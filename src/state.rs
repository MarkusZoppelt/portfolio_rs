//! The state of an application that shows and changes one portfolio.
//!
//! [`AppState`] is the main interface for the HTTP API and for graphical user
//! interfaces. It returns the types whose names end in `Dto`. Their JSON fields
//! are in camelCase, so that web frontends can use them directly.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eyre::{bail, eyre, Result, WrapErr};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::RwLock;

use crate::money::{dec, is_storable, to_f64, Decimal};
use crate::position::parse_purchase_date;
use crate::services::atomic_write::write_atomic_with_backup;
use crate::services::quotes::AnyProvider;
use crate::{
    check_positions,
    context::PortfolioContext,
    create_live_portfolio_with,
    decision::generate_decision_draft_with,
    doctor::{check_workspace, WorkspaceHealth},
    document::{
        decision_path, today, weekly_report_path, write_dated_document, DEFAULT_DECISION_TITLE,
    },
    error::InvalidPositionError,
    load_portfolio_file,
    policy::{AllocationTarget, Constraints, Policy, RiskProfile},
    report::generate_markdown_report_with,
    review::Review,
    simulate::{simulate_rebalance, RebalanceSimulation},
    validate::{validate_portfolio_file, ValidationReport},
    AppConfig, NetworkStatus, Portfolio, PortfolioPosition, PositionsParseError, Purchase,
};
#[path = "state_io.rs"]
mod io;

/// How long loaded prices are reused before [`AppState::portfolio`] loads them
/// again.
const PORTFOLIO_CACHE_TTL: Duration = Duration::from_secs(60);

struct CachedPortfolio {
    portfolio: Portfolio,
    fetched_at: Instant,
}

