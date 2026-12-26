//! Explains how the value of a portfolio changed between two snapshots.
//!
//! The change of each position is split into money that was added or taken out,
//! and gains or losses. How this works depends on the kind of the position:
//!
//! - Market positions: Purchases and sales are contributions. The rest is the
//!   effect of prices and exchange rates. If the quantity changed without a
//!   dated purchase or sale, the rest is an unknown contribution instead.
//! - Cash: The whole change is a contribution. This includes interest and
//!   dividends, because there are no records of them.
//! - Manual positions: Purchases and sales are contributions. The rest is a new
//!   valuation by the user.

use super::dto::{Transaction, TxType};
use super::snapshots::{round2, Snapshot, SnapshotPosition};
use chrono::NaiveDate;
use std::collections::{BTreeMap, HashMap};

/// The parts of a change in value. All amounts are in the base currency.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Effects {
    /// The value at the start.
    pub start_value: f64,
    /// The value at the end.
    pub end_value: f64,
    /// Money that was added minus money that was taken out.
    pub net_contributions: f64,
    /// The change caused by prices and exchange rates.
    pub market_effect: f64,
    /// The change of values that the user sets by hand.
    pub manual_revaluation: f64,
    /// The part of `net_contributions` that was moved between positions.
    ///
    /// An example is cash that was used for a purchase. The sum over all
    /// positions is 0.
    pub internal_transfers: f64,
    /// The part of `net_contributions` that entered or left the portfolio.
    pub external_flows: f64,
    /// The part of `net_contributions` without a matching transaction.
    ///
    /// An example is a position that disappeared without a sale.
    pub external_unknown: f64,
}

impl Effects {
    fn add(&mut self, o: &Effects) {
        self.start_value += o.start_value;
        self.end_value += o.end_value;
        self.net_contributions += o.net_contributions;
        self.market_effect += o.market_effect;
        self.manual_revaluation += o.manual_revaluation;
        self.internal_transfers += o.internal_transfers;
        self.external_flows += o.external_flows;
        self.external_unknown += o.external_unknown;
    }
    /// Returns the value at the end minus the value at the start.
    pub fn change(&self) -> f64 {
        self.end_value - self.start_value
    }
}

/// Returns 1 for money that goes into a position and -1 for money that comes
/// out.
fn flow_sign(tx: &Transaction) -> f64 {
    match tx.tx_type {
        TxType::Buy | TxType::Deposit => 1.0,
        TxType::Sell | TxType::Withdrawal => -1.0,
    }
}

/// Returns the amount of a transaction in the base currency, negative for a sale
/// or withdrawal.
///
/// `fx` is the exchange rate for foreign amounts. Returns `None` if the amount
/// is not known.
fn tx_flow(tx: &Transaction, fx: Option<f64>) -> Option<f64> {
    let amount = match tx.amount_base {
        Some(a) => a,
        None => tx.amount? * fx?,
    };
    Some(flow_sign(tx) * amount)
}

/// The transactions of each position, in their original order.
///
/// A performance report looks up every position for every snapshot. The index
/// avoids going through all transactions each time.
pub(super) struct TransactionIndex<'a>(HashMap<&'a str, Vec<&'a Transaction>>);

impl<'a> TransactionIndex<'a> {
    pub(super) fn new(txs: &'a [Transaction]) -> Self {
        let mut index: HashMap<&str, Vec<&Transaction>> = HashMap::new();
        for tx in txs {
            index.entry(&tx.position_id).or_default().push(tx);
        }
        Self(index)
    }

    fn for_position(&self, id: &str) -> &[&'a Transaction] {
        self.0.get(id).map_or(&[], Vec::as_slice)
    }

    /// Returns `true` if position `id` has transactions and each has a date.
    ///
    /// They then explain every change of its quantity, except for a stock
    /// split, where the user corrects the recorded purchases.
    fn all_dated(&self, id: &str) -> bool {
        let txs = self.for_position(id);
        !txs.is_empty() && txs.iter().all(|tx| tx.date.is_some())
    }

    /// Returns the transactions of position `id` that are dated after `after`,
    /// up to and including `upto`.
    fn for_position_between(&self, id: &str, after: &str, upto: &str) -> Vec<&'a Transaction> {
        let txs = self.for_position(id).iter().copied();
        txs.filter(|t| in_interval(t, after, upto)).collect()
    }

    /// Returns the net amount that went into position `id` up to and including
    /// `date`.
    ///
    /// Each snapshot stores this value as `ledgerBase`, which later shows
    /// whether the purchases were edited. Returns `None` when an amount is
    /// unknown.
    pub(super) fn ledger_to_date(&self, id: &str, date: &str, fx: Option<f64>) -> Option<f64> {
        let mut sum = 0.0;
        for tx in self.for_position(id) {
            if tx.date.as_deref().is_some_and(|d| d <= date) {
                sum += tx_flow(tx, fx)?;
            }
        }
        Some(round2(sum))
    }
}

/// Positions of two snapshots by id, each with its start and end entry.
type PositionPairs<'a> =
    BTreeMap<&'a str, (Option<&'a SnapshotPosition>, Option<&'a SnapshotPosition>)>;

fn pair_positions<'a>(start: &'a Snapshot, end: &'a Snapshot) -> PositionPairs<'a> {
    let mut out = PositionPairs::new();
    // If a snapshot contains an id twice, use the first entry.
    for p in &start.positions {
        out.entry(&p.position_id).or_default().0.get_or_insert(p);
    }
    for p in &end.positions {
        out.entry(&p.position_id).or_default().1.get_or_insert(p);
    }
    out
}

/// Returns the snapshots that no longer match the recorded purchases.
///
/// This happens if the user edits a purchase that is older than the snapshot.
/// Each result is the date of the snapshot and the id of the position. Old
/// snapshots that did not store the amount are not checked.
pub fn ledger_mismatches(points: &[&Snapshot], txs: &[Transaction]) -> Vec<(String, String)> {
    let txs = TransactionIndex::new(txs);
    let mut out = Vec::new();
    for snap in points {
        for p in &snap.positions {
            let Some(recorded) = p.ledger_base else {
                continue;
            };
            let now = txs.ledger_to_date(&p.position_id, &snap.date, p.fx_rate);
            if now.is_none_or(|n| (n - recorded).abs() > 0.01) {
                out.push((snap.date.clone(), p.position_id.clone()));
            }
        }
    }
    out
}

fn in_interval(tx: &Transaction, after: &str, upto: &str) -> bool {
    tx.date.as_deref().is_some_and(|d| d > after && d <= upto)
}

/// Explains the change of each position between two snapshots.
///
/// The result maps the id of each position to its asset class and the parts of
/// its change. Returns `None` if the value of a position, or the amount of a
/// transaction of a market position, is not known.
pub fn position_effects(
    start: &Snapshot,
    end: &Snapshot,
    txs: &[Transaction],
) -> Option<BTreeMap<String, (String, Effects)>> {
    position_effects_indexed(start, end, &TransactionIndex::new(txs))
}

