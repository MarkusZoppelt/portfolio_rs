//! The state of the terminal UI, and the changes it writes to the portfolio
//! file.

use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use eyre::{bail, eyre, Result, WrapErr};
use ratatui::style::Color;
use serde::Deserialize;
use serde_json::{json, Map, Number, Value};
use tokio::sync::mpsc;

use super::{AppMode, DisabledComponents, EditField, NetworkStatus, Tab, Trend};
use crate::error::ValidationError;
use crate::money::{is_storable, to_f64};
use crate::portfolio::Portfolio;
use crate::position::{ensure_json_position_ids, parse_purchase_date, PortfolioPosition, Purchase};
use crate::services::atomic_write::write_atomic_with_backup;

/// The state of the terminal UI.
pub struct App {
    /// The visible tab.
    pub current_tab: Tab,
    /// The portfolio with its latest prices.
    pub portfolio: Option<Portfolio>,
    /// Whether the program should end.
    pub should_quit: bool,
    /// Whether the first prices are still being loaded.
    pub loading: bool,
    /// A message to show until the next key press.
    pub error_message: Option<String>,
    /// The base currency.
    pub currency: String,
    /// The last known value of each position, by name. See
    /// [`App::update_trends`].
    pub previous_values: HashMap<String, f64>,
    /// How the value of each position changed, by name.
    pub trends: HashMap<String, Trend>,
    /// The time of the last update.
    pub last_update: Instant,
    /// Changes with each update, so that the screen can show it.
    pub flash_state: bool,
    /// The text of the portfolio file.
    pub positions_str: String,
    /// What the user is currently doing.
    pub mode: AppMode,
    /// The selected row in the table of positions.
    pub selected_position: usize,
    /// The selected row in the list of purchases. Row 0 adds a new one.
    pub selected_purchase: usize,
    /// The date in the purchase form.
    pub purchase_date_input: String,
    /// The quantity in the purchase form.
    pub purchase_quantity_input: String,
    /// The price in the purchase form.
    pub purchase_price_input: String,
    /// The active field of the purchase form.
    pub edit_field: EditField,
    /// The path of the portfolio file.
    pub data_file_path: String,
    /// Receives the portfolio with new prices from a background task.
    pub portfolio_receiver: Option<mpsc::UnboundedReceiver<(Portfolio, NetworkStatus)>>,
    /// The points of the chart. Each one is the number of weeks since the start
    /// and the value.
    pub historic_data: Option<Vec<(f64, f64)>>,
    /// Receives new points for the chart from a background task.
    pub historic_receiver: Option<mpsc::UnboundedReceiver<Vec<(f64, f64)>>>,
    /// How many prices could be loaded the last time.
    pub network_status: NetworkStatus,
    /// The parts of the screen that are hidden.
    pub disabled_components: DisabledComponents,
}

impl App {
    /// Creates the state without a portfolio.
    ///
    /// Call [`App::set_portfolio`] to show one.
    pub fn new(
        currency: String,
        positions_str: String,
        data_file_path: String,
        disabled_components: DisabledComponents,
    ) -> App {
        App {
            current_tab: Tab::Overview,
            portfolio: None,
            should_quit: false,
            loading: false,
            error_message: None,
            currency,
            previous_values: HashMap::new(),
            trends: HashMap::new(),
            last_update: Instant::now(),
            flash_state: false,
            positions_str,
            mode: AppMode::Normal,
            selected_position: 0,
            selected_purchase: 0,
            purchase_date_input: String::new(),
            purchase_quantity_input: String::new(),
            purchase_price_input: String::new(),
            edit_field: EditField::Date,
            data_file_path,
            portfolio_receiver: None,
            historic_data: None,
            historic_receiver: None,
            network_status: NetworkStatus::Connected,
            disabled_components,
        }
    }

    /// Sets the channel for updates of the portfolio.
    pub fn set_portfolio_receiver(
        &mut self,
        receiver: mpsc::UnboundedReceiver<(Portfolio, NetworkStatus)>,
    ) {
        self.portfolio_receiver = Some(receiver);
    }

    /// Sets the channel for updates of the chart.
    pub fn set_historic_receiver(&mut self, receiver: mpsc::UnboundedReceiver<Vec<(f64, f64)>>) {
        self.historic_receiver = Some(receiver);
    }

    /// Shows a new version of the portfolio if one has arrived.
    ///
    /// Returns `true` if there was one. An update that arrives while the user
    /// edits purchases is dropped, because it could change the order of the
    /// rows.
    pub fn try_receive_portfolio_update(&mut self) -> bool {
        let Some(Ok((portfolio, network_status))) =
            self.portfolio_receiver.as_mut().map(|r| r.try_recv())
        else {
            return false;
        };
        // The purchase list and form refer to positions by row. An update may
        // reorder the rows, so skip it until the user is done.
        if self.mode != AppMode::Normal {
            return false;
        }
        // Portfolio is already sorted by the background task
        self.apply_refresh(portfolio, network_status);
        true
    }

    /// Shows a new version of the chart if one has arrived. Returns `true` if
    /// there was one.
    pub fn try_receive_historic_update(&mut self) -> bool {
        let Some(Ok(series)) = self.historic_receiver.as_mut().map(|r| r.try_recv()) else {
            return false;
        };
        self.historic_data = Some(series);
        self.mark_refreshed();
        true
    }

    /// Shows a portfolio with new prices and highlights what changed.
    pub(super) fn apply_refresh(&mut self, portfolio: Portfolio, network_status: NetworkStatus) {
        self.update_trends(&portfolio);
        self.set_portfolio(portfolio);
        self.network_status = network_status;
        self.mark_refreshed();
    }

    /// Shows a portfolio.
    pub fn set_portfolio(&mut self, portfolio: Portfolio) {
        self.portfolio = Some(portfolio);
        self.loading = false;
    }

    fn tab_index(&self) -> usize {
        Tab::all()
            .iter()
            .position(|&t| t == self.current_tab)
            .unwrap_or(0)
    }

