//! The market maker's brain: events in, intents out.
//!
//! This is a plain state machine. It never waits on the network and never
//! talks to an exchange, so everything it decides can be tested in a
//! millisecond with made-up events (see the tests at the bottom).
//!
//! It keeps track of what it *believes* rests on the book: one bid and one
//! ask at most. It updates that belief the moment it asks for a change, and
//! corrects it if the executor reports a failure.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};

use crate::book::Book;
use crate::channel::{self, Channel};
use crate::clock;
use crate::config::Config;
use crate::events::{Event, Fill, FlowMarket, Intent, Order, Side};
use crate::fair_value::{FairValue, NotReady};
use crate::flow::Cvd;
use crate::indicators::{self, Candles};
use crate::inventory::Inventory;
use crate::momentum::Momentum;
use crate::strategy::{self, Adjust, Quotes, Ticks};
use crate::volatility::Volatility;

/// The most `momentum_lean` may shift fair value, in bps.
const MAX_MOMENTUM_LEAN_BPS: Decimal = Decimal::TEN;

/// How much Binance history the volatility spread looks at.
const VOL_WINDOW: Duration = Duration::from_secs(60);

/// Spot "clearly" buying or selling (`cvd_spot_lead_bps`): at least this
/// lopsided over the long window, while perps are within `PERPS_FLAT` of even.
const SPOT_LEADS: f64 = 0.3;
const PERPS_FLAT: f64 = 0.15;
/// Spot and perps "both clearly" buying or selling (`cvd_agree_bps`).
const BOTH_CLEAR: f64 = 0.15;

/// MACD only counts as "well above/below zero" past this fraction of the price.
const MACD_THRESHOLD: f64 = 0.0003;

/// How often to check our fills against the exchange's record.
const FILL_CHECK_EVERY: Duration = Duration::from_secs(10);

pub struct MarketMaker {
    config: Config,
    /// Which prices the exchange accepts on this market.
    ticks: Ticks,
    fair: FairValue,
    /// How jumpy Binance is (only with `vol_spread_mult`).
    volatility: Option<Volatility>,
    /// Which way Binance is going (only with `momentum_lean`).
    momentum: Option<Momentum>,
    /// Binance's channel over `channel_secs` (only with `channel_lean_bps`).
    channel: Option<Channel>,
    /// Binance's move over `big_move_secs` (only with `big_move_bps`).
    big_move: Option<Momentum>,
    /// Binance's move over `jump_ms` (only with `jump_bps`).
    jump: Option<Momentum>,
    /// After a Binance jump: which of our sides steps back, and until when.
    jump_side: Option<(Side, Instant)>,
    /// Since when we've held the current position (long or short), for `max_hold_secs`.
    position_since: Option<Instant>,
    last_position_sign: Decimal,
    /// Fills waiting to be scored `markout_secs` later: when, side, price.
    unscored_fills: VecDeque<(Instant, Side, Decimal)>,
    /// The latest fill scores (bps, + = the price went our way), for `markout_guard_bps`.
    markouts: VecDeque<Decimal>,
    /// Candles of Binance's price for the indicator leans (each only when
    /// its setting is on).
    rsi_fast: Option<Candles>,
    rsi_slow: Option<Candles>,
    macd_candles: Option<Candles>,
    /// The latest MACD turn (+1 up, -1 down) and until when it counts.
    macd_signal: Option<(i32, Instant)>,
    /// Aggressive buying and selling on Binance perps and Bybit spot (only
    /// with a CVD lean).
    cvd: Option<Cvd>,
    /// Wall-clock time of the latest Binance price (unix seconds), for the
    /// time-of-day settings. In a replay it is the recording's own time.
    wall_secs: Option<i64>,
    /// Since when we've held a position the channel bounce favours, near an
    /// edge (only with `channel_hold`).
    holding_since: Option<Instant>,
    /// Our recent fills: when, which side, how much (only with `fill_imbalance_bps`).
    recent_fills: VecDeque<(Instant, Side, Decimal)>,
    book: Option<(Book, Instant)>,
    bid: Option<Order>,
    ask: Option<Order>,
    /// When we asked for the resting bid and ask; they expire `quote_ttl_secs` later.
    bid_since: Option<Instant>,
    ask_since: Option<Instant>,
    inventory: Inventory,
    next_client_id: u64,
    last_requote: Option<Instant>,
    last_summary: Option<Instant>,
    last_fill_check: Option<Instant>,
    /// Set when something means we must not quote again this run, and why.
    stopped: Option<&'static str>,
    /// Fills counted, and what they earned against fair value at the time.
    trades: u64,
    spread_profit: Decimal,
    /// Why we are (or aren't) quoting; logged when it changes.
    status: &'static str,
}