/// [`position_effects`] for callers that already have an index.
fn position_effects_indexed(
    start: &Snapshot,
    end: &Snapshot,
    txs: &TransactionIndex,
) -> Option<BTreeMap<String, (String, Effects)>> {
    let mut out: BTreeMap<String, (String, Effects)> = BTreeMap::new();
    let mut cash_ids: Vec<String> = Vec::new();
    for (id, (s, e)) in pair_positions(start, end) {
        let sv = match s {
            Some(p) => p.value_base?,
            None => 0.0,
        };
        let ev = match e {
            Some(p) => p.value_base?,
            None => 0.0,
        };
        let any = e.or(s)?;
        let fx = e.and_then(|p| p.fx_rate).or(s.and_then(|p| p.fx_rate));
        let interval = txs.for_position_between(id, &start.date, &end.date);
        let mut eff = Effects {
            start_value: sv,
            end_value: ev,
            ..Default::default()
        };
        if any.kind == "cash" {
            eff.net_contributions = ev - sv;
            eff.external_flows = ev - sv;
            cash_ids.push(id.to_string());
        } else if (e.is_none() || s.is_none()) && interval.is_empty() {
            // Vanished without a sell entry, or appeared without a buy
            // dated in the interval: an unknown external flow, never a loss
            // or a gain (see [`vanished`] and [`appeared`]).
            eff.net_contributions = ev - sv;
            eff.external_unknown = ev - sv;
        } else if any.kind == "manual" {
            book_manual(&mut eff, s, e, &interval, fx, sv, ev);
        } else {
            eff = market_effects(s, e, (&start.date, &end.date), id, txs)?.0;
        }
        out.insert(id.to_string(), (any.asset_class.clone(), eff));
    }
    let deposits = dated_cash_deposits(txs, &cash_ids, &start.date, &end.date);
    split_internal(&mut out, &cash_ids, deposits);
    Some(out)
}

/// Explains the change of a market position between two dates.
///
/// `s` and `e` are its entries at the start and the end. The second result is
/// `true` if units came or went at an unknown time and price. Everything that
/// the transactions do not explain is then an unknown contribution. Returns
/// `None` if a value or the amount of a transaction is not known.
fn market_effects(
    s: Option<&SnapshotPosition>,
    e: Option<&SnapshotPosition>,
    (after, upto): (&str, &str),
    id: &str,
    txs: &TransactionIndex,
) -> Option<(Effects, bool)> {
    let value = |p: Option<&SnapshotPosition>| p.map_or(Some(0.0), |p| p.value_base);
    let quantity = |p: Option<&SnapshotPosition>| p.map_or(0.0, |p| p.quantity);
    let (sv, ev) = (value(s)?, value(e)?);
    let fx = e.and_then(|p| p.fx_rate).or(s.and_then(|p| p.fx_rate));
    let mut flows = 0.0;
    let mut units = 0.0;
    for tx in txs.for_position_between(id, after, upto) {
        flows += tx_flow(tx, fx)?;
        units += flow_sign(tx) * tx.quantity;
    }
    let differs = (quantity(e) - quantity(s) - units).abs() >= 1e-6;
    let unknown = differs && (s.is_none() || !txs.all_dated(id));
    let rest = ev - sv - flows;
    let mut effects = Effects {
        start_value: sv,
        end_value: ev,
        net_contributions: flows,
        external_flows: flows,
        ..Default::default()
    };
    if unknown {
        effects.net_contributions = ev - sv;
        effects.external_unknown = rest;
    } else {
        effects.market_effect = rest;
    }
    Some((effects, unknown))
}

/// Finds the known gains of a market position whose units changed at an unknown
/// time.
///
/// Returns its `net_contributions` and `market_effect`, added up over the
/// snapshots that have a value for it. Only the steps in which the units changed
/// are then unknown. Returns `None` if the transactions explain the change of
/// the whole period, or if the snapshots do not help.
fn refine_unknown(id: &str, points: &[Snapshot], txs: &TransactionIndex) -> Option<(f64, f64)> {
    let entry = |point: &Snapshot| {
        let mut positions = point.positions.iter();
        positions.position(|p| p.position_id == id)
    };
    let (first, last) = (points.first()?, points.last()?);
    let start = entry(first).map(|i| &first.positions[i]);
    let end = &last.positions[entry(last)?];
    if end.kind != "market" || start.is_some_and(|p| p.kind != "market") {
        return None;
    }
    let period = (first.date.as_str(), last.date.as_str());
    if !market_effects(start, Some(end), period, id, txs)?.1 {
        return None;
    }
    let mut sum = Effects::default();
    let mut previous = (first.date.as_str(), start);
    for point in &points[1..] {
        let position = entry(point).map(|i| &point.positions[i]);
        let usable = |p: &&SnapshotPosition| p.kind == "market" && p.value_base.is_some();
        let Some(position) = position.filter(usable) else {
            continue;
        };
        let step = (previous.0, point.date.as_str());
        sum.add(&market_effects(previous.1, Some(position), step, id, txs)?.0);
        previous = (&point.date, Some(position));
    }
    Some((sum.net_contributions, sum.market_effect))
}

/// Returns the recorded deposits minus withdrawals after `after`, up to and
/// including `upto`.
///
/// Returns `None` if there are none.
fn dated_cash_deposits(
    txs: &TransactionIndex,
    cash_ids: &[String],
    after: &str,
    upto: &str,
) -> Option<f64> {
    let mut sum = 0.0;
    let mut any = false;
    let dated = cash_ids
        .iter()
        .flat_map(|id| txs.for_position_between(id, after, upto));
    let is_transfer = |tx: &&Transaction| {
        !tx.synthesized && matches!(tx.tx_type, TxType::Deposit | TxType::Withdrawal)
    };
    for tx in dated.filter(is_transfer) {
        any = true;
        if let Some(amount) = tx.amount_base {
            sum += flow_sign(tx) * amount;
        }
    }
    any.then_some(sum)
}

/// Splits the change of a manual position into contributions and a new
/// valuation.
///
/// A purchase without a price is estimated from the value per unit at the
/// start. This is only possible if the quantities of both snapshots match the
/// transactions. Otherwise the change counts as an unknown contribution.
fn book_manual(
    eff: &mut Effects,
    s: Option<&SnapshotPosition>,
    e: Option<&SnapshotPosition>,
    interval: &[&Transaction],
    fx: Option<f64>,
    sv: f64,
    ev: f64,
) {
    let qty_delta: f64 = interval.iter().map(|t| flow_sign(t) * t.quantity).sum();
    let consistent = match (s, e) {
        (Some(s), Some(e)) => (e.quantity - s.quantity - qty_delta).abs() < 1e-6,
        _ => false,
    };
    let start_unit = s.and_then(|p| {
        if p.quantity > 0.0 {
            p.value_base.map(|v| v / p.quantity)
        } else {
            None
        }
    });
    let mut known = 0.0;
    let mut estimated = 0.0;
    let mut all_known = true;
    for tx in interval {
        if let Some(flow) = tx_flow(tx, fx) {
            known += flow;
            estimated += flow;
            continue;
        }
        let unit = if consistent {
            start_unit.or_else(|| {
                if tx.price_source == "manual_unit_value" {
                    tx.price
                } else {
                    None
                }
            })
        } else {
            None
        };
        if let Some(unit) = unit {
            estimated += flow_sign(tx) * tx.quantity * unit;
        } else {
            all_known = false;
        }
    }
    if all_known {
        eff.net_contributions = estimated;
        eff.external_flows = estimated;
        eff.manual_revaluation = ev - sv - estimated;
    } else {
        // Residual of the value change, plus any flows we could price.
        eff.net_contributions = ev - sv;
        eff.external_flows = known;
        eff.external_unknown = ev - sv - known;
        eff.manual_revaluation = 0.0;
    }
}