    /// Goes to the next tab, or from the last one to the first.
    pub fn next_tab(&mut self) {
        let tabs = Tab::all();
        self.current_tab = tabs[(self.tab_index() + 1) % tabs.len()];
    }

    /// Goes to the previous tab, or from the first one to the last.
    pub fn previous_tab(&mut self) {
        let tabs = Tab::all();
        self.current_tab = tabs[(self.tab_index() + tabs.len() - 1) % tabs.len()];
    }

    /// Compares the value of each position with the last one.
    ///
    /// Changes of less than 0.01 are ignored.
    pub fn update_trends(&mut self, portfolio: &Portfolio) {
        // Use a small threshold to avoid noise from tiny changes
        let threshold = 0.01; // 1 cent threshold
                              // A missing price says nothing about the value.
        let priced = portfolio.positions.iter().filter(|p| p.has_market_price());
        for position in priced {
            let name = position.display_name().to_string();
            let current_value = position.balance();

            let trend = match self.previous_values.get(&name) {
                Some(&previous) if current_value > previous + threshold => Trend::Up,
                Some(&previous) if current_value < previous - threshold => Trend::Down,
                // Keep the previous trend if the change is too small
                Some(_) => self.trends.get(&name).copied().unwrap_or(Trend::Neutral),
                // First time seeing this position
                None => Trend::Neutral,
            };
            self.trends.insert(name.clone(), trend);
            self.previous_values.insert(name, current_value);
        }
    }

    /// Remembers the current time as the time of the last update.
    pub fn mark_refreshed(&mut self) {
        self.last_update = Instant::now();
        self.flash_state = !self.flash_state; // Toggle flash state for animation
    }

    /// Returns the color for a position that went up or down, or `base_color` if
    /// it did not change.
    pub fn trend_color(&self, name: &str, base_color: Color) -> Color {
        match (self.trends.get(name), self.flash_state) {
            (Some(Trend::Up), true) => Color::LightGreen,
            (Some(Trend::Up), false) => Color::Green,
            (Some(Trend::Down), true) => Color::LightRed,
            (Some(Trend::Down), false) => Color::Red,
            _ => base_color,
        }
    }

    /// Selects the next position.
    pub fn select_next(&mut self) {
        if let Some(portfolio) = &self.portfolio {
            if self.selected_position < portfolio.positions.len().saturating_sub(1) {
                self.selected_position += 1;
            }
        }
    }

    /// Selects the previous position.
    pub fn select_previous(&mut self) {
        self.selected_position = self.selected_position.saturating_sub(1);
    }

    /// Opens the list of purchases for the selected position.
    pub fn enter_edit_mode(&mut self) {
        if self.selected_portfolio_position().is_some() {
            self.mode = AppMode::PurchaseList;
            self.selected_purchase = 0;
        }
    }

    /// Closes the list or form and discards the input.
    pub fn exit_edit_mode(&mut self) {
        self.mode = AppMode::Normal;
        self.clear_purchase_inputs();
    }

    /// Empties all fields of the purchase form.
    pub(super) fn clear_purchase_inputs(&mut self) {
        self.purchase_date_input.clear();
        self.purchase_quantity_input.clear();
        self.purchase_price_input.clear();
    }

    /// Selects the next purchase.
    pub fn select_next_purchase(&mut self) {
        if let Some(position) = self.selected_portfolio_position() {
            // 0 = Add New, 1 to purchases.len() = existing purchases
            if self.selected_purchase < position.purchases().len() {
                self.selected_purchase += 1;
            }
        }
    }

    /// Selects the previous purchase.
    pub fn select_previous_purchase(&mut self) {
        self.selected_purchase = self.selected_purchase.saturating_sub(1);
    }

    /// Opens an empty purchase form.
    pub fn enter_add_purchase_mode(&mut self) {
        self.mode = AppMode::AddPurchase;
        self.edit_field = EditField::Date;
        self.clear_purchase_inputs();
    }

    /// Opens the form with the selected purchase. Does nothing if none is
    /// selected.
    pub fn enter_edit_purchase_mode(&mut self) {
        let Some((_, purchase)) = self.selected_purchase_entry() else {
            return;
        };
        // The file may use another date format. The form uses YYYY-MM-DD.
        let date = purchase.date.clone().unwrap_or_default();
        let date =
            parse_purchase_date(&date).map_or(date, |parsed| parsed.format("%Y-%m-%d").to_string());
        let quantity = to_f64(purchase.quantity).to_string();
        // Only prefill a price from the file, so an estimated one is not saved
        // by accident.
        let price = purchase.price.map(to_f64);

        self.mode = AppMode::EditPurchase;
        self.edit_field = EditField::Date;
        self.purchase_date_input = date;
        self.purchase_quantity_input = quantity;
        self.purchase_price_input = price.map(|p| p.to_string()).unwrap_or_default();
    }

    /// Returns the selected position.
    pub(super) fn selected_portfolio_position(&self) -> Option<&PortfolioPosition> {
        self.portfolio
            .as_ref()?
            .positions
            .get(self.selected_position)
    }

    /// Returns the selected purchase and its index in the file.
    ///
    /// The list starts with a row for a new purchase. The others follow, newest
    /// first.
    fn selected_purchase_entry(&self) -> Option<(usize, &Purchase)> {
        let purchases = self.selected_portfolio_position()?.purchases();
        purchases_newest_first(purchases)
            .get(self.selected_purchase.checked_sub(1)?)
            .copied()
    }

    /// Goes to the next field of the form.
    pub fn next_edit_field(&mut self) {
        self.edit_field = match self.edit_field {
            EditField::Date => EditField::Quantity,
            EditField::Quantity => EditField::Price,
            EditField::Price => EditField::Date,
        };
    }

    /// Goes to the previous field of the form.
    pub fn previous_edit_field(&mut self) {
        self.edit_field = match self.edit_field {
            EditField::Date => EditField::Price,
            EditField::Quantity => EditField::Date,
            EditField::Price => EditField::Quantity,
        };
    }

