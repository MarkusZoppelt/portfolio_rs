//! The [`AppState`] functions that also update the user's config file.
//!
//! This file is excluded from the coverage gate (`*_io.rs`), because tests must
//! never touch the real config file. Each function only passes
//! [`AppConfig::save`] to a `*_with` function in `state.rs`. Those are tested
//! with a temporary directory.

use eyre::Result;

use super::AppState;
use crate::AppConfig;

impl AppState {
    /// Loads a workspace directory and remembers it in the config file.
    ///
    /// This reads `positions.json` and, if it exists, `portfolio/policy.toml`.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory has no `positions.json`, a file cannot
    /// be read, the policy is not valid or the config cannot be saved.
    pub async fn load_workspace(&self, dir: &str, cfg: &mut AppConfig) -> Result<()> {
        self.load_workspace_with(dir, cfg, AppConfig::save).await
    }

    /// Loads a single portfolio file and remembers it in the config file.
    ///
    /// This replaces a remembered workspace.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or the config cannot be
    /// saved.
    pub async fn load_simple_file(&self, path: &str, cfg: &mut AppConfig) -> Result<()> {
        self.load_simple_file_with(path, cfg, AppConfig::save).await
    }
}
