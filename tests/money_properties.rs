//! Checks of many generated portfolios, and of the surfaces against each other.
//!
//! The expected numbers are calculated here from the generated input, without
//! the code under test. The generator is seeded, so every run is the same. No
//! network.

use portfolio_rs::api::{create_router, ApiState};
use portfolio_rs::context::PortfolioContext;
use portfolio_rs::mcp::{load, CacheMode, McpOptions, PortfolioServer};
use portfolio_rs::{create_live_portfolio_with, AnyProvider, FixtureProvider};
use rmcp::model::CallToolRequestParams;
use rmcp::ServiceExt;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }

    /// A number between 0.01 and `max`, with two decimal places.
    fn cents(&mut self, max: u64) -> f64 {
        (self.below(max * 100) + 1) as f64 / 100.0
    }
}

/// How much one unit of a quote currency is in euros. CHF has no rate.
const RATES: [(&str, Option<f64>); 4] = [
    ("EUR", Some(1.0)),
    ("USD", Some(0.8)),
    ("GBp", Some(0.0125)),
    ("CHF", None),
];

#[derive(Default)]
struct Expected {
    total: f64,
    cash: f64,
    invested: f64,
    pnl: f64,
    day_change: f64,
    by_class: BTreeMap<&'static str, f64>,
    complete: bool,
}

struct Case {
    positions: Value,
    quotes: AnyProvider,
    expected: Expected,
}

fn generate(rng: &mut Rng) -> Case {
    let mut positions = Vec::new();
    let mut latest = json!({
        "EURUSD=X": {"price": 1.25, "currency": "USD"},
        "EURGBP=X": {"price": 0.8, "currency": "GBP"},
    });
    let mut previous = json!({});
    let mut expected = Expected {
        complete: true,
        ..Default::default()
    };
    for i in 0..rng.below(9) {
        let name = format!("P{i}");
        let class = ["Stocks", "Bonds", "Crypto"][rng.below(3) as usize];
        let quantity = rng.cents(500);
        match rng.below(6) {
            0 => {
                positions.push(json!({"Name": name, "AssetClass": "Cash", "Amount": quantity}));
                expected.total += quantity;
                expected.cash += quantity;
                *expected.by_class.entry("Cash").or_default() += quantity;
            }
            1 => {
                positions.push(json!({"Name": name, "AssetClass": class, "Amount": quantity}));
                expected.total += quantity;
                *expected.by_class.entry(class).or_default() += quantity;
            }
            kind => {
                // Two buys, or a holding without a known cost.
                let first = rng.cents(100);
                let (cost1, cost2) = (rng.cents(900), rng.cents(900));
                let buys = rng.below(3) > 0;
                let held = if buys { first + quantity } else { quantity };
                let mut position =
                    json!({"Name": name, "Ticker": name, "AssetClass": class, "Amount": held});
                if buys {
                    position["Purchases"] = json!([
                        {"Date": "2024-02-29", "Quantity": first, "Price": cost1},
                        {"Date": "2025-01-01", "Quantity": quantity, "Price": cost2}]);
                }
                positions.push(position);
                let (currency, rate) = RATES[rng.below(4) as usize];
                let price = rng.cents(900);
                // Kind 2 has no quote.
                if kind > 2 {
                    latest[&name] = json!({"price": price, "currency": currency});
                }
                let Some(rate) = rate.filter(|_| kind > 2) else {
                    expected.complete = false;
                    continue;
                };
                let value = held * price * rate;
                expected.total += value;
                *expected.by_class.entry(class).or_default() += value;
                if buys {
                    let cost = (first * cost1 + quantity * cost2) * rate;
                    expected.invested += cost;
                    expected.pnl += value - cost;
                }
                if rng.below(2) == 0 {
                    let close = rng.cents(900);
                    previous[&name] = json!(close);
                    expected.day_change += held * (price - close) * rate;
                }
            }
        }
    }
    let quotes = json!({"latest": latest, "previous_close": previous}).to_string();
    Case {
        positions: Value::Array(positions),
        quotes: AnyProvider::Fixture(Box::new(FixtureProvider::from_json(&quotes).unwrap())),
        expected,
    }
}

#[track_caller]
fn close(actual: &Value, expected: f64, tolerance: f64, what: &str) {
    let number = actual
        .as_f64()
        .unwrap_or_else(|| panic!("{what}: {actual}"));
    assert!(
        (number - expected).abs() <= tolerance,
        "{what}: {number} instead of {expected}"
    );
}