/// An open portfolio, its policy and its latest prices.
///
/// All functions take `&self`, so an application can share one state between
/// tasks, for example in an [`Arc`].
///
/// Changes to positions happen in memory. Call [`AppState::save`] to write them
/// to the portfolio file.
///
/// # Examples
///
/// ```
/// use portfolio_rs::{AnyProvider, AppState};
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() {
/// let state = AppState::with_quotes("EUR".to_string(), AnyProvider::Offline);
/// let json = r#"[{"Name": "Savings", "AssetClass": "Cash", "Amount": 250.0}]"#;
/// state.set_positions_json(json.to_string()).await;
///
/// assert_eq!(state.portfolio_summary().await.total_value, 250.0);
/// # }
/// ```
pub struct AppState {
    /// The positions as JSON text, including fields that this app does not
    /// know.
    ///
    /// Prefer [`AppState::set_positions_json`] to change it. That also loads
    /// new prices.
    pub positions_json: RwLock<String>,
    /// The path of the open portfolio file.
    pub file_path: RwLock<Option<String>>,
    /// The path of the open workspace.
    pub workspace_dir: RwLock<Option<String>>,
    /// The active policy.
    pub policy: RwLock<Option<Policy>>,
    /// The base currency. Prefer [`AppState::set_currency`] to change it.
    pub currency: RwLock<String>,
    /// How many prices could be loaded the last time.
    pub network_status: RwLock<NetworkStatus>,
    portfolio_cache: RwLock<Option<CachedPortfolio>>,
    quotes: AnyProvider,
    /// The number of days after which a price is stale.
    stale_after_days: i64,
}

fn path_to_string(path: &Path) -> Result<String> {
    path.to_str()
        .map(String::from)
        .ok_or_else(|| eyre!("path is not valid UTF-8: {}", path.display()))
}

impl AppState {
    /// Creates a state without a portfolio.
    ///
    /// `currency` is the base currency. The quote source comes from
    /// [`AnyProvider::configured`].
    pub fn new(currency: String) -> Self {
        Self {
            positions_json: RwLock::new(String::from("[]")),
            file_path: RwLock::new(None),
            workspace_dir: RwLock::new(None),
            policy: RwLock::new(None),
            currency: RwLock::new(currency),
            network_status: RwLock::new(NetworkStatus::Disconnected),
            portfolio_cache: RwLock::new(None),
            quotes: AnyProvider::configured().clone(),
            stale_after_days: crate::position::DEFAULT_STALE_AFTER_DAYS,
        }
    }

    /// Creates a state without a portfolio that gets its prices from `quotes`.
    pub fn with_quotes(currency: String, quotes: AnyProvider) -> Self {
        Self {
            quotes,
            ..Self::new(currency)
        }
    }

    /// Sets the number of days after which a price is stale.
    ///
    /// The default is
    /// [`DEFAULT_STALE_AFTER_DAYS`](crate::position::DEFAULT_STALE_AFTER_DAYS).
    pub fn with_stale_after(mut self, days: i64) -> Self {
        self.stale_after_days = days;
        self
    }

    /// Returns the number of days after which a price is stale.
    pub fn stale_after_days(&self) -> i64 {
        self.stale_after_days
    }

    /// Opens a portfolio file and loads its prices.
    ///
    /// The file can be encrypted if its name ends in `.gpg`. An open workspace
    /// is closed. The active policy does not change.
    ///
    /// A file that is not valid JSON is not an error here. Use
    /// [`AppState::positions_error`] to check it.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or decrypted.
    pub async fn load_file(&self, path: &str) -> Result<()> {
        let data = load_portfolio_file(path)
            .wrap_err_with(|| format!("failed to load portfolio file: {path}"))?;
        {
            // Change both under their locks. A save in between would write the
            // old positions to the new file.
            let mut file_path = self.file_path.write().await;
            let mut positions_json = self.positions_json.write().await;
            *file_path = Some(path.to_string());
            *positions_json = with_position_ids(data);
            self.invalidate_portfolio_cache().await;
        }
        {
            let mut workspace_dir = self.workspace_dir.write().await;
            *workspace_dir = None;
        }
        self.refresh_prices().await;
        Ok(())
    }

    /// Implements [`AppState::load_workspace`]. `save` writes the config.
    async fn load_workspace_with(
        &self,
        dir: &str,
        cfg: &mut AppConfig,
        save: impl FnOnce(&AppConfig) -> Result<()>,
    ) -> Result<()> {
        let positions_path = PathBuf::from(dir).join("positions.json");
        if !positions_path.exists() {
            bail!(
                "workspace does not contain positions.json: {}",
                positions_path.display()
            );
        }

        self.load_file(&path_to_string(&positions_path)?).await?;

        {
            let mut workspace_dir = self.workspace_dir.write().await;
            *workspace_dir = Some(dir.to_string());
        }

        let policy_path = PathBuf::from(dir).join("portfolio/policy.toml");
        if policy_path.exists() {
            let policy = Policy::from_file(&path_to_string(&policy_path)?)
                .wrap_err_with(|| format!("failed to load policy: {}", policy_path.display()))?;
            let mut p = self.policy.write().await;
            *p = Some(policy);
        }

        cfg.set_workspace(dir);
        save(cfg)
    }

    /// Implements [`AppState::load_simple_file`]. `save` writes the config.
    async fn load_simple_file_with(
        &self,
        path: &str,
        cfg: &mut AppConfig,
        save: impl FnOnce(&AppConfig) -> Result<()>,
    ) -> Result<()> {
        self.load_file(path).await?;
        cfg.set_portfolio_file(path);
        save(cfg)
    }

    /// Loads a policy file and makes it the active policy.
    ///
    /// Without `explicit_path`, this loads `portfolio/policy.toml` from the
    /// open workspace.
    ///
    /// # Errors
    ///
    /// Returns an error if there is neither a path nor a workspace, or if the
    /// file is not a valid policy.
    pub async fn load_policy(&self, explicit_path: Option<String>) -> Result<()> {
        let path = if let Some(p) = explicit_path {
            p
        } else if let Some(dir) = self.workspace_dir.read().await.clone() {
            path_to_string(&PathBuf::from(dir).join("portfolio/policy.toml"))?
        } else {
            bail!("no workspace loaded and no policy path provided");
        };

        let policy =
            Policy::from_file(&path).wrap_err_with(|| format!("failed to load policy: {path}"))?;
        let mut p = self.policy.write().await;
        *p = Some(policy);
        Ok(())
    }

    /// Parses a policy and makes it the active policy.
    ///
    /// # Errors
    ///
    /// Returns an error if `toml` is not a valid policy. The active policy does
    /// not change then.
    pub async fn set_policy_from_toml(&self, toml: &str) -> Result<()> {
        let policy = toml
            .parse::<Policy>()
            .wrap_err("failed to parse policy TOML")?;
        let mut p = self.policy.write().await;
        *p = Some(policy);
        Ok(())
    }

    /// Returns the path of the open workspace, if there is one.
    pub async fn workspace_dir(&self) -> Option<String> {
        self.workspace_dir.read().await.clone()
    }

    /// Returns the active policy, if there is one.
    pub async fn policy(&self) -> Option<Policy> {
        self.policy.read().await.clone()
    }

    /// Returns the path where the open workspace has its policy.
    ///
    /// The file may not exist. Returns `None` if no workspace is open.
    pub async fn policy_path(&self) -> Option<String> {
        if let Some(dir) = self.workspace_dir.read().await.clone() {
            let path = PathBuf::from(dir).join("portfolio/policy.toml");
            return path.to_str().map(String::from);
        }
        None
    }

    /// Replaces all positions with the ones in `json` and loads their prices.
    ///
    /// Positions without an id get one. Text that is not valid JSON is kept as
    /// it is, and the portfolio is empty. Use [`AppState::positions_error`] to
    /// check it.
    pub async fn set_positions_json(&self, json: String) {
        let json = with_position_ids(json);
        {
            let mut positions_json = self.positions_json.write().await;
            *positions_json = json;
            self.invalidate_portfolio_cache().await;
        }
        self.refresh_prices().await;
    }

    /// Loads the latest prices now, even if the current ones are still fresh.
    ///
    /// Positions without a name get the one from the quote source.
    pub async fn refresh_prices(&self) {
        // Unparseable JSON values as an empty portfolio. Keep the text as
        // written instead of replacing it with "[]", which a save would write.
        if self.positions_error().await.is_some() {
            return;
        }
        let portfolio = self.fetch_portfolio().await;
        // The positions may have been edited while the quotes were loading.
        // Add the names to the current positions, not to the ones that were
        // read before the fetch.
        let mut positions_json = self.positions_json.write().await;
        add_fetched_names(&mut positions_json, &portfolio);
    }

    /// Returns the reason why the positions cannot be parsed.
    ///
    /// Returns `None` if they are valid.
    pub async fn positions_error(&self) -> Option<PositionsParseError> {
        let file = self
            .file_path()
            .await
            .unwrap_or_else(|| "the positions data".to_string());
        check_positions(&file, &self.positions_json.read().await).err()
    }

    /// Returns the portfolio with its latest prices.
    ///
    /// Prices are reused for a minute. Use [`AppState::refresh_prices`] to load
    /// them earlier.
    pub async fn portfolio(&self) -> Portfolio {
        {
            let cache = self.portfolio_cache.read().await;
            if let Some(cached) = cache.as_ref() {
                if cached.fetched_at.elapsed() < PORTFOLIO_CACHE_TTL {
                    return cached.portfolio.clone();
                }
            }
        }
        self.fetch_portfolio().await
    }

    /// Loads the latest prices and updates the network status and the cache.
    async fn fetch_portfolio(&self) -> Portfolio {
        let json = self.positions_json.read().await.clone();
        let currency = self.currency().await;
        let quotes = Arc::new(self.quotes.clone());
        let (mut portfolio, status) =
            create_live_portfolio_with(quotes, json.clone(), &currency, false).await;
        crate::position::mark_stale(&mut portfolio, self.stale_after_days);
        self.quotes.flush_cache();
        *self.network_status.write().await = status;
        self.cache_portfolio_if_current(&portfolio, &json, &currency)
            .await;
        portfolio
    }

    /// Stores `portfolio` in the cache if it still matches the current state.
    ///
    /// `json` and `currency` are the positions and the base currency it was
    /// created from. If one of them changed since then, `portfolio` is out of
    /// date and the cache stays empty.
    async fn cache_portfolio_if_current(&self, portfolio: &Portfolio, json: &str, currency: &str) {
        // Hold both locks until the cache is written. An edit then has to
        // wait, and clears the cache afterwards.
        let positions_json = self.positions_json.read().await;
        let current_currency = self.currency.read().await;
        if *positions_json == json && *current_currency == currency {
            *self.portfolio_cache.write().await = Some(CachedPortfolio {
                portfolio: portfolio.clone(),
                fetched_at: Instant::now(),
            });
        }
    }

    /// Clears the cache, so that the next read loads new prices.
    async fn invalidate_portfolio_cache(&self) {
        *self.portfolio_cache.write().await = None;
    }

    /// Returns the path of the open portfolio file, if there is one.
    pub async fn file_path(&self) -> Option<String> {
        self.file_path.read().await.clone()
    }

    /// Returns the base currency.
    pub async fn currency(&self) -> String {
        self.currency.read().await.clone()
    }

    /// Sets the base currency.
    ///
    /// The next read loads new exchange rates.
    pub async fn set_currency(&self, currency: String) {
        {
            let mut cur = self.currency.write().await;
            *cur = currency;
        }
        // Cached totals were converted to the old base currency.
        self.invalidate_portfolio_cache().await;
    }

    /// Writes the positions to the open portfolio file.
    ///
    /// The file is replaced in one step, and the old version is kept with the
    /// ending `.bak`. Positions without an id get one.
    ///
    /// # Errors
    ///
    /// Returns an error if no file is open, the file is encrypted or it cannot
    /// be written. Encrypted files are never written, because that would put
    /// decrypted data on the disk.
    pub async fn save(&self) -> Result<()> {
        // Hold both locks until the file is written. Otherwise another file
        // could be loaded in between, or a slower save could replace a newer
        // file with older positions.
        let file_path = self.file_path.read().await;
        let path = file_path
            .as_deref()
            .ok_or_else(|| eyre!("no portfolio file is loaded"))?;
        if path.ends_with(".gpg") {
            bail!(
                "refusing to overwrite encrypted portfolio file {}: \
                 writing decrypted data to disk is not supported",
                path
            );
        }
        let mut guard = self.positions_json.write().await;
        // Give legacy positions stable ids on first write.
        *guard = with_position_ids(std::mem::take(&mut *guard));
        // Atomic replace + one backup: a crash must not leave the portfolio
        // file truncated or empty.
        write_atomic_with_backup(Path::new(path), guard.as_bytes())
            .wrap_err_with(|| format!("failed to write portfolio file: {path}"))?;
        Ok(())
    }

    /// Returns `true` if a portfolio file is open that is not encrypted.
    pub async fn can_save(&self) -> bool {
        matches!(
            self.file_path.read().await.as_deref(),
            Some(path) if !path.ends_with(".gpg")
        )
    }

    /// Returns all positions.
    pub async fn positions(&self) -> Vec<PositionDto> {
        let portfolio = self.portfolio().await;
        portfolio
            .positions
            .iter()
            .enumerate()
            .map(|(i, p)| position_to_dto(i, p))
            .collect()
    }

    /// Returns the position at `index` in the portfolio file.
    ///
    /// An index changes when positions are added or deleted. Use
    /// [`AppState::position_by_key`] with a stable id instead if you can.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no such position.
    pub async fn position(&self, index: usize) -> Result<PositionDto> {
        self.position_by_key(&PositionKey::Index(index)).await
    }

    /// Returns the position with the given id or index.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no such position.
    pub async fn position_by_key(&self, key: &PositionKey) -> Result<PositionDto> {
        let portfolio = self.portfolio().await;
        key.index_in(&portfolio.positions)
            .map(|i| position_to_dto(i, &portfolio.positions[i]))
            .ok_or_else(|| eyre!("position not found"))
    }

    /// Returns the totals, the allocation and all positions.
    pub async fn portfolio_summary(&self) -> PortfolioSummaryDto {
        let portfolio = self.portfolio().await;
        let breakdown = portfolio.value_breakdown();
        let allocation = portfolio.allocation();

        // Same scope as the CLI and TUI: securities with a price and a
        // complete cost basis. Cash and the rest are excluded (and flagged
        // per position via `invested: null`).
        let (total_invested, total_pnl) = portfolio.cost_basis_totals_dec();
        let positions: Vec<PositionDto> = portfolio
            .positions
            .iter()
            .enumerate()
            .map(|(i, p)| position_to_dto(i, p))
            .collect();

        let pnl_percent = portfolio.hist_percent();
        let has_stale = portfolio.positions.iter().any(PortfolioPosition::is_stale);
        let complete = portfolio
            .positions
            .iter()
            .all(|p| p.ticker().is_none() || p.has_market_price());

        PortfolioSummaryDto {
            has_stale,
            complete,
            data_status: crate::mcp::analytics::data_status(complete, has_stale).to_string(),
            total_value: to_f64(breakdown.total),
            total_invested: to_f64(total_invested),
            total_pnl: to_f64(total_pnl),
            pnl_percent,
            day_change: breakdown.day_pnl(),
            day_change_percent: breakdown.day_percent(),
            cash_value: to_f64(breakdown.cash),
            securities_value: to_f64(breakdown.securities),
            allocation,
            positions,
        }
    }

    /// Returns the value and the share of each asset class, largest share first.
    pub async fn allocation(&self) -> Vec<AllocationItemDto> {
        let portfolio = self.portfolio().await;
        let total = portfolio.total_value_dec();
        portfolio
            .sorted_allocation()
            .into_iter()
            .map(|(asset_class, percent)| AllocationItemDto {
                asset_class,
                percent,
                value: to_f64(total.saturating_mul(dec(percent)) / Decimal::ONE_HUNDRED),
            })
            .collect()
    }

    /// Returns the profit or loss and the largest price changes of the day.
    pub async fn performance(&self) -> PerformanceDto {
        let portfolio = self.portfolio().await;
        let breakdown = portfolio.value_breakdown();
        let current_value = to_f64(breakdown.total);
        let cash_value = to_f64(breakdown.cash);
        let securities_value = to_f64(breakdown.securities);

        // Cash is neither a gain nor a loss: do not subtract invested from
        // total value (which includes cash).
        let (total_invested, unrealized_pnl) = portfolio.cost_basis_totals();
        let pnl_percent = portfolio.hist_percent();

        let day_pnl = breakdown.day_pnl();
        let day_percent = breakdown.day_percent();
        let movers = portfolio.day_movers();

        let to_dto = |(name, percent, pnl): (String, f64, f64)| TopMoverDto { name, percent, pnl };
        let (gainers, losers) = crate::portfolio::top_movers(movers, 3);
        let gainers: Vec<TopMoverDto> = gainers.into_iter().map(to_dto).collect();
        let losers: Vec<TopMoverDto> = losers.into_iter().map(to_dto).collect();

        PerformanceDto {
            total_value: current_value,
            securities_value,
            cash_value,
            invested: total_invested,
            unrealized_pnl,
            pnl_percent,
            day_pnl,
            day_percent,
            top_gainers: gainers,
            top_losers: losers,
        }
    }

    /// Adds a position and returns it with its new id.
    ///
    /// The change is in memory only. Call [`AppState::save`] to write it to the
    /// portfolio file.
    ///
    /// # Errors
    ///
    /// Returns an [`InvalidPositionError`] if `req` contains an unusable value:
    /// an empty asset class, a number beyond
    /// [`MAX_STORABLE_VALUE`](crate::money::MAX_STORABLE_VALUE), a negative
    /// purchase price, or a purchase date that cannot be read. Also returns an
    /// error if the current positions are not valid JSON.
    pub async fn add_position(&self, req: CreatePositionRequest) -> Result<PositionDto> {
        check_position_values(Some(&req.asset_class), Some(req.amount), &req.purchases)?;
        let position = PortfolioPosition {
            id: Some(crate::position::new_position_id()),
            name: req.name,
            ticker: req.ticker,
            asset_class: req.asset_class,
            amount: dec(req.amount),
            last_spot: Decimal::ZERO,
            price_status: crate::position::PriceStatus::Live,
            price_currency: None,
            price_as_of: None,
            price_source: None,
            fx_from_cache: false,
            excluded_estimate: None,
            currency: None,
            runtime: Default::default(),
            fx_rate: None,
            purchases: req
                .purchases
                .into_iter()
                .map(|p| Purchase {
                    date: p.date,
                    quantity: dec(p.quantity),
                    price: p.price.map(dec),
                    fees: p.fees.map(dec),
                    estimated_price: None,
                })
                .collect(),
            previous_close: None,
        };

        let dto;
        {
            let mut json = self.positions_json.write().await;
            let (mut raw, positions) = parse_for_update(&json)?;
            raw.push(serde_json::to_value(&position)?);
            *json = serde_json::to_string_pretty(&raw)?;
            dto = position_to_dto(positions.len(), &position);
        }
        self.invalidate_portfolio_cache().await;
        Ok(dto)
    }

    /// Changes the position at `index` in the portfolio file and returns the
    /// result.
    ///
    /// Fields that are `None` in `req` keep their value. If `purchases` is set,
    /// it replaces the whole list. Fields in the portfolio file that this app
    /// does not know are kept.
    ///
    /// The change is in memory only. Call [`AppState::save`] to write it to the
    /// portfolio file.
    ///
    /// # Errors
    ///
    /// Returns an [`InvalidPositionError`] for the same unusable values as
    /// [`AppState::add_position`]. Also returns an error if the position does
    /// not exist or the current positions are not valid JSON.
    pub async fn update_position(
        &self,
        index: usize,
        req: UpdatePositionRequest,
    ) -> Result<PositionDto> {
        self.update_position_by_key(&PositionKey::Index(index), req)
            .await
    }

    /// Changes the position with the given id or index and returns the result.
    ///
    /// This works like [`AppState::update_position`].
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`AppState::update_position`].
    pub async fn update_position_by_key(
        &self,
        key: &PositionKey,
        req: UpdatePositionRequest,
    ) -> Result<PositionDto> {
        check_position_values(
            req.asset_class.as_deref(),
            req.amount,
            req.purchases.as_deref().unwrap_or_default(),
        )?;
        let dto;
        {
            let mut json = self.positions_json.write().await;
            let (mut raw, positions) = parse_for_update(&json)?;

            let Some(id) = key.index_in(&positions) else {
                bail!("position not found");
            };

            let mut position = positions[id].clone();
            if let Some(name) = req.name {
                position.name = Some(name);
            }
            if let Some(ticker) = req.ticker {
                position.ticker = Some(ticker);
            }
            if let Some(asset_class) = req.asset_class {
                position.asset_class = asset_class;
            }
            if let Some(amount) = req.amount {
                position.set_amount(amount);
            }
            if let Some(purchases) = req.purchases {
                position.purchases = purchases
                    .into_iter()
                    .map(|p| Purchase {
                        date: p.date,
                        quantity: dec(p.quantity),
                        price: p.price.map(dec),
                        fees: p.fees.map(dec),
                        estimated_price: None,
                    })
                    .collect();
            }

            let before = serde_json::to_value(&positions[id])?;
            let after = serde_json::to_value(&position)?;
            apply_changes(&mut raw[id], &before, &after);
            *json = serde_json::to_string_pretty(&raw)?;
            dto = position_to_dto(id, &position);
        }
        self.invalidate_portfolio_cache().await;
        Ok(dto)
    }

    /// Removes the position at `index` in the portfolio file.
    ///
    /// The change is in memory only. Call [`AppState::save`] to write it to the
    /// portfolio file.
    ///
    /// # Errors
    ///
    /// Returns an error if the position does not exist or the current positions
    /// are not valid JSON.
    pub async fn delete_position(&self, index: usize) -> Result<()> {
        self.delete_position_by_key(&PositionKey::Index(index))
            .await
    }

    /// Removes the position with the given id or index.
    ///
    /// This works like [`AppState::delete_position`].
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`AppState::delete_position`].
    pub async fn delete_position_by_key(&self, key: &PositionKey) -> Result<()> {
        {
            let mut json = self.positions_json.write().await;
            let (mut raw, positions) = parse_for_update(&json)?;

            let Some(id) = key.index_in(&positions) else {
                bail!("position not found");
            };

            raw.remove(id);
            *json = serde_json::to_string_pretty(&raw)?;
        }
        self.invalidate_portfolio_cache().await;
        Ok(())
    }

    /// Returns a summary for AI agents.
    ///
    /// It uses the limits of the active policy, if there is one.
    ///
    /// # Errors
    ///
    /// This function currently always returns `Ok`.
    pub async fn context(&self) -> Result<PortfolioContext> {
        let portfolio = self.portfolio().await;
        let currency = self.currency.read().await.clone();
        let network_status = format!("{:?}", *self.network_status.read().await);
        let policy = self.policy().await;
        Ok(PortfolioContext::from_portfolio_with_policy(
            &portfolio,
            &currency,
            &network_status,
            policy.as_ref(),
        ))
    }

    /// Compares the portfolio with the active policy.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no active policy.
    pub async fn review(&self) -> Result<Review> {
        let portfolio = self.portfolio().await;
        let policy = self.required_policy().await?;
        Ok(Review::from_portfolio_and_policy(
            &portfolio,
            &policy,
            &self.currency().await,
        ))
    }

    /// Calculates the trades that would bring the portfolio back to the active
    /// policy.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no active policy.
    pub async fn simulation(&self) -> Result<RebalanceSimulation> {
        let portfolio = self.portfolio().await;
        let policy = self.required_policy().await?;
        Ok(simulate_rebalance(
            &portfolio,
            &policy,
            &self.currency().await,
        ))
    }

    async fn required_policy(&self) -> Result<Policy> {
        self.policy()
            .await
            .ok_or_else(|| eyre!("no investment policy is loaded"))
    }

    /// Returns `dir`, or the open workspace if it is `None`.
    async fn dir_or_workspace(&self, dir: Option<String>) -> Result<String> {
        match dir {
            Some(dir) => Ok(dir),
            None => self
                .workspace_dir()
                .await
                .ok_or_else(|| eyre!("no workspace directory provided or loaded")),
        }
    }

    /// Checks a workspace for common problems.
    ///
    /// Without `dir`, this checks the open workspace.
    ///
    /// # Errors
    ///
    /// Returns an error if there is neither a directory nor a workspace.
    pub async fn run_doctor(&self, dir: Option<String>) -> Result<WorkspaceHealth> {
        check_workspace(&self.dir_or_workspace(dir).await?)
    }

    /// Checks the open portfolio file.
    ///
    /// This reads the file again, so changes that were not saved are not
    /// checked.
    ///
    /// # Errors
    ///
    /// Returns an error if no file is open or it is not a valid list of
    /// positions.
    pub async fn validate_portfolio(&self) -> Result<ValidationReport> {
        let file_path = self
            .file_path()
            .await
            .ok_or_else(|| eyre!("no portfolio file is loaded"))?;
        validate_portfolio_file(&file_path)
    }

    /// Writes a weekly report for today to the workspace `dir`.
    ///
    /// Without `dir`, this uses the open workspace. If `dry_run` is `true`, no
    /// file is written.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no workspace, the report already exists or
    /// it cannot be written.
    pub async fn generate_report(
        &self,
        dir: Option<String>,
        dry_run: bool,
    ) -> Result<GeneratedDocument> {
        let dir = self.dir_or_workspace(dir).await?;
        let date = today();
        let file_path = weekly_report_path(Path::new(&dir), &date);
        let file_path_str = path_to_string(&file_path)?;
        let (filename, policy_file) = self.report_inputs().await;
        let content = generate_markdown_report_with(
            &self.quotes,
            &filename,
            &policy_file,
            &date,
            &self.currency().await,
        )
        .await;

        write_dated_document(
            &file_path,
            &content,
            dry_run,
            "weekly report",
            "Remove it to regenerate.",
        )?;

        Ok(GeneratedDocument {
            file_path: file_path_str,
            content,
            dry_run,
        })
    }

    /// Writes a draft of a decision record to the workspace `dir`.
    ///
    /// Without `dir`, this uses the open workspace. Without `title`, it uses
    /// [`DEFAULT_DECISION_TITLE`]. If `dry_run` is `true`, no file is written.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no workspace, the record already exists or
    /// it cannot be written.
    pub async fn draft_decision(
        &self,
        title: Option<String>,
        dir: Option<String>,
        dry_run: bool,
    ) -> Result<GeneratedDocument> {
        let dir = self.dir_or_workspace(dir).await?;
        let title = title.as_deref().unwrap_or(DEFAULT_DECISION_TITLE);
        let file_path = decision_path(Path::new(&dir), title);
        let file_path_str = path_to_string(&file_path)?;
        let (filename, policy_file) = self.report_inputs().await;
        let content = generate_decision_draft_with(
            &self.quotes,
            &filename,
            &policy_file,
            title,
            &self.currency().await,
        )
        .await;

        write_dated_document(
            &file_path,
            &content,
            dry_run,
            "decision record",
            "Use a different title.",
        )?;

        Ok(GeneratedDocument {
            file_path: file_path_str,
            content,
            dry_run,
        })
    }

    /// Returns the paths of the portfolio file and the policy file for a report.
    /// The first one is empty if no file is open.
    async fn report_inputs(&self) -> (String, String) {
        let filename = self.file_path().await.unwrap_or_default();
        let policy_file = self
            .policy_path()
            .await
            .unwrap_or_else(|| "portfolio/policy.toml".to_string());
        (filename, policy_file)
    }
}