impl MarketMaker {
    pub fn new(config: Config, ticks: Ticks) -> Self {
        // Start ids from the clock so they never repeat across restarts.
        let next_client_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_millis() as u64 * 1000);
        // Moves over one requote gap: how far the price can go before we can follow.
        let volatility = config.vol_spread_mult.map(|_| {
            Volatility::new(
                Duration::from_millis(config.min_requote_ms.max(100)),
                VOL_WINDOW,
            )
        });
        let momentum = config
            .momentum_lean
            .map(|_| Momentum::new(Duration::from_millis(config.momentum_ms)));
        let big_move = config
            .big_move_bps
            .map(|_| Momentum::new(Duration::from_secs(config.big_move_secs)));
        let jump = config
            .jump_bps
            .map(|_| Momentum::new(Duration::from_millis(config.jump_ms)));
        let channel = config
            .channel_lean_bps
            .map(|_| Channel::new(Duration::from_secs(config.channel_secs)));
        let candles =
            |on: bool, secs: u64| on.then(|| Candles::new(Duration::from_secs(secs), 120));
        let rsi_fast = candles(config.rsi_fast_lean_bps.is_some(), config.rsi_fast_secs);
        let rsi_slow = candles(config.rsi_slow_lean_bps.is_some(), config.rsi_slow_secs);
        let macd_candles = candles(config.macd_lean_bps.is_some(), config.macd_secs);
        let cvd = config
            .cvd_enabled()
            .then(|| Cvd::new(Duration::from_secs(config.cvd_long_secs)));
        let fair = FairValue::new(config.bybit_weight);
        Self {
            config,
            ticks,
            fair,
            volatility,
            momentum,
            big_move,
            jump,
            jump_side: None,
            position_since: None,
            last_position_sign: Decimal::ZERO,
            unscored_fills: VecDeque::new(),
            markouts: VecDeque::new(),
            channel,
            recent_fills: VecDeque::new(),
            holding_since: None,
            rsi_fast,
            rsi_slow,
            macd_candles,
            macd_signal: None,
            cvd,
            wall_secs: None,
            book: None,
            bid: None,
            ask: None,
            bid_since: None,
            ask_since: None,
            inventory: Inventory::default(),
            next_client_id,
            last_requote: None,
            last_summary: None,
            last_fill_check: None,
            stopped: None,
            trades: 0,
            spread_profit: Decimal::ZERO,
            status: "",
        }
    }

    /// First thing on startup: clear out stale orders and learn our position.
    pub fn start(&mut self) -> Vec<Intent> {
        vec![Intent::CancelAll, Intent::SyncPosition]
    }

    /// Last thing before exiting: cancel everything, then catch up on any
    /// fill that landed just before the cancel did.
    pub fn stop(&mut self) -> Vec<Intent> {
        let mut intents = self.pull();
        intents.push(Intent::SyncFills);
        intents
    }

    /// Update what we know. Returns intents only when an event demands an
    /// immediate reaction; normal quoting happens in [`Self::requote`].
    pub fn on_event(&mut self, event: &Event, now: Instant) -> Vec<Intent> {
        match event {
            Event::Reference { bid, ask, stamp } => {
                self.fair.on_binance(*bid, *ask, stamp.received_at);
                if stamp.received_unix_us > 0 {
                    self.wall_secs = Some((stamp.received_unix_us / 1_000_000) as i64);
                }
                let mid = (*bid + *ask) / Decimal::TWO;
                if let Some(volatility) = &mut self.volatility {
                    volatility.on_price(mid, stamp.received_at);
                }
                if let Some(momentum) = &mut self.momentum {
                    momentum.on_price(mid, stamp.received_at);
                }
                if let Some(big_move) = &mut self.big_move {
                    big_move.on_price(mid, stamp.received_at);
                }
                self.watch_for_jumps(mid, stamp.received_at);
                self.score_fills(now);
                if let Some(channel) = &mut self.channel {
                    channel.on_price(mid.to_f64().unwrap_or(0.0), stamp.received_at);
                }
                let price = mid.to_f64().unwrap_or(0.0);
                for candles in [&mut self.rsi_fast, &mut self.rsi_slow]
                    .into_iter()
                    .flatten()
                {
                    candles.on_price(price, stamp.received_at);
                }
                if let Some(candles) = &mut self.macd_candles
                    && candles.on_price(price, stamp.received_at)
                {
                    let turn = indicators::macd_turn(candles.closes(), MACD_THRESHOLD);
                    if turn != 0 {
                        let lasts = Duration::from_secs(self.config.macd_secs * 6);
                        self.macd_signal = Some((turn, stamp.received_at + lasts));
                    }
                }
                self.track_holding(now);
            }
            Event::SecondReference { bid, ask, stamp } => {
                self.fair.on_bybit(*bid, *ask, stamp.received_at)
            }
            Event::History(closes) => self.load_history(closes, now),
            Event::Book(book, _) => {
                if let Some(mid) = book.mid() {
                    self.fair
                        .on_venue_mid(mid, now, self.reference_stale(), self.basis_halflife());
                    self.inventory.mark(mid);
                }
                self.book = Some((book.clone(), now));
            }
            Event::Flow {
                market,
                buy,
                sell,
                stamp,
            } => {
                if let Some(cvd) = &mut self.cvd {
                    let (buy, sell) = (buy.to_f64().unwrap_or(0.0), sell.to_f64().unwrap_or(0.0));
                    cvd.on_flow(*market, buy, sell, stamp.received_at);
                }
            }
            Event::BookLost => self.book = None,
            Event::Fill(fill) => self.on_fill(fill, now),
            Event::OrderGone { client_id } => self.forget(*client_id),
            Event::PlaceFailed { client_ids } => client_ids.iter().for_each(|id| self.forget(*id)),
            Event::CancelFailed => {
                // An order we tried to cancel may still be resting. Cancel everything.
                tracing::warn!("a cancel failed; cancelling all our orders");
                return self.pull();
            }
            Event::Position(venue) => {
                if *venue != self.inventory.position {
                    tracing::warn!(ours = %self.inventory.position, exchange = %venue, "using the exchange's position");
                    self.inventory.adopt(*venue);
                    self.track_position_age(now);
                }
                // The bot never holds more than max_position, so a bigger
                // position was opened by hand. Quoting would trade it down.
                if venue.abs() > self.config.max_position && self.stopped.is_none() {
                    tracing::error!(
                        "this account holds {venue} {}, more than max_position ({}). That isn't the \
                         bot's position, so it won't trade it. Close it, or raise max_position.",
                        self.config.symbol,
                        self.config.max_position
                    );
                    self.stopped =
                        Some("stopped: position bigger than max_position (opened by hand?)");
                    return self.pull();
                }
            }
            Event::Reconnecting => {
                // We may have missed fills or cancels: pull everything, catch up on fills.
                tracing::warn!("exchange reconnecting: pulling quotes and checking our fills");
                self.book = None;
                let mut intents = self.pull();
                intents.push(Intent::SyncFills);
                return intents;
            }
            Event::Tick => {
                if self
                    .last_summary
                    .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(10))
                {
                    self.log_summary(now);
                    self.last_summary = Some(now);
                }
                if self
                    .last_fill_check
                    .is_none_or(|t| now.duration_since(t) >= FILL_CHECK_EVERY)
                {
                    self.last_fill_check = Some(now);
                    return vec![Intent::SyncFills];
                }
            }
            // Other people's trades only matter to the paper executor.
            Event::Trade { .. }
            | Event::Disconnected(_)
            | Event::Shutdown
            | Event::OrderLive { .. }
            | Event::Sent { .. } => {}
        }
        Vec::new()
    }

    /// Compare the quotes we want with what rests, and say what to change.
    pub fn requote(&mut self, now: Instant) -> Vec<Intent> {
        let (wanted, status) = self.wanted_quotes(now);
        if status != self.status {
            tracing::info!("{status}");
            self.status = status;
        }

        // Rate-limit replacing quotes, but never delay pulling them.
        let pulling = wanted.bid.is_none() && wanted.ask.is_none();
        let min_gap = Duration::from_millis(self.config.min_requote_ms);
        let waiting = !pulling
            && self
                .last_requote
                .is_some_and(|t| now.duration_since(t) < min_gap);

        // Replace a quote at half its lifetime, long before it expires.
        let refresh_after = Duration::from_secs(self.config.quote_ttl_secs) / 2;
        let mut intents = Vec::new();
        for (side, want) in [(Side::Buy, wanted.bid), (Side::Sell, wanted.ask)] {
            let resting = *self.slot(side);
            // While we wait out the gap, only a quote in the market's way moves.
            if waiting && !self.in_the_way(side, resting, want) {
                continue;
            }
            let young = self
                .since(side)
                .is_some_and(|t| now.duration_since(t) < refresh_after);
            let keep = match (resting, want) {
                (Some(order), Some(price)) => {
                    young && drift_bps(order.price, price) < self.config.requote_threshold_bps
                }
                (None, None) => true,
                _ => false,
            };
            if keep {
                continue;
            }
            let new = want.map(|price| Order {
                side,
                price,
                size: self.config.order_size,
                client_id: self.new_client_id(),
            });
            intents.push(match (resting, new) {
                // Moving a quote is one request: no moment with nothing on the book.
                (Some(old), Some(new)) => Intent::Replace {
                    old: old.client_id,
                    new,
                },
                (Some(old), None) => Intent::Cancel {
                    client_id: old.client_id,
                },
                (None, Some(new)) => Intent::Place(new),
                (None, None) => unreachable!("kept above"),
            });
            *self.slot(side) = new;
            *self.since(side) = Some(now);
        }
        if !intents.is_empty() {
            self.last_requote = Some(now);
        }
        intents
    }

    /// Has fair value (Binance) moved towards this resting order by at least
    /// `urgent_requote_bps`? Then the market is about to trade with a price we
    /// no longer want: a sell left too cheap, or a buy left too dear.
    fn in_the_way(&self, side: Side, resting: Option<Order>, want: Option<Decimal>) -> bool {
        let (Some(urgent), Some(order), Some(price)) =
            (self.config.urgent_requote_bps, resting, want)
        else {
            return false;
        };
        let towards = match side {
            Side::Buy => order.price > price,  // we'd now bid lower
            Side::Sell => order.price < price, // we'd now ask higher
        };
        towards && drift_bps(order.price, price) >= urgent
    }

    fn wanted_quotes(&self, now: Instant) -> (Quotes, &'static str) {
        let none = Quotes::default();
        if let Some(why) = self.stopped {
            return (none, why);
        }
        let Some((book, at)) = &self.book else {
            return (none, "waiting for the order book");
        };
        if now.duration_since(*at) > Duration::from_secs(self.config.book_stale_secs) {
            return (none, "order book is stale, not quoting");
        }
        match self.fair.get(now, self.reference_stale()) {
            Ok(fair) => {
                let quotes = strategy::quote_adjusted(
                    self.lean_with_binance(fair, now),
                    self.inventory.position,
                    &self.config,
                    book,
                    self.ticks,
                    self.spread_bps(),
                    self.adjust(now),
                );
                (self.join_only(quotes, book), "quoting")
            }
            Err(NotReady::NoPrice) => (none, "waiting for Binance"),
            Err(NotReady::Stale) => (none, "Binance price is stale, not quoting"),
            Err(NotReady::WarmingUp) => (
                none,
                "learning the price gap to Binance (takes about a minute)",
            ),
        }
    }

    fn on_fill(&mut self, fill: &Fill, now: Instant) {
        if !self.inventory.on_fill(fill) {
            return;
        }
        self.track_holding(now);
        self.track_position_age(now);
        if self.config.markout_guard_bps.is_some() {
            self.unscored_fills.push_back((now, fill.side, fill.price));
        }
        // What this fill earned against fair value right now: the spread part
        // of our profit (the rest is what the position did afterwards).
        self.trades += 1;
        if self.config.fill_imbalance_bps.is_some() {
            self.recent_fills.push_back((now, fill.side, fill.size));
            let keep = Duration::from_secs(self.config.fill_imbalance_secs);
            while self
                .recent_fills
                .front()
                .is_some_and(|(at, _, _)| now.saturating_duration_since(*at) > keep)
            {
                self.recent_fills.pop_front();
            }
        }
        if let Ok(fair) = self.fair.get(now, self.reference_stale()) {
            self.spread_profit += match fill.side {
                Side::Buy => (fair - fill.price) * fill.size,
                Side::Sell => (fill.price - fair) * fill.size,
            };
        }
        if fill.order_finished
            && let Some(id) = fill.client_id
        {
            self.forget(id);
        }
        let pnl = self.pnl();
        tracing::info!(
            "FILL: {:?} {} @ {} | position {} | pnl ${}",
            fill.side,
            fill.size,
            fill.price,
            self.inventory.position,
            show(pnl.map(|p| p.round_dp(4)))
        );
        if self.stopped.is_none() && pnl.is_some_and(|p| p <= -self.config.max_loss_usd) {
            tracing::error!(
                "loss limit of ${} hit: no more quoting this run",
                self.config.max_loss_usd
            );
            self.stopped = Some("stopped: loss limit hit");
        }
    }

    /// Cancel everything and forget it.
    fn pull(&mut self) -> Vec<Intent> {
        self.bid = None;
        self.ask = None;
        vec![Intent::CancelAll]
    }

    fn forget(&mut self, client_id: u64) {
        for side in [Side::Buy, Side::Sell] {
            let slot = self.slot(side);
            if slot.is_some_and(|o| o.client_id == client_id) {
                *slot = None;
            }
        }
    }

    fn slot(&mut self, side: Side) -> &mut Option<Order> {
        match side {
            Side::Buy => &mut self.bid,
            Side::Sell => &mut self.ask,
        }
    }

    fn since(&mut self, side: Side) -> &mut Option<Instant> {
        match side {
            Side::Buy => &mut self.bid_since,
            Side::Sell => &mut self.ask_since,
        }
    }

    fn new_client_id(&mut self) -> u64 {
        self.next_client_id += 1;
        self.next_client_id
    }

    fn mid(&self) -> Option<Decimal> {
        self.book.as_ref().and_then(|(book, _)| book.mid())
    }

    fn pnl(&self) -> Option<Decimal> {
        self.mid().map(|mid| self.inventory.pnl(mid))
    }

    fn reference_stale(&self) -> Duration {
        Duration::from_secs(self.config.reference_stale_secs)
    }

    fn basis_halflife(&self) -> Duration {
        Duration::from_secs(self.config.basis_halflife_secs)
    }

    /// Fair value shifted the way Binance just went (with `momentum_lean`)
    /// and towards the line of a clean channel (with `channel_lean_bps`).
    fn lean_with_binance(&self, fair: Decimal, now: Instant) -> Decimal {
        let mut shift = self.momentum_shift_bps()
            + self.channel_shift_bps()
            + self.indicator_shift_bps(now)
            + self.cvd_shift_bps(now)
            + self.book_shift_bps();
        if let Some(cap) = self.config.max_total_lean_bps {
            shift = shift.clamp(-cap, cap);
        }
        if shift.is_zero() {
            return fair;
        }
        fair * (Decimal::ONE + shift / Decimal::from(10_000))
    }

    /// With `join_only`: never better than the best price others show. Our
    /// own resting order isn't "others", so a level that is only us is skipped.
    fn join_only(&self, quotes: Quotes, book: &Book) -> Quotes {
        if !self.config.join_only {
            return quotes;
        }
        let others = |levels: Vec<(&Decimal, &Decimal)>, ours: &Option<Order>| {
            levels.into_iter().find_map(|(price, size)| {
                let mine = ours
                    .as_ref()
                    .filter(|o| o.price == *price)
                    .map_or(Decimal::ZERO, |o| o.size);
                (*size > mine).then_some(*price)
            })
        };
        let best_bid = others(book.bids.iter().rev().collect(), &self.bid);
        let best_ask = others(book.asks.iter().collect(), &self.ask);
        Quotes {
            bid: quotes.bid.map(|b| best_bid.map_or(b, |best| b.min(best))),
            ask: quotes.ask.map(|a| best_ask.map_or(a, |best| a.max(best))),
        }
    }

    /// Rebuild the slow signals (channel, RSI and MACD candles) from past
    /// 1-minute closes, oldest first, as (seconds ago, close). They start
    /// fresh: the few seconds of live prices they had are dropped, so the
    /// prices stay in time order. Points from before this machine started
    /// can't be placed on its clock and are skipped.
    fn load_history(&mut self, closes: &[(u64, Decimal)], now: Instant) {
        let candles =
            |on: bool, secs: u64| on.then(|| Candles::new(Duration::from_secs(secs), 120));
        let mut channel = self
            .config
            .channel_lean_bps
            .map(|_| Channel::new(Duration::from_secs(self.config.channel_secs)));
        let mut rsi_fast = candles(self.rsi_fast.is_some(), self.config.rsi_fast_secs);
        let mut rsi_slow = candles(self.rsi_slow.is_some(), self.config.rsi_slow_secs);
        let mut macd = candles(self.macd_candles.is_some(), self.config.macd_secs);
        for (ago, close) in closes {
            let (Some(at), Some(price)) =
                (now.checked_sub(Duration::from_secs(*ago)), close.to_f64())
            else {
                continue;
            };
            if let Some(c) = &mut channel {
                c.on_price(price, at);
            }
            for c in [&mut rsi_fast, &mut rsi_slow, &mut macd]
                .into_iter()
                .flatten()
            {
                c.on_price(price, at);
            }
        }
        if channel.is_some() {
            self.channel = channel;
        }
        if rsi_fast.is_some() {
            self.rsi_fast = rsi_fast;
        }
        if rsi_slow.is_some() {
            self.rsi_slow = rsi_slow;
        }
        if macd.is_some() {
            self.macd_candles = macd;
        }
    }

    /// With `book_lean_bps`: lean toward the side of the venue's own book
    /// with less size behind it. When far more is waiting to sell than to
    /// buy, the next tick is more often down. Our own resting orders are left
    /// out, so the bot doesn't lean on itself.
    fn book_shift_bps(&self) -> Decimal {
        let (Some(bps), Some((book, _))) = (self.config.book_lean_bps, &self.book) else {
            return Decimal::ZERO;
        };
        let levels = self.config.book_lean_levels as usize;
        let ours = |order: &Option<Order>, price: &Decimal| {
            order
                .as_ref()
                .filter(|o| o.price == *price)
                .map_or(Decimal::ZERO, |o| o.size)
        };
        let side_size = |levels_iter: Vec<(&Decimal, &Decimal)>, order: &Option<Order>| {
            levels_iter
                .into_iter()
                .map(|(price, size)| (*size - ours(order, price)).max(Decimal::ZERO))
                .sum::<Decimal>()
        };
        let bids = side_size(book.bids.iter().rev().take(levels).collect(), &self.bid);
        let asks = side_size(book.asks.iter().take(levels).collect(), &self.ask);
        let total = bids + asks;
        if total.is_zero() {
            return Decimal::ZERO;
        }
        bps * (bids - asks) / total
    }

    /// The CVD leans: with (or, for negative settings, against) who has
    /// been more aggressive over the short and long windows, perps and spot
    /// together; shrunk when perps and spot disagree (`cvd_divergence`).
    fn cvd_shift_bps(&self, now: Instant) -> Decimal {
        let Some(cvd) = &self.cvd else {
            return Decimal::ZERO;
        };
        let both = |secs: u64| -> Option<f64> {
            let window = Duration::from_secs(secs);
            let perp = cvd.imbalance(FlowMarket::Perp, window, now);
            let spot = cvd.imbalance(FlowMarket::Spot, window, now);
            match (perp, spot) {
                (Some(p), Some(s)) => Some((p + s) / 2.0),
                (one, other) => one.or(other),
            }
        };
        let lean = |bps: Option<Decimal>, secs: u64| -> f64 {
            match (bps.and_then(|b| b.to_f64()), both(secs)) {
                (Some(b), Some(i)) => b * i,
                _ => 0.0,
            }
        };
        let mut shift = lean(self.config.cvd_short_lean_bps, self.config.cvd_short_secs)
            + lean(self.config.cvd_long_lean_bps, self.config.cvd_long_secs);
        if let Some(shrink) = self.config.cvd_divergence.and_then(|d| d.to_f64()) {
            let window = Duration::from_secs(self.config.cvd_long_secs);
            let perp = cvd.imbalance(FlowMarket::Perp, window, now);
            let spot = cvd.imbalance(FlowMarket::Spot, window, now);
            if let (Some(p), Some(s)) = (perp, spot)
                && p * s < 0.0
            {
                shift *= 1.0 - shrink;
            }
        }
        if let Some(lead) = self.config.cvd_spot_lead_bps.and_then(|b| b.to_f64()) {
            let window = Duration::from_secs(self.config.cvd_long_secs);
            let perp = cvd.imbalance(FlowMarket::Perp, window, now).unwrap_or(0.0);
            if let Some(spot) = cvd.imbalance(FlowMarket::Spot, window, now)
                && spot.abs() >= SPOT_LEADS
                && perp.abs() < PERPS_FLAT
            {
                shift += lead * spot.signum();
            }
        }
        if let Some(agree) = self.config.cvd_agree_bps.and_then(|b| b.to_f64()) {
            let window = Duration::from_secs(self.config.cvd_long_secs);
            let perp = cvd.imbalance(FlowMarket::Perp, window, now);
            let spot = cvd.imbalance(FlowMarket::Spot, window, now);
            if let (Some(p), Some(s)) = (perp, spot)
                && p * s > 0.0
                && p.abs() >= BOTH_CLEAR
                && s.abs() >= BOTH_CLEAR
            {
                shift += agree * s.signum();
            }
        }
        Decimal::from_f64(shift).unwrap_or_default().round_dp(4)
    }

    /// The RSI and MACD leans (each only when its setting is on).
    fn indicator_shift_bps(&self, now: Instant) -> Decimal {
        let mut shift = Decimal::ZERO;
        let rsi_of = |c: &Option<Candles>| c.as_ref().and_then(|c| indicators::rsi(c.closes(), 14));
        if let Some(bps) = self.config.rsi_fast_lean_bps
            && rsi_of(&self.rsi_fast).is_some_and(|r| r > 70.0)
        {
            shift -= bps; // overbought: quick run-ups tended to fade
        }
        if let Some(bps) = self.config.rsi_slow_lean_bps
            && rsi_of(&self.rsi_slow).is_some_and(|r| r < 30.0)
        {
            shift += bps; // oversold on the slow candles: tended to recover
        }
        if let (Some(bps), Some((turn, until))) = (self.config.macd_lean_bps, self.macd_signal)
            && now < until
        {
            shift += bps * Decimal::from(turn);
        }
        shift
    }

    fn momentum_shift_bps(&self) -> Decimal {
        let (Some(lean), Some(momentum)) = (self.config.momentum_lean, &self.momentum) else {
            return Decimal::ZERO;
        };
        momentum.move_bps().map_or(Decimal::ZERO, |moved| {
            (moved * lean).clamp(-MAX_MOMENTUM_LEAN_BPS, MAX_MOMENTUM_LEAN_BPS)
        })
    }

    /// Near the lower edge of a clean channel: up (prices tend to bounce
    /// back up); near the upper edge: down. Full lean two typical distances
    /// from the line; none once the channel has broken.
    fn channel_shift_bps(&self) -> Decimal {
        let (Some(_), Some(channel)) = (self.config.channel_lean_bps, &self.channel) else {
            return Decimal::ZERO;
        };
        channel
            .position()
            .map_or(Decimal::ZERO, |p| self.channel_shift_for(p))
    }

    fn channel_shift_for(&self, p: channel::Position) -> Decimal {
        let Some(max) = self.config.channel_lean_bps else {
            return Decimal::ZERO;
        };
        let min_fit = self.config.channel_fit;
        if p.fit < min_fit || p.distance.abs() > channel::BROKEN {
            return Decimal::ZERO;
        }
        let mut towards_line = (-p.distance / 2.0).clamp(-1.0, 1.0);
        // Fade out between two typical distances and the break, instead of
        // dropping from the full lean to none at the break.
        if self.config.channel_fade && p.distance.abs() > 2.0 {
            towards_line *= (channel::BROKEN - p.distance.abs()) / (channel::BROKEN - 2.0);
        }
        // Cleaner channels lean harder: half the lean at the minimum fit,
        // all of it for a perfect line.
        if self.config.channel_scale_by_fit {
            towards_line *= 0.5 + 0.5 * ((p.fit - min_fit) / (1.0 - min_fit)).clamp(0.0, 1.0);
        }
        (max * Decimal::from_f64(towards_line).unwrap_or_default()).round_dp(4)
    }

    /// Where the price is in a clean, unbroken channel (`None` otherwise).
    fn clean_channel(&self) -> Option<channel::Position> {
        let p = self.channel.as_ref()?.position()?;
        (p.fit >= self.config.channel_fit && p.distance.abs() <= channel::BROKEN).then_some(p)
    }

    /// With `channel_hold`: +1 when our position is the kind the bounce
    /// favours near this edge (long near the bottom, short near the top),
    /// -1 for the other kind, 0 when not near an edge or flat.
    fn channel_bias(&self) -> i32 {
        let Some(p) = self.clean_channel() else {
            return 0;
        };
        let position = self.inventory.position;
        if p.distance.abs() < 1.0 || position.is_zero() {
            return 0;
        }
        let long = position > Decimal::ZERO;
        if (p.distance < 0.0) == long { 1 } else { -1 }
    }

    /// Note when we started holding a favoured position near an edge.
    fn track_holding(&mut self, now: Instant) {
        if self.config.channel_hold.is_none() {
            return;
        }
        if self.channel_bias() == 1 {
            self.holding_since.get_or_insert(now);
        } else {
            self.holding_since = None;
        }
    }

    /// How much of the skew to apply with `channel_hold` (1 = normal).
    fn hold_skew(&self, now: Instant) -> Decimal {
        let (Some(hold), Some(p)) = (self.config.channel_hold, self.clean_channel()) else {
            return Decimal::ONE;
        };
        match self.channel_bias() {
            1 => {
                let held = self.holding_since.map_or(0.0, |since| {
                    now.saturating_duration_since(since).as_secs_f64()
                });
                // Past this channel's usual time back to the line: stop waiting.
                if held > p.return_secs {
                    Decimal::ONE
                } else {
                    Decimal::ONE - hold
                }
            }
            -1 => Decimal::ONE + hold,
            _ => Decimal::ONE,
        }
    }

    /// Position handling on top of the plain quote (see `fill_imbalance_bps`
    /// and `big_move_bps`).
    fn adjust(&self, now: Instant) -> Adjust {
        let mut adjust = Adjust::NONE;
        if let Some(bps) = self.config.fill_imbalance_bps {
            // From -1 (all our recent fills were sells) to +1 (all buys).
            let keep = Duration::from_secs(self.config.fill_imbalance_secs);
            let (mut bought, mut sold) = (Decimal::ZERO, Decimal::ZERO);
            for (at, side, size) in &self.recent_fills {
                if now.saturating_duration_since(*at) <= keep {
                    match side {
                        Side::Buy => bought += size,
                        Side::Sell => sold += size,
                    }
                }
            }
            let total = bought + sold;
            if !total.is_zero() {
                let lopsided = (bought - sold) / total;
                adjust.bid_bps = bps * lopsided.max(Decimal::ZERO);
                adjust.ask_bps = bps * (-lopsided).max(Decimal::ZERO);
            }
        }
        if let Some((side, until)) = self.jump_side
            && now < until
        {
            let widen = self.config.jump_widen_bps;
            match side {
                Side::Buy => adjust.bid_bps += widen,
                Side::Sell => adjust.ask_bps += widen,
            }
        }
        if let (Some(limit), Some(since)) = (self.config.max_hold_secs, self.position_since)
            && now.saturating_duration_since(since) >= Duration::from_secs(limit)
        {
            // Closing side closer, adding side further out.
            let exit = self.config.hold_exit_bps;
            if self.inventory.position > Decimal::ZERO {
                adjust.ask_bps -= exit;
                adjust.bid_bps += exit;
            } else if self.inventory.position < Decimal::ZERO {
                adjust.bid_bps -= exit;
                adjust.ask_bps += exit;
            }
        }
        adjust.skew = self.hold_skew(now);
        if let (Some(limit), Some(big_move)) = (self.config.big_move_bps, &self.big_move)
            && let Some(moved) = big_move.move_bps()
        {
            let position = self.inventory.position;
            let against = (position > Decimal::ZERO && moved <= -limit)
                || (position < Decimal::ZERO && moved >= limit);
            if against {
                adjust.skew = Decimal::ZERO;
            }
        }
        adjust
    }

    /// Start the holding clock when a position opens or flips side, stop it when flat.
    fn track_position_age(&mut self, now: Instant) {
        let position = self.inventory.position;
        let side = if position > Decimal::ZERO {
            Decimal::ONE
        } else if position < Decimal::ZERO {
            Decimal::NEGATIVE_ONE
        } else {
            Decimal::ZERO
        };
        if position.is_zero() {
            self.position_since = None;
        } else if self.position_since.is_none() || self.last_position_sign != side {
            self.position_since = Some(now);
        }
        self.last_position_sign = side;
    }

    /// With `markout_guard_bps`: score fills that are `markout_secs` old
    /// against today's fair value, keeping the last `markout_fills` scores.
    fn score_fills(&mut self, now: Instant) {
        if self.config.markout_guard_bps.is_none() {
            return;
        }
        let wait = Duration::from_secs(self.config.markout_secs);
        let Ok(fair) = self.fair.get(now, self.reference_stale()) else {
            return;
        };
        while let Some(&(at, side, price)) = self.unscored_fills.front() {
            if now.saturating_duration_since(at) < wait || price.is_zero() {
                break;
            }
            self.unscored_fills.pop_front();
            let moved = (fair - price) / price * Decimal::from(10_000);
            self.markouts.push_back(match side {
                Side::Buy => moved,
                Side::Sell => -moved,
            });
            while self.markouts.len() > self.config.markout_fills {
                self.markouts.pop_front();
            }
        }
    }

    /// `markout_widen_bps` while the average of the last `markout_fills`
    /// fill scores is below minus `markout_guard_bps`.
    fn markout_bps(&self) -> Decimal {
        let Some(guard) = self.config.markout_guard_bps else {
            return Decimal::ZERO;
        };
        if self.markouts.len() < self.config.markout_fills {
            return Decimal::ZERO;
        }
        let average = self.markouts.iter().sum::<Decimal>() / Decimal::from(self.markouts.len());
        if average < -guard {
            self.config.markout_widen_bps
        } else {
            Decimal::ZERO
        }
    }

    /// With `jump_bps`: when Binance has just moved that far within
    /// `jump_ms`, the venue usually follows over the next seconds, so the
    /// side the move is heading for (our ask when Binance rises, our bid when
    /// it falls) would be filled at a stale price. Step that side back for
    /// `jump_hold_secs`.
    fn watch_for_jumps(&mut self, mid: Decimal, at: Instant) {
        let (Some(limit), Some(jump)) = (self.config.jump_bps, &mut self.jump) else {
            return;
        };
        jump.on_price(mid, at);
        if let Some(moved) = jump.move_bps()
            && moved.abs() >= limit
        {
            let side = if moved > Decimal::ZERO {
                Side::Sell
            } else {
                Side::Buy
            };
            let until = at + Duration::from_secs(self.config.jump_hold_secs);
            self.jump_side = Some((side, until));
        }
    }

    /// The spread to quote: `spread_bps`, or wider if the market is jumpy.
    fn spread_bps(&self) -> Decimal {
        let jumpy = match (self.config.vol_spread_mult, &self.volatility) {
            (Some(mult), Some(volatility)) => volatility.move_bps().map(|m| m * mult),
            _ => None,
        };
        let spread = jumpy.map_or(self.config.spread_bps, |j| j.max(self.config.spread_bps));
        spread + self.time_of_day_bps() + self.markout_bps()
    }

    /// `busy_spread_bps` around the US open (weekdays, New York time) and
    /// `weekend_spread_bps` on UTC weekends; never pushes the spread below 0.1 bps.
    fn time_of_day_bps(&self) -> Decimal {
        let Some(now) = self.wall_secs else {
            return Decimal::ZERO;
        };
        let mut extra = Decimal::ZERO;
        if let Some(busy) = self.config.busy_spread_bps {
            let (day, minute) = clock::new_york(now);
            let start = clock::parse_hhmm(&self.config.busy_start).unwrap_or(540);
            let end = clock::parse_hhmm(&self.config.busy_end).unwrap_or(690);
            if day < 5 && (start..end).contains(&minute) {
                extra += busy;
            }
        }
        if let Some(weekend) = self.config.weekend_spread_bps
            && clock::utc_weekend(now)
        {
            extra += weekend;
        }
        if let Some(event) = self.config.event_spread_bps
            && self.near_event(now)
        {
            extra += event;
        }
        // Keep at least 0.1 bps of spread whatever the weekend setting says.
        extra.max(Decimal::new(1, 1) - self.config.spread_bps)
    }

    /// Within `event_before_mins` before, or `event_after_mins` after, a
    /// scheduled event from the calendar?
    fn near_event(&self, now: i64) -> bool {
        let before = self.config.event_before_mins as i64 * 60;
        let after = self.config.event_after_mins as i64 * 60;
        self.config
            .event_times
            .iter()
            .any(|&t| now >= t - before && now < t + after)
    }

    /// How this run went so far (for the backtester).
    pub fn results(&self) -> Results {
        Results {
            trades: self.trades,
            spread_profit: self.spread_profit,
            fees: self.inventory.fees,
            position: self.inventory.position,
            after_fees: self.pnl(),
            stopped: self.stopped.is_some(),
        }
    }

    pub fn log_summary(&self, now: Instant) {
        let fair = self.fair.get(now, self.reference_stale()).ok();
        tracing::info!(
            "mid {} | fair {} | our bid {} ask {} | position {} | pnl ${} (fees ${})",
            show(self.mid()),
            show(fair.map(|f| f.round_dp(4))),
            show(self.bid.map(|o| o.price)),
            show(self.ask.map(|o| o.price)),
            self.inventory.position,
            show(self.pnl().map(|p| p.round_dp(4))),
            self.inventory.fees
        );
        if self.volatility.is_some() {
            tracing::info!("spread now {} bps", self.spread_bps().round_dp(2));
        }
    }
}