async fn http(router: &axum::Router, uri: &str) -> Value {
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let request = axum::http::Request::builder()
        .uri(uri)
        .body(axum::body::Body::empty())
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    assert!(response.status().is_success(), "{uri}");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

/// 300 portfolios with foreign currencies, pence, missing prices, missing
/// exchange rates and empty lists.
#[tokio::test]
async fn totals_match_an_independent_calculation() {
    let mut rng = Rng(1);
    for number in 0..300 {
        let case = generate(&mut rng);
        let want = &case.expected;
        let positions = case.positions.to_string();
        let api = ApiState::with_quotes(positions.clone(), None, None, "EUR".into(), case.quotes)
            .await
            .unwrap();
        let summary = http(&create_router(api), "/api/portfolio").await;
        let what = |field: &str| format!("portfolio {number}, {field}: {positions}");
        for (field, value) in [
            ("totalValue", want.total),
            ("cashValue", want.cash),
            ("securitiesValue", want.total - want.cash),
            ("totalInvested", want.invested),
            ("totalPnl", want.pnl),
            ("dayChange", want.day_change),
        ] {
            close(&summary[field], value, 1e-6, &what(field));
        }
        assert_eq!(summary["complete"], want.complete, "{}", what("complete"));

        let allocation = summary["allocation"].as_object().unwrap();
        assert_eq!(allocation.len(), want.by_class.len(), "{allocation:?}");
        for (class, value) in &want.by_class {
            let percent = value / want.total * 100.0;
            close(&allocation[*class], percent, 1e-6, &what(class));
        }
        if want.total > 0.0 {
            let sum: f64 = allocation.values().map(|v| v.as_f64().unwrap()).sum();
            assert!((sum - 100.0).abs() < 1e-9, "{sum}");
        }
    }
}

/// The library, the context report, the HTTP API and the MCP server show the
/// same portfolio.
#[tokio::test]
async fn all_surfaces_agree() {
    let mut rng = Rng(2);
    let dir = tempfile::TempDir::new().unwrap();
    for number in 0..40 {
        let case = generate(&mut rng);
        let want = &case.expected;
        let positions = case.positions.to_string();
        let what = |field: &str| format!("portfolio {number}, {field}: {positions}");

        let quotes = Arc::new(case.quotes.clone());
        let (portfolio, _) =
            create_live_portfolio_with(quotes, positions.clone(), "EUR", false).await;
        close(
            &json!(portfolio.total_value()),
            want.total,
            1e-6,
            &what("library"),
        );

        // The context and the MCP server add up the rounded positions.
        let rounding = 0.0051 * (1 + case.positions.as_array().unwrap().len()) as f64;
        let context = PortfolioContext::from_portfolio(&portfolio, "EUR", "fixture");
        let context: Value = serde_json::from_str(&context.to_json().unwrap()).unwrap();
        let summary = &context["summary"];
        close(
            &summary["totalValue"],
            want.total,
            rounding,
            &what("context"),
        );
        close(
            &summary["cashValue"],
            want.cash,
            0.0051,
            &what("context cash"),
        );
        assert_eq!(context["complete"], want.complete);

        let file = dir.path().join(format!("{number}.json"));
        std::fs::write(&file, &positions).unwrap();
        let options = McpOptions {
            file: Some(file.to_str().unwrap().to_string()),
            currency: "EUR".into(),
            quotes: Some(case.quotes.clone()),
            cache: CacheMode::Off,
            data_dir: Some(dir.path().join("data")),
            ..Default::default()
        };
        let served = load(&options).await.unwrap();
        let (server_io, client_io) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            let running = PortfolioServer::new(served).serve(server_io).await;
            running.unwrap().waiting().await.unwrap();
        });
        let client = ().serve(client_io).await.unwrap();
        let result = client
            .call_tool(CallToolRequestParams::new("get_positions"))
            .await
            .unwrap();
        let mcp = result.structured_content.unwrap();
        close(&mcp["totalValue"], want.total, rounding, &what("mcp"));
        close(&mcp["cashValue"], want.cash, rounding, &what("mcp cash"));

        // A value is a number everywhere or missing everywhere, never 0.
        let rows = context["positions"].as_array().unwrap();
        assert_eq!(mcp["positions"].as_array().unwrap().len(), rows.len());
        for position in &portfolio.positions {
            let name = position.display_name();
            let row = rows.iter().find(|p| p["name"] == name).unwrap();
            let mcp_row = mcp["positions"].as_array().unwrap();
            let mcp_row = mcp_row.iter().find(|p| p["name"] == name).unwrap();
            for (value, pnl) in [
                (&row["value"], &row["pnl"]),
                (&mcp_row["valueBase"], &mcp_row["unrealizedPnl"]),
            ] {
                if position.has_market_price() {
                    close(value, position.balance(), 0.0051, &what(name));
                } else {
                    assert!(value.is_null() && pnl.is_null(), "{}", what(name));
                }
                match position.pnl() {
                    Some(expected) => close(pnl, expected, 0.0101, &what(name)),
                    None => assert!(pnl.is_null(), "{}", what(name)),
                }
            }
        }
        client.cancel().await.unwrap();
    }
}