/// A position with its current value.
///
/// Amounts are in the base currency unless noted otherwise. A field is `None`
/// if its value is not known.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PositionDto {
    /// The index in the portfolio file. It changes when positions are added or
    /// deleted.
    pub id: usize,
    /// The stable id, which starts with `pos_`.
    #[serde(default)]
    pub position_id: Option<String>,
    /// The name, if the position has one.
    pub name: Option<String>,
    /// The ticker symbol. Cash and manual positions have none.
    pub ticker: Option<String>,
    /// The asset class, such as `Stocks` or `Cash`.
    pub asset_class: String,
    /// The number of units, the balance of a cash position or the value of a
    /// manual one.
    pub amount: f64,
    /// The latest price in the currency of the quote, or 0 if there is none.
    pub price: f64,
    /// The current value, or 0 if there is no usable price.
    pub value: f64,
    /// The unrealized profit or loss.
    pub pnl: Option<f64>,
    /// The unrealized profit or loss in percent of `invested`.
    pub pnl_percent: Option<f64>,
    /// The change since the previous close in percent.
    pub day_change_percent: Option<f64>,
    /// The average purchase price per unit in the currency of the quote.
    pub average_cost: Option<f64>,
    /// The purchase cost of the units that are still held.
    pub invested: Option<f64>,
    /// The purchases and sales, in the order of the file.
    pub purchases: Vec<PurchaseDto>,
}

/// A purchase or sale of a position.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PurchaseDto {
    /// The date as written in the file.
    pub date: Option<String>,
    /// The number of units. Negative for a sale.
    pub quantity: f64,
    /// The recorded price per unit in the currency of the quote. Never an
    /// estimate.
    pub price: Option<f64>,
    /// The recorded fees.
    pub fees: Option<f64>,
}

/// The totals of a portfolio, in the base currency.
///
/// Positions without a usable price are left out of the totals. Check
/// `complete` to find out whether there are any.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PortfolioSummaryDto {
    /// The total value, including cash.
    pub total_value: f64,
    /// The purchase cost of all positions where it is known. Cash is not
    /// included.
    pub total_invested: f64,
    /// The unrealized profit or loss of the same positions.
    pub total_pnl: f64,
    /// The unrealized profit or loss in percent of `total_invested`, or 0 if
    /// nothing was invested.
    pub pnl_percent: f64,
    /// The change of the total value since the previous close.
    pub day_change: f64,
    /// The change of the total value since the previous close in percent.
    pub day_change_percent: f64,
    /// The value of all cash positions.
    pub cash_value: f64,
    /// The value of all other positions.
    pub securities_value: f64,
    /// The share of each asset class in percent.
    pub allocation: HashMap<String, f64>,
    /// All positions, including those without a price.
    pub positions: Vec<PositionDto>,
    /// Whether a price or an exchange rate is too old.
    #[serde(default)]
    pub has_stale: bool,
    /// Whether every position with a ticker has a usable price.
    #[serde(default)]
    pub complete: bool,
    /// `complete`, `partial` or `stale`.
    ///
    /// `partial` means that a price is missing. `stale` means that all prices
    /// are known, but at least one is too old.
    #[serde(default)]
    pub data_status: String,
}

/// The share of one asset class.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AllocationItemDto {
    /// The name of the asset class.
    pub asset_class: String,
    /// The share of the total value in percent.
    pub percent: f64,
    /// The value in the base currency.
    pub value: f64,
}

/// The profit or loss of a portfolio, in the base currency.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceDto {
    /// The total value, including cash.
    pub total_value: f64,
    /// The value of all positions that are not cash.
    pub securities_value: f64,
    /// The value of all cash positions.
    pub cash_value: f64,
    /// The purchase cost of all positions where it is known. Cash is not
    /// included.
    pub invested: f64,
    /// The unrealized profit or loss of the same positions.
    pub unrealized_pnl: f64,
    /// The unrealized profit or loss in percent of `invested`, or 0 if nothing
    /// was invested.
    pub pnl_percent: f64,
    /// The change of the total value since the previous close.
    pub day_pnl: f64,
    /// The change of the total value since the previous close in percent.
    pub day_percent: f64,
    /// Up to three positions with the largest gains of the day in percent.
    pub top_gainers: Vec<TopMoverDto>,
    /// Up to three positions with the largest losses of the day in percent.
    pub top_losers: Vec<TopMoverDto>,
}

