//! A history of portfolio values, with one snapshot per day.
//!
//! `portfolio_rs snapshot` writes the snapshots and the `get_performance` tool
//! reads them. They are stored in the file
//! `<data_dir>/<portfolio_id>/snapshots.jsonl`, with one JSON object per line.
//! On Unix, only the owner can read it.

use super::analytics;
use crate::portfolio::Portfolio;
use eyre::{Result, WrapErr};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// One position in a [`Snapshot`].
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotPosition {
    /// The id of the position.
    pub position_id: String,
    /// Either `cash`, `market` or `manual`.
    pub kind: String,
    /// The asset class.
    pub asset_class: String,
    /// The number of units.
    pub quantity: f64,
    /// The price in the currency of the quote.
    #[serde(default)]
    pub price: Option<f64>,
    /// The currency of the price.
    #[serde(default)]
    pub price_currency: Option<String>,
    /// The exchange rate from the currency of the price to the base currency.
    #[serde(default)]
    pub fx_rate: Option<f64>,
    /// The value in the base currency. Null if it was not known that day.
    #[serde(default)]
    pub value_base: Option<f64>,
    /// All purchases minus all sales up to the date of the snapshot, in the
    /// base currency.
    ///
    /// A different result later on shows that the purchases were edited since
    /// then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger_base: Option<f64>,
    /// Whether the price or the exchange rate was too old. Missing in old
    /// snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<bool>,
}

/// The value of a portfolio on one day.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    /// The local date, `YYYY-MM-DD`.
    pub date: String,
    /// The base currency.
    pub base_currency: String,
    /// All positions.
    pub positions: Vec<SnapshotPosition>,
    /// The value of all cash positions.
    pub cash_base: f64,
    /// The total value. If `complete` is false, it only covers positions whose
    /// value was known.
    pub total_base: f64,
    /// Always 0. Purchases and sales are read from the portfolio file instead.
    #[serde(default)]
    pub net_flows_base: f64,
    /// Whether the value of every position was known.
    #[serde(default = "yes")]
    pub complete: bool,
    /// Either `complete`, `partial` or `stale`.
    #[serde(default = "complete_str")]
    pub data_status: String,
}

fn yes() -> bool {
    true
}
fn complete_str() -> String {
    "complete".to_string()
}

/// Returns the directory for snapshots.
///
/// The first of these that is set is used:
///
/// - The argument `explicit`.
/// - The environment variable `PORTFOLIO_RS_DATA_DIR`.
/// - The directory `portfolio/history` in `workspace`.
/// - The directory `portfolio_rs` in `$XDG_DATA_HOME`.
/// - The directory `~/.local/share/portfolio_rs`.
///
/// Returns `None` if none of them is set and there is no home directory.
pub fn data_dir(explicit: Option<&Path>, workspace: Option<&Path>) -> Option<PathBuf> {
    data_dir_with(explicit, workspace, |k| std::env::var_os(k))
}

/// Returns the directory for snapshots, with environment variables from `env`.
fn data_dir_with(
    explicit: Option<&Path>,
    workspace: Option<&Path>,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let var = |k| env(k).filter(|v| !v.is_empty());
    if let Some(d) = explicit {
        return Some(d.to_path_buf());
    }
    if let Some(d) = var("PORTFOLIO_RS_DATA_DIR") {
        return Some(PathBuf::from(d));
    }
    if let Some(ws) = workspace {
        return Some(ws.join("portfolio").join("history"));
    }
    if let Some(d) = var("XDG_DATA_HOME") {
        return Some(PathBuf::from(d).join("portfolio_rs"));
    }
    var("HOME").map(|h| PathBuf::from(h).join(".local/share/portfolio_rs"))
}

/// Returns the path of the snapshot file of a portfolio.
pub fn snapshots_path(data_dir: &Path, portfolio_id: &str) -> PathBuf {
    data_dir.join(portfolio_id).join("snapshots.jsonl")
}

/// Parses a date that is written exactly as `YYYY-MM-DD`.
///
/// Snapshots are compared by the text of their date, so other spellings would
/// be sorted wrong. Returns `None` for these and for days that do not exist.
///
/// # Examples
///
/// ```
/// use portfolio_rs::mcp::snapshots::strict_date;
///
/// assert!(strict_date("2026-01-07").is_some());
/// assert!(strict_date("2026-1-7").is_none());
/// assert!(strict_date("2026-02-30").is_none());
/// ```
pub fn strict_date(s: &str) -> Option<chrono::NaiveDate> {
    let b = s.as_bytes();
    let shape = b.len() == 10
        && b.iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        });
    if !shape {
        return None;
    }
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

