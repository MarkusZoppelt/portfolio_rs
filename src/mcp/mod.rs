//! A local server for AI agents that use the Model Context Protocol (MCP).
//!
//! The server gives read-only access to one portfolio. An AI program starts it
//! with `portfolio_rs mcp` and talks to it over the standard input and output.
//! `docs/mcp.md` describes the tools and resources.
//!
//! # Where to start
//!
//! - [`serve_stdio`] runs the server.
//! - [`record_snapshot`] stores the current value of the portfolio. The
//!   `get_performance` tool compares these snapshots.
//! - [`analytics`] and [`performance`] contain the calculations.
//! - [`dto`] contains the types of all inputs and outputs.

pub mod analytics;
pub mod dto;
pub mod performance;
mod server;
pub mod snapshots;
pub mod stdio;

pub use server::PortfolioServer;

use crate::services::quote_cache::{cache_path_for, CachedProvider, DEFAULT_MAX_AGE_DAYS};
use crate::services::quotes::AnyProvider;
use crate::state::AppState;
use eyre::{bail, Result, WrapErr};
use rmcp::ServiceExt;
use std::path::{Path, PathBuf};

/// Selects the portfolio and changes how the server works.
///
/// Set either `file` or `workspace`. If both are set, `workspace` is used.
#[derive(Debug, Clone, Default)]
pub struct McpOptions {
    /// The id of the portfolio in tool calls and resource addresses. The
    /// default is `main`.
    pub portfolio_id: Option<String>,
    /// The portfolio file, which may be encrypted.
    pub file: Option<String>,
    /// The workspace directory.
    pub workspace: Option<String>,
    /// The policy file. Only used together with `file`.
    pub policy: Option<String>,
    /// Do not load any prices from the network. A fixture still works.
    pub offline: bool,
    /// The base currency.
    pub currency: String,
    /// The quote source. If set, `offline` and the environment variable
    /// [`QUOTES_ENV`](crate::services::quotes::QUOTES_ENV) have no effect.
    pub quotes: Option<AnyProvider>,
    /// Whether to use the cache of last known prices.
    pub cache: CacheMode,
    /// How many days a cached price can replace a current one. The default is
    /// 7.
    pub cache_max_age_days: Option<i64>,
    /// The number of days after which a price is stale. The default is 3.
    pub stale_after_days: Option<i64>,
    /// The share in percent below which positions without a price are ignored
    /// in policy checks. The default is 0.5.
    ///
    /// See [`analytics::PolicyOptions::possible_breach_min_share`].
    pub possible_breach_min_share: Option<f64>,
    /// How much an asset class may have gained since the purchase. See
    /// [`analytics::PolicyOptions::gain_factors`].
    pub gain_factors: Vec<(String, Option<f64>)>,
    /// The directory for snapshots. See [`snapshots::data_dir`] for the
    /// default.
    pub data_dir: Option<PathBuf>,
}

/// Whether to use the cache of last known prices.
///
/// An encrypted portfolio never has a cache, because the cache would reveal its
/// tickers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CacheMode {
    /// Use the cache unless the prices come from a fixture.
    #[default]
    Auto,
    /// Never use the cache.
    Off,
    /// Always use the cache, even with a fixture.
    On,
}

/// A loaded portfolio with everything the server needs.
pub struct ServedPortfolio {
    /// The id that clients use for the portfolio.
    pub id: String,
    /// The name of the file or the workspace directory.
    pub label: String,
    /// Either `simple` or `workspace`.
    pub mode: &'static str,
    /// The path of the portfolio file.
    pub path: String,
    /// The workspace directory, if there is one.
    pub workspace_dir: Option<PathBuf>,
    /// The positions, the policy and the prices.
    pub state: AppState,
    /// The reason why the policy could not be loaded.
    pub policy_error: Option<String>,
    /// Whether prices can come from the network.
    pub network: bool,
    /// The quote source: `yahoo`, `offline` or `fixture`.
    pub quote_source: &'static str,
    /// The path of the price cache, if it is used.
    pub cache_path: Option<PathBuf>,
    /// The settings for policy checks.
    pub policy_options: analytics::PolicyOptions,
    /// The path of the snapshot file.
    pub snapshots_path: Option<PathBuf>,
}

impl ServedPortfolio {
    /// Returns `true` if the portfolio file is encrypted.
    pub fn encrypted(&self) -> bool {
        self.path.ends_with(".gpg")
    }

    /// Returns the path of `INVESTMENT_POLICY.md` in the workspace, if that file
    /// exists.
    pub fn policy_md_path(&self) -> Option<PathBuf> {
        self.workspace_dir
            .as_ref()
            .map(|d| d.join("INVESTMENT_POLICY.md"))
            .filter(|p| p.is_file())
    }
}

/// Returns the offline source if `offline` is set, but keeps a fixture.
fn quote_provider(configured: &AnyProvider, offline: bool) -> AnyProvider {
    match configured {
        AnyProvider::Fixture(_) => configured.clone(),
        _ if offline => AnyProvider::Offline,
        other => other.clone(),
    }
}