/// The change of one position since the previous close.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TopMoverDto {
    /// The name of the position.
    pub name: String,
    /// The change in percent.
    pub percent: f64,
    /// The change in the base currency.
    pub pnl: f64,
}

/// The data for a new position. See [`AppState::add_position`].
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CreatePositionRequest {
    /// The name. Without one, the name comes from the quote source.
    pub name: Option<String>,
    /// The ticker symbol. Leave it out for cash and manual positions.
    pub ticker: Option<String>,
    /// The asset class, such as `Stocks` or `Cash`. Must not be empty.
    pub asset_class: String,
    /// The number of units, the balance of a cash position or the value of a
    /// manual one.
    ///
    /// If there are purchases, the sum of their quantities is used instead.
    pub amount: f64,
    /// The purchases and sales. Can be empty.
    pub purchases: Vec<CreatePurchaseRequest>,
}

/// The data for a purchase or sale.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CreatePurchaseRequest {
    /// The date. See [`parse_purchase_date`] for the accepted formats.
    pub date: Option<String>,
    /// The number of units. Negative for a sale.
    pub quantity: f64,
    /// The price per unit in the currency of the quote. Must not be negative.
    ///
    /// Without a price, the closing price of that day is used as an estimate.
    pub price: Option<f64>,
    /// The fees for the whole purchase.
    pub fees: Option<f64>,
}

/// The changes to a position. See [`AppState::update_position`].
///
/// A field that is `None` does not change. This also means that a name or a
/// ticker cannot be removed this way.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct UpdatePositionRequest {
    /// The new name.
    pub name: Option<String>,
    /// The new ticker symbol.
    pub ticker: Option<String>,
    /// The new asset class. Must not be empty.
    pub asset_class: Option<String>,
    /// The new amount. See [`CreatePositionRequest::amount`].
    pub amount: Option<f64>,
    /// The new list of purchases. It replaces the old one.
    pub purchases: Option<Vec<CreatePurchaseRequest>>,
}

/// A generated Markdown document.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct GeneratedDocument {
    /// The path of the file.
    pub file_path: String,
    /// The text of the document.
    pub content: String,
    /// `true` if the file was not written.
    pub dry_run: bool,
}

/// The user's settings for graphical user interfaces.
///
/// This is a copy of [`AppConfig`] that never contains the API key. Use
/// [`AppConfigDto::apply_to`] to write changes back.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AppConfigDto {
    /// The version of the config format.
    pub version: u32,
    /// The base currency for totals, such as `EUR`.
    pub currency: String,
    /// The color theme.
    pub theme: crate::ThemeMode,
    /// Whether the user last opened a single file or a workspace.
    pub last_mode: crate::AppMode,
    /// The portfolio file to open if no other is given.
    pub portfolio_file: Option<String>,
    /// The workspace directory.
    pub workspace_dir: Option<String>,
    /// The URL of the language model service.
    pub llm_provider_url: Option<String>,
    /// A new API key for the language model service.
    ///
    /// This field is only for input. It is always `None` when the settings are
    /// read, so the key never appears in JSON. Use
    /// [`AppConfigDto::has_llm_api_key`] to find out whether there is one.
    ///
    /// `None` keeps the stored key, and an empty string removes it.
    #[serde(default)]
    pub llm_api_key: Option<String>,
    /// Whether an API key is stored.
    #[serde(default)]
    pub has_llm_api_key: bool,
    /// The name of the language model.
    pub llm_model: Option<String>,
}

impl AppConfigDto {
    /// Copies the settings to `cfg`.
    ///
    /// Every field is replaced except the API key. See
    /// [`AppConfigDto::llm_api_key`] for how that one is treated.
    pub fn apply_to(&self, cfg: &mut AppConfig) {
        cfg.version = self.version;
        cfg.currency = self.currency.clone();
        cfg.theme = self.theme;
        cfg.last_mode = self.last_mode;
        cfg.portfolio_file = self.portfolio_file.clone();
        cfg.workspace_dir = self.workspace_dir.clone();
        cfg.llm_provider_url = self.llm_provider_url.clone();
        cfg.llm_model = self.llm_model.clone();
        if let Some(key) = &self.llm_api_key {
            cfg.set_llm_api_key(key.clone());
        }
    }
}

fn llm_api_key_configured(key: &Option<String>) -> bool {
    key.as_ref().is_some_and(|value| !value.trim().is_empty())
}

impl From<&AppConfig> for AppConfigDto {
    fn from(cfg: &AppConfig) -> Self {
        Self {
            version: cfg.version,
            currency: cfg.currency.clone(),
            theme: cfg.theme,
            last_mode: cfg.last_mode,
            portfolio_file: cfg.portfolio_file.clone(),
            workspace_dir: cfg.workspace_dir.clone(),
            llm_provider_url: cfg.llm_provider_url.clone(),
            llm_api_key: None,
            has_llm_api_key: llm_api_key_configured(&cfg.llm_api_key),
            llm_model: cfg.llm_model.clone(),
        }
    }
}

/// A [`Policy`] with JSON fields in camelCase.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PolicyDto {
    /// The version of the policy format.
    pub version: String,
    /// The name of the policy.
    pub name: String,
    /// The currency of all amounts in the policy.
    pub base_currency: String,
    /// How long the money is meant to stay invested, in years.
    pub time_horizon_years: u32,
    /// How much risk is acceptable.
    pub risk_profile: RiskProfile,
    /// Limits that apply in addition to the targets.
    pub constraints: PolicyConstraintsDto,
    /// The target share of each asset class.
    pub allocations: Vec<AllocationTargetDto>,
}

/// The limits of a policy. See [`Constraints`]. JSON leaves out limits that are
/// not set.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct PolicyConstraintsDto {
    /// The cash reserve in months of expenses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_cash_months: Option<u32>,
    /// The smallest cash reserve in the base currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_cash_amount: Option<f64>,
    /// The largest share of a single position in percent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub single_position_limit_percent: Option<f64>,
    /// The largest share of a single asset class in percent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_class_limit_percent: Option<f64>,
}

/// The target share of one asset class. See [`AllocationTarget`].
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AllocationTargetDto {
    /// The name of the asset class.
    pub asset_class: String,
    /// The target share in percent.
    pub target_percent: f64,
    /// How far the share may be from the target, in percentage points.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tolerance_percent: Option<f64>,
}

impl From<Constraints> for PolicyConstraintsDto {
    fn from(c: Constraints) -> Self {
        Self {
            minimum_cash_months: c.minimum_cash_months,
            minimum_cash_amount: c.minimum_cash_amount,
            single_position_limit_percent: c.single_position_limit_percent,
            asset_class_limit_percent: c.asset_class_limit_percent,
        }
    }
}

impl From<AllocationTarget> for AllocationTargetDto {
    fn from(a: AllocationTarget) -> Self {
        Self {
            asset_class: a.asset_class,
            target_percent: a.target_percent,
            tolerance_percent: a.tolerance_percent,
        }
    }
}