/// How a run went: see [`MarketMaker::results`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Results {
    pub trades: u64,
    /// What the fills earned against fair value when they happened.
    pub spread_profit: Decimal,
    pub fees: Decimal,
    pub position: Decimal,
    /// Profit after fees, valuing the position at the mid (None: no mid yet).
    pub after_fees: Option<Decimal>,
    /// The loss limit (or a too-big position) stopped quoting.
    pub stopped: bool,
}

/// A number, or "-" when we don't have one yet.
fn show(value: Option<Decimal>) -> String {
    value.map_or_else(|| "-".to_string(), |v| v.to_string())
}

/// How far apart two prices are, in basis points.
fn drift_bps(a: Decimal, b: Decimal) -> Decimal {
    if b.is_zero() {
        return Decimal::MAX;
    }
    (a - b).abs() / b * Decimal::from(10_000)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::events::Stamp;
    use crate::fair_value::WARMUP;

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    /// A market maker that has watched Binance at 100 and Bullet at 100 long
    /// enough to trust its fair value of 100. Returns it and the current time.
    fn warmed_up() -> (MarketMaker, Instant) {
        let mut config = Config::load(Path::new("bot.toml")).unwrap();
        config.spread_bps = d("10");
        config.skew_bps = Decimal::ZERO;
        config.order_size = d("1");
        config.max_position = d("2");
        config.requote_threshold_bps = d("5");
        config.min_requote_ms = 0;
        let mut mm = MarketMaker::new(config, Ticks::Fixed(d("0.01")));
        let start = Instant::now();
        let book = Book::from_levels(&[(d("99.5"), d("10"))], &[(d("100.5"), d("10"))]);
        for s in 0..=WARMUP.as_secs() {
            let t = start + Duration::from_secs(s);
            mm.on_event(
                &Event::Reference {
                    bid: d("99.5"),
                    ask: d("100.5"),
                    stamp: Stamp::at(t),
                },
                t,
            );
            mm.on_event(&Event::Book(book.clone(), Stamp::at(t)), t);
        }
        (mm, start + WARMUP)
    }

    fn places(intents: &[Intent]) -> Vec<(Side, Decimal)> {
        intents
            .iter()
            .filter_map(|i| match i {
                Intent::Place(o) | Intent::Replace { new: o, .. } => Some((o.side, o.price)),
                _ => None,
            })
            .collect()
    }

    /// Binance's best bid and ask moved to these, `after` from `start`.
    fn binance(mm: &mut MarketMaker, bid: &str, ask: &str, at: Instant) {
        let event = Event::Reference {
            bid: d(bid),
            ask: d(ask),
            stamp: Stamp::at(at),
        };
        mm.on_event(&event, at);
    }

    /// Warmed up, quoting 99.90 / 100.10, and just requoted: the next
    /// ordinary requote has to wait 2 s.
    fn quoting_with_urgent(urgent: Option<&str>) -> (MarketMaker, Instant) {
        let (mut mm, now) = warmed_up();
        mm.config.min_requote_ms = 2000;
        mm.config.urgent_requote_bps = urgent.map(d);
        assert_eq!(
            places(&mm.requote(now)),
            vec![(Side::Buy, d("99.90")), (Side::Sell, d("100.10"))]
        );
        (mm, now)
    }

    #[test]
    fn a_binance_jump_up_moves_our_ask_at_once() {
        let (mut mm, now) = quoting_with_urgent(Some("5"));
        // Binance up 10 bps, 0.1 s after we quoted: our ask at 100.10 is now cheap.
        let soon = now + Duration::from_millis(100);
        binance(&mut mm, "99.6", "100.6", soon);
        assert_eq!(
            places(&mm.requote(soon)),
            vec![(Side::Sell, d("100.21"))],
            "only the side in the way moves; the bid can wait"
        );
    }

    #[test]
    fn a_binance_jump_down_moves_our_bid_at_once() {
        let (mut mm, now) = quoting_with_urgent(Some("5"));
        let soon = now + Duration::from_millis(100);
        binance(&mut mm, "99.4", "100.4", soon);
        assert_eq!(places(&mm.requote(soon)), vec![(Side::Buy, d("99.80"))]);
    }

    #[test]
    fn a_small_move_still_waits_for_the_requote_gap() {
        let (mut mm, now) = quoting_with_urgent(Some("5"));
        // Up 3 bps: past the 5 bps requote threshold? No. Urgent? No.
        let soon = now + Duration::from_millis(100);
        binance(&mut mm, "99.53", "100.53", soon);
        assert!(mm.requote(soon).is_empty());
    }

    #[test]
    fn without_urgent_requotes_a_jump_waits_too() {
        let (mut mm, now) = quoting_with_urgent(None);
        let soon = now + Duration::from_millis(100);
        binance(&mut mm, "99.6", "100.6", soon);
        assert!(mm.requote(soon).is_empty(), "the old behaviour");
        // Once the gap has passed, both sides move.
        let later = now + Duration::from_millis(2000);
        binance(&mut mm, "99.6", "100.6", later);
        assert_eq!(places(&mm.requote(later)).len(), 2);
    }

    /// Warmed up (1 s requote gap), then 60 s of Binance moving `swing` up
    /// and back every second, with the books following. Returns how far each
    /// quote then sits from their midpoint, in bps (half the bid-ask width).
    fn spread_after(swing: &str, vol_mult: Option<&str>) -> Decimal {
        let (mut mm, start) = warmed_up();
        mm.config.min_requote_ms = 1000;
        mm.config.vol_spread_mult = vol_mult.map(d);
        mm.volatility = mm
            .config
            .vol_spread_mult
            .map(|_| Volatility::new(Duration::from_secs(1), VOL_WINDOW));
        let mut now = start;
        for step in 0..600u64 {
            now = start + Duration::from_millis(step * 100);
            let mid = if (step / 10) % 2 == 0 {
                d("100")
            } else {
                d("100") + d(swing)
            };
            let half = d("0.5");
            mm.on_event(
                &Event::Reference {
                    bid: mid - half,
                    ask: mid + half,
                    stamp: Stamp::at(now),
                },
                now,
            );
            let book = Book::from_levels(&[(mid - half, d("10"))], &[(mid + half, d("10"))]);
            mm.on_event(&Event::Book(book, Stamp::at(now)), now);
        }
        let intents = mm.requote(now + Duration::from_secs(2));
        let p = places(&intents);
        let (bid, ask) = (p[0].1, p[1].1);
        ((ask - bid) / (ask + bid) * Decimal::from(10_000)).round_dp(1)
    }

    #[test]
    fn a_jumpy_market_widens_the_spread() {
        // Binance swings 20 bps a second; spread at least 1 x that typical move.
        let spread = spread_after("0.2", Some("1"));
        assert!(spread >= d("19"), "quoted {spread} bps, expected about 20");
    }

    #[test]
    fn a_calm_market_keeps_the_minimum_spread() {
        // Swings of 1 bp: 1 x 1 bp is below spread_bps (10), so 10 it is
        // (give or take the rounding to the 0.01 price step).
        let spread = spread_after("0.01", Some("1"));
        assert!(
            spread >= d("9.5") && spread <= d("11"),
            "quoted {spread} bps"
        );
    }

    #[test]
    fn without_vol_spread_mult_the_spread_is_fixed() {
        let spread = spread_after("0.2", None);
        assert!(
            spread >= d("9.5") && spread <= d("11"),
            "quoted {spread} bps"
        );
    }

    /// Warmed up, then Binance moves `by` (in price) over one second, with
    /// the book following. Returns the bid and ask quoted right after.
    fn quotes_after_binance_moves(by: &str, lean: Option<&str>) -> (Decimal, Decimal) {
        let (mut mm, start) = warmed_up();
        mm.config.momentum_lean = lean.map(d);
        mm.momentum = mm
            .config
            .momentum_lean
            .map(|_| Momentum::new(Duration::from_secs(1)));
        let mut now = start;
        for step in 0..=50u64 {
            now = start + Duration::from_millis(step * 20);
            let mid = d("100") + d(by) * Decimal::from(step) / Decimal::from(50);
            let half = d("0.5");
            let reference = Event::Reference {
                bid: mid - half,
                ask: mid + half,
                stamp: Stamp::at(now),
            };
            mm.on_event(&reference, now);
        }
        let p = places(&mm.requote(now));
        (p[0].1, p[1].1)
    }

    #[test]
    fn leans_the_way_binance_just_moved() {
        // Binance up 10 bps in a second; lean 0.5 shifts both quotes up 5 bps.
        let (bid, ask) = quotes_after_binance_moves("0.1", None);
        let (lean_bid, lean_ask) = quotes_after_binance_moves("0.1", Some("0.5"));
        assert_eq!(lean_bid - bid, d("0.05"));
        assert_eq!(lean_ask - ask, d("0.05"));
    }

    #[test]
    fn leans_down_when_binance_falls() {
        let (bid, _) = quotes_after_binance_moves("-0.1", None);
        let (lean_bid, _) = quotes_after_binance_moves("-0.1", Some("0.5"));
        assert_eq!(lean_bid - bid, d("-0.05"));
    }

    #[test]
    fn the_lean_is_capped() {
        // Binance up 20 bps: lean 1 would shift 20 bps, capped at 10 (0.10).
        let (bid, _) = quotes_after_binance_moves("0.2", None);
        let (lean_bid, _) = quotes_after_binance_moves("0.2", Some("1"));
        assert_eq!(lean_bid - bid, d("0.10"));
    }

    #[test]
    fn no_lean_when_binance_is_still() {
        assert_eq!(
            quotes_after_binance_moves("0", Some("0.5")),
            quotes_after_binance_moves("0", None)
        );
    }

    #[test]
    fn counts_trades_and_the_spread_each_one_earned() {
        let (mut mm, now) = warmed_up();
        mm.requote(now);
        // Fair value is 100. A buy at 99.90 earned 0.10 x 2 = 0.20 against it.
        let fill = Fill {
            trade_id: 1,
            client_id: None,
            side: Side::Buy,
            price: d("99.90"),
            size: d("2"),
            fee: d("0.01"),
            order_finished: false,
        };
        mm.on_event(&Event::Fill(fill.clone()), now);
        mm.on_event(&Event::Fill(fill), now); // the same fill again: not counted twice
        let r = mm.results();
        assert_eq!(
            (r.trades, r.spread_profit, r.fees),
            (1, d("0.20"), d("0.01"))
        );
        assert_eq!(r.position, d("2"));
    }

    #[test]
    fn shutdown_cancels_everything_then_checks_fills() {
        let (mut mm, now) = warmed_up();
        mm.requote(now);
        assert_eq!(mm.stop(), vec![Intent::CancelAll, Intent::SyncFills]);
    }

    #[test]
    fn startup_clears_old_orders_and_reads_the_position() {
        let (mut mm, _) = warmed_up();
        assert_eq!(mm.start(), vec![Intent::CancelAll, Intent::SyncPosition]);
    }

    #[test]
    fn quotes_both_sides_once_warmed_up() {
        let (mut mm, now) = warmed_up();
        assert_eq!(
            places(&mm.requote(now)),
            vec![(Side::Buy, d("99.90")), (Side::Sell, d("100.10"))]
        );
        assert!(mm.requote(now).is_empty(), "nothing changed, nothing to do");
    }

    #[test]
    fn does_not_quote_before_the_basis_is_learned() {
        let (mut mm, now) = warmed_up();
        mm.fair = FairValue::default();
        mm.on_event(
            &Event::Reference {
                bid: d("99.5"),
                ask: d("100.5"),
                stamp: Stamp::at(now),
            },
            now,
        );
        assert!(mm.requote(now).is_empty());
    }

    #[test]
    fn small_moves_keep_the_quote_big_moves_replace_it() {
        let (mut mm, now) = warmed_up();
        mm.requote(now);
        // Binance up 2 bps: under the 5 bps threshold, keep.
        mm.on_event(
            &Event::Reference {
                bid: d("99.52"),
                ask: d("100.52"),
                stamp: Stamp::at(now),
            },
            now,
        );
        assert!(mm.requote(now).is_empty());
        // Up 10 bps: cancel both, place both.
        mm.on_event(
            &Event::Reference {
                bid: d("99.6"),
                ask: d("100.6"),
                stamp: Stamp::at(now),
            },
            now,
        );
        let intents = mm.requote(now);
        assert!(
            intents.iter().all(|i| matches!(i, Intent::Replace { .. })),
            "moved quotes are replaced in one request: {intents:?}"
        );
        // Fair 100.10: bid 99.9999 rounds down, ask 100.2001 rounds up.
        assert_eq!(
            places(&intents),
            vec![(Side::Buy, d("99.99")), (Side::Sell, d("100.21"))]
        );
    }

    #[test]
    fn refreshes_quotes_before_they_expire() {
        let (mut mm, now) = warmed_up();
        mm.requote(now);
        let half_life = Duration::from_secs(mm.config.quote_ttl_secs) / 2;
        // The market doesn't move, but keeps ticking so nothing goes stale.
        let book = mm.book.clone().unwrap().0;
        let tick = |mm: &mut MarketMaker, t: Instant| {
            mm.on_event(
                &Event::Reference {
                    bid: d("99.5"),
                    ask: d("100.5"),
                    stamp: Stamp::at(t),
                },
                t,
            );
            mm.on_event(&Event::Book(book.clone(), Stamp::at(t)), t);
        };
        let young = now + half_life - Duration::from_secs(1);
        tick(&mut mm, young);
        assert!(mm.requote(young).is_empty(), "still young: keep");
        tick(&mut mm, now + half_life);
        let intents = mm.requote(now + half_life);
        assert_eq!(
            places(&intents),
            vec![(Side::Buy, d("99.90")), (Side::Sell, d("100.10"))],
            "same prices, fresh orders"
        );
        assert!(
            intents.iter().all(|i| matches!(i, Intent::Replace { .. })),
            "{intents:?}"
        );
    }

    #[test]
    fn pulls_quotes_when_binance_goes_quiet() {
        let (mut mm, now) = warmed_up();
        mm.requote(now);
        let later = now + Duration::from_secs(mm.config.reference_stale_secs + 1);
        // Bullet keeps updating, Binance doesn't.
        let book = mm.book.clone().unwrap().0;
        mm.on_event(&Event::Book(book, Stamp::at(later)), later);
        let intents = mm.requote(later);
        assert_eq!(intents.len(), 2);
        assert!(
            intents.iter().all(|i| matches!(i, Intent::Cancel { .. })),
            "{intents:?}"
        );
    }

    /// We bought (or sold) 1 at 100, trade `id`, with no order of ours behind it.
    fn filled(mm: &mut MarketMaker, id: u64, side: Side, at: Instant) {
        let fill = Fill {
            trade_id: id,
            client_id: None,
            side,
            price: d("100"),
            size: d("1"),
            fee: Decimal::ZERO,
            order_finished: false,
        };
        mm.on_event(&Event::Fill(fill), at);
    }

    /// Binance and the book both still at 99.5 / 100.5 at `at`.
    fn still(mm: &mut MarketMaker, at: Instant) {
        binance(mm, "99.5", "100.5", at);
        let book = Book::from_levels(&[(d("99.5"), d("10"))], &[(d("100.5"), d("10"))]);
        mm.on_event(&Event::Book(book, Stamp::at(at)), at);
    }

    #[test]
    fn lopsided_fills_push_that_side_away_until_they_age_out() {
        let (mut mm, now) = warmed_up();
        mm.config.max_position = d("10");
        mm.config.fill_imbalance_bps = Some(d("10"));
        // Sold to twice in a row: we bought 2. Someone may know something.
        filled(&mut mm, 1, Side::Buy, now);
        filled(&mut mm, 2, Side::Buy, now);
        let q = mm.wanted_quotes(now).0;
        assert_eq!((q.bid, q.ask), (Some(d("99.80")), Some(d("100.10"))));
        // A sell evens it out half way: 2 bought, 1 sold, a third lopsided.
        filled(&mut mm, 3, Side::Sell, now);
        let q = mm.wanted_quotes(now).0;
        assert_eq!(q.bid, Some(d("99.86")), "10 bps x 1/3 further away");
        // A minute later those fills no longer count.
        let later = now + Duration::from_secs(61);
        still(&mut mm, later);
        let q = mm.wanted_quotes(later).0;
        assert_eq!((q.bid, q.ask), (Some(d("99.90")), Some(d("100.10"))));
    }

    /// Long 1 (half of max 2) with 10 bps skew, then Binance falls 30 bps.
    fn long_after_a_drop(big_move: Option<&str>) -> Quotes {
        let (mut mm, now) = warmed_up();
        mm.config.skew_bps = d("10");
        mm.config.big_move_bps = big_move.map(d);
        mm.config.big_move_secs = 60;
        mm.big_move = mm
            .config
            .big_move_bps
            .map(|_| Momentum::new(Duration::from_secs(60)));
        // Replay the warm-up's Binance prices into the new tracker.
        for s in 0..=60 {
            if let Some(b) = &mut mm.big_move {
                b.on_price(d("100"), now - Duration::from_secs(60 - s));
            }
        }
        filled(&mut mm, 1, Side::Buy, now);
        let soon = now + Duration::from_secs(1);
        binance(&mut mm, "99.2", "100.2", soon);
        mm.wanted_quotes(soon).0
    }

    /// A clean two-hour climb in Binance fed to the channel, ending at `last`
    /// (the climb's line ends near 100.0 x 1.012); returns fair value's lean.
    fn channel_lean_at(last: f64) -> Decimal {
        let (mut mm, now) = warmed_up();
        mm.config.channel_lean_bps = Some(d("2"));
        let mut channel = Channel::new(Duration::from_secs(7200));
        let start = now - Duration::from_secs(7200);
        for m in 0..120u64 {
            let wiggle = if m % 2 == 0 { 0.02 } else { -0.02 };
            channel.on_price(
                100.0 + 0.01 * m as f64 + wiggle,
                start + Duration::from_secs(60 * m),
            );
        }
        channel.on_price(last, now);
        mm.channel = Some(channel);
        mm.channel_shift_bps()
    }

    #[test]
    fn leans_towards_the_line_of_a_clean_channel() {
        assert!(channel_lean_at(101.17) > Decimal::ZERO, "a dip: lean up");
        assert!(
            channel_lean_at(101.23) < Decimal::ZERO,
            "a spike: lean down"
        );
        assert!(
            channel_lean_at(101.2).abs() < d("1"),
            "on the line: little lean"
        );
        assert!(channel_lean_at(101.2).abs() <= d("2"), "never past the max");
        assert_eq!(
            channel_lean_at(100.5),
            Decimal::ZERO,
            "a broken channel: no lean"
        );
    }

    /// The channel lean (max 2 bps) for a price at `distance` in a channel of `fit`.
    fn lean_with(fade: bool, by_fit: bool, distance: f64, fit: f64) -> Decimal {
        let (mut mm, _) = warmed_up();
        mm.config.channel_lean_bps = Some(d("2"));
        mm.config.channel_fade = fade;
        mm.config.channel_scale_by_fit = by_fit;
        mm.channel_shift_for(channel::Position {
            fit,
            distance,
            return_secs: 1800.0,
        })
    }

    /// The climb channel ending at `last`, holding `position` (max 2), with
    /// `channel_hold` 0.5; returns the skew multiplier `seconds` after we
    /// started holding.
    fn hold_skew_at(last: f64, position: &str, seconds: u64) -> Decimal {
        let (mut mm, now) = warmed_up();
        mm.config.channel_lean_bps = Some(d("2"));
        mm.config.channel_hold = Some(d("0.5"));
        let mut channel = Channel::new(Duration::from_secs(7200));
        let start = now - Duration::from_secs(7200);
        for m in 0..120u64 {
            let wiggle = if m % 2 == 0 { 0.02 } else { -0.02 };
            channel.on_price(
                100.0 + 0.01 * m as f64 + wiggle,
                start + Duration::from_secs(60 * m),
            );
        }
        channel.on_price(last, now);
        mm.channel = Some(channel);
        mm.inventory.position = d(position);
        mm.track_holding(now);
        mm.hold_skew(now + Duration::from_secs(seconds))
    }

    #[test]
    fn near_the_bottom_a_long_is_held_and_a_short_cut() {
        // A dip to the lower edge: hold a long (half the skew), cut a short (1.5x).
        assert_eq!(hold_skew_at(101.17, "1", 60), d("0.5"));
        assert_eq!(hold_skew_at(101.17, "-1", 60), d("1.5"));
        // Near the top it's the other way round.
        assert_eq!(hold_skew_at(101.23, "-1", 60), d("0.5"));
        assert_eq!(hold_skew_at(101.23, "1", 60), d("1.5"));
        // On the line, or flat: normal skew.
        assert_eq!(hold_skew_at(101.2, "1", 60), d("1"));
        assert_eq!(hold_skew_at(101.17, "0", 60), d("1"));
    }

    #[test]
    fn holding_stops_after_the_channels_own_return_time() {
        // This channel has no measured return time, so a quarter of its
        // two hours: 30 minutes. After that, back to the normal skew.
        assert_eq!(hold_skew_at(101.17, "1", 29 * 60), d("0.5"));
        assert_eq!(hold_skew_at(101.17, "1", 31 * 60), d("1"));
    }

    #[test]
    fn a_broken_channel_holds_nothing() {
        assert_eq!(hold_skew_at(100.5, "1", 60), d("1"));
    }

    #[test]
    fn indicator_leans_follow_rsi_and_macd() {
        let (mut mm, now) = warmed_up();
        mm.config.rsi_fast_lean_bps = Some(d("1"));
        mm.config.rsi_slow_lean_bps = Some(d("2"));
        mm.config.macd_lean_bps = Some(d("0.5"));
        assert_eq!(mm.indicator_shift_bps(now), Decimal::ZERO, "no candles yet");
        // Twenty fast candles, all up: RSI 100, overbought: lean down 1.
        let mut fast = Candles::new(Duration::from_secs(300), 120);
        let start = now - Duration::from_secs(300 * 21);
        for i in 0..=21u64 {
            fast.on_price(100.0 + i as f64, start + Duration::from_secs(300 * i));
        }
        mm.rsi_fast = Some(fast);
        assert_eq!(mm.indicator_shift_bps(now), d("-1"));
        // Twenty slow candles, all down: oversold, lean up 2; together +1.
        let mut slow = Candles::new(Duration::from_secs(3600), 120);
        let start = now - Duration::from_secs(3600 * 21);
        for i in 0..=21u64 {
            slow.on_price(100.0 - i as f64, start + Duration::from_secs(3600 * i));
        }
        mm.rsi_slow = Some(slow);
        assert_eq!(mm.indicator_shift_bps(now), d("1"));
        // A MACD turn down, still in force: another half bps down.
        mm.macd_signal = Some((-1, now + Duration::from_secs(60)));
        assert_eq!(mm.indicator_shift_bps(now), d("0.5"));
        // ...and once it has run out, gone again.
        assert_eq!(
            mm.indicator_shift_bps(now + Duration::from_secs(61)),
            d("1")
        );
    }

    /// CVD set up with `short`/`long` leans; perps and spot as given (buy, sell)
    /// over the last minute, and for the long window the same plus `earlier`.
    fn cvd_lean(
        short: &str,
        long: &str,
        divergence: Option<&str>,
        perp: (f64, f64),
        spot: (f64, f64),
    ) -> Decimal {
        let (mut mm, now) = warmed_up();
        mm.config.cvd_short_lean_bps = Some(d(short));
        mm.config.cvd_long_lean_bps = Some(d(long));
        mm.config.cvd_divergence = divergence.map(d);
        let mut cvd = Cvd::new(Duration::from_secs(900));
        cvd.on_flow(
            FlowMarket::Perp,
            perp.0,
            perp.1,
            now - Duration::from_secs(30),
        );
        cvd.on_flow(
            FlowMarket::Spot,
            spot.0,
            spot.1,
            now - Duration::from_secs(30),
        );
        mm.cvd = Some(cvd);
        mm.cvd_shift_bps(now)
    }

    #[test]
    fn leans_with_the_order_flow() {
        // Perps 3 bought / 1 sold (+0.5), spot all bought (+1): together +0.75.
        // Short lean 2 and long lean 1 (same trades in both windows): 2.25 bps up.
        assert_eq!(cvd_lean("2", "1", None, (3.0, 1.0), (1.0, 0.0)), d("2.25"));
        // A negative setting leans against the flow.
        assert_eq!(
            cvd_lean("-2", "-1", None, (3.0, 1.0), (1.0, 0.0)),
            d("-2.25")
        );
    }

    /// Only the spot-lead lean (1 bps), with perps and spot as given.
    fn spot_lead(perp: (f64, f64), spot: (f64, f64)) -> Decimal {
        let (mut mm, now) = warmed_up();
        mm.config.cvd_spot_lead_bps = Some(d("1"));
        let mut cvd = Cvd::new(Duration::from_secs(900));
        cvd.on_flow(
            FlowMarket::Perp,
            perp.0,
            perp.1,
            now - Duration::from_secs(30),
        );
        cvd.on_flow(
            FlowMarket::Spot,
            spot.0,
            spot.1,
            now - Duration::from_secs(30),
        );
        mm.cvd = Some(cvd);
        mm.cvd_shift_bps(now)
    }

    /// Only the agree lean (0.5 bps), with perps and spot as given.
    fn agree(perp: (f64, f64), spot: (f64, f64)) -> Decimal {
        let (mut mm, now) = warmed_up();
        mm.config.cvd_agree_bps = Some(d("0.5"));
        let mut cvd = Cvd::new(Duration::from_secs(900));
        cvd.on_flow(
            FlowMarket::Perp,
            perp.0,
            perp.1,
            now - Duration::from_secs(30),
        );
        cvd.on_flow(
            FlowMarket::Spot,
            spot.0,
            spot.1,
            now - Duration::from_secs(30),
        );
        mm.cvd = Some(cvd);
        mm.cvd_shift_bps(now)
    }

    #[test]
    fn past_prices_fill_the_slow_signals_at_startup() {
        let (mut mm, now) = warmed_up();
        // Short windows so the test needs only 20 minutes of past prices:
        // 1-minute RSI candles and a 10-minute channel.
        mm.config.rsi_slow_lean_bps = Some(d("2"));
        mm.config.rsi_slow_secs = 60;
        mm.rsi_slow = Some(Candles::new(Duration::from_secs(60), 120));
        mm.config.channel_lean_bps = Some(d("2"));
        mm.config.channel_secs = 600;
        mm.channel = Some(Channel::new(Duration::from_secs(600)));
        // 20 minutes of 1-minute closes, falling steadily.
        let closes: Vec<(u64, Decimal)> = (1..=20u64)
            .rev()
            .map(|m| {
                (
                    m * 60,
                    Decimal::from(100) + Decimal::from(m) / Decimal::from(10),
                )
            })
            .collect();
        // Past prices can't be placed before this machine started.
        if now.checked_sub(Duration::from_secs(20 * 60)).is_none() {
            return;
        }
        assert_eq!(
            mm.rsi_slow.as_ref().unwrap().closes().len(),
            0,
            "empty before"
        );
        mm.on_event(&Event::History(closes), now);
        let rsi = indicators::rsi(mm.rsi_slow.as_ref().unwrap().closes(), 14).unwrap();
        assert!(rsi < 30.0, "20 minutes of falling prices: {rsi}");
        assert!(
            mm.channel.as_ref().unwrap().position().is_some(),
            "the channel is full"
        );
    }

    #[test]
    fn fair_value_leans_toward_the_thin_side_of_the_book() {
        let (mut mm, now) = warmed_up();
        mm.config.book_lean_bps = Some(d("2"));
        mm.config.book_lean_levels = 1;
        // 10 to buy at the best bid, 30 to sell at the best ask: sellers are
        // heavier, so the price is more likely to tick down. Imbalance -0.5.
        let book = Book::from_levels(&[(d("99.5"), d("10"))], &[(d("100.5"), d("30"))]);
        mm.book = Some((book, now));
        assert_eq!(mm.lean_with_binance(d("100"), now), d("99.99"), "-1 bps");
        // Our own 20 resting at the best ask don't count: 10 vs 10, no lean.
        mm.ask = Some(Order {
            side: Side::Sell,
            price: d("100.5"),
            size: d("20"),
            client_id: 7,
        });
        assert_eq!(mm.lean_with_binance(d("100"), now), d("100"));
        // Off by default.
        mm.config.book_lean_bps = None;
        mm.ask = None;
        assert_eq!(mm.lean_with_binance(d("100"), now), d("100"));
    }

    #[test]
    fn the_total_lean_can_be_capped() {
        let (mut mm, now) = warmed_up();
        // Two leans pointing the same way: RSI overbought (-1) and a MACD turn down (-2).
        mm.config.rsi_fast_lean_bps = Some(d("1"));
        mm.config.macd_lean_bps = Some(d("2"));
        let mut fast = Candles::new(Duration::from_secs(300), 120);
        let start = now - Duration::from_secs(300 * 21);
        for i in 0..=21u64 {
            fast.on_price(100.0 + i as f64, start + Duration::from_secs(300 * i));
        }
        mm.rsi_fast = Some(fast);
        mm.macd_signal = Some((-1, now + Duration::from_secs(60)));
        let fair = d("100");
        assert_eq!(
            mm.lean_with_binance(fair, now),
            d("99.97"),
            "-3 bps uncapped"
        );
        mm.config.max_total_lean_bps = Some(d("2"));
        assert_eq!(
            mm.lean_with_binance(fair, now),
            d("99.98"),
            "capped at -2 bps"
        );
    }

    #[test]
    fn a_negative_agree_lean_leans_against_the_crowd() {
        let (mut mm, now) = warmed_up();
        mm.config.cvd_agree_bps = Some(d("-0.5"));
        let mut cvd = Cvd::new(Duration::from_secs(900));
        cvd.on_flow(FlowMarket::Perp, 3.0, 1.0, now - Duration::from_secs(30));
        cvd.on_flow(FlowMarket::Spot, 3.0, 1.0, now - Duration::from_secs(30));
        mm.cvd = Some(cvd);
        assert_eq!(mm.cvd_shift_bps(now), d("-0.5"), "both buying: lean down");
    }

    #[test]
    fn spot_and_perps_buying_together_lean_up_a_little() {
        assert_eq!(agree((3.0, 1.0), (3.0, 1.0)), d("0.5"), "both +0.5");
        assert_eq!(agree((1.0, 3.0), (1.0, 3.0)), d("-0.5"), "both selling");
        assert_eq!(
            agree((3.0, 1.0), (1.0, 3.0)),
            Decimal::ZERO,
            "they disagree"
        );
        assert_eq!(agree((10.0, 10.0), (3.0, 1.0)), Decimal::ZERO, "perps flat");
    }

    #[test]
    fn spot_buying_while_perps_are_flat_leans_up() {
        assert_eq!(
            spot_lead((10.0, 10.0), (3.0, 1.0)),
            d("1"),
            "spot +0.5, perps even"
        );
        assert_eq!(spot_lead((10.0, 10.0), (1.0, 3.0)), d("-1"), "spot selling");
        assert_eq!(
            spot_lead((15.0, 5.0), (3.0, 1.0)),
            Decimal::ZERO,
            "perps not flat"
        );
        assert_eq!(
            spot_lead((10.0, 10.0), (11.0, 10.0)),
            Decimal::ZERO,
            "spot only slightly up"
        );
    }

    #[test]
    fn perps_and_spot_disagreeing_shrinks_the_lean() {
        // Perps buy (+0.5), spot sells (-1): together -0.25; long lean 2: -0.5,
        // and with divergence 0.5 only half of that.
        assert_eq!(
            cvd_lean("0.0001", "2", None, (3.0, 1.0), (0.0, 1.0)).round_dp(2),
            d("-0.5")
        );
        assert_eq!(
            cvd_lean("0.0001", "2", Some("0.5"), (3.0, 1.0), (0.0, 1.0)).round_dp(2),
            d("-0.25")
        );
    }

    /// The spread with busy 2 bps and weekend -1 bps, at a UTC time (unix seconds).
    fn spread_at(unix_secs: i64) -> Decimal {
        let (mut mm, _) = warmed_up();
        mm.config.busy_spread_bps = Some(d("2"));
        mm.config.weekend_spread_bps = Some(d("-1"));
        mm.wall_secs = Some(unix_secs);
        mm.spread_bps()
    }

    #[test]
    fn wider_around_scheduled_news() {
        // CPI on Tuesday 2026-11-10 08:30 New York = 13:30 UTC.
        let cpi = 1_794_009_600 + 3 * 86_400 + 13 * 3600 + 30 * 60;
        let (mut mm, _) = warmed_up();
        mm.config.event_spread_bps = Some(d("3"));
        mm.config.event_times = vec![cpi];
        let mut at = |secs: i64| {
            mm.wall_secs = Some(secs);
            mm.spread_bps()
        };
        assert_eq!(at(cpi - 5 * 60 - 1), d("10"), "before the window");
        assert_eq!(at(cpi - 5 * 60), d("13"), "5 minutes before");
        assert_eq!(at(cpi + 14 * 60), d("13"), "just after");
        assert_eq!(at(cpi + 15 * 60), d("10"), "15 minutes after: over");
    }

    #[test]
    fn wider_around_the_us_open_tighter_at_weekends() {
        // warmed_up quotes 10 bps. Friday 2026-11-06 (winter): the open is 14:30 UTC.
        let friday = 1_794_009_600 - 86_400; // 2026-11-06 00:00 UTC
        assert_eq!(
            spread_at(friday + 13 * 3600 + 59 * 60),
            d("10"),
            "13:59 UTC: not yet"
        );
        assert_eq!(
            spread_at(friday + 14 * 3600),
            d("12"),
            "14:00 UTC = 09:00 New York"
        );
        assert_eq!(
            spread_at(friday + 16 * 3600 + 29 * 60),
            d("12"),
            "16:29 UTC"
        );
        assert_eq!(
            spread_at(friday + 16 * 3600 + 30 * 60),
            d("10"),
            "16:30 UTC: over"
        );
        assert_eq!(
            spread_at(friday + 86_400 + 15 * 3600),
            d("9"),
            "Saturday: tighter"
        );
    }

    #[test]
    fn the_channel_lean_can_fade_before_the_break() {
        // 2.5 typical distances below the line: full lean without the fade,
        // half of it with (half way from 2 to the break at 3).
        assert_eq!(lean_with(false, false, -2.5, 0.9), d("2"));
        assert_eq!(lean_with(true, false, -2.5, 0.9), d("1"));
        assert_eq!(
            lean_with(true, false, -1.0, 0.9),
            d("1"),
            "no fade inside 2"
        );
        assert_eq!(lean_with(true, false, 3.5, 0.9), Decimal::ZERO, "broken");
    }

    #[test]
    fn cleaner_channels_can_lean_harder() {
        // At the lower edge (1 typical distance): 1 bps plain.
        assert_eq!(lean_with(false, false, -1.0, 0.7), d("1"));
        assert_eq!(
            lean_with(false, true, -1.0, 0.7),
            d("0.5"),
            "minimum fit: half"
        );
        assert_eq!(lean_with(false, true, -1.0, 0.85), d("0.75"));
        assert_eq!(
            lean_with(false, true, -1.0, 1.0),
            d("1"),
            "perfect line: all"
        );
        assert_eq!(
            lean_with(false, true, -1.0, 0.6),
            Decimal::ZERO,
            "too messy"
        );
    }

    /// Binance at 100 for two seconds, then at `to` half a second later;
    /// the quotes `after` that, with or without the jump setting.
    fn quotes_after_jump(jump: Option<&str>, to: &str, after: Duration) -> Quotes {
        let (mut mm, now) = warmed_up();
        mm.config.jump_bps = jump.map(d);
        mm.config.jump_widen_bps = d("5");
        mm.config.jump_hold_secs = 10;
        mm.jump = mm
            .config
            .jump_bps
            .map(|_| Momentum::new(Duration::from_millis(2000)));
        // Two seconds of Binance at 100 first: the tracker needs that much history.
        for ms in [2000, 1500, 1000, 500, 0] {
            binance(&mut mm, "99.9", "100.1", now - Duration::from_millis(ms));
        }
        let jumped = now + Duration::from_millis(500);
        let ask = (d(to) + d("0.1")).to_string();
        let bid = (d(to) - d("0.1")).to_string();
        binance(&mut mm, &bid, &ask, jumped);
        // Binance stays there, so only the jump setting differs.
        let later = jumped + after;
        binance(&mut mm, &bid, &ask, later);
        mm.wanted_quotes(later).0
    }

    #[test]
    fn a_position_held_too_long_is_pushed_out() {
        // Long 1, quoting 99.90 / 100.10 (no skew). After max_hold_secs the
        // ask comes 2 bps closer to sell it, and the bid 2 bps further out.
        let (mut mm, now) = warmed_up();
        mm.config.max_hold_secs = Some(300);
        mm.config.hold_exit_bps = d("2");
        filled(&mut mm, 1, Side::Buy, now);
        let early = now + Duration::from_secs(100);
        still(&mut mm, early);
        let before = mm.wanted_quotes(early).0;
        let late = now + Duration::from_secs(301);
        still(&mut mm, late);
        let after = mm.wanted_quotes(late).0;
        assert!(
            before.ask.unwrap() - after.ask.unwrap() >= d("0.019"),
            "{before:?} {after:?}"
        );
        assert!(before.bid.unwrap() - after.bid.unwrap() >= d("0.019"));
        // Flat again: the clock stops.
        filled(&mut mm, 2, Side::Sell, late);
        let flat = mm.wanted_quotes(late).0;
        assert_eq!(flat.ask, before.ask);
    }

    #[test]
    fn join_only_never_beats_the_best_price_alone() {
        let (mut mm, now) = warmed_up();
        // Others: 99.85 bid / 100.15 ask. We'd quote 99.90 / 100.10, inside them.
        let book = Book::from_levels(
            &[(d("99.85"), d("5")), (d("99.80"), d("5"))],
            &[(d("100.15"), d("5")), (d("100.20"), d("5"))],
        );
        mm.on_event(&Event::Book(book.clone(), Stamp::at(now)), now);
        assert_eq!(
            mm.wanted_quotes(now).0.bid,
            Some(d("99.90")),
            "off: we improve"
        );
        mm.config.join_only = true;
        let q = mm.wanted_quotes(now).0;
        assert_eq!(
            (q.bid, q.ask),
            (Some(d("99.85")), Some(d("100.15"))),
            "we join"
        );
        // If the 99.85 bid is only our own order, the others' best is 99.80.
        mm.bid = Some(Order {
            side: Side::Buy,
            price: d("99.85"),
            size: d("5"),
            client_id: 9,
        });
        assert_eq!(mm.wanted_quotes(now).0.bid, Some(d("99.80")));
        // A wider quote than the best stays where it is.
        mm.config.spread_bps = d("30");
        mm.bid = None;
        assert_eq!(mm.wanted_quotes(now).0.bid, Some(d("99.70")));
    }

    #[test]
    fn bad_fills_widen_the_spread_until_they_recover() {
        let (mut mm, now) = warmed_up();
        mm.config.markout_guard_bps = Some(d("1"));
        mm.config.markout_widen_bps = d("2");
        mm.config.markout_secs = 30;
        mm.config.markout_fills = 10;
        let base = mm.spread_bps();
        // Ten buys at 100.10; 30 s later Binance (fair) is down at ~99.95: each about -15 bps.
        for i in 0..10u64 {
            let at = now + Duration::from_secs(i);
            mm.on_event(
                &Event::Fill(Fill {
                    trade_id: 100 + i,
                    client_id: None,
                    side: Side::Buy,
                    price: d("100.10"),
                    size: d("0.1"),
                    fee: Decimal::ZERO,
                    order_finished: false,
                }),
                at,
            );
        }
        let later = now + Duration::from_secs(45);
        binance(&mut mm, "99.85", "100.05", later);
        assert_eq!(mm.spread_bps(), base + d("2"), "picked off: wider");
        // Ten good fills (buys well under fair) bring the average back up.
        for i in 0..10u64 {
            let at = later + Duration::from_secs(i);
            mm.on_event(
                &Event::Fill(Fill {
                    trade_id: 200 + i,
                    client_id: None,
                    side: Side::Buy,
                    price: d("99.70"),
                    size: d("0.1"),
                    fee: Decimal::ZERO,
                    order_finished: false,
                }),
                at,
            );
        }
        binance(&mut mm, "99.85", "100.05", later + Duration::from_secs(60));
        assert_eq!(mm.spread_bps(), base, "recovered");
    }

    #[test]
    fn after_a_binance_jump_the_side_it_heads_for_steps_back() {
        // Up 5 bps (limit 3): our ask, which the move is heading for, goes 5 bps further out.
        let soon = Duration::from_secs(1);
        let normal = quotes_after_jump(None, "100.05", soon);
        let stepped = quotes_after_jump(Some("3"), "100.05", soon);
        assert_eq!(stepped.bid, normal.bid, "the bid is not at risk");
        let gap = stepped.ask.unwrap() - normal.ask.unwrap();
        assert!(
            gap >= d("0.04") && gap <= d("0.06"),
            "about 5 bps further: {gap}"
        );
        // Ten seconds later it is back to normal.
        let late = Duration::from_secs(11);
        assert_eq!(
            quotes_after_jump(Some("3"), "100.05", late),
            quotes_after_jump(None, "100.05", late)
        );
        // A 2 bps move doesn't trigger it.
        assert_eq!(
            quotes_after_jump(Some("3"), "100.02", soon),
            quotes_after_jump(None, "100.02", soon)
        );
        // Down 5 bps: now the bid steps back instead.
        let down = quotes_after_jump(Some("3"), "99.95", soon);
        let plain = quotes_after_jump(None, "99.95", soon);
        assert_eq!(down.ask, plain.ask);
        assert!(plain.bid.unwrap() - down.bid.unwrap() >= d("0.04"));
    }

    #[test]
    fn a_big_move_against_us_stops_the_skew() {
        // Normally the skew leans both quotes down 5 bps to sell the long.
        let normal = long_after_a_drop(None);
        assert_eq!(
            (normal.bid, normal.ask),
            (Some(d("99.55")), Some(d("99.75")))
        );
        // After a 30 bps drop (limit 20) we don't cut it cheaply: no skew.
        let held = long_after_a_drop(Some("20"));
        assert_eq!((held.bid, held.ask), (Some(d("99.60")), Some(d("99.80"))));
        // A 40 bps limit isn't reached: the skew stays.
        assert_eq!(long_after_a_drop(Some("40")), normal);
    }

    #[test]
    fn a_fill_moves_the_position_and_the_filled_side_is_requoted() {
        let (mut mm, now) = warmed_up();
        let intents = mm.requote(now);
        let Intent::Place(bid) = intents[0] else {
            panic!()
        };
        mm.on_event(
            &Event::Fill(Fill {
                trade_id: 1,
                client_id: Some(bid.client_id),
                side: Side::Buy,
                price: bid.price,
                size: d("1"),
                fee: Decimal::ZERO,
                order_finished: true,
            }),
            now,
        );
        assert_eq!(mm.inventory.position, d("1"));
        assert_eq!(
            places(&mm.requote(now)),
            vec![(Side::Buy, d("99.90"))],
            "only the filled side is replaced"
        );
    }

    #[test]
    fn hitting_the_loss_limit_pulls_quotes_for_good() {
        let (mut mm, now) = warmed_up();
        mm.requote(now);
        // Bought 1 at 110 with the mid at 100: down $10, limit is $2.
        mm.on_event(
            &Event::Fill(Fill {
                trade_id: 1,
                client_id: None,
                side: Side::Buy,
                price: d("110"),
                size: d("1"),
                fee: Decimal::ZERO,
                order_finished: false,
            }),
            now,
        );
        let intents = mm.requote(now);
        assert!(intents.iter().all(|i| matches!(i, Intent::Cancel { .. })) && !intents.is_empty());
        assert!(
            mm.requote(now + Duration::from_secs(60)).is_empty(),
            "and never quotes again"
        );
    }

    #[test]
    fn a_failed_place_is_forgotten_and_retried() {
        let (mut mm, now) = warmed_up();
        let intents = mm.requote(now);
        let ids = intents
            .iter()
            .filter_map(|i| {
                if let Intent::Place(o) = i {
                    Some(o.client_id)
                } else {
                    None
                }
            })
            .collect();
        mm.on_event(&Event::PlaceFailed { client_ids: ids }, now);
        assert_eq!(places(&mm.requote(now)).len(), 2);
    }

    #[test]
    fn adopts_a_small_position_from_the_exchange() {
        let (mut mm, now) = warmed_up();
        assert!(mm.on_event(&Event::Position(d("1")), now).is_empty());
        assert_eq!(mm.inventory.position, d("1"));
        assert!(!mm.requote(now).is_empty(), "still quotes");
    }

    #[test]
    fn refuses_to_trade_a_position_opened_by_hand() {
        // max_position is 2; the account already holds 5 (someone traded by hand).
        let (mut mm, now) = warmed_up();
        mm.requote(now);
        assert_eq!(
            mm.on_event(&Event::Position(d("5")), now),
            vec![Intent::CancelAll]
        );
        assert!(mm.requote(now).is_empty(), "never sells it down");
        assert!(mm.requote(now + Duration::from_secs(60)).is_empty());
    }

    #[test]
    fn checks_fills_against_the_exchange_every_ten_seconds() {
        let (mut mm, now) = warmed_up();
        assert_eq!(mm.on_event(&Event::Tick, now), vec![Intent::SyncFills]);
        assert!(
            mm.on_event(&Event::Tick, now + Duration::from_secs(5))
                .is_empty()
        );
        assert_eq!(
            mm.on_event(&Event::Tick, now + FILL_CHECK_EVERY),
            vec![Intent::SyncFills]
        );
    }

    #[test]
    fn a_fill_the_websocket_missed_is_recovered_once() {
        let (mut mm, now) = warmed_up();
        let fill = Fill {
            trade_id: 42,
            client_id: None,
            side: Side::Sell,
            price: d("100"),
            size: d("1"),
            fee: Decimal::ZERO,
            order_finished: false,
        };
        // The exchange's record brings it in; a late websocket copy changes nothing.
        mm.on_event(&Event::Fill(fill.clone()), now);
        mm.on_event(&Event::Fill(fill), now);
        assert_eq!(mm.inventory.position, d("-1"));
    }

    #[test]
    fn a_reconnect_pulls_everything_and_checks_fills() {
        let (mut mm, now) = warmed_up();
        mm.requote(now);
        assert_eq!(
            mm.on_event(&Event::Reconnecting, now),
            vec![Intent::CancelAll, Intent::SyncFills]
        );
        assert!(
            mm.requote(now).is_empty(),
            "no book until the next snapshot"
        );
    }
}