/// What [`upsert`] did with a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upsert {
    /// The snapshot was written.
    Written,
    /// Nothing was written, because the file already has a complete snapshot
    /// for that day and the new one is incomplete.
    KeptComplete,
}

/// A line of the snapshot file that cannot be used.
#[derive(Debug, Clone, PartialEq)]
pub struct SkippedLine {
    /// The number of the line, starting at 1.
    pub line: usize,
    /// The reason as a stable code.
    ///
    /// - `bad_json`: The line is not valid JSON.
    /// - `bad_date`: The date is missing or not written as `YYYY-MM-DD`.
    /// - `total_base_null`: The total is null.
    /// - `incomplete_line`: Another field is missing or has the wrong type.
    /// - `negative_value`: A value is negative for a quantity that is not, or is not a number.
    /// - `total_mismatch`: The total is not the sum of the positions.
    pub reason: &'static str,
    /// The date of the line, if it has one.
    pub date: Option<String>,
}

/// How far the total of a snapshot may be from the sum of its positions,
/// because of rounding.
pub const TOTAL_TOLERANCE: f64 = 0.05;

/// Parses one line of the snapshot file.
///
/// The error contains the reason, as in [`SkippedLine::reason`], and the date
/// of the line if it has one.
fn parse_line(line: &str) -> Result<Snapshot, (&'static str, Option<String>)> {
    let v: serde_json::Value = serde_json::from_str(line).map_err(|_| ("bad_json", None))?;
    let date = v.get("date").and_then(|d| d.as_str()).map(String::from);
    let total_is_null = v.get("totalBase").is_some_and(|t| t.is_null());
    match serde_json::from_value::<Snapshot>(v) {
        Ok(s) if strict_date(&s.date).is_some() => Ok(s),
        Ok(_) => Err(("bad_date", date)),
        Err(_) if total_is_null => Err(("total_base_null", date)),
        Err(_) if date.as_deref().and_then(strict_date).is_none() => Err(("bad_date", date)),
        Err(_) => Err(("incomplete_line", date)),
    }
}

/// Parses all lines, and returns the valid snapshots and the lines that do not
/// parse.
///
/// This does not check whether the values make sense. See [`validate`].
fn parse(text: &str) -> (Vec<(usize, Snapshot)>, Vec<SkippedLine>) {
    let mut ok = Vec::new();
    let mut bad = Vec::new();
    for (i, l) in text.lines().enumerate() {
        if l.trim().is_empty() {
            continue;
        }
        let line = i + 1;
        match parse_line(l) {
            Ok(s) => ok.push((line, s)),
            Err((reason, date)) => bad.push(SkippedLine { line, reason, date }),
        }
    }
    (ok, bad)
}

/// Checks whether the values of a snapshot make sense.
///
/// Returns the code of the problem, or `None` if there is none. See
/// [`SkippedLine::reason`] for the codes.
pub fn validate(s: &Snapshot) -> Option<&'static str> {
    if s.positions.iter().any(|p| {
        // An overdrawn account has a negative quantity and value.
        p.value_base
            .is_some_and(|v| (v < 0.0 && p.quantity >= 0.0) || !v.is_finite())
    }) || !s.total_base.is_finite()
    {
        return Some("negative_value");
    }
    let sum: f64 = s.positions.iter().filter_map(|p| p.value_base).sum();
    ((s.total_base - sum).abs() > TOTAL_TOLERANCE).then_some("total_mismatch")
}

fn sort_dedup(mut out: Vec<Snapshot>) -> Vec<Snapshot> {
    out.sort_by(|a, b| a.date.cmp(&b.date));
    out.dedup_by(|b, a| {
        // Keep the later line for a date (it replaced the earlier one).
        if a.date == b.date {
            *a = b.clone();
            true
        } else {
            false
        }
    });
    out
}

/// Reads a snapshot file.
///
/// Returns the snapshots, sorted by date, and the lines that cannot be used. If
/// a day has several snapshots, only the last one is returned. A missing file
/// has no snapshots.
pub fn read(path: &Path) -> (Vec<Snapshot>, Vec<SkippedLine>) {
    let Ok(bytes) = std::fs::read(path) else {
        return (Vec::new(), Vec::new());
    };
    // Replace invalid UTF-8 instead of failing. One damaged byte then affects
    // a single line and not the whole history.
    let (parsed, mut bad) = parse(&String::from_utf8_lossy(&bytes));
    let mut out = Vec::new();
    for (line, s) in parsed {
        match validate(&s) {
            Some(reason) => bad.push(SkippedLine {
                line,
                reason,
                date: Some(s.date.clone()),
            }),
            None => out.push(s),
        }
    }
    bad.sort_by_key(|b| b.line);
    (sort_dedup(out), bad)
}