impl From<Policy> for PolicyDto {
    fn from(policy: Policy) -> Self {
        Self {
            version: policy.version,
            name: policy.name,
            base_currency: policy.base_currency,
            time_horizon_years: policy.time_horizon_years,
            risk_profile: policy.risk_profile,
            constraints: policy.constraints.into(),
            allocations: policy.allocations.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<&Policy> for PolicyDto {
    fn from(policy: &Policy) -> Self {
        policy.clone().into()
    }
}

/// Identifies a position in a portfolio.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PositionKey {
    /// The index in the portfolio file. It changes when positions are added or
    /// deleted.
    Index(usize),
    /// The stable id, which starts with `pos_`. Prefer this one.
    Id(String),
}

impl PositionKey {
    /// Parses an id or an index.
    ///
    /// Returns `None` if `raw` is neither.
    ///
    /// # Examples
    ///
    /// ```
    /// use portfolio_rs::state::PositionKey;
    ///
    /// let key = PositionKey::parse("pos_1a2b");
    /// assert_eq!(key, Some(PositionKey::Id("pos_1a2b".to_string())));
    /// assert_eq!(PositionKey::parse("3"), Some(PositionKey::Index(3)));
    /// assert_eq!(PositionKey::parse("house"), None);
    /// ```
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.starts_with("pos_") {
            Some(Self::Id(raw.to_string()))
        } else {
            raw.parse().ok().map(Self::Index)
        }
    }

    fn index_in(&self, positions: &[PortfolioPosition]) -> Option<usize> {
        match self {
            Self::Index(i) => (*i < positions.len()).then_some(*i),
            Self::Id(id) => positions.iter().position(|p| p.id() == Some(id.as_str())),
        }
    }
}

/// Rejects values of a new or changed position that cannot be used.
///
/// A number that is too large would be saved as 0, so it is an error here.
/// Negative amounts are allowed because a cash account can be overdrawn.
fn check_position_values(
    asset_class: Option<&str>,
    amount: Option<f64>,
    purchases: &[CreatePurchaseRequest],
) -> Result<(), InvalidPositionError> {
    let invalid = |message: String| Err(InvalidPositionError(message));
    if asset_class.is_some_and(|class| class.trim().is_empty()) {
        return invalid("assetClass must not be empty".to_string());
    }
    let purchase_numbers = purchases
        .iter()
        .flat_map(|p| [Some(p.quantity), p.price, p.fees]);
    let mut numbers = purchase_numbers.chain([amount]).flatten();
    if let Some(number) = numbers.find(|number| !is_storable(*number)) {
        return invalid(format!("{number} is out of range"));
    }
    for purchase in purchases {
        let date = purchase.date.as_deref().unwrap_or_default();
        if !date.trim().is_empty() && parse_purchase_date(date).is_none() {
            return invalid(format!("purchase date '{date}' is not YYYY-MM-DD"));
        }
        if purchase.price.is_some_and(|price| price < 0.0) {
            return invalid("purchase price must not be negative".to_string());
        }
    }
    Ok(())
}

/// Parses `json` twice: as raw JSON and as positions, in the same order.
///
/// Edits are written to the raw JSON. This keeps fields that the app does not
/// know, such as notes or broker data.
fn parse_for_update(json: &str) -> Result<(Vec<Value>, Vec<PortfolioPosition>)> {
    const CONTEXT: &str = "failed to parse current positions for update";
    let raw = serde_json::from_str(json).wrap_err(CONTEXT)?;
    let positions = serde_json::from_str(json).wrap_err(CONTEXT)?;
    Ok((raw, positions))
}

/// Copies the fields that differ between `before` and `after` into `raw`.
///
/// `raw` is the position as it is in the file. `before` and `after` are the
/// serialized position, before and after the edit.
fn apply_changes(raw: &mut Value, before: &Value, after: &Value) {
    for (key, value) in after.as_object().into_iter().flatten() {
        if before.get(key) == Some(value) {
            continue;
        }
        raw[key] = match value.as_array() {
            Some(purchases) => {
                let list = |v: &Value| v[key].as_array().cloned().unwrap_or_default();
                merge_purchases(&list(raw), &list(before), purchases)
            }
            None => value.clone(),
        };
    }
}

/// Returns the purchases in `after`, with the unknown fields from `raw` added.
///
/// Purchases have no id, so each one is matched to the purchase it came from.
/// An identical purchase is the best match. Otherwise it is the one at the
/// same index, which covers a purchase that was edited. If the list got
/// shorter, the index says nothing, and only identical purchases match. Each
/// purchase in `raw` is used at most once.
fn merge_purchases(raw: &[Value], before: &[Value], after: &[Value]) -> Value {
    let keeps_index = after.len() >= raw.len();
    // First the purchases that did not change, so that no other takes theirs.
    let mut sources: Vec<Option<usize>> = (0..after.len())
        .map(|i| (keeps_index && before.get(i) == after.get(i)).then_some(i))
        .collect();
    let mut unused: Vec<usize> = (0..raw.len())
        .filter(|j| !sources.contains(&Some(*j)))
        .collect();
    for (purchase, source) in after.iter().zip(&mut sources) {
        if source.is_none() {
            let same = unused.iter().position(|j| before.get(*j) == Some(purchase));
            *source = same.map(|k| unused.remove(k));
        }
    }
    if keeps_index {
        for j in unused {
            sources[j].get_or_insert(j);
        }
    }
    let merge = |(purchase, source): (&Value, Option<usize>)| {
        let mut merged = source
            .and_then(|j| raw[j].as_object().cloned())
            .unwrap_or_default();
        merged.extend(purchase.as_object().cloned().unwrap_or_default());
        Value::Object(merged)
    };
    after.iter().zip(sources).map(merge).collect()
}

/// Adds the names that were fetched with `portfolio` to the positions in
/// `json` that have none. Positions are matched by id and ticker.
/// Text that does not parse stays unchanged.
fn add_fetched_names(json: &mut String, portfolio: &Portfolio) {
    let Ok(mut values) = serde_json::from_str::<Vec<Value>>(json) else {
        return;
    };
    let names: HashMap<(&str, &str), &str> = portfolio
        .positions
        .iter()
        .filter_map(|p| Some(((p.id()?, p.ticker()?), p.name()?)))
        .collect();
    for position in values.iter_mut().filter_map(Value::as_object_mut) {
        let field = |key: &str| position.get(key).and_then(Value::as_str);
        if field("Name").is_some() {
            continue;
        }
        let key = field("Id").zip(field("Ticker"));
        if let Some(name) = key.and_then(|key| names.get(&key)) {
            position.insert("Name".to_string(), Value::from(*name));
        }
    }
    *json = format!("{:#}", Value::Array(values));
}

/// Gives an id to every position that has none.
///
/// Text that does not parse as positions is returned as it is. The line and
/// column of a parse error then still match the user's file.
fn with_position_ids(json: String) -> String {
    // Leave text that does not parse as positions exactly as written, so a
    // parse error's line and column still point into the user's file.
    let parsed = check_positions("", &json)
        .ok()
        .and_then(|()| serde_json::from_str::<Vec<serde_json::Value>>(&json).ok());
    let Some(mut values) = parsed else {
        return json;
    };
    if !crate::position::ensure_json_position_ids(&mut values) {
        return json;
    }
    serde_json::to_string_pretty(&values).unwrap_or(json)
}

fn position_to_dto(id: usize, position: &PortfolioPosition) -> PositionDto {
    PositionDto {
        id,
        position_id: position.id().map(String::from),
        name: position.name().map(String::from),
        ticker: position.ticker().map(String::from),
        asset_class: position.asset_class().to_string(),
        amount: position.amount(),
        price: position.market_price(),
        value: position.market_value(),
        pnl: position.pnl(),
        pnl_percent: position.historic_variation_percent(),
        day_change_percent: position.daily_variation_percent(),
        average_cost: position.average_cost(),
        invested: position.total_invested(),
        purchases: position
            .purchases()
            .iter()
            .map(|p| PurchaseDto {
                date: p.date.clone(),
                quantity: to_f64(p.quantity),
                // Only a recorded price. Estimated (historic close) prices are null.
                price: p.recorded_price().map(to_f64),
                fees: p.fees.map(to_f64),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::default_balanced_growth_policy;

    #[test]
    fn test_purchase_dto_price_is_null_when_estimated() {
        let json = r#"[{"Id": "pos_t1", "Name": "Fund", "Ticker": "SPY", "AssetClass": "Stocks",
            "Amount": 3, "Purchases": [
              {"Date": "2025-01-02", "Quantity": 1, "Price": null},
              {"Date": "2025-01-03", "Quantity": 1, "Price": 0},
              {"Date": "2025-01-04", "Quantity": 1, "Price": 10}]}]"#;
        let mut positions: Vec<PortfolioPosition> = serde_json::from_str(json).unwrap();
        for p in &mut positions[0].purchases {
            p.estimated_price = Some(dec(99.0));
        }
        let dto = position_to_dto(0, &positions[0]);
        let prices: Vec<Option<f64>> = dto.purchases.iter().map(|p| p.price).collect();
        assert_eq!(prices, vec![None, None, Some(10.0)]);
        assert_eq!(dto.position_id.as_deref(), Some("pos_t1"));
        // Shape: purchase price is still present, as null.
        let v = serde_json::to_value(&dto).unwrap();
        assert!(v["purchases"][0]["price"].is_null());
        assert_eq!(v["positionId"], "pos_t1");
        assert_eq!(v["id"], 0);
    }

    #[test]
    fn test_position_key_parse() {
        assert_eq!(PositionKey::parse("3"), Some(PositionKey::Index(3)));
        assert_eq!(
            PositionKey::parse("pos_abc"),
            Some(PositionKey::Id("pos_abc".to_string()))
        );
        assert_eq!(PositionKey::parse("abc"), None);
        assert_eq!(PositionKey::parse("-1"), None);
    }

    #[test]
    fn test_with_position_ids_assigns_missing_only() {
        let out = with_position_ids(
            r#"[{"Id": "pos_keep", "AssetClass": "Cash", "Amount": 1},
                {"AssetClass": "Cash", "Amount": 2}]"#
                .to_string(),
        );
        let v: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
        assert_eq!(v[0]["Id"], "pos_keep");
        assert!(v[1]["Id"].as_str().unwrap().starts_with("pos_"));
        assert_eq!(with_position_ids("not json".to_string()), "not json");
        // Valid JSON that is not a positions list stays byte for byte.
        let missing_amount = "[\n {\"AssetClass\": \"Cash\"}\n]";
        assert_eq!(
            with_position_ids(missing_amount.to_string()),
            missing_amount
        );
    }

    #[test]
    fn test_app_config_dto_serializes_camel_case() {
        let cfg = AppConfig::default();
        let dto = AppConfigDto::from(&cfg);
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json["currency"], "EUR");
        assert_eq!(json["theme"], "dark");
        assert_eq!(json["lastMode"], "simple");
        assert!(json.get("portfolioFile").is_some());
        assert!(json.get("workspaceDir").is_some());
        assert!(json.get("llmProviderUrl").is_some());
        assert!(json.get("llmApiKey").is_some());
        assert!(json.get("llmModel").is_some());
        assert_eq!(json["hasLlmApiKey"], false);
    }

    #[test]
    fn test_app_config_dto_redacts_llm_api_key() {
        let mut cfg = AppConfig::default();
        cfg.set_llm_api_key("sk-test-FAKE-123");
        let dto = AppConfigDto::from(&cfg);
        let json = serde_json::to_string(&dto).unwrap();
        assert!(
            json.contains("\"llmApiKey\":null"),
            "expected redacted key, got {json}"
        );
        assert!(
            json.contains("\"hasLlmApiKey\":true"),
            "expected hasLlmApiKey, got {json}"
        );
        assert!(
            !json.contains("sk-test-FAKE-123"),
            "secret leaked into JSON: {json}"
        );
        assert!(dto.llm_api_key.is_none());
        assert!(dto.has_llm_api_key);

        let blank = AppConfig {
            llm_api_key: Some("   ".to_string()),
            ..Default::default()
        };
        assert!(!AppConfigDto::from(&blank).has_llm_api_key);
    }

    #[test]
    fn test_app_config_dto_old_json_without_has_llm_api_key_deserializes() {
        let dto = AppConfigDto::from(&AppConfig::default());
        let mut json = serde_json::to_value(&dto).unwrap();
        json.as_object_mut().unwrap().remove("hasLlmApiKey");
        let parsed: AppConfigDto = serde_json::from_value(json).unwrap();
        assert!(!parsed.has_llm_api_key);
        assert!(parsed.llm_api_key.is_none());
    }

    #[test]
    fn test_app_config_dto_apply_does_not_wipe_key_on_null() {
        let mut cfg = AppConfig::default();
        cfg.set_llm_api_key("sk-test-FAKE-123");
        cfg.set_currency("USD");

        let mut incoming = AppConfigDto::from(&cfg);
        incoming.currency = "EUR".to_string();
        assert!(incoming.llm_api_key.is_none());
        incoming.apply_to(&mut cfg);
        assert_eq!(cfg.llm_api_key.as_deref(), Some("sk-test-FAKE-123"));
        assert_eq!(cfg.currency, "EUR");

        // Missing llmApiKey deserializes as None and must not clear either.
        let mut json = serde_json::to_value(&incoming).unwrap();
        json.as_object_mut().unwrap().remove("llmApiKey");
        let missing: AppConfigDto = serde_json::from_value(json).unwrap();
        assert!(missing.llm_api_key.is_none());
        missing.apply_to(&mut cfg);
        assert_eq!(cfg.llm_api_key.as_deref(), Some("sk-test-FAKE-123"));

        incoming.llm_api_key = Some("sk-replaced".to_string());
        incoming.apply_to(&mut cfg);
        assert_eq!(cfg.llm_api_key.as_deref(), Some("sk-replaced"));

        // Explicit clear: empty / whitespace, same as AppConfig::set_llm_api_key.
        incoming.llm_api_key = Some("   ".to_string());
        incoming.apply_to(&mut cfg);
        assert!(cfg.llm_api_key.is_none());
    }