/// Finds out which contributions were paid from cash in the same portfolio.
///
/// `deposits` is the result of [`dated_cash_deposits`]. The sum of all parts of
/// `net_contributions` does not change.
fn split_internal(
    out: &mut BTreeMap<String, (String, Effects)>,
    cash_ids: &[String],
    deposits: Option<f64>,
) {
    let is_cash = |id: &String| cash_ids.contains(id);
    let securities: f64 = out
        .iter()
        .filter(|(id, _)| !is_cash(id))
        .map(|(_, (_, e))| e.external_flows)
        .sum();
    let cash: f64 = out
        .iter()
        .filter(|(id, _)| is_cash(id))
        .map(|(_, (_, e))| e.external_flows)
        .sum();
    if let Some(d) = deposits {
        // Cash that left the cash balances toward securities.
        let moved = -(cash - d);
        if securities == 0.0 || moved == 0.0 || securities.signum() != moved.signum() {
            return;
        }
        // `deposits` is only `Some` for a cash position in `out`: n_cash ≥ 1.
        let n_cash = out.keys().filter(|id| is_cash(id)).count();
        let matched = moved.abs().min(securities.abs());
        let sec_share = matched / securities.abs();
        let cash_internal = -securities.signum() * matched;
        for (id, (_, e)) in out.iter_mut() {
            if is_cash(id) {
                continue;
            }
            let internal = e.external_flows * sec_share;
            e.internal_transfers = internal;
            e.external_flows -= internal;
        }
        for (id, (_, e)) in out.iter_mut() {
            if !is_cash(id) {
                continue;
            }
            let share = if cash == 0.0 {
                1.0 / n_cash as f64
            } else {
                e.external_flows / cash
            };
            let internal = cash_internal * share;
            e.internal_transfers = internal;
            e.external_flows -= internal;
        }
    } else {
        if securities == 0.0 || cash == 0.0 {
            return;
        }
        if securities.signum() == cash.signum() {
            // Same-step deposit and buy, with no dated cash entry: the
            // security flow is external of unknown origin. Cash stays.
            for (id, (_, e)) in out.iter_mut() {
                if !is_cash(id) {
                    e.external_unknown += e.external_flows;
                    e.external_flows = 0.0;
                }
            }
            return;
        }
        let matched = securities.abs().min(cash.abs());
        let sec_share = matched / securities.abs();
        let cash_share = matched / cash.abs();
        for (id, (_, e)) in out.iter_mut() {
            let share = if is_cash(id) { cash_share } else { sec_share };
            e.internal_transfers = e.external_flows * share;
            e.external_flows -= e.internal_transfers;
        }
    }
}

/// Repeats the split into internal and external contributions for each pair of
/// consecutive snapshots, and adds up the results.
///
/// This finds a deposit on one day that pays for a purchase on a later day. A
/// split over the whole period cannot see the connection.
///
/// If the units of a market position changed at an unknown time, its
/// `net_contributions` and `market_effect` are also added up from the snapshots
/// that contain it, so that gains from before and after the change are kept.
/// Otherwise, `net_contributions` does not change.
///
/// Apart from that, nothing happens if there are fewer than three snapshots or the value of a
/// position in between is not known.
pub fn split_stepwise(
    effects: &mut BTreeMap<String, (String, Effects)>,
    points: &[Snapshot],
    txs: &[Transaction],
) {
    if points.len() <= 2 {
        return;
    }
    let txs = TransactionIndex::new(txs);
    for (id, (_, e)) in effects.iter_mut() {
        if let Some((contributions, market)) = refine_unknown(id, points, &txs) {
            e.external_unknown += contributions - e.net_contributions;
            e.net_contributions = contributions;
            e.market_effect = market;
        }
    }
    let mut sums: BTreeMap<String, Effects> = BTreeMap::new();
    for w in points.windows(2) {
        let Some(step) = position_effects_indexed(&w[0], &w[1], &txs) else {
            return;
        };
        for (id, (_, e)) in step {
            sums.entry(id).or_default().add(&e);
        }
    }
    for (id, (_, e)) in effects.iter_mut() {
        let sum = sums.remove(id).unwrap_or_default();
        e.internal_transfers = sum.internal_transfers;
        e.external_flows = sum.external_flows;
        e.external_unknown = sum.external_unknown;
        let residual = e.net_contributions
            - (sum.internal_transfers + sum.external_flows + sum.external_unknown);
        e.external_unknown += residual;
    }
}

fn has_tx_in(txs: &[Transaction], id: &str, start: &Snapshot, end: &Snapshot) -> bool {
    txs.iter()
        .any(|t| t.position_id == id && in_interval(t, &start.date, &end.date))
}

/// Returns the ids of positions that exist only at the end and have no purchase
/// in between.
///
/// The user probably recorded an old purchase late. The value of such a
/// position is an unknown contribution and not a gain. Cash is not included.
pub fn appeared(start: &Snapshot, end: &Snapshot, txs: &[Transaction]) -> Vec<String> {
    end.positions
        .iter()
        .filter(|p| p.kind != "cash" && p.value_base.is_some_and(|v| v != 0.0))
        .filter(|p| {
            !start
                .positions
                .iter()
                .any(|s| s.position_id == p.position_id)
        })
        .filter(|p| !has_tx_in(txs, &p.position_id, start, end))
        .map(|p| p.position_id.clone())
        .collect()
}

/// Returns the ids of positions that exist only at the start and have no sale in
/// between.
///
/// The user probably removed them from the file. The value of such a position
/// is an unknown contribution and not a loss. Cash is not included.
pub fn vanished(start: &Snapshot, end: &Snapshot, txs: &[Transaction]) -> Vec<String> {
    start
        .positions
        .iter()
        .filter(|p| p.kind != "cash" && p.value_base.is_some_and(|v| v != 0.0))
        .filter(|p| !end.positions.iter().any(|e| e.position_id == p.position_id))
        .filter(|p| !has_tx_in(txs, &p.position_id, start, end))
        .map(|p| p.position_id.clone())
        .collect()
}

/// Adds up the effects of all positions.
pub fn total(effects: &BTreeMap<String, (String, Effects)>) -> Effects {
    let mut t = Effects::default();
    for (_, e) in effects.values() {
        t.add(e);
    }
    t
}

/// Adds up the effects of all positions in each asset class.
pub fn group_by_class(effects: &BTreeMap<String, (String, Effects)>) -> BTreeMap<String, Effects> {
    let mut out: BTreeMap<String, Effects> = BTreeMap::new();
    for (class, e) in effects.values() {
        out.entry(class.clone()).or_default().add(e);
    }
    out
}

fn days(a: &str, b: &str) -> Option<i64> {
    let a = NaiveDate::parse_from_str(a, "%Y-%m-%d").ok()?;
    let b = NaiveDate::parse_from_str(b, "%Y-%m-%d").ok()?;
    Some((b - a).num_days())
}