/// Creates a snapshot of `portfolio`.
///
/// `base` is the base currency and `date` the local date as `YYYY-MM-DD`.
/// `stale` tells whether any price is too old.
pub fn from_portfolio(portfolio: &Portfolio, base: &str, date: &str, stale: bool) -> Snapshot {
    let (rows, _, _) =
        analytics::position_rows(portfolio, base, true, None, super::dto::SortBy::Name);
    let txs = analytics::transactions(portfolio, base, None);
    let txs = super::performance::TransactionIndex::new(&txs);
    // Cash quantity is the account balance (`Amount`), not a purchase sum.
    let cash_qty: std::collections::HashMap<String, f64> = portfolio
        .positions
        .iter()
        .filter(|p| p.is_cash())
        .map(|p| {
            (
                p.id().unwrap_or_default().to_string(),
                super::dto::qty(p.balance_dec()),
            )
        })
        .collect();
    let positions: Vec<SnapshotPosition> = rows
        .into_iter()
        .map(|r| {
            let quantity = if r.kind == "cash" {
                cash_qty.get(&r.id).copied().unwrap_or(r.quantity)
            } else {
                r.quantity
            };
            SnapshotPosition {
                ledger_base: (r.kind != "cash")
                    .then(|| txs.ledger_to_date(&r.id, date, r.fx_rate))
                    .flatten(),
                position_id: r.id,
                kind: r.kind,
                asset_class: r.asset_class,
                quantity,
                price: r.price,
                price_currency: r.price_currency,
                fx_rate: r.fx_rate,
                value_base: r.value_base,
                stale: Some(r.is_stale),
            }
        })
        .collect();
    let complete = positions.iter().all(|p| p.value_base.is_some());
    // Same cents as get_positions: sum of money()-rounded valueBase, then round2.
    let cash_base = super::dto::sum_money(
        positions
            .iter()
            .filter(|p| p.kind == "cash")
            .filter_map(|p| p.value_base),
    );
    let total_base = super::dto::sum_money(positions.iter().filter_map(|p| p.value_base));
    Snapshot {
        date: date.to_string(),
        base_currency: base.to_string(),
        positions,
        cash_base,
        total_base,
        net_flows_base: 0.0,
        complete,
        data_status: analytics::data_status(complete, stale).to_string(),
    }
}