    /// Returns the text of the active field.
    pub fn current_input(&self) -> &str {
        match self.edit_field {
            EditField::Date => &self.purchase_date_input,
            EditField::Quantity => &self.purchase_quantity_input,
            EditField::Price => &self.purchase_price_input,
        }
    }

    /// Returns the text of the active field for editing.
    pub fn current_input_mut(&mut self) -> &mut String {
        match self.edit_field {
            EditField::Date => &mut self.purchase_date_input,
            EditField::Quantity => &mut self.purchase_quantity_input,
            EditField::Price => &mut self.purchase_price_input,
        }
    }

    /// Checks the form and returns the quantity and the price.
    ///
    /// The price is 0 if the field is empty.
    fn validated_purchase_inputs(&self) -> Result<(f64, f64), ValidationError> {
        if self.purchase_date_input.trim().is_empty() {
            return Err(ValidationError::DateRequired);
        }
        if parse_purchase_date(&self.purchase_date_input).is_none() {
            return Err(ValidationError::InvalidDate(
                self.purchase_date_input.clone(),
            ));
        }
        if self.purchase_quantity_input.trim().is_empty() {
            return Err(ValidationError::QuantityRequired);
        }
        let quantity: f64 = self
            .purchase_quantity_input
            .parse()
            .map_err(|_| ValidationError::InvalidQuantity(self.purchase_quantity_input.clone()))?;
        if quantity <= 0.0 {
            return Err(ValidationError::NonPositiveQuantity(quantity));
        }
        // The file could not be opened again with a number that is too large.
        if !is_storable(quantity) {
            return Err(ValidationError::InvalidQuantity(
                self.purchase_quantity_input.clone(),
            ));
        }
        let price: f64 = if self.purchase_price_input.trim().is_empty() {
            0.0
        } else {
            self.purchase_price_input
                .parse()
                .map_err(|_| ValidationError::InvalidPrice(self.purchase_price_input.clone()))?
        };
        if price < 0.0 {
            return Err(ValidationError::NegativePrice(price));
        }
        if !is_storable(price) {
            return Err(ValidationError::InvalidPrice(
                self.purchase_price_input.clone(),
            ));
        }
        Ok((quantity, price))
    }

    /// Checks the form, writes it to the file with `save` and closes it.
    ///
    /// If the file cannot be written, the form is closed too and a message is
    /// shown.
    fn save_purchase_form(
        &mut self,
        save: fn(&App, &str, f64, f64) -> Result<()>,
    ) -> Result<(), ValidationError> {
        let (quantity, price) = self.validated_purchase_inputs()?;
        if let Err(e) = save(self, &self.purchase_date_input, quantity, price) {
            // File I/O errors aren't validation errors. Show them instead.
            self.error_message = Some(format!("Failed to save: {e:#}"));
        }
        self.exit_edit_mode();
        Ok(())
    }

    /// Writes the changed purchase to the portfolio file and closes the form.
    ///
    /// If the file cannot be written, [`App::error_message`] contains the
    /// reason.
    ///
    /// # Errors
    ///
    /// Returns an error if a field is not valid. The form stays open then.
    pub fn save_edited_purchase(&mut self) -> Result<(), ValidationError> {
        self.save_purchase_form(App::save_purchase_edit_to_file)
    }

    /// Writes the new purchase to the portfolio file and closes the form.
    ///
    /// If the file cannot be written, [`App::error_message`] contains the
    /// reason.
    ///
    /// # Errors
    ///
    /// Returns an error if a field is not valid. The form stays open then.
    pub fn save_new_purchase(&mut self) -> Result<(), ValidationError> {
        self.save_purchase_form(App::save_purchase_to_file)
    }

    /// Changes one position in the portfolio file with `updater`.
    ///
    /// `row` is its row in the table. The file is read again first, because
    /// another program may have changed it.
    ///
    /// # Errors
    ///
    /// Returns an error if the file is encrypted, cannot be read or written, or
    /// does not contain exactly one matching position.
    fn update_position_in_file<F>(&self, row: usize, updater: F) -> Result<()>
    where
        F: FnOnce(&mut Map<String, Value>) -> Result<()>,
    {
        // Decrypted .gpg portfolios must never be written back to disk.
        if self.data_file_path.ends_with(".gpg") {
            bail!(
                "refusing to overwrite encrypted portfolio file {}: \
                 writing decrypted data to disk is not supported",
                self.data_file_path
            );
        }

        let Some(portfolio) = &self.portfolio else {
            bail!("No portfolio available");
        };
        let Some(selected_position) = portfolio.positions.get(row) else {
            bail!("Invalid sorted position index: {row}");
        };

        // Start from the current file, which another program may have changed.
        let file = std::fs::read_to_string(&self.data_file_path)
            .wrap_err_with(|| format!("failed to read file: {}", self.data_file_path))?;
        let mut original_data: Vec<Value> =
            serde_json::from_str(&file).wrap_err("failed to parse original portfolio data")?;

        // Find and update the position in original data by matching identifiers
        let level = |obj: &Map<String, Value>| match_position(obj, selected_position);
        let objects = original_data.iter().filter_map(Value::as_object);
        let best = objects.filter_map(level).max();
        let mut matches = original_data
            .iter_mut()
            .filter_map(Value::as_object_mut)
            .filter(|obj| best.is_some() && level(obj) == best);
        let name = selected_position.display_name();
        let Some(position_json) = matches.next() else {
            bail!("Could not find position '{name}' in original data");
        };
        if matches.next().is_some() {
            bail!("Several positions match '{name}'. Give each one its own \"Id\" in the file");
        }
        updater(position_json)?;

        // Give legacy positions stable ids on first write.
        ensure_json_position_ids(&mut original_data);

        let json_string = serde_json::to_string_pretty(&original_data)
            .wrap_err("failed to serialize portfolio data to JSON")?;
        write_atomic_with_backup(Path::new(&self.data_file_path), json_string.as_bytes())
            .wrap_err_with(|| format!("failed to write to file: {}", self.data_file_path))
    }

