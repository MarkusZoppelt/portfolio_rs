//! The terminal UI, which is the default command. See `docs/tui.md`.
//!
//! Most of the code works without a terminal and is tested that way. [`App`]
//! holds the state, `input` handles keys, `render` draws the screen, `history`
//! calculates the chart and `runtime` runs the event loop. Only the files that
//! end in `_io.rs` use the real terminal and the network.

mod app;
mod format;
mod history;
mod input;
mod live;
mod live_io;
mod render;
mod runtime;
mod terminal_io;
#[cfg(test)]
mod test_support;

use std::collections::HashSet;
use std::fmt::{Display, Formatter};
use std::str::FromStr;

pub use app::App;
pub use terminal_io::run_tui;

/// A part of the screen that the user can hide with `--disable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Component {
    // Overview tab components
    /// The tabs at the top.
    TabBar,
    /// The total value in large text.
    TotalValue,
    /// The chart of past values.
    PortfolioGrowth,
    /// The bars for each asset class.
    AssetBreakdown,
    /// The share of each position.
    DetailedAllocation,
    /// The list of keys at the bottom.
    Help,
    // Balances tab components (table columns)
    /// The column with the name.
    Name,
    /// The column with the asset class.
    AssetClass,
    /// The column with the quantity.
    Amount,
    /// The column with the latest price.
    Price,
    /// The column with the average purchase price.
    AvgCost,
    /// The column with the purchase cost.
    Invested,
    /// The column with the unrealized profit or loss.
    Pnl,
    /// The column with the change since the purchase in percent.
    Hist,
    /// The column with the change since the previous close in percent.
    Daily,
    /// The column with the current value.
    Balance,
}

impl Component {
    /// Return all components.
    pub fn all() -> Vec<Component> {
        vec![
            Component::TabBar,
            Component::TotalValue,
            Component::PortfolioGrowth,
            Component::AssetBreakdown,
            Component::DetailedAllocation,
            Component::Help,
            Component::Name,
            Component::AssetClass,
            Component::Amount,
            Component::Price,
            Component::AvgCost,
            Component::Invested,
            Component::Pnl,
            Component::Hist,
            Component::Daily,
            Component::Balance,
        ]
    }

    /// Return the name that `--disable` accepts.
    pub fn as_str(&self) -> &'static str {
        match self {
            Component::TabBar => "tab_bar",
            Component::TotalValue => "total_value",
            Component::PortfolioGrowth => "portfolio_growth",
            Component::AssetBreakdown => "asset_breakdown",
            Component::DetailedAllocation => "detailed_allocation",
            Component::Help => "help",
            Component::Name => "name",
            Component::AssetClass => "asset_class",
            Component::Amount => "amount",
            Component::Price => "price",
            Component::AvgCost => "avg_cost",
            Component::Invested => "invested",
            Component::Pnl => "pnl",
            Component::Hist => "%hist",
            Component::Daily => "%day",
            Component::Balance => "balance",
        }
    }

    /// Return a short description for the user.
    pub fn description(&self) -> &'static str {
        match self {
            Component::TabBar => "Top navigation bar showing active tab",
            Component::TotalValue => "Total portfolio value display",
            Component::PortfolioGrowth => "Portfolio growth chart over time",
            Component::AssetBreakdown => "Asset allocation visualization",
            Component::DetailedAllocation => "Asset percentages",
            Component::Help => "Keyboard shortcuts",
            Component::Name => "Name column in the balances table",
            Component::AssetClass => "Asset Class column in the balances table",
            Component::Amount => "Amount column in the balances table",
            Component::Price => "Market price column in the balances table",
            Component::AvgCost => "Average cost column (from purchases)",
            Component::Invested => "Invested amount column (from purchases)",
            Component::Pnl => "Unrealized PnL column",
            Component::Hist => "Historic variation % column (vs invested)",
            Component::Daily => "Daily variation % column (vs previous close)",
            Component::Balance => "Balance column in the balances table",
        }
    }
}

impl FromStr for Component {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_lowercase().as_str() {
            "tab_bar" => Ok(Component::TabBar),
            "total_value" => Ok(Component::TotalValue),
            "portfolio_growth" => Ok(Component::PortfolioGrowth),
            "asset_breakdown" => Ok(Component::AssetBreakdown),
            "asset_allocation" => Ok(Component::AssetBreakdown), // Backward compatibility
            "detailed_allocation" => Ok(Component::DetailedAllocation),
            "help" => Ok(Component::Help),
            "name" => Ok(Component::Name),
            "asset_class" => Ok(Component::AssetClass),
            "amount" => Ok(Component::Amount),
            "price" => Ok(Component::Price),
            "avg_cost" => Ok(Component::AvgCost),
            "invested" => Ok(Component::Invested),
            "pnl" => Ok(Component::Pnl),
            "%hist" | "hist" => Ok(Component::Hist),
            "%day" | "day" => Ok(Component::Daily),
            "balance" => Ok(Component::Balance),
            _ => Err(format!("Unknown component: '{s}'")),
        }
    }
}