/// Rounds a number to two decimal places.
pub fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Writes `snap` to the snapshot file at `path`, replacing an earlier snapshot
/// of the same day.
///
/// All other lines stay exactly as they are, even if [`read`] skips them. The
/// file is the only copy of the history, so a damaged line may still be worth
/// repairing by hand.
///
/// An incomplete snapshot does not replace a complete one of the same day. In
/// that case, the file is left alone and the result is
/// [`Upsert::KeptComplete`].
///
/// The file is replaced atomically and only its owner can read it (mode 0600).
/// Missing directories are created.
///
/// # Errors
///
/// Returns an error if the existing file cannot be read or the new one cannot
/// be written. The existing file is not changed then.
pub fn upsert(path: &Path, snap: &Snapshot) -> Result<Upsert> {
    let dir = path
        .parent()
        .ok_or_else(|| eyre::eyre!("bad snapshot path"))?;
    // Directories this call creates (the data dir and its parents too) get
    // 0700. Existing ones keep their mode, except the per-portfolio dir.
    let created: Vec<PathBuf> = dir
        .ancestors()
        .take_while(|d| !d.as_os_str().is_empty() && !d.exists())
        .map(Path::to_path_buf)
        .collect();
    std::fs::create_dir_all(dir).wrap_err("cannot create the snapshot directory")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for d in created
            .iter()
            .map(PathBuf::as_path)
            .chain(std::iter::once(dir))
        {
            let _ = std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700));
        }
    }
    let existing = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e).wrap_err("cannot read the snapshot history"),
    };
    let mut body = Vec::with_capacity(existing.len());
    // If a day has several lines, the last one counts, as in `read`.
    let mut replaced = None;
    for line in existing.split(|b| *b == b'\n') {
        if line.trim_ascii().is_empty() {
            continue;
        }
        let parsed = parse_line(&String::from_utf8_lossy(line)).ok();
        if let Some(same_day) = parsed.filter(|s| s.date == snap.date) {
            replaced = Some(same_day);
            continue;
        }
        body.extend_from_slice(line);
        body.push(b'\n');
    }
    if !snap.complete && replaced.is_some_and(|s| s.complete) {
        return Ok(Upsert::KeptComplete);
    }
    serde_json::to_writer(&mut body, snap)?;
    body.push(b'\n');
    crate::services::atomic_write::write_atomic_private(path, &body)
        .wrap_err("cannot write the snapshot file")?;
    Ok(Upsert::Written)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(date: &str, total: f64) -> Snapshot {
        Snapshot {
            date: date.into(),
            base_currency: "EUR".into(),
            positions: vec![SnapshotPosition {
                position_id: "pos_cash".into(),
                kind: "cash".into(),
                asset_class: "Cash".into(),
                quantity: total,
                price: None,
                price_currency: None,
                fx_rate: None,
                value_base: Some(total),
                ledger_base: None,
                stale: None,
            }],
            cash_base: total,
            total_base: total,
            net_flows_base: 0.0,
            complete: true,
            data_status: "complete".into(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn upsert_creates_private_parents() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("a/b");
        upsert(&snapshots_path(&data, "main"), &snap("2026-01-01", 1.0)).unwrap();
        for d in [dir.path().join("a"), data.clone(), data.join("main")] {
            let mode = std::fs::metadata(&d).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", d.display());
        }
    }

    #[test]
    fn strict_date_rejects_loose_forms() {
        assert!(strict_date("2026-10-17").is_some());
        for bad in [
            "2026-10-17T00:00:00",
            "+2026-10-17",
            " 2026-10-17",
            "2026-1-7",
            "2026-02-30",
            "20261017",
            "",
        ] {
            assert!(strict_date(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn read_skips_non_strict_dates() {
        let dir = tempfile::tempdir().unwrap();
        let path = snapshots_path(dir.path(), "main");
        upsert(&path, &snap("2026-01-01", 1.0)).unwrap();
        let mut loose = serde_json::to_value(snap("2026-01-02", 2.0)).unwrap();
        loose["date"] = "2026-01-02T00:00:00".into();
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str(&format!("{loose}\nnot json\n"));
        std::fs::write(&path, text).unwrap();
        let (all, bad) = read(&path);
        assert_eq!(bad.len(), 2);
        assert_eq!(bad[0].reason, "bad_date");
        assert_eq!(bad[1].reason, "bad_json");
        assert_eq!(all.len(), 1);
    }

    /// Negative values and a total off the positions' sum.
    #[test]
    fn validate_flags_implausible_snapshots() {
        let mut s = snap("2026-01-01", 10.0);
        assert_eq!(validate(&s), None);
        s.total_base = 10.04;
        assert_eq!(validate(&s), None);
        s.total_base = 11.0;
        assert_eq!(validate(&s), Some("total_mismatch"));
        s.positions[0].value_base = Some(-11.0);
        assert_eq!(validate(&s), Some("negative_value"));
    }

    /// An incomplete snapshot never replaces a complete one.
    #[test]
    fn incomplete_snapshot_keeps_same_day_complete_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = snapshots_path(dir.path(), "main");
        assert_eq!(
            upsert(&path, &snap("2026-01-02", 1.0)).unwrap(),
            Upsert::Written
        );
        let mut partial = snap("2026-01-02", 0.5);
        partial.complete = false;
        partial.data_status = "partial".into();
        assert_eq!(upsert(&path, &partial).unwrap(), Upsert::KeptComplete);
        let (all, _) = read(&path);
        assert_eq!(all[0].total_base, 1.0);
        assert!(all[0].complete);
        // A complete one still replaces. An incomplete one replaces an incomplete one.
        assert_eq!(
            upsert(&path, &snap("2026-01-02", 2.0)).unwrap(),
            Upsert::Written
        );
        let mut p2 = partial.clone();
        p2.date = "2026-01-03".into();
        upsert(&path, &p2).unwrap();
        p2.total_base = 0.7;
        p2.positions[0].value_base = Some(0.7);
        assert_eq!(upsert(&path, &p2).unwrap(), Upsert::Written);
        let (all, _) = read(&path);
        assert_eq!(
            all.iter().map(|s| s.total_base).collect::<Vec<_>>(),
            vec![2.0, 0.7]
        );
    }

    #[test]
    fn upsert_replaces_same_day_and_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = snapshots_path(dir.path(), "main");
        upsert(&path, &snap("2026-01-02", 1.0)).unwrap();
        upsert(&path, &snap("2026-01-01", 2.0)).unwrap();
        upsert(&path, &snap("2026-01-02", 3.0)).unwrap();
        let (all, bad) = read(&path);
        assert!(bad.is_empty());
        assert_eq!(
            all.iter().map(|s| s.total_base).collect::<Vec<_>>(),
            vec![2.0, 3.0]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // No temp files left behind.
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
    }

    /// New snapshots record per-position staleness (also `false`); a line
    /// written before the marker existed still loads, without it.
    #[test]
    fn from_portfolio_records_stale_positions_and_old_lines_load() {
        use crate::position::{PortfolioPosition, PriceStatus};

        let mut stale =
            PortfolioPosition::for_test(Some("FAKE"), "Stocks", 1.0, 10.0, PriceStatus::Live);
        stale.id = Some("pos_stale".into());
        stale.runtime.stale = true;
        let mut fresh =
            PortfolioPosition::for_test(Some("FRESH"), "Stocks", 1.0, 10.0, PriceStatus::Live);
        fresh.id = Some("pos_fresh".into());
        let mut portfolio = Portfolio::new();
        portfolio.add_position(stale);
        portfolio.add_position(fresh);

        let snap = from_portfolio(&portfolio, "EUR", "2026-01-01", true);
        let stale_of = |id: &str| {
            snap.positions
                .iter()
                .find(|p| p.position_id == id)
                .unwrap()
                .stale
        };
        assert_eq!(stale_of("pos_stale"), Some(true));
        assert_eq!(stale_of("pos_fresh"), Some(false));

        let mut old = serde_json::to_value(&snap).unwrap();
        for p in old["positions"].as_array_mut().unwrap() {
            p.as_object_mut().unwrap().remove("stale");
        }
        let loaded: Snapshot = serde_json::from_value(old).unwrap();
        assert!(loaded.positions.iter().all(|p| p.stale.is_none()));
    }

    #[test]
    fn data_dir_prefers_explicit_then_env_then_workspace_then_xdg_then_home() {
        use std::ffi::OsString;
        let ws = Some(Path::new("/ws"));
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        let all: &[_] = &[
            ("PORTFOLIO_RS_DATA_DIR", "/env"),
            ("XDG_DATA_HOME", "/xdg"),
            ("HOME", "/home/u"),
        ];
        let p = |s: &str| Some(PathBuf::from(s));
        assert_eq!(data_dir_with(Some(Path::new("/x")), ws, env(all)), p("/x"));
        assert_eq!(data_dir_with(None, ws, env(all)), p("/env"));
        let no_env: &[_] = &[("PORTFOLIO_RS_DATA_DIR", ""), ("XDG_DATA_HOME", "/xdg")];
        assert_eq!(
            data_dir_with(None, ws, env(no_env)),
            p("/ws/portfolio/history")
        );
        assert_eq!(
            data_dir_with(None, None, env(no_env)),
            p("/xdg/portfolio_rs")
        );
        let home: &[_] = &[("XDG_DATA_HOME", ""), ("HOME", "/home/u")];
        assert_eq!(
            data_dir_with(None, None, env(home)),
            p("/home/u/.local/share/portfolio_rs")
        );
        // Empty values count as unset. Nothing set means no data dir at all.
        assert_eq!(data_dir_with(None, None, env(&[("HOME", "")])), None);
        assert_eq!(data_dir_with(None, None, env(&[])), None);
        // The real environment is consulted first-hand for an explicit dir.
        assert_eq!(data_dir(Some(Path::new("/x")), None), p("/x"));
    }

    /// Blank lines are ignored. A line missing a field is `bad_date` when
    /// its date is not strict and `incomplete_line` otherwise. Optional
    /// fields default (an old line is complete); the last line for a day wins.
    #[test]
    fn read_classifies_lines_and_defaults_old_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = snapshots_path(dir.path(), "main");
        let mut old = serde_json::to_value(snap("2026-01-01", 1.0)).unwrap();
        let o = old.as_object_mut().unwrap();
        o.remove("complete");
        o.remove("dataStatus");
        o.remove("netFlowsBase");
        let replaced = serde_json::to_value(snap("2026-01-01", 5.0)).unwrap();
        let text = format!(
            "{old}\n\n   \n{}\n{}\n{}\n{replaced}\n",
            r#"{"date":"2026-1-2","baseCurrency":"EUR"}"#,
            r#"{"baseCurrency":"EUR"}"#,
            r#"{"date":"2026-01-03","baseCurrency":"EUR"}"#,
        );
        let text = format!("{text}{}\n", r#"{"date":"2026-01-04","totalBase":null}"#);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        let (all, bad) = read(&path);
        assert_eq!(
            bad,
            vec![
                SkippedLine {
                    line: 4,
                    reason: "bad_date",
                    date: Some("2026-1-2".into())
                },
                SkippedLine {
                    line: 5,
                    reason: "bad_date",
                    date: None
                },
                SkippedLine {
                    line: 6,
                    reason: "incomplete_line",
                    date: Some("2026-01-03".into())
                },
                SkippedLine {
                    line: 8,
                    reason: "total_base_null",
                    date: Some("2026-01-04".into())
                },
            ]
        );
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].total_base, 5.0);

        // Without the replacement, the old line loads with its defaults.
        std::fs::write(&path, format!("{old}\n")).unwrap();
        let (all, bad) = read(&path);
        assert!(bad.is_empty());
        assert!(all[0].complete);
        assert_eq!(all[0].data_status, "complete");
        assert_eq!(all[0].net_flows_base, 0.0);
    }

    #[test]
    fn upsert_rejects_a_path_without_a_directory() {
        let err = upsert(Path::new(""), &snap("2026-01-01", 1.0)).unwrap_err();
        assert_eq!(err.to_string(), "bad snapshot path");
    }

    /// Lines `read` skips are still history: a cut-off write, a stray byte
    /// or another version's format stays in the file, byte for byte.
    #[test]
    fn upsert_keeps_lines_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = snapshots_path(dir.path(), "main");
        upsert(&path, &snap("2026-01-01", 1.0)).unwrap();
        let mut before = std::fs::read(&path).unwrap();
        before.extend_from_slice(b"{\"date\":\"2026-01-02\",\"baseCur\n\xff\n");
        before.extend_from_slice(b"{\"date\":\"2026-01-03\",\"future\":true}\n");
        std::fs::write(&path, &before).unwrap();
        let (all, bad) = read(&path);
        assert_eq!((all.len(), bad.len()), (1, 3));

        upsert(&path, &snap("2026-01-04", 2.0)).unwrap();
        let after = std::fs::read(&path).unwrap();
        assert!(after.starts_with(&before));
        let (all, bad) = read(&path);
        assert_eq!((all.len(), bad.len()), (2, 3));
    }

    /// An unreadable history is an error, never an empty one to overwrite.
    #[test]
    fn upsert_fails_when_the_history_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = snapshots_path(dir.path(), "main");
        std::fs::create_dir_all(path.join("occupied")).unwrap();
        let err = upsert(&path, &snap("2026-01-01", 1.0)).unwrap_err();
        assert_eq!(err.to_string(), "cannot read the snapshot history");
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("snapshots.jsonl")]);
    }

    /// An overdrawn account is a debt, and its history stays readable.
    #[test]
    fn a_debt_is_read_back_as_it_was_written() {
        let position = |id: &str, class: &str, amount: f64| {
            crate::position::positions_from_str(&format!(
                r#"[{{"Id":"{id}","Name":"{id}","AssetClass":"{class}","Amount":{amount}}}]"#
            ))
            .unwrap()
            .remove(0)
        };
        let mut portfolio = Portfolio::new();
        portfolio.add_position(position("pos_fund", "Stocks", 120.0));
        portfolio.add_position(position("pos_debt", "Cash", -20.0));
        let snapshot = from_portfolio(&portfolio, "EUR", "2026-01-01", false);
        assert_eq!((snapshot.cash_base, snapshot.total_base), (-20.0, 100.0));

        let dir = tempfile::tempdir().unwrap();
        let path = snapshots_path(dir.path(), "main");
        upsert(&path, &snapshot).unwrap();
        let (all, bad) = read(&path);
        assert_eq!(bad, vec![]);
        assert_eq!(all[0].positions, snapshot.positions);

        // A negative value for a positive amount is still a damaged line.
        let mut damaged = snapshot;
        let fund = damaged.positions.iter_mut().find(|p| p.quantity > 0.0);
        fund.unwrap().value_base = Some(-120.0);
        damaged.total_base = -140.0;
        assert_eq!(validate(&damaged), Some("negative_value"));
    }
}