    /// Adds a purchase to the selected position in the file.
    pub(super) fn save_purchase_to_file(
        &self,
        date: &str,
        quantity: f64,
        price: f64,
    ) -> Result<()> {
        self.update_position_in_file(self.selected_position, |position_obj| {
            let purchases = position_obj
                .entry("Purchases".to_string())
                .or_insert_with(|| Value::Array(vec![]))
                .as_array_mut()
                .ok_or_else(|| eyre!("Purchases field is not an array"))?;

            let mut purchase = Map::new();
            purchase.insert("Date".to_string(), json!(date));
            purchase.insert("Quantity".to_string(), json_number(quantity));
            set_purchase_price(&mut purchase, price);
            purchases.push(Value::Object(purchase));

            update_amount_from_purchases(position_obj);
            Ok(())
        })
    }

    /// Changes the selected purchase in the file.
    pub(super) fn save_purchase_edit_to_file(
        &self,
        date: &str,
        quantity: f64,
        price: f64,
    ) -> Result<()> {
        let Some((index, selected)) = self.selected_purchase_entry() else {
            bail!("No purchase selected");
        };
        self.update_position_in_file(self.selected_position, |position_obj| {
            let purchases = position_obj
                .get_mut("Purchases")
                .ok_or_else(|| eyre!("No purchases found for this position"))?
                .as_array_mut()
                .ok_or_else(|| eyre!("Purchases field is not an array"))?;

            // The file may have changed since the form was opened.
            let Some(purchase) = purchases
                .get_mut(index)
                .filter(|purchase| is_recorded_as(purchase, selected))
                .and_then(Value::as_object_mut)
            else {
                bail!("The purchase was changed in the file. Please try again");
            };
            purchase.insert("Date".to_string(), json!(date));
            purchase.insert("Quantity".to_string(), json_number(quantity));
            set_purchase_price(purchase, price);

            update_amount_from_purchases(position_obj);
            Ok(())
        })
    }
}

/// Returns each purchase with its index in `purchases`, newest first.
pub(super) fn purchases_newest_first(purchases: &[Purchase]) -> Vec<(usize, &Purchase)> {
    let mut list: Vec<(usize, &Purchase)> = purchases.iter().enumerate().collect();
    list.sort_by(|a, b| {
        let date_a = a.1.date.as_deref().unwrap_or("");
        let date_b = b.1.date.as_deref().unwrap_or("");
        date_b.cmp(date_a)
    });
    list
}

/// Returns `true` if `json` from the file is the same purchase.
///
/// The estimated price is ignored, because it is not in the file.
fn is_recorded_as(json: &Value, purchase: &Purchase) -> bool {
    Purchase::deserialize(json).is_ok_and(|recorded| {
        recorded
            == Purchase {
                estimated_price: None,
                ..purchase.clone()
            }
    })
}

/// Converts a number to JSON. A number that is not finite becomes 0.
fn json_number(value: f64) -> Value {
    json!(if value.is_finite() { value } else { 0.0 })
}

/// Sets the price of a purchase, or removes it if it is not positive.
fn set_purchase_price(purchase: &mut Map<String, Value>, price: f64) {
    if price > 0.0 {
        if let Some(num) = Number::from_f64(price) {
            purchase.insert("Price".to_string(), Value::Number(num));
        }
    } else {
        purchase.remove("Price");
    }
}

/// Sets `Amount` to the sum of the purchase quantities.
fn update_amount_from_purchases(position: &mut Map<String, Value>) {
    let total_quantity: f64 = position
        .get("Purchases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| p.get("Quantity")?.as_f64())
        .sum();
    position.insert("Amount".to_string(), json_number(total_quantity));
}

/// How a position in the file was recognized, from weakest to strongest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PositionMatch {
    /// Same ticker and class. The file has no name, so the name may come from
    /// the quote.
    Ticker,
    /// Same name, ticker and class.
    Name,
    Id,
}