    #[test]
    fn test_policy_dto_serializes_camel_case() {
        let dto = PolicyDto::from(default_balanced_growth_policy());
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json["riskProfile"], "moderate");
        assert!(json.get("baseCurrency").is_some());
        assert!(json.get("timeHorizonYears").is_some());
        assert!(json["constraints"].get("minimumCashMonths").is_some());
        let alloc = &json["allocations"][0];
        assert!(alloc.get("assetClass").is_some());
        assert!(alloc.get("targetPercent").is_some());
    }

    #[tokio::test]
    async fn test_save_refuses_gpg_files() {
        let state = AppState::new("EUR".to_string());
        *state.file_path.write().await = Some("positions.json.gpg".to_string());
        let err = state.save().await.unwrap_err();
        assert!(err.to_string().contains("encrypted"));
        assert!(!state.can_save().await);
    }

    #[tokio::test]
    async fn test_save_writes_atomically_with_one_backup() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("positions.json");
        std::fs::write(&path, b"old").unwrap();

        let state = AppState::new("EUR".to_string());
        *state.file_path.write().await = Some(path.to_str().unwrap().to_string());
        *state.positions_json.write().await = "new".to_string();
        state.save().await.unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(
            std::fs::read(tmp.path().join("positions.json.bak")).unwrap(),
            b"old"
        );
    }

    #[tokio::test]
    async fn test_estimated_purchase_prices_are_not_saved() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("positions.json");
        let raw = r#"[{"Name": "Fake", "Ticker": "FAKE", "AssetClass": "Stocks", "Amount": 3,
            "Purchases": [{"Date": "2025/01/02", "Quantity": 2},
                          {"Date": "2025/02/03", "Quantity": 1, "Price": 50}]}]"#;
        std::fs::write(&path, raw).unwrap();
        let fixture = crate::FixtureProvider::from_json(
            r#"{"latest": {"FAKE": {"price": 60.0, "currency": "EUR"}},
                "close_on": {"FAKE": 40.0}}"#,
        )
        .unwrap();
        let state =
            AppState::with_quotes("EUR".to_string(), AnyProvider::Fixture(Box::new(fixture)));

        // load_file refreshes prices, like the API does at startup.
        state.load_file(path.to_str().unwrap()).await.unwrap();
        let portfolio = state.portfolio().await;
        let pos = &portfolio.positions[0];
        assert_eq!(pos.purchases[0].estimated_price, Some(dec(40.0)));
        assert_eq!(pos.total_invested(), Some(130.0));

        state.save().await.unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let purchases = &saved[0]["Purchases"];
        assert!(purchases[0]["Price"].is_null(), "guessed price was saved");
        assert_eq!(purchases[1]["Price"].as_f64(), Some(50.0));
    }

    #[tokio::test]
    async fn test_save_assigns_stable_position_ids() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("positions.json");
        let legacy = r#"[{"Name": "Cash", "AssetClass": "Cash", "Amount": 100}]"#;
        std::fs::write(&path, legacy).unwrap();

        let state = AppState::new("EUR".to_string());
        *state.file_path.write().await = Some(path.to_str().unwrap().to_string());
        *state.positions_json.write().await = legacy.to_string();
        state.save().await.unwrap();

        let read_ids = || {
            let saved: Vec<PortfolioPosition> =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            saved
                .iter()
                .map(|p| p.id().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        let first = read_ids();
        assert!(first[0].starts_with("pos_"));

        state.save().await.unwrap();
        assert_eq!(read_ids(), first, "ids must not change on later writes");
    }

    #[tokio::test]
    async fn test_add_update_delete_position_roundtrip() {
        let state = AppState::new("EUR".to_string());
        let dto = state
            .add_position(CreatePositionRequest {
                name: Some("Cash".to_string()),
                ticker: None,
                asset_class: "Cash".to_string(),
                amount: 1000.0,
                purchases: vec![],
            })
            .await
            .unwrap();
        assert_eq!(dto.id, 0);
        assert_eq!(dto.amount, 1000.0);

        let dto = state
            .update_position(
                0,
                UpdatePositionRequest {
                    amount: Some(2000.0),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(dto.amount, 2000.0);

        state.delete_position(0).await.unwrap();
        assert!(state.delete_position(0).await.is_err());
    }

    #[tokio::test]
    async fn test_performance_cash_is_neither_gain_nor_loss() {
        use crate::position::PriceStatus;

        let mut stock =
            PortfolioPosition::for_test(Some("FAKE"), "Stocks", 10.0, 80.0, PriceStatus::Live);
        stock.purchases.push(Purchase {
            date: None,
            quantity: dec(10.0),
            price: Some(dec(100.0)),
            fees: None,
            estimated_price: None,
        });
        // Balance would count as profit under total-value-minus-invested. The
        // purchase would count as a loss if cash cost basis were included.
        let mut cash = PortfolioPosition::for_test(None, "Cash", 5_000.0, 0.0, PriceStatus::Live);
        cash.purchases.push(Purchase {
            date: None,
            quantity: dec(1.0),
            price: Some(dec(8_000.0)),
            fees: None,
            estimated_price: None,
        });

        let mut portfolio = Portfolio::new();
        portfolio.add_position(stock);
        portfolio.add_position(cash);

        let state = AppState::new("EUR".to_string());
        *state.portfolio_cache.write().await = Some(CachedPortfolio {
            portfolio,
            fetched_at: Instant::now(),
        });

        let perf = state.performance().await;
        assert_eq!(perf.total_value, 5_800.0);
        assert_eq!(perf.cash_value, 5_000.0);
        assert_eq!(perf.securities_value, 800.0);
        assert_eq!(perf.invested, 1_000.0);
        assert_eq!(perf.unrealized_pnl, -200.0);
        assert!((perf.pnl_percent - (-20.0)).abs() < 1e-9);
    }

    #[tokio::test]
    async fn test_summary_totals_use_cost_basis_scope() {
        use crate::position::PriceStatus;
        let mut priced =
            PortfolioPosition::for_test(Some("FAKE"), "Stocks", 10.0, 80.0, PriceStatus::Live);
        priced.purchases.push(Purchase {
            quantity: dec(10.0),
            price: Some(dec(100.0)),
            ..Default::default()
        });
        let mut no_basis =
            PortfolioPosition::for_test(Some("FAKENB"), "Stocks", 1.0, 50.0, PriceStatus::Live);
        no_basis.purchases.push(Purchase {
            quantity: dec(1.0),
            ..Default::default()
        });
        let mut gone = PortfolioPosition::for_test(
            Some("FAKEGONE"),
            "Stocks",
            1.0,
            0.0,
            PriceStatus::Unavailable,
        );
        gone.purchases.push(Purchase {
            quantity: dec(1.0),
            price: Some(dec(500.0)),
            ..Default::default()
        });
        let mut cash = PortfolioPosition::for_test(None, "Cash", 1_000.0, 0.0, PriceStatus::Live);
        cash.purchases.push(Purchase {
            quantity: dec(1.0),
            price: Some(dec(1_000.0)),
            ..Default::default()
        });
        let mut portfolio = Portfolio::new();
        for p in [priced, no_basis, gone, cash] {
            portfolio.add_position(p);
        }
        let flagged: Vec<_> = portfolio
            .positions_without_cost_basis()
            .iter()
            .map(|p| p.ticker().unwrap().to_string())
            .collect();
        assert_eq!(flagged, vec!["FAKENB"]);

        let state = AppState::new("EUR".to_string());
        *state.portfolio_cache.write().await = Some(CachedPortfolio {
            portfolio,
            fetched_at: Instant::now(),
        });
        let summary = state.portfolio_summary().await;
        assert_eq!(summary.total_invested, 1_000.0);
        assert_eq!(summary.total_pnl, -200.0);
        assert!((summary.pnl_percent - (-20.0)).abs() < 1e-9);
        let perf = state.performance().await;
        assert_eq!(perf.invested, summary.total_invested);
        assert_eq!(perf.unrealized_pnl, summary.total_pnl);
    }

    fn offline_state() -> AppState {
        AppState::with_quotes("EUR".to_string(), AnyProvider::Offline)
    }

    /// A config writer into `path` (never the user's real config).
    fn saver(path: PathBuf) -> impl FnOnce(&AppConfig) -> Result<()> {
        move |cfg| cfg.save_to(&path)
    }

    const TWO_MANUAL: &str = r#"[{"Id": "pos_cash", "Name": "Cash", "AssetClass": "Cash", "Amount": 300},
        {"Id": "pos_house", "Name": "House", "AssetClass": "RealEstate", "Amount": 700}]"#;

    fn workspace(policy: Option<&str>) -> tempfile::TempDir {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("positions.json"), TWO_MANUAL).unwrap();
        if let Some(policy) = policy {
            std::fs::create_dir_all(tmp.path().join("portfolio")).unwrap();
            std::fs::write(tmp.path().join("portfolio/policy.toml"), policy).unwrap();
        }
        tmp
    }

    fn policy_toml() -> String {
        default_balanced_growth_policy().to_toml().unwrap()
    }

    #[tokio::test]
    async fn test_load_workspace_reads_positions_and_policy_and_saves_config() {
        let ws = workspace(Some(&policy_toml()));
        let dir = ws.path().to_str().unwrap();
        let cfg_path = ws.path().join("cfg/config.yml");
        let state = offline_state();
        let mut cfg = AppConfig::default();
        state
            .load_workspace_with(dir, &mut cfg, saver(cfg_path.clone()))
            .await
            .unwrap();

        assert_eq!(state.workspace_dir().await.as_deref(), Some(dir));
        let positions_path = ws.path().join("positions.json");
        assert_eq!(state.file_path().await.as_deref(), positions_path.to_str());
        let expected_policy = ws.path().join("portfolio/policy.toml");
        assert_eq!(
            state.policy_path().await.as_deref(),
            expected_policy.to_str()
        );
        assert_eq!(
            state.policy().await.unwrap().name,
            default_balanced_growth_policy().name
        );
        assert_eq!(state.positions().await.len(), 2);
        assert_eq!(cfg.workspace_dir.as_deref(), Some(dir));
        assert_eq!(cfg.portfolio_file, None);
        let saved = AppConfig::load_from(&cfg_path).unwrap();
        assert_eq!(saved.workspace_dir.as_deref(), Some(dir));
    }

    #[tokio::test]
    async fn test_load_workspace_without_policy_keeps_none() {
        let ws = workspace(None);
        let state = offline_state();
        let mut cfg = AppConfig::default();
        let cfg_path = ws.path().join("config.yml");
        state
            .load_workspace_with(ws.path().to_str().unwrap(), &mut cfg, saver(cfg_path))
            .await
            .unwrap();
        assert!(state.policy().await.is_none());
        assert!(state.workspace_dir().await.is_some());
    }

    #[tokio::test]
    async fn test_load_workspace_errors_leave_config_unsaved() {
        let state = offline_state();
        let mut cfg = AppConfig::default();

        let empty = tempfile::TempDir::new().unwrap();
        let cfg_path = empty.path().join("config.yml");
        let err = state
            .load_workspace_with(
                empty.path().to_str().unwrap(),
                &mut cfg,
                saver(cfg_path.clone()),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("workspace does not contain positions.json"),
            "{err}"
        );
        assert!(!cfg_path.exists());
        assert_eq!(cfg.workspace_dir, None);

        let ws = workspace(Some("not = [valid"));
        let err = state
            .load_workspace_with(
                ws.path().to_str().unwrap(),
                &mut cfg,
                saver(cfg_path.clone()),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with("failed to load policy"),
            "{err}"
        );
        assert!(!cfg_path.exists());
        assert_eq!(cfg.workspace_dir, None);
    }

    #[tokio::test]
    async fn test_load_workspace_reports_config_write_failure() {
        let ws = workspace(None);
        // The config's parent directory is a regular file.
        let blocker = ws.path().join("blocker");
        std::fs::write(&blocker, "").unwrap();
        let mut cfg = AppConfig::default();
        let err = offline_state()
            .load_workspace_with(
                ws.path().to_str().unwrap(),
                &mut cfg,
                saver(blocker.join("config.yml")),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("config dir"), "{err}");
    }

    #[tokio::test]
    async fn test_load_simple_file_remembers_file_and_clears_workspace() {
        let ws = workspace(None);
        let path = ws.path().join("positions.json");
        let path = path.to_str().unwrap();
        let cfg_path = ws.path().join("config.yml");
        let state = offline_state();
        *state.workspace_dir.write().await = Some("old".to_string());
        let mut cfg = AppConfig::default();
        cfg.set_workspace("old");

        state
            .load_simple_file_with(path, &mut cfg, saver(cfg_path.clone()))
            .await
            .unwrap();
        assert_eq!(state.file_path().await.as_deref(), Some(path));
        assert_eq!(state.workspace_dir().await, None);
        assert_eq!(cfg.portfolio_file.as_deref(), Some(path));
        assert_eq!(cfg.workspace_dir, None);
        assert_eq!(
            AppConfig::load_from(&cfg_path)
                .unwrap()
                .portfolio_file
                .as_deref(),
            Some(path)
        );

        let missing = ws.path().join("missing.json");
        let other_cfg = ws.path().join("other.yml");
        let err = state
            .load_simple_file_with(
                missing.to_str().unwrap(),
                &mut cfg,
                saver(other_cfg.clone()),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with("failed to load portfolio file"),
            "{err}"
        );
        assert!(!other_cfg.exists());
    }

    #[tokio::test]
    async fn test_load_policy_from_path_or_workspace() {
        let state = offline_state();
        let err = state.load_policy(None).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "no workspace loaded and no policy path provided"
        );
        assert_eq!(state.policy_path().await, None);

        let ws = workspace(Some(&policy_toml()));
        let explicit = ws.path().join("portfolio/policy.toml");
        state
            .load_policy(Some(explicit.to_str().unwrap().to_string()))
            .await
            .unwrap();
        assert!(state.policy().await.is_some());

        *state.policy.write().await = None;
        *state.workspace_dir.write().await = Some(ws.path().to_str().unwrap().to_string());
        state.load_policy(None).await.unwrap();
        assert!(state.policy().await.is_some());

        let missing = ws.path().join("nope.toml");
        let err = state
            .load_policy(Some(missing.to_str().unwrap().to_string()))
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with("failed to load policy: "),
            "{err}"
        );
    }

    #[tokio::test]
    async fn test_set_policy_from_toml() {
        let state = offline_state();
        state.set_policy_from_toml(&policy_toml()).await.unwrap();
        let name = state.policy().await.unwrap().name;
        assert_eq!(name, default_balanced_growth_policy().name);

        let err = state.set_policy_from_toml("not toml [").await.unwrap_err();
        assert_eq!(err.to_string(), "failed to parse policy TOML");
        assert_eq!(state.policy().await.unwrap().name, name, "policy unchanged");
    }

    fn cached(portfolio: Portfolio, age: Duration) -> Option<CachedPortfolio> {
        Some(CachedPortfolio {
            portfolio,
            fetched_at: Instant::now().checked_sub(age).unwrap(),
        })
    }

    fn one_cash_position() -> Portfolio {
        let mut portfolio = Portfolio::new();
        portfolio.add_position(PortfolioPosition::for_test(
            None,
            "Cash",
            42.0,
            0.0,
            crate::position::PriceStatus::Live,
        ));
        portfolio
    }

    #[tokio::test]
    async fn test_expired_portfolio_cache_is_refetched() {
        let state = offline_state().with_stale_after(7);
        assert_eq!(state.stale_after_days(), 7);
        *state.portfolio_cache.write().await = cached(one_cash_position(), Duration::from_secs(1));
        assert_eq!(state.portfolio().await.positions.len(), 1, "fresh cache");

        *state.portfolio_cache.write().await = cached(
            one_cash_position(),
            PORTFOLIO_CACHE_TTL + Duration::from_secs(1),
        );
        assert!(
            state.portfolio().await.positions.is_empty(),
            "expired cache is replaced by the loaded (empty) positions"
        );
    }

    #[tokio::test]
    async fn test_set_currency_invalidates_cache() {
        let state = offline_state();
        *state.portfolio_cache.write().await = cached(one_cash_position(), Duration::from_secs(0));
        state.set_currency("USD".to_string()).await;
        assert_eq!(state.currency().await, "USD");
        assert!(state.portfolio_cache.read().await.is_none());
        assert!(state.portfolio().await.positions.is_empty());
    }

    #[tokio::test]
    async fn test_loading_drops_the_previous_portfolio() {
        let dir = tempfile::tempdir().unwrap();
        let broken = dir.path().join("broken.json");
        std::fs::write(&broken, "not json").unwrap();
        let state = offline_state();
        let cash = r#"[{"Name": "Cash", "AssetClass": "Cash", "Amount": 1}]"#;
        state.set_positions_json(cash.to_string()).await;
        assert_eq!(state.positions().await.len(), 1);
        state.load_file(broken.to_str().unwrap()).await.unwrap();
        assert!(state.positions().await.is_empty());

        state.set_positions_json(cash.to_string()).await;
        assert_eq!(state.positions().await.len(), 1);
        state.set_positions_json("not json".to_string()).await;
        assert!(state.positions().await.is_empty());
    }

    #[tokio::test]
    async fn test_save_while_loading_keeps_the_files_apart() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| {
            let path = dir.path().join(name).to_string_lossy().into_owned();
            let json = format!(r#"[{{"Name": "{name}", "AssetClass": "Cash", "Amount": 1}}]"#);
            std::fs::write(&path, json).unwrap();
            path
        };
        let (old, new) = (file("old"), file("new"));
        let state = offline_state();
        state.load_file(&old).await.unwrap();

        // Pause the load halfway, and save at that moment.
        let paused = state.workspace_dir.read().await;
        let save = async {
            state.save().await.unwrap();
            drop(paused);
        };
        let (loaded, ()) = tokio::join!(state.load_file(&new), save);
        loaded.unwrap();
        for (path, name) in [(old, "old"), (new, "new")] {
            let saved = std::fs::read_to_string(path).unwrap();
            assert!(saved.contains(&format!(r#""{name}""#)), "{name}: {saved}");
        }
    }

    #[tokio::test]
    async fn test_unusable_position_values_are_rejected() {
        let state = offline_state();
        for (request, error) in [
            (r#"{"assetClass": " "}"#, "assetClass must not be empty"),
            (
                r#"{"amount": 1e20}"#,
                "100000000000000000000 is out of range",
            ),
            (
                r#"{"purchases": [{"quantity": 1, "date": "soon"}]}"#,
                "purchase date 'soon' is not YYYY-MM-DD",
            ),
            (
                r#"{"purchases": [{"quantity": 1, "price": -1}]}"#,
                "purchase price must not be negative",
            ),
        ] {
            let request = serde_json::from_str(request).unwrap();
            let err = state.update_position(0, request).await.unwrap_err();
            assert_eq!(err.to_string(), format!("invalid position: {error}"));
        }
    }

    /// `Broker` stands for any field the app does not know. The other fields
    /// are what the app compares.
    #[test]
    fn test_purchases_keep_their_own_unknown_fields() {
        let list = |items: &str| -> Vec<Value> {
            let purchase = |c: char| serde_json::json!({ "Quantity": c });
            items.chars().map(purchase).collect()
        };
        // Each letter is a purchase, a repeated letter an identical one. The
        // digits are the indexes of the brokers in the result.
        for (before, after, expected) in [
            ("ab", "xb", "01"),
            ("ab", "xbc", "01-"),
            ("ab", "bc", "1-"),
            ("ab", "abb", "01-"),
            ("abb", "bb", "12"),
            ("bb", "xb", "01"),
            ("ab", "bb", "01"),
            ("ab", "ba", "10"),
            ("abc", "x", "-"),
        ] {
            let before = list(before);
            let mut raw = before.clone();
            for (i, purchase) in raw.iter_mut().enumerate() {
                purchase["Broker"] = Value::from(i.to_string());
            }
            let merged = merge_purchases(&raw, &before, &list(after));
            let brokers = merged.as_array().unwrap().iter();
            let brokers: String = brokers
                .map(|p| p["Broker"].as_str().unwrap_or("-"))
                .collect();
            assert_eq!(brokers, expected, "{after}");
        }
        // Serde also reads a purchase written as an array.
        let array = [serde_json::json!(["2025-01-01", 1])];
        let merged = merge_purchases(&array, &list("a"), &list("b"));
        assert_eq!(merged, Value::Array(list("b")));
    }

    #[tokio::test]
    async fn test_unknown_fields_survive_edits_and_saves() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("positions.json");
        std::fs::write(
            &path,
            r#"[{"Name": "Fund", "Ticker": "FAKE", "AssetClass": "Stocks", "Amount": 3, "Notes": "keep",
                 "Purchases": [{"Date": "2025-01-02", "Quantity": 1, "Broker": "A"},
                               {"Date": "2025-01-03", "Quantity": 2, "Price": 5, "Broker": "B"}]},
                {"Name": "Cash", "AssetClass": "Cash", "Amount": 1, "Iban": "keep too"}]"#,
        )
        .unwrap();
        let state = offline_state();
        state.load_file(path.to_str().unwrap()).await.unwrap();
        let read = || -> Vec<Value> {
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
        };

        let update = r#"{"purchases": [{"date": "2025-01-02", "quantity": 1},
                                       {"date": "2025-01-03", "quantity": 2, "price": 6}]}"#;
        let update = serde_json::from_str(update).unwrap();
        state.update_position(0, update).await.unwrap();
        state.save().await.unwrap();
        let saved = read();
        assert_eq!(saved[0]["Notes"], "keep");
        assert_eq!(saved[1]["Iban"], "keep too");
        assert_eq!(saved[0]["Purchases"][0]["Broker"], "A");
        assert_eq!(saved[0]["Purchases"][1]["Broker"], "B");
        assert_eq!(saved[0]["Purchases"][1]["Price"], 6.0);

        state.add_position(cash_request(5.0)).await.unwrap();
        state.delete_position(1).await.unwrap();
        state.save().await.unwrap();
        let saved = read();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0]["Notes"], "keep");
    }

    fn cash_request(amount: f64) -> CreatePositionRequest {
        CreatePositionRequest {
            name: Some("Cash".to_string()),
            ticker: None,
            asset_class: "Cash".to_string(),
            amount,
            purchases: vec![],
        }
    }

    /// An edit made while quotes were loading used to be undone by the
    /// refresh, and erased from the file by the next save.
    #[tokio::test]
    async fn test_refresh_results_never_undo_a_concurrent_edit() {
        let state = offline_state();
        state.set_positions_json(TWO_MANUAL.to_string()).await;
        let before = state.positions_json.read().await.clone();
        let valued_before = state.portfolio().await;

        // The edit lands after the refresh read the positions...
        state.delete_position(0).await.unwrap();
        // ...and before its result comes back.
        state
            .cache_portfolio_if_current(&valued_before, &before, "EUR")
            .await;
        assert!(state.portfolio_cache.read().await.is_none());
        assert_eq!(state.positions().await.len(), 1);

        // Same for a base currency changed in the meantime.
        let now = state.positions_json.read().await.clone();
        state.set_currency("USD".to_string()).await;
        state
            .cache_portfolio_if_current(&valued_before, &now, "EUR")
            .await;
        assert!(state.portfolio_cache.read().await.is_none());
        state
            .cache_portfolio_if_current(&valued_before, &now, "USD")
            .await;
        assert!(state.portfolio_cache.read().await.is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_positions_added_during_refreshes_are_kept() {
        let state = Arc::new(offline_state());
        let refresher = Arc::clone(&state);
        let refreshes = tokio::spawn(async move {
            for _ in 0..50 {
                refresher.refresh_prices().await;
            }
        });
        for i in 0..50 {
            state
                .add_position(CreatePositionRequest {
                    name: Some(format!("P{i}")),
                    ticker: None,
                    asset_class: "Cash".to_string(),
                    amount: 1.0,
                    purchases: vec![],
                })
                .await
                .unwrap();
        }
        refreshes.await.unwrap();
        assert_eq!(state.positions().await.len(), 50);
    }

    #[tokio::test]
    async fn test_refresh_fills_in_missing_names_only() {
        let fixture = crate::FixtureProvider::from_json(
            r#"{"latest": {"AAA": {"price": 1.0}, "BBB": {"price": 1.0}},
                "names": {"AAA": "Fund A", "BBB": "Fund B"}}"#,
        )
        .unwrap();
        let state =
            AppState::with_quotes("EUR".to_string(), AnyProvider::Fixture(Box::new(fixture)));
        state
            .set_positions_json(
                r#"[{"Id": "pos_a", "Ticker": "AAA", "AssetClass": "Stocks", "Amount": 1},
                    {"Id": "pos_b", "Name": "Mine", "Ticker": "BBB", "AssetClass": "Stocks", "Amount": 1},
                    {"Id": "pos_c", "Name": null, "Ticker": "CCC", "AssetClass": "Stocks", "Amount": 1}]"#
                    .to_string(),
            )
            .await;
        let saved: Vec<Value> = serde_json::from_str(&state.positions_json.read().await).unwrap();
        let names: Vec<Option<&str>> = saved.iter().map(|p| p["Name"].as_str()).collect();
        assert_eq!(names, vec![Some("Fund A"), Some("Mine"), None]);

        let mut broken = "not json".to_string();
        add_fetched_names(&mut broken, &Portfolio::new());
        assert_eq!(broken, "not json");
    }

    #[tokio::test]
    async fn test_get_position_and_allocation() {
        let state = offline_state();
        state.set_positions_json(TWO_MANUAL.to_string()).await;

        let house = state.position(1).await.unwrap();
        assert_eq!(house.name.as_deref(), Some("House"));
        assert_eq!(house.position_id.as_deref(), Some("pos_house"));
        let by_id = state
            .position_by_key(&PositionKey::Id("pos_cash".to_string()))
            .await
            .unwrap();
        assert_eq!(by_id.id, 0);
        let err = state.position(2).await.unwrap_err();
        assert_eq!(err.to_string(), "position not found");

        let allocation = state.allocation().await;
        let rows: Vec<(String, f64, f64)> = allocation
            .into_iter()
            .map(|a| (a.asset_class, a.percent, a.value))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("RealEstate".to_string(), 70.0, 700.0),
                ("Cash".to_string(), 30.0, 300.0)
            ]
        );
    }

    #[tokio::test]
    async fn test_add_and_update_position_with_purchases() {
        let state = offline_state();
        let purchase = |quantity: f64| CreatePurchaseRequest {
            date: Some("2025-01-02".to_string()),
            quantity,
            price: Some(10.0),
            fees: Some(1.0),
        };
        let added = state
            .add_position(CreatePositionRequest {
                name: None,
                ticker: Some("FAKE".to_string()),
                asset_class: "Stocks".to_string(),
                amount: 2.0,
                purchases: vec![purchase(2.0)],
            })
            .await
            .unwrap();
        assert_eq!(added.purchases.len(), 1);
        assert_eq!(added.purchases[0].price, Some(10.0));
        assert_eq!(added.purchases[0].fees, Some(1.0));
        let id = added.position_id.clone().unwrap();

        let updated = state
            .update_position_by_key(
                &PositionKey::Id(id.clone()),
                UpdatePositionRequest {
                    name: Some("Fake Fund".to_string()),
                    ticker: Some("FAKE2".to_string()),
                    asset_class: Some("Bonds".to_string()),
                    amount: Some(3.0),
                    purchases: Some(vec![purchase(1.0), purchase(2.0)]),
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.name.as_deref(), Some("Fake Fund"));
        assert_eq!(updated.ticker.as_deref(), Some("FAKE2"));
        assert_eq!(updated.asset_class, "Bonds");
        assert_eq!(updated.amount, 3.0);
        let quantities: Vec<f64> = updated.purchases.iter().map(|p| p.quantity).collect();
        assert_eq!(quantities, vec![1.0, 2.0]);
        assert_eq!(updated.position_id.as_deref(), Some(id.as_str()));

        // Fields left out of the request keep their values.
        let renamed = state
            .update_position_by_key(
                &PositionKey::Id(id.clone()),
                UpdatePositionRequest {
                    name: Some("Renamed".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(renamed.name.as_deref(), Some("Renamed"));
        assert_eq!(
            (
                renamed.ticker.as_deref(),
                renamed.asset_class.as_str(),
                renamed.amount
            ),
            (Some("FAKE2"), "Bonds", 3.0)
        );
        assert_eq!(renamed.purchases.len(), 2);

        let err = state
            .update_position_by_key(
                &PositionKey::Id("pos_missing".to_string()),
                UpdatePositionRequest::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "position not found");
    }

    #[tokio::test]
    async fn test_run_doctor_uses_given_or_loaded_workspace() {
        let state = offline_state();
        let err = state.run_doctor(None).await.unwrap_err();
        assert_eq!(err.to_string(), "no workspace directory provided or loaded");

        let ws = workspace(Some(&policy_toml()));
        let dir = ws.path().to_str().unwrap().to_string();
        let health = state.run_doctor(Some(dir.clone())).await.unwrap();
        assert_eq!(health.dir, dir);

        *state.workspace_dir.write().await = Some(dir.clone());
        let health = state.run_doctor(None).await.unwrap();
        assert_eq!(health.dir, dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_path_to_string_rejects_non_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new(std::ffi::OsStr::from_bytes(b"bad\xff.json"));
        let err = path_to_string(path).unwrap_err();
        assert!(
            err.to_string().starts_with("path is not valid UTF-8: bad"),
            "{err}"
        );
        assert_eq!(path_to_string(Path::new("ok.json")).unwrap(), "ok.json");
    }

    #[tokio::test]
    async fn test_save_errors_without_file_or_directory() {
        let state = offline_state();
        let err = state.save().await.unwrap_err();
        assert_eq!(err.to_string(), "no portfolio file is loaded");
        assert!(!state.can_save().await);

        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("missing-dir/positions.json");
        *state.file_path.write().await = Some(path.to_str().unwrap().to_string());
        assert!(state.can_save().await);
        let err = state.save().await.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("failed to write portfolio file: "),
            "{err}"
        );
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn test_performance_lists_top_movers() {
        use crate::position::PriceStatus;
        let mut up =
            PortfolioPosition::for_test(Some("FAKEUP"), "Stocks", 1.0, 110.0, PriceStatus::Live);
        up.previous_close = Some(dec(100.0));
        let mut down =
            PortfolioPosition::for_test(Some("FAKEDN"), "Stocks", 2.0, 45.0, PriceStatus::Live);
        down.previous_close = Some(dec(50.0));
        let mut portfolio = Portfolio::new();
        portfolio.add_position(up);
        portfolio.add_position(down);
        let state = offline_state();
        *state.portfolio_cache.write().await = cached(portfolio, Duration::from_secs(0));

        let perf = state.performance().await;
        let gainers: Vec<(&str, f64, f64)> = perf
            .top_gainers
            .iter()
            .map(|m| (m.name.as_str(), m.percent, m.pnl))
            .collect();
        assert_eq!(gainers, vec![("FAKEUP", 10.0, 10.0)]);
        assert_eq!(perf.top_losers.len(), 1);
        assert_eq!(perf.top_losers[0].name, "FAKEDN");
        assert_eq!(perf.top_losers[0].pnl, -10.0);
    }

    #[tokio::test]
    async fn test_report_inputs_default_without_file_or_workspace() {
        let state = offline_state();
        assert_eq!(
            state.report_inputs().await,
            (String::new(), "portfolio/policy.toml".to_string())
        );
        *state.file_path.write().await = Some("p.json".to_string());
        *state.workspace_dir.write().await = Some("ws".to_string());
        assert_eq!(
            state.report_inputs().await,
            ("p.json".to_string(), "ws/portfolio/policy.toml".to_string())
        );
    }

    #[test]
    fn test_policy_dto_from_reference_matches_owned() {
        let policy = default_balanced_growth_policy();
        let by_ref = serde_json::to_value(PolicyDto::from(&policy)).unwrap();
        let owned = serde_json::to_value(PolicyDto::from(policy)).unwrap();
        assert_eq!(by_ref, owned);
    }

    /// 10 units at 110 USD and a rate of 1.10 USD per EUR are 1000 EUR or
    /// 1100 USD. The documents must use the currency and the quotes of the
    /// state, not the ones of the config file and the environment.
    #[tokio::test]
    async fn test_documents_agree_with_the_summary_of_the_state() {
        let tmp = tempfile::TempDir::new().unwrap();
        let workspace = tmp.path().to_str().unwrap().to_string();
        std::fs::create_dir(tmp.path().join("portfolio")).unwrap();
        let policy = default_balanced_growth_policy().to_toml().unwrap();
        std::fs::write(tmp.path().join("portfolio/policy.toml"), policy).unwrap();
        let path = tmp.path().join("positions.json");
        std::fs::write(
            &path,
            r#"[{"Name": "Fake", "Ticker": "FAKE", "AssetClass": "Stocks", "Amount": 10}]"#,
        )
        .unwrap();
        for (currency, value) in [("EUR", 1000.0), ("USD", 1100.0)] {
            let fixture = crate::FixtureProvider::from_json(
                r#"{"latest": {"FAKE": {"price": 110.0, "currency": "USD"},
                               "EURUSD=X": {"price": 1.1, "currency": "USD"}}}"#,
            )
            .unwrap();
            let quotes = AnyProvider::Fixture(Box::new(fixture));
            let state = AppState::with_quotes(currency.to_string(), quotes);
            state.load_file(path.to_str().unwrap()).await.unwrap();
            *state.workspace_dir.write().await = Some(workspace.clone());

            let total = state.portfolio_summary().await.total_value;
            assert!((total - value).abs() < 1e-9, "{total}");
            let report = state.generate_report(None, true).await.unwrap().content;
            let expected = format!("- Total Value: {value:.2} {currency}\n");
            assert!(report.contains(&expected), "{report}");
            let draft = state.draft_decision(None, None, true).await.unwrap();
            let expected = format!("Portfolio value: {value:.2} {currency}\n");
            assert!(draft.content.contains(&expected), "{}", draft.content);
        }
    }
}