impl Display for Component {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// The components that the user has hidden.
#[derive(Debug, Clone, Default)]
pub struct DisabledComponents {
    disabled: HashSet<Component>,
}

impl DisabledComponents {
    /// Create the set from names, as entered with `--disable`.
    ///
    /// # Errors
    ///
    /// Returns one message for each name that is not known.
    ///
    /// # Examples
    ///
    /// ```
    /// use portfolio_rs::tui::{Component, DisabledComponents};
    ///
    /// let disabled = DisabledComponents::new(vec!["help".to_string()]).unwrap();
    /// assert!(disabled.is_disabled(Component::Help));
    /// assert!(!disabled.is_disabled(Component::TabBar));
    ///
    /// assert!(DisabledComponents::new(vec!["unknown".to_string()]).is_err());
    /// ```
    pub fn new(disabled_list: Vec<String>) -> Result<Self, Vec<String>> {
        let mut disabled = HashSet::new();
        let mut errors = Vec::new();

        for component_str in disabled_list {
            match Component::from_str(&component_str) {
                Ok(component) => {
                    disabled.insert(component);
                }
                Err(err) => errors.push(err),
            }
        }

        if errors.is_empty() {
            Ok(DisabledComponents { disabled })
        } else {
            Err(errors)
        }
    }

    /// Hide a component.
    pub fn disable_component(&mut self, component: Component) {
        self.disabled.insert(component);
    }

    /// Return `true` if a component is hidden.
    pub fn is_disabled(&self, component: Component) -> bool {
        self.disabled.contains(&component)
    }
}

/// A tab of the terminal UI.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Tab {
    /// The total value, the chart and the allocation.
    Overview,
    /// The table of positions.
    Balances,
}

/// What the user is currently doing. This decides what a key does.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AppMode {
    /// Looking at a tab.
    Normal,
    /// Editing an amount directly. No key opens this mode anymore.
    Edit,
    /// Looking at the purchases of a position.
    PurchaseList,
    /// Entering a new purchase.
    AddPurchase,
    /// Changing an existing purchase.
    EditPurchase,
}

/// A field of the purchase form.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EditField {
    /// The date.
    Date,
    /// The quantity.
    Quantity,
    /// The price per unit.
    Price,
}

impl Tab {
    fn title(self) -> &'static str {
        match self {
            Tab::Overview => "Overview & Allocation",
            Tab::Balances => "Balances",
        }
    }

    fn all() -> &'static [Tab] {
        &[Tab::Overview, Tab::Balances]
    }

    /// Parse `overview` or `balances`, in upper or lower case. Returns `None`
    /// for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "overview" => Some(Tab::Overview),
            "balances" => Some(Tab::Balances),
            _ => None,
        }
    }
}

/// How a value changed since the last update.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Trend {
    /// The value went up.
    Up,
    /// The value went down.
    Down,
    /// The value did not change, or there is nothing to compare it with.
    Neutral,
}

/// How many prices could be loaded.
///
/// Positions without a ticker do not matter. Prices from the cache do not
/// count.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NetworkStatus {
    /// All prices could be loaded.
    Connected,
    /// No price could be loaded.
    Disconnected,
    /// Some prices could be loaded.
    Partial,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components_round_trip_through_their_names() {
        let all = Component::all();
        assert_eq!(all.len(), 16);
        for component in all {
            assert_eq!(component.as_str().parse::<Component>(), Ok(component));
            assert_eq!(component.to_string(), component.as_str());
            assert!(!component.description().is_empty());
        }
        assert_eq!(
            Component::Hist.description(),
            "Historic variation % column (vs invested)"
        );
        assert_eq!(
            Component::Daily.description(),
            "Daily variation % column (vs previous close)"
        );
    }

    #[test]
    fn component_names_accept_aliases_and_reject_unknown() {
        assert_eq!(" Asset_Allocation ".parse(), Ok(Component::AssetBreakdown));
        assert_eq!("hist".parse(), Ok(Component::Hist));
        assert_eq!("day".parse(), Ok(Component::Daily));
        assert_eq!(
            "bogus".parse::<Component>(),
            Err("Unknown component: 'bogus'".to_string())
        );
    }

    #[test]
    fn disabled_components_collect_every_unknown_name() {
        let mut disabled = DisabledComponents::new(vec!["help".into(), "pnl".into()]).unwrap();
        assert!(disabled.is_disabled(Component::Help));
        assert!(disabled.is_disabled(Component::Pnl));
        assert!(!disabled.is_disabled(Component::Name));
        disabled.disable_component(Component::Name);
        assert!(disabled.is_disabled(Component::Name));

        let errors =
            DisabledComponents::new(vec!["x".into(), "help".into(), "y".into()]).unwrap_err();
        assert_eq!(
            errors,
            vec!["Unknown component: 'x'", "Unknown component: 'y'"]
        );
    }

    #[test]
    fn tabs_parse_case_insensitively_and_have_titles() {
        assert_eq!(Tab::parse("Overview"), Some(Tab::Overview));
        assert_eq!(Tab::parse("BALANCES"), Some(Tab::Balances));
        assert_eq!(Tab::parse("charts"), None);
        assert_eq!(Tab::Overview.title(), "Overview & Allocation");
        assert_eq!(Tab::Balances.title(), "Balances");
        assert_eq!(Tab::all(), &[Tab::Overview, Tab::Balances]);
    }
}