/// Calculates the time-weighted return in percent.
///
/// This return does not depend on when money was added or taken out. `points`
/// are the snapshots, sorted by date.
///
/// The second value is the method. With a snapshot for every day, it is
/// `daily_twr`, which multiplies the returns of all days. Otherwise it is
/// `modified_dietz`, an approximation that weights each contribution by the
/// time it was invested.
///
/// The return is `None` if a value is not known, or if the invested amount is
/// not positive. For `modified_dietz`, this is the average of the period.
pub fn twr(points: &[Snapshot], txs: &[Transaction]) -> (Option<f64>, &'static str) {
    if points.len() < 2 {
        return (None, "modified_dietz");
    }
    let daily = points
        .windows(2)
        .all(|w| days(&w[0].date, &w[1].date) == Some(1));
    let txs = TransactionIndex::new(txs);
    let mut intervals = Vec::new();
    let mut per_position = Vec::new();
    for w in points.windows(2) {
        match position_effects_indexed(&w[0], &w[1], &txs) {
            Some(e) => {
                intervals.push((w[1].date.clone(), total(&e)));
                per_position.push(e);
            }
            None => return (None, if daily { "daily_twr" } else { "modified_dietz" }),
        }
    }
    if daily {
        let mut growth = 1.0;
        for (_, e) in &intervals {
            if e.start_value <= 0.0 {
                return (None, "daily_twr");
            }
            growth *= (e.end_value - e.net_contributions) / e.start_value;
        }
        (Some((growth - 1.0) * 100.0), "daily_twr")
    } else {
        let start = &points[0];
        let end = points.last().unwrap();
        let Some(span) = days(&start.date, &end.date).filter(|d| *d > 0) else {
            return (None, "modified_dietz");
        };
        let v0 = intervals[0].1.start_value;
        let v1 = intervals.last().unwrap().1.end_value;
        let mut flows = 0.0;
        let mut weighted = 0.0;
        // Weight each buy/sell at its own transaction date. Cash changes
        // and unknown flows (no dated transaction) at the snapshot that
        // shows them.
        let weight = |date: &str| {
            let t = days(&start.date, date).unwrap_or(span).clamp(0, span) as f64;
            (span as f64 - t) / span as f64
        };
        for (i, (date, e)) in intervals.iter().enumerate() {
            flows += e.net_contributions;
            let (w0, w1) = (&points[i], &points[i + 1]);
            // Both sides are sorted by id and contain the same positions.
            for ((id, (s, en)), (_, pe)) in pair_positions(w0, w1)
                .into_iter()
                .zip(per_position[i].values())
            {
                let is_cash = en.or(s).is_some_and(|p| p.kind == "cash");
                let dated = txs.for_position_between(id, &w0.date, &w1.date);
                if is_cash || dated.is_empty() {
                    weighted += pe.net_contributions * weight(date);
                    continue;
                }
                let fx = en.and_then(|p| p.fx_rate).or(s.and_then(|p| p.fx_rate));
                // What the known amounts do not explain. This belongs to the
                // transactions without an amount, or else to units without a
                // dated transaction (see `all_dated`).
                let mut rest = pe.net_contributions;
                let mut unpriced = Vec::new();
                for tx in dated {
                    let at = weight(tx.date.as_deref().unwrap_or(date));
                    match tx_flow(tx, fx) {
                        Some(amount) => {
                            weighted += amount * at;
                            rest -= amount;
                        }
                        None => unpriced.push(at),
                    }
                }
                weighted += rest
                    * if unpriced.is_empty() {
                        weight(date)
                    } else {
                        unpriced.iter().sum::<f64>() / unpriced.len() as f64
                    };
            }
        }
        let denom = v0 + weighted;
        if denom <= 0.0 {
            return (None, "modified_dietz");
        }
        (Some((v1 - v0 - flows) / denom * 100.0), "modified_dietz")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::dto::TxType;
    use crate::mcp::snapshots::SnapshotPosition;

    fn pos(id: &str, kind: &str, class: &str, v: f64) -> SnapshotPosition {
        SnapshotPosition {
            ledger_base: None,
            position_id: id.into(),
            kind: kind.into(),
            asset_class: class.into(),
            quantity: 1.0,
            price: None,
            price_currency: None,
            fx_rate: None,
            value_base: Some(v),
            stale: None,
        }
    }

    fn snap(date: &str, a: f64, cash: f64) -> Snapshot {
        Snapshot {
            date: date.into(),
            base_currency: "EUR".into(),
            positions: vec![
                pos("a", "market", "Stocks", a),
                pos("c", "cash", "Cash", cash),
            ],
            cash_base: cash,
            total_base: a + cash,
            net_flows_base: 0.0,
            complete: true,
            data_status: "complete".into(),
        }
    }

    fn buy(date: &str, amount: f64) -> Transaction {
        Transaction {
            id: format!("tx_a_{date}"),
            date: Some(date.into()),
            synthesized: false,
            date_source: None,
            tx_type: TxType::Buy,
            position_id: "a".into(),
            ticker: Some("A".into()),
            asset_class: "Stocks".into(),
            quantity: 1.0,
            price: Some(amount),
            price_source: "recorded".into(),
            fees: Some(0.0),
            amount: Some(amount),
            currency: Some("EUR".into()),
            amount_base: Some(amount),
        }
    }

    #[test]
    fn identity_holds_and_buys_are_contributions() {
        let s = snap("2026-01-01", 100.0, 10.0);
        let e = snap("2026-01-03", 220.0, 10.0);
        let t = total(&position_effects(&s, &e, &[buy("2026-01-02", 100.0)]).unwrap());
        assert_eq!(t.change(), 120.0);
        assert_eq!(t.net_contributions, 100.0);
        assert_eq!(t.market_effect, 20.0);
        assert!(
            (t.change() - (t.net_contributions + t.market_effect + t.manual_revaluation)).abs()
                < 1e-9
        );
        // A buy before the interval does not count.
        let t = total(&position_effects(&s, &e, &[buy("2026-01-01", 100.0)]).unwrap());
        assert_eq!(t.net_contributions, 0.0);
    }

    /// Finding 4 regression: a cash deposit is a contribution, never return.
    #[test]
    fn buy_from_tracked_cash_is_internal_for_both_classes() {
        // a: 100 → 200 with a 100 buy. Cash 500 → 450: 50 came from cash,
        // 50 from outside.
        let txs = vec![buy("2026-01-02", 100.0)];
        let fx = position_effects(
            &snap("2026-01-01", 100.0, 500.0),
            &snap("2026-01-10", 200.0, 450.0),
            &txs,
        )
        .unwrap();
        let c = group_by_class(&fx);
        let st = &c["Stocks"];
        assert_eq!((st.internal_transfers, st.external_flows), (50.0, 50.0));
        let ca = &c["Cash"];
        assert_eq!((ca.internal_transfers, ca.external_flows), (-50.0, 0.0));
        let t = total(&fx);
        assert_eq!(t.internal_transfers, 0.0);
        assert_eq!(t.external_flows, t.net_contributions);
    }

    #[test]
    fn cash_deposit_is_not_return() {
        let s = snap("2026-01-01", 100.0, 0.0);
        let e = snap("2026-01-11", 100.0, 500.0);
        let t = total(&position_effects(&s, &e, &[]).unwrap());
        assert_eq!(t.net_contributions, 500.0);
        assert_eq!(t.market_effect, 0.0);
        assert_eq!(twr(&[s, e], &[]).0, Some(0.0));
    }

    #[test]
    fn daily_twr_matches_hand_calculation() {
        // d1 100 → d2 110 (+10%); buy 100 on d3, end 220: (220-100)/110 - 1.
        let pts = [
            snap("2026-01-01", 100.0, 0.0),
            snap("2026-01-02", 110.0, 0.0),
            snap("2026-01-03", 220.0, 0.0),
        ];
        let (r, m) = twr(&pts, &[buy("2026-01-03", 100.0)]);
        assert_eq!(m, "daily_twr");
        let expected = (1.1 * (120.0 / 110.0) - 1.0) * 100.0;
        assert!((r.unwrap() - expected).abs() < 1e-9, "{r:?}");
    }

    #[test]
    fn modified_dietz_matches_hand_calculation() {
        // d1: 100 + 0 cash; d6: 105 + 50 cash (deposit, weight 5/10); d11: 120 + 50.
        // MD = (170 - 100 - 50) / (100 + 50 * 0.5) = 16 %.
        let pts = [
            snap("2026-01-01", 100.0, 0.0),
            snap("2026-01-06", 105.0, 50.0),
            snap("2026-01-11", 120.0, 50.0),
        ];
        let (r, m) = twr(&pts, &[]);
        assert_eq!(m, "modified_dietz");
        assert!((r.unwrap() - 16.0).abs() < 1e-9, "{r:?}");
    }

    /// A buy is weighted at its transaction date, the cash
    /// that paid for it at the snapshot that shows it.
    #[test]
    fn modified_dietz_dates_buys_on_the_transaction_date() {
        // d1: a 100. d11: a 230 after an external 100 buy on d2 (no cash).
        let pts = [
            snap("2026-01-01", 100.0, 0.0),
            snap("2026-01-11", 230.0, 0.0),
        ];
        let tx = buy("2026-01-02", 100.0);
        let (r, m) = twr(&pts, &[tx]);
        assert_eq!(m, "modified_dietz");
        // (230 - 100 - 100) / (100 + 100 * 9/10) = 30 / 190.
        assert!((r.unwrap() - 3000.0 / 190.0).abs() < 1e-9, "{r:?}");
    }

    #[test]
    fn unknown_value_gives_none() {
        let s = snap("2026-01-01", 100.0, 0.0);
        let mut e = snap("2026-01-02", 100.0, 0.0);
        e.positions[0].value_base = None;
        assert!(position_effects(&s, &e, &[]).is_none());
    }

    fn deposit(date: &str, amount: f64) -> Transaction {
        Transaction {
            id: format!("tx_c_{date}"),
            date: Some(date.into()),
            synthesized: false,
            date_source: None,
            tx_type: TxType::Deposit,
            position_id: "c".into(),
            ticker: None,
            asset_class: "Cash".into(),
            quantity: amount.abs(),
            price: Some(1.0),
            price_source: "cash".into(),
            fees: Some(0.0),
            amount: Some(amount.abs()),
            currency: Some("EUR".into()),
            amount_base: Some(amount.abs()),
        }
    }

    /// A deposit on one day and a buy from that cash on the next must match
    /// per step. Over the whole span both external flows are positive, so a
    /// single split leaves the buy external.
    #[test]
    fn stepwise_split_separates_deposit_day_from_buy_day() {
        let pts = [
            snap("2026-01-01", 100.0, 0.0),
            snap("2026-01-02", 100.0, 10_000.0),
            snap("2026-01-03", 3_940.0, 6_160.0),
        ];
        let txs = vec![buy("2026-01-03", 3_840.0)];
        let mut fx = position_effects(&pts[0], &pts[2], &txs).unwrap();
        let before = fx.clone();
        split_stepwise(&mut fx, &pts, &txs);
        let c = group_by_class(&fx);
        let st = &c["Stocks"];
        assert_eq!(st.internal_transfers, 3_840.0);
        assert_eq!(st.external_flows, 0.0);
        let ca = &c["Cash"];
        assert_eq!(ca.internal_transfers, -3_840.0);
        assert_eq!(ca.external_flows, 10_000.0);
        for (id, (_, e)) in &fx {
            let (_, orig) = &before[id];
            assert_eq!(e.net_contributions, orig.net_contributions);
            assert_eq!(e.market_effect, orig.market_effect);
            assert_eq!(e.manual_revaluation, orig.manual_revaluation);
            let parts = e.internal_transfers + e.external_flows + e.external_unknown;
            assert!((parts - e.net_contributions).abs() < 1e-9, "{id} {e:?}");
        }
    }

    #[test]
    fn same_day_deposit_and_buy_without_tx_is_unknown() {
        let s = snap("2026-01-01", 100.0, 0.0);
        let e = snap("2026-01-02", 3_940.0, 6_160.0);
        let fx = position_effects(&s, &e, &[buy("2026-01-02", 3_840.0)]).unwrap();
        let c = group_by_class(&fx);
        let st = &c["Stocks"];
        assert_eq!(st.external_unknown, 3_840.0);
        assert_eq!(st.external_flows, 0.0);
        assert_eq!(c["Cash"].external_flows, 6_160.0);
    }

    #[test]
    fn same_day_deposit_tx_matches_the_buy() {
        let s = snap("2026-01-01", 100.0, 0.0);
        let e = snap("2026-01-02", 3_940.0, 6_160.0);
        let txs = vec![buy("2026-01-02", 3_840.0), deposit("2026-01-02", 10_000.0)];
        let fx = position_effects(&s, &e, &txs).unwrap();
        let c = group_by_class(&fx);
        assert_eq!(c["Stocks"].internal_transfers, 3_840.0);
        assert_eq!(c["Cash"].internal_transfers, -3_840.0);
        assert_eq!(c["Cash"].external_flows, 10_000.0);
        let parts = |e: &Effects| e.internal_transfers + e.external_flows + e.external_unknown;
        assert!((parts(&c["Stocks"]) - c["Stocks"].net_contributions).abs() < 1e-9);
        assert!((parts(&c["Cash"]) - c["Cash"].net_contributions).abs() < 1e-9);
    }

    fn manual_snap(date: &str, qty: f64, value: f64) -> Snapshot {
        Snapshot {
            date: date.into(),
            base_currency: "EUR".into(),
            positions: vec![SnapshotPosition {
                position_id: "apt".into(),
                kind: "manual".into(),
                asset_class: "RealEstate".into(),
                quantity: qty,
                price: None,
                price_currency: None,
                fx_rate: None,
                value_base: Some(value),
                ledger_base: None,
                stale: None,
            }],
            cash_base: 0.0,
            total_base: value,
            net_flows_base: 0.0,
            complete: true,
            data_status: "complete".into(),
        }
    }

    fn manual_buy(date: &str, qty: f64, price: Option<f64>, source: &str) -> Transaction {
        Transaction {
            id: format!("tx_apt_{date}"),
            date: Some(date.into()),
            synthesized: false,
            date_source: None,
            tx_type: TxType::Buy,
            position_id: "apt".into(),
            ticker: None,
            asset_class: "RealEstate".into(),
            quantity: qty,
            price,
            price_source: source.into(),
            fees: Some(0.0),
            amount: None,
            currency: Some("EUR".into()),
            amount_base: None,
        }
    }

    #[test]
    fn manual_addon_without_price_estimates_when_quantities_agree() {
        // qty 1 → 3, add-on of 2, unit 200: flow 400, the rest is revaluation.
        let s = manual_snap("2026-01-01", 1.0, 200.0);
        let e = manual_snap("2026-01-02", 3.0, 500.0);
        let fx = position_effects(&s, &e, &[manual_buy("2026-01-02", 2.0, None, "missing")])
            .expect("manual missing price must not null the period");
        let eff = &fx["apt"].1;
        assert_eq!(eff.net_contributions, 400.0);
        assert_eq!(eff.external_flows, 400.0);
        assert_eq!(eff.manual_revaluation, -100.0);
        assert_eq!(eff.external_unknown, 0.0);

        // No start unit (quantity 0): fall back to manual_unit_value.
        let s = manual_snap("2026-01-01", 0.0, 0.0);
        let e = manual_snap("2026-01-02", 2.0, 250.0);
        let tx = manual_buy("2026-01-02", 2.0, Some(100.0), "manual_unit_value");
        let fx = position_effects(&s, &e, &[tx]).unwrap();
        let eff = &fx["apt"].1;
        assert_eq!(eff.net_contributions, 200.0);
        assert_eq!(eff.manual_revaluation, 50.0);
    }

    #[test]
    fn manual_addon_without_price_books_unknown_when_quantities_disagree() {
        let s = manual_snap("2026-01-01", 1.0, 200.0);
        let e = manual_snap("2026-01-02", 1.0, 350.0);
        let fx = position_effects(&s, &e, &[manual_buy("2026-01-02", 2.0, None, "missing")])
            .expect("inconsistent manual add-on must not null the period");
        let eff = &fx["apt"].1;
        assert_eq!(eff.net_contributions, 150.0);
        assert_eq!(eff.external_unknown, 150.0);
        assert_eq!(eff.external_flows, 0.0);
        assert_eq!(eff.manual_revaluation, 0.0);

        // A market position with a missing amount still fails the period.
        let s = snap("2026-01-01", 100.0, 0.0);
        let e = snap("2026-01-02", 200.0, 0.0);
        let mut tx = buy("2026-01-02", 50.0);
        tx.amount = None;
        tx.amount_base = None;
        assert!(position_effects(&s, &e, &[tx]).is_none());
    }

    /// A manual position bought in the interval but absent at the start has
    /// no start quantity to reconcile with: its unpriced buy is unknown.
    #[test]
    fn manual_position_appearing_with_an_unpriced_buy_is_unknown() {
        let mut s = manual_snap("2026-01-01", 0.0, 0.0);
        s.positions.clear();
        s.total_base = 0.0;
        let e = manual_snap("2026-01-02", 2.0, 300.0);
        let tx = manual_buy("2026-01-02", 2.0, Some(100.0), "manual_unit_value");
        let eff = &position_effects(&s, &e, &[tx]).unwrap()["apt"].1;
        assert_eq!(eff.net_contributions, 300.0);
        assert_eq!(eff.external_unknown, 300.0);
        assert_eq!(eff.external_flows, 0.0);
        assert_eq!(eff.manual_revaluation, 0.0);
    }

    /// Consistent quantities but no unit value (start quantity 0) and a
    /// price that is not a manual unit value: the buy cannot be estimated.
    #[test]
    fn manual_addon_without_any_unit_value_is_unknown() {
        let s = manual_snap("2026-01-01", 0.0, 0.0);
        let e = manual_snap("2026-01-02", 2.0, 250.0);
        let tx = manual_buy("2026-01-02", 2.0, Some(100.0), "recorded");
        let eff = &position_effects(&s, &e, &[tx]).unwrap()["apt"].1;
        assert_eq!(eff.net_contributions, 250.0);
        assert_eq!(eff.external_unknown, 250.0);
        assert_eq!(eff.manual_revaluation, 0.0);
    }

    /// A manual buy with a recorded amount is a known flow, also next to
    /// an unpriced one: the priced part stays external, the rest unknown.
    #[test]
    fn manual_buys_with_amounts_are_known_flows() {
        let s = manual_snap("2026-01-01", 1.0, 200.0);
        let e = manual_snap("2026-01-02", 2.0, 450.0);
        let mut priced = manual_buy("2026-01-02", 1.0, Some(220.0), "recorded");
        priced.amount = Some(220.0);
        priced.amount_base = Some(220.0);
        let eff = &position_effects(&s, &e, std::slice::from_ref(&priced)).unwrap()["apt"].1;
        assert_eq!(eff.net_contributions, 220.0);
        assert_eq!(eff.external_flows, 220.0);
        assert_eq!(eff.manual_revaluation, 30.0);

        // Quantities disagree (1 → 2 with 2 bought): the unpriced buy is unknown.
        let mut other = manual_buy("2026-01-02", 1.0, None, "missing");
        other.id = "tx_apt_2".into();
        let eff = &position_effects(&s, &e, &[priced, other]).unwrap()["apt"].1;
        assert_eq!(eff.net_contributions, 250.0);
        assert_eq!(eff.external_flows, 220.0);
        assert_eq!(eff.external_unknown, 30.0);
        assert_eq!(eff.manual_revaluation, 0.0);
    }

    /// One step (two points) keeps the overall split as it is.
    #[test]
    fn stepwise_split_needs_more_than_one_step() {
        let pts = [
            snap("2026-01-01", 100.0, 0.0),
            snap("2026-01-02", 3_940.0, 6_160.0),
        ];
        let txs = vec![buy("2026-01-02", 3_840.0)];
        let mut fx = position_effects(&pts[0], &pts[1], &txs).unwrap();
        let before = fx.clone();
        split_stepwise(&mut fx, &pts, &txs);
        assert_eq!(fx, before);
    }

    /// A dated deposit with no security flow moves nothing between positions.
    #[test]
    fn deposit_without_security_flows_stays_external() {
        let s = snap("2026-01-01", 100.0, 0.0);
        let e = snap("2026-01-02", 110.0, 500.0);
        let fx = position_effects(&s, &e, &[deposit("2026-01-02", 500.0)]).unwrap();
        let c = group_by_class(&fx);
        assert_eq!(c["Cash"].external_flows, 500.0);
        assert_eq!(c["Cash"].internal_transfers, 0.0);
        assert_eq!(c["Stocks"].internal_transfers, 0.0);
        assert_eq!(c["Stocks"].market_effect, 10.0);
    }

    /// Deposit and buy of the same amount leave the cash balance unchanged.
    /// The cash side of the transfer is split evenly over the cash positions.
    #[test]
    fn deposit_spent_on_a_buy_with_unchanged_cash_is_matched() {
        let mut s = snap("2026-01-01", 100.0, 50.0);
        let mut e = snap("2026-01-02", 200.0, 50.0);
        for p in [&mut s, &mut e] {
            p.positions.push(pos("c2", "cash", "Cash", 50.0));
        }
        let txs = vec![buy("2026-01-02", 100.0), deposit("2026-01-02", 100.0)];
        let fx = position_effects(&s, &e, &txs).unwrap();
        assert_eq!(fx["a"].1.internal_transfers, 100.0);
        assert_eq!(fx["a"].1.external_flows, 0.0);
        for id in ["c", "c2"] {
            assert_eq!(fx[id].1.internal_transfers, -50.0, "{id}");
            assert_eq!(fx[id].1.external_flows, 50.0, "{id}");
        }
        assert_eq!(total(&fx).internal_transfers, 0.0);
    }

    /// A step without a value keeps the overall split.
    #[test]
    fn stepwise_split_keeps_the_overall_split_when_a_step_is_unknown() {
        let mut mid = snap("2026-01-02", 100.0, 10_000.0);
        mid.positions[0].value_base = None;
        let pts = [
            snap("2026-01-01", 100.0, 0.0),
            mid,
            snap("2026-01-03", 3_940.0, 6_160.0),
        ];
        let txs = vec![buy("2026-01-03", 3_840.0)];
        let mut fx = position_effects(&pts[0], &pts[2], &txs).unwrap();
        let before = fx.clone();
        split_stepwise(&mut fx, &pts, &txs);
        assert_eq!(fx, before);
    }

    #[test]
    fn twr_is_unknown_without_a_usable_span_or_denominator() {
        let p = |d, a, c| snap(d, a, c);
        // Fewer than two points.
        assert_eq!(
            twr(&[p("2026-01-01", 1.0, 0.0)], &[]),
            (None, "modified_dietz")
        );
        assert_eq!(twr(&[], &[]), (None, "modified_dietz"));
        // An unknown value, daily and not.
        let mut unknown = p("2026-01-02", 1.0, 0.0);
        unknown.positions[0].value_base = None;
        assert_eq!(
            twr(&[p("2026-01-01", 1.0, 0.0), unknown.clone()], &[]),
            (None, "daily_twr")
        );
        unknown.date = "2026-01-05".into();
        assert_eq!(
            twr(&[p("2026-01-01", 1.0, 0.0), unknown], &[]),
            (None, "modified_dietz")
        );
        // Daily, starting from nothing.
        assert_eq!(
            twr(&[p("2026-01-01", 0.0, 0.0), p("2026-01-02", 5.0, 0.0)], &[]),
            (None, "daily_twr")
        );
        // Two points on the same day: no span.
        assert_eq!(
            twr(&[p("2026-01-01", 1.0, 0.0), p("2026-01-01", 2.0, 0.0)], &[]),
            (None, "modified_dietz")
        );
        // Modified Dietz from nothing, without flows: zero denominator.
        assert_eq!(
            twr(&[p("2026-01-01", 0.0, 0.0), p("2026-01-11", 5.0, 0.0)], &[]),
            (None, "modified_dietz")
        );
    }

    /// A cash deposit without a base amount still counts as a dated deposit.
    /// Only the known amounts are summed.
    #[test]
    fn dated_cash_deposit_without_base_amount_counts_but_adds_nothing() {
        let cash = |date: &str, tx_type, amount_base| Transaction {
            id: format!("tx_c_{date}"),
            tx_type,
            position_id: "c".into(),
            ticker: None,
            asset_class: "Cash".into(),
            amount_base,
            ..buy(date, 0.0)
        };
        let ids = ["c".to_string()];
        let unknown = [cash("2026-01-02", TxType::Deposit, None)];
        assert_eq!(
            dated_cash_deposits(
                &TransactionIndex::new(&unknown),
                &ids,
                "2026-01-01",
                "2026-01-10"
            ),
            Some(0.0)
        );
        let mixed = [
            cash("2026-01-02", TxType::Deposit, None),
            cash("2026-01-03", TxType::Deposit, Some(40.0)),
            cash("2026-01-04", TxType::Withdrawal, Some(10.0)),
        ];
        assert_eq!(
            dated_cash_deposits(
                &TransactionIndex::new(&mixed),
                &ids,
                "2026-01-01",
                "2026-01-10"
            ),
            Some(30.0)
        );
        assert_eq!(
            dated_cash_deposits(
                &TransactionIndex::new(&mixed),
                &ids,
                "2026-01-10",
                "2026-01-20"
            ),
            None
        );
    }

    /// 100 doubles to 200, 150 are taken out on day 3 of 11, and 50 are left.
    /// That is a gain of 100, but the average invested amount
    /// 100 - 150 * 0.8 = -20 is negative, and -500 % would be wrong.
    #[test]
    fn modified_dietz_needs_a_positive_average_investment() {
        let points = [
            snap("2026-01-01", 100.0, 0.0),
            snap("2026-01-11", 50.0, 0.0),
        ];
        let mut sale = buy("2026-01-03", 150.0);
        sale.tx_type = TxType::Sell;
        let effects = position_effects(&points[0], &points[1], std::slice::from_ref(&sale));
        assert_eq!(total(&effects.unwrap()).market_effect, 100.0);
        assert_eq!(twr(&points, &[sale]), (None, "modified_dietz"));
    }

    /// A snapshot of 10 or more units of `a` at `price`, without cash.
    fn units(date: &str, quantity: f64, price: f64) -> Snapshot {
        let mut snapshot = snap(date, quantity * price, 0.0);
        snapshot.positions[0].quantity = quantity;
        snapshot
    }

    /// The user changed `Amount` from 10 to 20 units, or added a purchase
    /// without a date. The 1000 that this added are not a gain.
    #[test]
    fn units_without_a_dated_transaction_are_an_unknown_flow() {
        let points = [
            units("2026-01-01", 10.0, 100.0),
            units("2026-01-02", 20.0, 100.0),
        ];
        let mut undated = buy("2026-01-02", 1_000.0);
        undated.date = None;
        for txs in [vec![], vec![undated]] {
            let effects = position_effects(&points[0], &points[1], &txs).unwrap();
            let a = &effects["a"].1;
            assert_eq!(a.market_effect, 0.0);
            assert_eq!(a.net_contributions, 1_000.0);
            assert_eq!(a.external_unknown, 1_000.0);
            assert_eq!(twr(&points, &txs), (Some(0.0), "daily_twr"));
        }
    }

    /// 5 units were bought for 500 on a known day and 5 at an unknown time.
    #[test]
    fn dated_and_undated_purchases_are_told_apart() {
        let points = [
            units("2026-01-01", 10.0, 100.0),
            units("2026-01-11", 20.0, 100.0),
        ];
        let mut txs = [buy("2026-01-06", 500.0), buy("2026-01-06", 500.0)];
        txs[0].quantity = 5.0;
        txs[1].quantity = 5.0;
        txs[1].date = None;
        let effects = position_effects(&points[0], &points[1], &txs).unwrap();
        let a = &effects["a"].1;
        assert_eq!((a.external_flows, a.external_unknown), (500.0, 500.0));
        assert_eq!(a.market_effect, 0.0);
        assert_eq!(twr(&points, &txs), (Some(0.0), "modified_dietz"));
    }

    /// After a split, the user corrects the recorded purchase from 10 units at
    /// 100 to 20 at 50. No money moved, so a later rise to 55 is a gain.
    #[test]
    fn a_corrected_split_is_not_a_flow() {
        let points = [
            units("2026-01-01", 10.0, 100.0),
            units("2026-01-02", 20.0, 55.0),
        ];
        let mut old = buy("2025-06-02", 1_000.0);
        old.quantity = 20.0;
        let effects = position_effects(&points[0], &points[1], &[old]).unwrap();
        assert_eq!(effects["a"].1.market_effect, 100.0);
        assert_eq!(effects["a"].1.external_unknown, 0.0);
    }

    /// 100 of stock and 100 of cash. A buy for 100 on day 3 of 11, and new cash
    /// of 50 that is seen on day 6. The gain is 30 on an average investment of
    /// 200 + 100 * 0.8 + 50 * 0.5 = 305, also when the origin of the money for
    /// the buy is not known.
    #[test]
    fn modified_dietz_counts_each_flow_once() {
        let points = [
            snap("2026-01-01", 100.0, 100.0),
            snap("2026-01-06", 230.0, 150.0),
            snap("2026-01-11", 230.0, 150.0),
        ];
        let txs = [buy("2026-01-03", 100.0)];
        let effects = position_effects(&points[0], &points[1], &txs).unwrap();
        assert_eq!(effects["a"].1.external_unknown, 100.0);
        let (percent, method) = twr(&points, &txs);
        assert_eq!(method, "modified_dietz");
        assert!(
            (percent.unwrap() - 30.0 / 305.0 * 100.0).abs() < 1e-9,
            "{percent:?}"
        );
    }

    /// 1 unit worth 200. Two more were bought on day 6 of 11 without a price,
    /// so they count as 200 each. The loss of 100 is on 200 + 400 * 0.5 = 400.
    #[test]
    fn modified_dietz_includes_estimated_manual_buys() {
        let points = [
            manual_snap("2026-01-01", 1.0, 200.0),
            manual_snap("2026-01-11", 3.0, 500.0),
        ];
        let txs = [manual_buy("2026-01-06", 2.0, None, "missing")];
        assert_eq!(twr(&points, &txs), (Some(-25.0), "modified_dietz"));
    }

    /// A debt that shrinks from 200 to 100 is a gain. `-100 / -200` would be a
    /// loss of 50 %.
    #[test]
    fn a_negative_start_value_has_no_daily_return() {
        let points = [
            snap("2026-01-01", 100.0, -300.0),
            snap("2026-01-02", 200.0, -300.0),
        ];
        let effects = position_effects(&points[0], &points[1], &[]).unwrap();
        assert_eq!(total(&effects).market_effect, 100.0);
        assert_eq!(twr(&points, &[]), (None, "daily_twr"));
    }

    /// One position is traded at random, at the price of each day and
    /// the time-weighted return must be the return
    /// of the price alone, and the market effect what the units gained.
    #[test]
    fn random_trades_do_not_change_the_return() {
        let mut state = 7_u64;
        let mut random = |max: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            ((state >> 33) % max) as f64
        };
        for _ in 0..200 {
            let (first, mut held) = (random(90) + 10.0, random(50) + 1.0);
            let mut price = first;
            let mut gain = 0.0;
            let mut txs = Vec::new();
            let mut points = vec![units("2026-02-27", held, price)];
            // The days cross the end of a month.
            for date in ["2026-02-28", "2026-03-01", "2026-03-02", "2026-03-03"] {
                let next = random(90) + 10.0;
                gain += held * (next - price);
                price = next;
                // Sell at most half of the units, so that some always remain.
                let traded = random(40) - (held / 2.0).min(20.0);
                if traded != 0.0 {
                    let mut tx = buy(date, traded.abs() * price);
                    tx.quantity = traded.abs();
                    if traded < 0.0 {
                        tx.tx_type = TxType::Sell;
                    }
                    txs.push(tx);
                    held += traded;
                }
                points.push(units(date, held, price));
            }
            let (percent, method) = twr(&points, &txs);
            let expected = (price / first - 1.0) * 100.0;
            assert_eq!(method, "daily_twr");
            assert!((percent.unwrap() - expected).abs() < 1e-6, "{percent:?}");
            let effect: f64 = points
                .windows(2)
                .map(|w| total(&position_effects(&w[0], &w[1], &txs).unwrap()).market_effect)
                .sum();
            assert!((effect - gain).abs() < 1e-6, "{effect} instead of {gain}");
        }
    }

    /// `a` was removed from the file without a sale. That is not a loss of 100.
    #[test]
    fn a_vanished_position_is_an_unknown_flow() {
        let start = snap("2026-01-01", 100.0, 10.0);
        let mut end = snap("2026-01-02", 0.0, 10.0);
        end.positions.remove(0);
        end.total_base = 10.0;
        let effects = position_effects(&start, &end, &[]).unwrap();
        let a = &effects["a"].1;
        assert_eq!((a.market_effect, a.external_unknown), (0.0, -100.0));
        assert_eq!(twr(&[start, end], &[]), (Some(0.0), "daily_twr"));
    }

    /// The price moves on the first day, and on the second day the number of
    /// units changes without a dated transaction. Only the value that this step
    /// adds is unknown. The gain or loss from before stays one.
    #[test]
    fn a_late_change_of_units_keeps_the_gain_from_before() {
        for (prices, end_units, market, unknown) in [
            ([100.0, 200.0, 200.0], 11.0, 1_000.0, 200.0),
            ([200.0, 100.0, 100.0], 11.0, -1_000.0, 100.0),
            // An undated purchase that was corrected for a 2:1 split.
            ([100.0, 200.0, 100.0], 20.0, 1_000.0, 0.0),
        ] {
            let points = [
                units("2026-01-01", 10.0, prices[0]),
                units("2026-01-02", 10.0, prices[1]),
                units("2026-01-03", end_units, prices[2]),
            ];
            let mut undated = buy("2026-01-01", 1_000.0);
            undated.date = None;
            for txs in [vec![], vec![undated]] {
                let mut effects = position_effects(&points[0], &points[2], &txs).unwrap();
                split_stepwise(&mut effects, &points, &txs);
                let a = &effects["a"].1;
                assert_eq!((a.market_effect, a.external_unknown), (market, unknown));
                assert_eq!(a.net_contributions + a.market_effect, a.change());
            }
        }
    }

    /// 10 units from 2024 and 1 from today are tracked for the first time. The
    /// old units did not appear because of a split and are no gain.
    #[test]
    fn old_units_of_a_new_position_are_an_unknown_flow() {
        let mut start = units("2026-01-01", 1.0, 0.0);
        start.positions.remove(0);
        let end = units("2026-01-02", 11.0, 100.0);
        let mut old = buy("2024-03-01", 1_000.0);
        old.quantity = 10.0;
        let txs = [old, buy("2026-01-02", 100.0)];
        let effects = position_effects(&start, &end, &txs).unwrap();
        let a = &effects["a"].1;
        assert_eq!((a.market_effect, a.net_contributions), (0.0, 1_100.0));
        assert_eq!((a.external_flows, a.external_unknown), (100.0, 1_000.0));
    }

    /// Checks the market effect of `a` for a snapshot per day, given as units
    /// and price. `None` is a day without the position.
    #[track_caller]
    fn check_days(days: &[Option<(f64, f64)>], txs: &[Transaction], market: f64, unknown: f64) {
        let points: Vec<Snapshot> = (1..)
            .zip(days)
            .map(|(day, entry)| {
                let (quantity, price) = entry.unwrap_or((0.0, 0.0));
                let mut point = units(&format!("2026-01-{day:02}"), quantity, price);
                if entry.is_none() {
                    point.positions.remove(0);
                }
                point
            })
            .collect();
        let (first, last) = (&points[0], points.last().unwrap());
        let mut effects = position_effects(first, last, txs).unwrap();
        split_stepwise(&mut effects, &points, txs);
        let a = &effects["a"].1;
        let parts = a.internal_transfers + a.external_flows + a.external_unknown;
        assert_eq!((a.market_effect, a.external_unknown), (market, unknown));
        assert_eq!(a.net_contributions, parts);
        assert_eq!(a.net_contributions + a.market_effect, a.change());
    }

    /// 10 units double from 100 to 200, and the period as a whole is explained.
    /// A wrong entry in between must not make a part of the gain unknown.
    #[test]
    fn a_temporary_gap_or_typo_keeps_the_gain() {
        let gap = [Some((10.0, 100.0)), None, Some((10.0, 200.0))];
        check_days(&gap, &[], 1_000.0, 0.0);
        let typo = [
            Some((10.0, 100.0)),
            Some((100.0, 140.0)),
            Some((10.0, 200.0)),
        ];
        check_days(&typo, &[], 1_000.0, 0.0);

        // One unit bought for 160 on day 2, recorded on day 3.
        let late = [
            Some((10.0, 100.0)),
            Some((10.0, 160.0)),
            Some((11.0, 200.0)),
        ];
        let mut undated = buy("2025-01-01", 1_000.0);
        undated.quantity = 10.0;
        undated.date = None;
        check_days(&late, &[undated, buy("2026-01-02", 160.0)], 1_040.0, 0.0);
    }

    /// The units change on the last day. Days without the position or its value
    /// are skipped, also if they are days of another position.
    #[test]
    fn missing_values_do_not_hide_the_gain_before_a_change_of_units() {
        let gap = [
            Some((10.0, 100.0)),
            None,
            Some((10.0, 200.0)),
            Some((11.0, 200.0)),
        ];
        check_days(&gap, &[], 1_000.0, 200.0);

        for unpriced in [0, 1] {
            let mut points = [
                units("2026-01-01", 10.0, 100.0),
                units("2026-01-02", 10.0, 150.0),
                units("2026-01-03", 10.0, 200.0),
                units("2026-01-04", 11.0, 200.0),
            ];
            points[1].positions[unpriced].value_base = None;
            let mut effects = position_effects(&points[0], &points[3], &[]).unwrap();
            split_stepwise(&mut effects, &points, &[]);
            let a = &effects["a"].1;
            assert_eq!((a.market_effect, a.external_unknown), (1_000.0, 200.0));
            assert_eq!(a.net_contributions, 200.0);
        }
    }

    /// 11 units are tracked from day 2 on, 1 of them bought that day for 100.
    /// The price then doubles, which is a gain of 1100.
    #[test]
    fn a_new_position_gains_from_the_day_it_appears() {
        let mut old = buy("2024-03-01", 1_000.0);
        old.quantity = 10.0;
        let mut start = units("2026-01-01", 1.0, 0.0);
        start.positions.remove(0);
        let points = [
            start,
            units("2026-01-02", 11.0, 100.0),
            units("2026-01-03", 11.0, 200.0),
        ];
        let txs = [old, buy("2026-01-02", 100.0)];
        let mut effects = position_effects(&points[0], &points[2], &txs).unwrap();
        split_stepwise(&mut effects, &points, &txs);
        let a = &effects["a"].1;
        assert_eq!((a.market_effect, a.net_contributions), (1_100.0, 1_100.0));
        assert_eq!((a.external_flows, a.external_unknown), (100.0, 1_000.0));
    }

    /// A position that was valued by hand before cannot be followed by units.
    #[test]
    fn a_former_manual_position_is_not_refined() {
        let mut points = [
            units("2026-01-01", 10.0, 100.0),
            units("2026-01-02", 10.0, 200.0),
            units("2026-01-03", 11.0, 200.0),
        ];
        points[0].positions[0].kind = "manual".into();
        let index = TransactionIndex::new(&[]);
        assert_eq!(refine_unknown("a", &points, &index), None);
        points[0].positions[0].kind = "market".into();
        let refined = refine_unknown("a", &points, &index);
        assert_eq!(refined, Some((200.0, 1_000.0)));
        assert_eq!(refine_unknown("c", &points, &index), None);
    }
}