/// Compares a raw JSON position object with `pos`.
///
/// If both have an `Id`, only the id counts. Files written before ids existed
/// are compared by name, ticker and asset class. Returns `None` if they are
/// different positions.
fn match_position(obj: &Map<String, Value>, pos: &PortfolioPosition) -> Option<PositionMatch> {
    let field = |key: &str| obj.get(key).and_then(Value::as_str);
    if let (Some(id), Some(json_id)) = (pos.id(), field("Id")) {
        return (id == json_id).then_some(PositionMatch::Id);
    }
    if field("Ticker") != pos.ticker() || field("AssetClass") != Some(pos.asset_class()) {
        return None;
    }
    if field("Name") == pos.name() {
        return Some(PositionMatch::Name);
    }
    (field("Name").is_none() && pos.ticker().is_some()).then_some(PositionMatch::Ticker)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::position::{PortfolioPosition, PriceStatus};

    fn json_matches_position(obj: &Map<String, Value>, pos: &PortfolioPosition) -> bool {
        match_position(obj, pos).is_some()
    }

    fn raw(id: Option<&str>, class: &str) -> Map<String, Value> {
        let mut v = serde_json::json!({"Ticker": "FAKE", "AssetClass": class, "Amount": 1});
        if let Some(id) = id {
            v["Id"] = serde_json::json!(id);
        }
        v.as_object().unwrap().clone()
    }

    #[test]
    fn test_json_matches_position_prefers_id() {
        let mut pos =
            PortfolioPosition::for_test(Some("FAKE"), "Stocks", 1.0, 10.0, PriceStatus::Live);
        // No ids: legacy ticker/class match.
        assert!(json_matches_position(&raw(None, "Stocks"), &pos));
        assert!(!json_matches_position(&raw(None, "Bonds"), &pos));
        // Same ticker and class but another id is a different position.
        pos.id = Some("pos_aaa".to_string());
        assert!(json_matches_position(&raw(Some("pos_aaa"), "Stocks"), &pos));
        assert!(!json_matches_position(
            &raw(Some("pos_bbb"), "Stocks"),
            &pos
        ));
        // Id on one side only: legacy match.
        assert!(json_matches_position(&raw(None, "Stocks"), &pos));
    }

    /// An app on a temporary portfolio file with one position and two
    /// purchases (the older one without a recorded price).
    fn purchase_app(dir: &tempfile::TempDir) -> (App, std::path::PathBuf) {
        let positions = r#"[{"Name": "Fake", "Ticker": "FAKE", "AssetClass": "Stocks", "Amount": 3,
            "Purchases": [{"Date": "2024-01-01", "Quantity": 1},
                          {"Date": "2025-01-01", "Quantity": 2, "Price": 10.5}]}]"#;
        let path = dir.path().join("positions.json");
        std::fs::write(&path, positions).unwrap();
        let mut app = App::new(
            "EUR".to_string(),
            positions.to_string(),
            path.to_string_lossy().into_owned(),
            DisabledComponents::default(),
        );
        let mut portfolio = Portfolio::new();
        for position in crate::position::positions_from_str(positions).unwrap() {
            portfolio.add_position(position);
        }
        app.portfolio = Some(portfolio);
        (app, path)
    }

    fn saved_purchases(path: &Path) -> Value {
        let data: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        json!({"Amount": data[0]["Amount"], "Purchases": data[0]["Purchases"]})
    }

    #[test]
    fn test_add_purchase_updates_amount() {
        let dir = tempfile::tempdir().unwrap();
        let (app, path) = purchase_app(&dir);
        app.save_purchase_to_file("2026-01-01", 4.0, 0.0).unwrap();
        assert_eq!(
            saved_purchases(&path),
            json!({"Amount": 7.0, "Purchases": [
                {"Date": "2024-01-01", "Quantity": 1},
                {"Date": "2025-01-01", "Quantity": 2, "Price": 10.5},
                {"Date": "2026-01-01", "Quantity": 4.0}]})
        );
    }

    #[test]
    fn test_edit_purchase_maps_newest_first_to_file_order() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, path) = purchase_app(&dir);

        // Row 1 is the newest purchase, the second one in the file.
        app.selected_purchase = 1;
        app.enter_edit_purchase_mode();
        assert_eq!(app.mode, AppMode::EditPurchase);
        assert_eq!(app.purchase_date_input, "2025-01-01");
        assert_eq!(app.purchase_quantity_input, "2");
        assert_eq!(app.purchase_price_input, "10.5");

        // Row 2 has no recorded price, so the input stays empty.
        app.selected_purchase = 2;
        app.enter_edit_purchase_mode();
        assert_eq!(app.purchase_date_input, "2024-01-01");
        assert_eq!(app.purchase_price_input, "");

        app.save_purchase_edit_to_file("2023-06-01", 5.0, 9.0)
            .unwrap();
        assert_eq!(
            saved_purchases(&path),
            json!({"Amount": 7.0, "Purchases": [
                {"Date": "2023-06-01", "Quantity": 5.0, "Price": 9.0},
                {"Date": "2025-01-01", "Quantity": 2, "Price": 10.5}]})
        );
    }

    fn error_of(result: Result<()>) -> String {
        format!("{:#}", result.unwrap_err())
    }

    /// The app after another program replaced the file with `content`.
    fn with_file(dir: &tempfile::TempDir, content: &str) -> App {
        let (app, path) = purchase_app(dir);
        std::fs::write(path, content).unwrap();
        app
    }

    #[test]
    fn test_new_app_starts_on_overview_in_normal_mode() {
        let app = App::new(
            "USD".into(),
            "[]".into(),
            "p.json".into(),
            DisabledComponents::default(),
        );
        assert_eq!(app.current_tab, Tab::Overview);
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.network_status, NetworkStatus::Connected);
        assert!(app.portfolio.is_none() && !app.should_quit && !app.flash_state);
    }

    #[test]
    fn test_receives_background_updates() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _) = purchase_app(&dir);
        // No channels yet.
        assert!(!app.try_receive_portfolio_update());
        assert!(!app.try_receive_historic_update());

        let (portfolio_tx, portfolio_rx) = mpsc::unbounded_channel();
        app.set_portfolio_receiver(portfolio_rx);
        let (historic_tx, historic_rx) = mpsc::unbounded_channel();
        app.set_historic_receiver(historic_rx);
        // Channels without messages.
        assert!(!app.try_receive_portfolio_update());
        assert!(!app.try_receive_historic_update());

        portfolio_tx
            .send((Portfolio::new(), NetworkStatus::Partial))
            .unwrap();
        assert!(app.try_receive_portfolio_update());
        assert_eq!(app.network_status, NetworkStatus::Partial);
        assert!(app.portfolio.as_ref().unwrap().positions.is_empty());
        assert!(app.flash_state);

        historic_tx.send(vec![(0.0, 1.0)]).unwrap();
        assert!(app.try_receive_historic_update());
        assert_eq!(app.historic_data, Some(vec![(0.0, 1.0)]));
        assert!(!app.flash_state);
    }

    #[test]
    fn test_updates_wait_while_a_purchase_is_edited() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _) = purchase_app(&dir);
        let (tx, rx) = mpsc::unbounded_channel();
        app.set_portfolio_receiver(rx);
        app.enter_edit_mode();
        tx.send((Portfolio::new(), NetworkStatus::Partial)).unwrap();
        assert!(!app.try_receive_portfolio_update());
        assert_eq!(
            app.selected_portfolio_position().unwrap().display_name(),
            "Fake"
        );

        app.exit_edit_mode();
        tx.send((Portfolio::new(), NetworkStatus::Partial)).unwrap();
        assert!(app.try_receive_portfolio_update());
    }

    #[test]
    fn test_saving_keeps_changes_made_by_other_programs() {
        let dir = tempfile::tempdir().unwrap();
        let file = format!(
            r#"[{{"Name": "New", "AssetClass": "Cash", "Amount": 5}},
                {{{FAKE}, "Amount": 3, "Purchases": [
                    {{"Date": "2024-01-01", "Quantity": 1}},
                    {{"Date": "2025-01-01", "Quantity": 2, "Price": 10.5, "Broker": "B"}}]}}]"#
        );
        let mut app = with_file(&dir, &file);
        app.selected_purchase = 1;
        app.save_purchase_edit_to_file("2025-01-02", 4.0, 11.0)
            .unwrap();
        let saved = std::fs::read_to_string(&app.data_file_path).unwrap();
        let saved: Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(saved[0]["Name"], "New");
        assert_eq!(
            saved[1]["Purchases"][1],
            json!({"Date": "2025-01-02", "Quantity": 4.0, "Price": 11.0, "Broker": "B"})
        );
    }

    #[test]
    fn test_tabs_wrap_around() {
        let mut app = App::new(
            "USD".into(),
            "[]".into(),
            "p".into(),
            DisabledComponents::default(),
        );
        app.next_tab();
        assert_eq!(app.current_tab, Tab::Balances);
        app.next_tab();
        assert_eq!(app.current_tab, Tab::Overview);
        app.previous_tab();
        assert_eq!(app.current_tab, Tab::Balances);
        app.previous_tab();
        assert_eq!(app.current_tab, Tab::Overview);
    }

    fn priced(balance: f64) -> Portfolio {
        let mut portfolio = Portfolio::new();
        portfolio.add_position(PortfolioPosition::for_test(
            Some("FAKE"),
            "Stocks",
            1.0,
            balance,
            PriceStatus::Live,
        ));
        portfolio
    }

    #[test]
    fn test_trends_follow_value_changes() {
        let mut app = App::new(
            "USD".into(),
            "[]".into(),
            "p".into(),
            DisabledComponents::default(),
        );
        let trend = |app: &App| app.trends.get("FAKE").copied();
        app.update_trends(&priced(10.0));
        assert_eq!(trend(&app), Some(Trend::Neutral));
        app.update_trends(&priced(11.0));
        assert_eq!(trend(&app), Some(Trend::Up));
        // A sub-cent change keeps the trend.
        app.update_trends(&priced(11.005));
        assert_eq!(trend(&app), Some(Trend::Up));
        app.update_trends(&priced(5.0));
        assert_eq!(trend(&app), Some(Trend::Down));
        // A tiny change without a stored trend is neutral.
        app.trends.clear();
        app.update_trends(&priced(5.0));
        assert_eq!(trend(&app), Some(Trend::Neutral));
    }

    #[test]
    fn test_trend_colors_flash() {
        let mut app = App::new(
            "USD".into(),
            "[]".into(),
            "p".into(),
            DisabledComponents::default(),
        );
        app.trends.insert("up".into(), Trend::Up);
        app.trends.insert("down".into(), Trend::Down);
        app.trends.insert("flat".into(), Trend::Neutral);
        assert_eq!(app.trend_color("up", Color::White), Color::Green);
        assert_eq!(app.trend_color("down", Color::White), Color::Red);
        assert_eq!(app.trend_color("flat", Color::White), Color::White);
        assert_eq!(app.trend_color("unknown", Color::Cyan), Color::Cyan);
        app.flash_state = true;
        assert_eq!(app.trend_color("up", Color::White), Color::LightGreen);
        assert_eq!(app.trend_color("down", Color::White), Color::LightRed);
    }

    #[test]
    fn test_position_and_purchase_selection_stay_in_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _) = purchase_app(&dir);
        app.portfolio
            .as_mut()
            .unwrap()
            .add_position(PortfolioPosition::for_test(
                None,
                "Cash",
                5.0,
                5.0,
                PriceStatus::Live,
            ));
        app.select_previous();
        assert_eq!(app.selected_position, 0);
        app.select_next();
        app.select_next();
        assert_eq!(app.selected_position, 1);

        app.selected_position = 0;
        app.enter_edit_mode();
        assert_eq!(app.mode, AppMode::PurchaseList);
        for _ in 0..3 {
            app.select_next_purchase();
        }
        // "Add New" plus two purchases.
        assert_eq!(app.selected_purchase, 2);
        app.select_previous_purchase();
        app.select_previous_purchase();
        app.select_previous_purchase();
        assert_eq!(app.selected_purchase, 0);

        // Out of range (the file shrank): nothing to select or edit.
        app.mode = AppMode::Normal;
        app.selected_position = 9;
        app.select_next_purchase();
        assert_eq!(app.selected_purchase, 0);
        app.enter_edit_mode();
        assert_eq!(app.mode, AppMode::Normal);

        app.portfolio = None;
        app.selected_position = 0;
        app.select_next();
        assert_eq!(app.selected_position, 0);
    }

    #[test]
    fn test_purchase_form_modes_reset_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _) = purchase_app(&dir);
        app.purchase_date_input = "x".into();
        app.edit_field = EditField::Price;
        app.enter_add_purchase_mode();
        assert_eq!(app.mode, AppMode::AddPurchase);
        assert_eq!(app.edit_field, EditField::Date);
        assert_eq!(app.purchase_date_input, "");

        // Row 0 is "Add New": there is no purchase to edit.
        app.selected_purchase = 0;
        app.enter_edit_purchase_mode();
        assert_eq!(app.mode, AppMode::AddPurchase);

        app.purchase_quantity_input = "2".into();
        app.exit_edit_mode();
        assert_eq!(app.mode, AppMode::Normal);
        assert!(app.purchase_quantity_input.is_empty());
    }

    #[test]
    fn test_edit_fields_cycle_both_ways() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _) = purchase_app(&dir);
        app.purchase_date_input = "d".into();
        app.purchase_quantity_input = "q".into();
        app.purchase_price_input = "p".into();
        let mut seen = vec![];
        for _ in 0..3 {
            seen.push(app.current_input().to_string());
            app.next_edit_field();
        }
        assert_eq!(seen, ["d", "q", "p"]);
        assert_eq!(app.edit_field, EditField::Date);
        app.previous_edit_field();
        assert_eq!(app.edit_field, EditField::Price);
        app.current_input_mut().push('!');
        app.previous_edit_field();
        assert_eq!(app.edit_field, EditField::Quantity);
        app.current_input_mut().push('!');
        app.previous_edit_field();
        assert_eq!(app.edit_field, EditField::Date);
        app.current_input_mut().push('!');
        assert_eq!(
            [
                &app.purchase_date_input,
                &app.purchase_quantity_input,
                &app.purchase_price_input
            ],
            ["d!", "q!", "p!"]
        );
    }

    #[test]
    fn test_purchase_form_validation() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, path) = purchase_app(&dir);
        let before = std::fs::read_to_string(&path).unwrap();
        let mut check = |date: &str, quantity: &str, price: &str| {
            app.purchase_date_input = date.into();
            app.purchase_quantity_input = quantity.into();
            app.purchase_price_input = price.into();
            app.save_new_purchase().unwrap_err().to_string()
        };
        assert_eq!(check(" ", "1", ""), "Date is required");
        assert_eq!(check("2025-01-01", "", ""), "Quantity is required");
        assert_eq!(check("2025-01-01", ".", ""), "Invalid quantity format: .");
        assert_eq!(
            check("2025-01-01", "0", ""),
            "Quantity must be positive, got 0"
        );
        assert_eq!(
            check("2025-01-01", "1", "1.2.3"),
            "Invalid price format: 1.2.3"
        );
        assert_eq!(
            check("2025-01-01", "1", "-2"),
            "Price cannot be negative, got -2"
        );
        // Nothing was written.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn test_saving_the_forms_writes_and_closes_them() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, path) = purchase_app(&dir);
        app.mode = AppMode::AddPurchase;
        app.purchase_date_input = "2026-02-03".into();
        app.purchase_quantity_input = "1.5".into();
        app.purchase_price_input = "12".into();
        app.save_new_purchase().unwrap();
        assert_eq!(app.mode, AppMode::Normal);
        assert!(app.error_message.is_none());
        let saved = saved_purchases(&path);
        assert_eq!(saved["Amount"], json!(4.5));
        assert_eq!(
            saved["Purchases"][2],
            json!({"Date": "2026-02-03", "Quantity": 1.5, "Price": 12.0})
        );

        // Edit the newest purchase (still the 2025 one in `portfolio`).
        app.selected_purchase = 1;
        app.mode = AppMode::EditPurchase;
        app.purchase_date_input = "2025-01-02".into();
        app.purchase_quantity_input = "3".into();
        app.purchase_price_input = String::new();
        app.save_edited_purchase().unwrap();
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(
            saved_purchases(&path)["Purchases"][1],
            json!({"Date": "2025-01-02", "Quantity": 3.0})
        );
    }

    #[test]
    fn test_write_failures_are_shown_not_returned() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _) = purchase_app(&dir);
        app.data_file_path = dir.path().join("secret.json.gpg").to_string_lossy().into();
        app.mode = AppMode::AddPurchase;
        app.purchase_date_input = "2026-02-03".into();
        app.purchase_quantity_input = "1".into();
        app.save_new_purchase().unwrap();
        assert_eq!(app.mode, AppMode::Normal);
        let message = app.error_message.clone().unwrap();
        assert!(
            message.starts_with("Failed to save: refusing to overwrite encrypted"),
            "{message}"
        );
        assert!(!dir.path().join("secret.json.gpg").exists());
    }

    #[test]
    fn test_file_update_errors() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _) = purchase_app(&dir);

        app.data_file_path = dir
            .path()
            .join("missing/dir/p.json")
            .to_string_lossy()
            .into();
        let message = error_of(app.save_purchase_to_file("2026-01-01", 1.0, 0.0));
        assert!(message.starts_with("failed to read file: "), "{message}");

        // A directory in place of the backup makes the write fail.
        let (app, path) = purchase_app(&dir);
        let backup = dir.path().join("positions.json.bak");
        std::fs::create_dir(&backup).unwrap();
        let message = error_of(app.save_purchase_to_file("2026-01-01", 1.0, 0.0));
        let expected = format!("failed to write to file: {}", path.display());
        assert!(message.starts_with(&expected), "{message}");
        std::fs::remove_dir(&backup).unwrap();

        let app = with_file(&dir, "{");
        assert!(error_of(app.save_purchase_to_file("2026-01-01", 1.0, 0.0))
            .starts_with("failed to parse original portfolio data"));

        let mut app = with_file(&dir, r#"[{"Name": "Other", "AssetClass": "Cash"}, 3]"#);
        assert_eq!(
            error_of(app.save_purchase_to_file("2026-01-01", 1.0, 0.0)),
            "Could not find position 'Fake' in original data"
        );

        // Which of the two was selected is unknown, so neither may change.
        let twins = format!("[{{{FAKE}, \"Amount\": 1}}, {{{FAKE}, \"Amount\": 5}}]");
        let twin = with_file(&dir, &twins);
        assert_eq!(
            error_of(twin.save_purchase_to_file("2026-01-01", 7.0, 0.0)),
            "Several positions match 'Fake'. Give each one its own \"Id\" in the file"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), twins);

        // The recorded name is a better match than a missing one.
        let unnamed = r#""Name": null, "Ticker": "FAKE", "AssetClass": "Stocks""#;
        let files = [
            (format!("[{{{unnamed}, \"Amount\": 1}}]"), 0),
            (
                format!("[{{{unnamed}, \"Amount\": 1}}, {{{FAKE}, \"Amount\": 5}}]"),
                1,
            ),
        ];
        for (file, index) in files {
            let app = with_file(&dir, &file);
            app.save_purchase_to_file("2026-01-01", 7.0, 0.0).unwrap();
            let saved = std::fs::read_to_string(&path).unwrap();
            let saved: Value = serde_json::from_str(&saved).unwrap();
            assert_eq!(saved[index]["Amount"], json!(7.0), "{file}");
        }

        app.selected_position = 5;
        assert_eq!(
            error_of(app.save_purchase_to_file("2026-01-01", 1.0, 0.0)),
            "Invalid sorted position index: 5"
        );

        app.portfolio = None;
        assert_eq!(
            error_of(app.save_purchase_to_file("2026-01-01", 1.0, 0.0)),
            "No portfolio available"
        );
    }

    const FAKE: &str = r#""Name": "Fake", "Ticker": "FAKE", "AssetClass": "Stocks""#;

    #[test]
    fn test_add_purchase_to_a_position_without_purchases() {
        let dir = tempfile::tempdir().unwrap();
        let app = with_file(&dir, &format!("[{{{FAKE}, \"Amount\": 3}}]"));
        app.save_purchase_to_file("2026-01-01", 2.0, f64::INFINITY)
            .unwrap();
        // A non-finite price is not saved. The amount is the purchase total.
        assert_eq!(
            saved_purchases(&dir.path().join("positions.json")),
            json!({"Amount": 2.0, "Purchases": [{"Date": "2026-01-01", "Quantity": 2.0}]})
        );

        let app = with_file(&dir, &format!("[{{{FAKE}, \"Purchases\": 5}}]"));
        assert_eq!(
            error_of(app.save_purchase_to_file("2026-01-01", 2.0, 0.0)),
            "Purchases field is not an array"
        );
    }

    #[test]
    fn test_edit_purchase_errors() {
        let dir = tempfile::tempdir().unwrap();
        let edit = |positions: &str, selected: usize| {
            let mut app = with_file(&dir, positions);
            app.selected_purchase = selected;
            error_of(app.save_purchase_edit_to_file("2026-01-01", 1.0, 1.0))
        };
        assert_eq!(
            edit(&format!("[{{{FAKE}}}]"), 1),
            "No purchases found for this position"
        );
        assert_eq!(
            edit(&format!("[{{{FAKE}, \"Purchases\": {{}}}}]"), 1),
            "Purchases field is not an array"
        );
        assert_eq!(edit("[]", 0), "No purchase selected");
        // Removed, or replaced by another purchase.
        let other = r#"{"Date": "2025-01-01", "Quantity": 9, "Price": 10.5}"#;
        for purchases in ["", &format!("{other}, {other}")] {
            assert_eq!(
                edit(&format!("[{{{FAKE}, \"Purchases\": [{purchases}]}}]"), 1),
                "The purchase was changed in the file. Please try again"
            );
        }
    }

    #[test]
    fn test_json_helpers() {
        assert_eq!(json_number(f64::NAN), json!(0.0));
        assert_eq!(json_number(1.5), json!(1.5));

        let mut purchase = Map::new();
        set_purchase_price(&mut purchase, 2.5);
        assert_eq!(purchase["Price"], json!(2.5));
        // Not finite: the old price stays.
        set_purchase_price(&mut purchase, f64::INFINITY);
        assert_eq!(purchase["Price"], json!(2.5));
        set_purchase_price(&mut purchase, 0.0);
        assert!(!purchase.contains_key("Price"));

        let mut position = Map::new();
        update_amount_from_purchases(&mut position);
        assert_eq!(position["Amount"], json!(0.0));
    }

    #[test]
    fn test_json_matches_position_by_name_and_ticker() {
        let positions = crate::position::positions_from_str(
            r#"[{"Name": "N", "Ticker": "T", "AssetClass": "Stocks", "Amount": 1},
                {"AssetClass": "Cash", "Amount": 1}]"#,
        )
        .unwrap();
        let (named, bare) = (&positions[0], &positions[1]);
        let obj = |v: Value| v.as_object().unwrap().clone();
        assert!(json_matches_position(
            &obj(json!({"Name": "N", "Ticker": "T", "AssetClass": "Stocks"})),
            named
        ));
        assert!(!json_matches_position(
            &obj(json!({"Name": "X", "Ticker": "T", "AssetClass": "Stocks"})),
            named
        ));
        assert!(!json_matches_position(
            &obj(json!({"Name": "N", "Ticker": "X", "AssetClass": "Stocks"})),
            named
        ));
        assert!(json_matches_position(
            &obj(json!({"Ticker": "T", "AssetClass": "Stocks"})),
            named
        ));
        assert!(json_matches_position(
            &obj(json!({"AssetClass": "Cash"})),
            bare
        ));
        assert!(!json_matches_position(
            &obj(json!({"Name": "N", "AssetClass": "Cash"})),
            bare
        ));
        assert!(!json_matches_position(
            &obj(json!({"Ticker": "T", "AssetClass": "Cash"})),
            bare
        ));
    }

    #[test]
    fn test_purchases_newest_first_puts_undated_last() {
        let purchases: Vec<Purchase> = serde_json::from_str(
            r#"[{"Quantity": 1}, {"Date": "2024-01-01", "Quantity": 2},
                {"Date": "2025-01-01", "Quantity": 3}]"#,
        )
        .unwrap();
        let order: Vec<usize> = purchases_newest_first(&purchases)
            .into_iter()
            .map(|(index, _)| index)
            .collect();
        assert_eq!(order, [2, 1, 0]);
    }

    /// 10 without a price is still 10 as far as anyone knows. Losing the quote
    /// is not a fall, and getting it back is not a rise.
    #[test]
    fn test_trends_ignore_missing_prices() {
        let mut app = App::new(
            "USD".into(),
            "[]".into(),
            "p".into(),
            DisabledComponents::default(),
        );
        let mut lost = Portfolio::new();
        lost.add_position(PortfolioPosition::for_test(
            Some("FAKE"),
            "Stocks",
            1.0,
            0.0,
            PriceStatus::Unavailable,
        ));
        for portfolio in [&priced(10.0), &lost, &priced(10.0)] {
            app.update_trends(portfolio);
            assert_eq!(
                app.trends.get("FAKE").copied().unwrap_or(Trend::Neutral),
                Trend::Neutral
            );
        }
        app.update_trends(&lost);
        app.update_trends(&priced(9.0));
        assert_eq!(app.trends["FAKE"], Trend::Down);
    }
}