/// Loads the portfolio that `opts` selects.
///
/// A policy that cannot be loaded is not an error. The reason is stored in
/// [`ServedPortfolio::policy_error`].
///
/// # Errors
///
/// Returns an error if the portfolio id contains other characters than letters,
/// digits, `-` and `_`, if no portfolio is selected or if its file cannot be
/// read.
pub async fn load(opts: &McpOptions) -> Result<ServedPortfolio> {
    let id = opts
        .portfolio_id
        .clone()
        .unwrap_or_else(|| "main".to_string());
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("invalid portfolio id {id:?} (use letters, digits, - and _)");
    }
    let provider = opts
        .quotes
        .clone()
        .unwrap_or_else(|| quote_provider(AnyProvider::configured(), opts.offline));
    let network = matches!(provider, AnyProvider::Yahoo);
    let quote_source = provider.source_name();
    let data_file = match (&opts.workspace, &opts.file) {
        (Some(dir), _) => Some(Path::new(dir).join("positions.json")),
        (None, Some(file)) => Some(PathBuf::from(file)),
        _ => None,
    };
    let use_cache = match opts.cache {
        CacheMode::Off => false,
        CacheMode::On => true,
        CacheMode::Auto => !matches!(provider, AnyProvider::Fixture(_)),
    };
    // Never a plaintext list of tickers next to an encrypted portfolio.
    let cache_path = data_file
        .as_deref()
        .filter(|f| use_cache && !f.to_string_lossy().ends_with(".gpg"))
        .and_then(cache_path_for);
    let provider = match &cache_path {
        Some(path) => {
            let write = !matches!(provider, AnyProvider::Offline);
            AnyProvider::Cached(std::sync::Arc::new(CachedProvider::new(
                provider,
                Some(path.clone()),
                opts.cache_max_age_days.unwrap_or(DEFAULT_MAX_AGE_DAYS),
                write,
            )))
        }
        None => provider,
    };
    let state = AppState::with_quotes(opts.currency.clone(), provider).with_stale_after(
        opts.stale_after_days
            .unwrap_or(crate::position::DEFAULT_STALE_AFTER_DAYS),
    );
    let mut policy_error = None;
    let (mode, path, workspace_dir) = if let Some(dir) = &opts.workspace {
        let positions = Path::new(dir).join("positions.json");
        if !positions.is_file() {
            bail!(
                "workspace does not contain positions.json: {}",
                positions.display()
            );
        }
        let positions = positions.to_string_lossy().into_owned();
        state.load_file(&positions).await?;
        *state.workspace_dir.write().await = Some(dir.clone());
        if Path::new(dir).join("portfolio/policy.toml").is_file() {
            if let Err(e) = state.load_policy(None).await {
                policy_error = Some(format!("{e:#}"));
            }
        }
        ("workspace", positions, Some(PathBuf::from(dir)))
    } else if let Some(file) = &opts.file {
        state
            .load_file(file)
            .await
            .wrap_err("cannot load the portfolio for the MCP server")?;
        if let Some(policy) = &opts.policy {
            if let Err(e) = state.load_policy(Some(policy.clone())).await {
                policy_error = Some(format!("{e:#}"));
            }
        }
        ("simple", file.clone(), None)
    } else {
        bail!("no portfolio selected: pass FILE or --workspace DIR (or configure one)");
    };
    if let Some(err) = &policy_error {
        eprintln!("Warning: policy not loaded: {err}");
    }
    // `path` loaded as a file, so it has a file name.
    let label = Path::new(&path)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let label = match &workspace_dir {
        Some(d) => d
            .file_name()
            .map_or(label, |n| n.to_string_lossy().into_owned()),
        None => label,
    };
    let snapshots_path = snapshots::data_dir(opts.data_dir.as_deref(), workspace_dir.as_deref())
        .map(|d| snapshots::snapshots_path(&d, &id));
    Ok(ServedPortfolio {
        snapshots_path,
        id,
        label,
        mode,
        path,
        workspace_dir,
        state,
        policy_error,
        network,
        quote_source,
        cache_path,
        policy_options: analytics::PolicyOptions {
            possible_breach_min_share: opts
                .possible_breach_min_share
                .unwrap_or(analytics::DEFAULT_POSSIBLE_BREACH_MIN_SHARE),
            gain_factors: opts.gain_factors.clone(),
        },
    })
}

/// Runs the server on the standard input and output until the client
/// disconnects.
///
/// # Errors
///
/// Returns an error if the portfolio cannot be loaded or the connection fails.
pub async fn serve_stdio(opts: McpOptions) -> Result<()> {
    let served = load(&opts).await?;
    eprintln!(
        "portfolio_rs MCP server: serving portfolio {:?} ({}) on stdio",
        served.id, served.mode
    );
    let (rx, tx, writer) = stdio::filtered(tokio::io::stdin(), tokio::io::stdout());
    let service = PortfolioServer::new(served)
        .serve((rx, tx))
        .await
        .wrap_err("MCP initialization failed")?;
    let quit = service.waiting().await;
    // Let queued responses reach stdout before the process exits.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), writer).await;
    quit.wrap_err("MCP server stopped with an error")?;
    Ok(())
}

/// Stores the current value of the portfolio that `opts` selects.
///
/// Returns the path of the snapshot file, what happened to the snapshot, and
/// whether it contains the value of every position. The server itself never
/// writes snapshots.
///
/// # Errors
///
/// Returns an error if the portfolio cannot be loaded or is not valid, or if
/// the snapshot cannot be written.
pub async fn record_snapshot(opts: &McpOptions) -> Result<(PathBuf, snapshots::Upsert, bool)> {
    let today = chrono::Local::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string();
    record_snapshot_on(load(opts).await?, &today).await
}

/// Stores the current value of a loaded portfolio under the date `today`.
async fn record_snapshot_on(
    served: ServedPortfolio,
    today: &str,
) -> Result<(PathBuf, snapshots::Upsert, bool)> {
    // A broken positions file must never replace a good snapshot.
    if let Some(e) = served.state.positions_error().await {
        return Err(e.into());
    }
    let path = served.snapshots_path.clone().ok_or_else(|| {
        eyre::eyre!("no snapshot dir: pass --data-dir or set PORTFOLIO_RS_DATA_DIR")
    })?;
    served.state.refresh_prices().await;
    let portfolio = served.state.portfolio().await;
    let base = served.state.currency().await;
    let stale = portfolio.positions.iter().any(|p| p.is_stale());
    let snap = snapshots::from_portfolio(&portfolio, &base, today, stale);
    let outcome = snapshots::upsert(&path, &snap)?;
    Ok((path, outcome, snap.complete))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::quotes::FixtureProvider;

    fn example_data() -> String {
        concat!(env!("CARGO_MANIFEST_DIR"), "/example_data.json").to_string()
    }

    fn fixture() -> AnyProvider {
        let json = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/quotes_example.json"
        ))
        .unwrap();
        AnyProvider::Fixture(Box::new(FixtureProvider::from_json(&json).unwrap()))
    }

    #[test]
    fn offline_overrides_everything_but_a_fixture() {
        let fx = fixture();
        for offline in [false, true] {
            assert_eq!(quote_provider(&fx, offline).source_name(), "fixture");
            assert_eq!(
                quote_provider(&AnyProvider::Offline, offline).source_name(),
                "offline"
            );
        }
        assert_eq!(
            quote_provider(&AnyProvider::Yahoo, false).source_name(),
            "yahoo"
        );
        assert_eq!(
            quote_provider(&AnyProvider::Yahoo, true).source_name(),
            "offline"
        );
    }

    /// A workspace whose policy.toml does not load still serves the
    /// portfolio and reports why the policy is missing.
    #[tokio::test]
    async fn workspace_with_a_broken_policy_reports_it() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("my-ws");
        std::fs::create_dir_all(ws.join("portfolio")).unwrap();
        std::fs::copy(example_data(), ws.join("positions.json")).unwrap();
        std::fs::write(ws.join("portfolio/policy.toml"), "this is = not [valid").unwrap();
        let served = load(&McpOptions {
            workspace: Some(ws.to_string_lossy().into_owned()),
            currency: "EUR".into(),
            quotes: Some(fixture()),
            data_dir: Some(tmp.path().join("data")),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(served.mode, "workspace");
        assert_eq!(served.label, "my-ws");
        assert!(served.policy_error.is_some());
        assert!(served.state.policy().await.is_none());
        assert!(!served.state.portfolio().await.positions.is_empty());
    }

    /// Without a snapshot dir nothing is written and the error says how to
    /// configure one. With one, the snapshot lands under the given date.
    #[tokio::test]
    async fn record_snapshot_needs_a_data_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let opts = McpOptions {
            file: Some(example_data()),
            currency: "EUR".into(),
            quotes: Some(fixture()),
            data_dir: Some(tmp.path().to_path_buf()),
            ..Default::default()
        };
        let mut served = load(&opts).await.unwrap();
        served.snapshots_path = None;
        let err = record_snapshot_on(served, "2026-01-02").await.unwrap_err();
        assert!(err.to_string().contains("no snapshot dir"), "{err}");
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);

        let served = load(&opts).await.unwrap();
        let (path, outcome, _) = record_snapshot_on(served, "2026-01-02").await.unwrap();
        assert_eq!(path, tmp.path().join("main/snapshots.jsonl"));
        assert_eq!(outcome, snapshots::Upsert::Written);
        let (all, _) = snapshots::read(&path);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].date, "2026-01-02");
    }

    /// A positions file that does not parse never replaces a snapshot.
    #[tokio::test]
    async fn record_snapshot_refuses_a_broken_positions_file() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("positions.json");
        std::fs::write(&file, "[{\"Name\": ").unwrap();
        let data = tmp.path().join("data");
        let served = load(&McpOptions {
            file: Some(file.to_string_lossy().into_owned()),
            currency: "EUR".into(),
            quotes: Some(fixture()),
            data_dir: Some(data.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
        let err = record_snapshot_on(served, "2026-01-02").await.unwrap_err();
        assert!(err.to_string().contains("positions.json"), "{err}");
        assert!(!data.exists());
    }
}
