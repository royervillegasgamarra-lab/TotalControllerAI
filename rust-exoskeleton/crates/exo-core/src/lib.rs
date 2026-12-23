//! Core governance, workspaces, privacy guards, SHA-256 checkpoints, episodic memory, and Six Clocks telemetry.

pub mod checkpoint;
pub mod config;
pub mod git_info;
pub mod governance;
pub mod memory;
pub mod policy;
pub mod privacy;
pub mod telemetry;
pub mod trajectories;
pub mod workspaces;

use thiserror::Error;

pub const ENGINE_NAME: &str = "totalcontrollerai";
pub const ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Error)]
pub enum ExoError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Invalid input: {0}")]
    InvalidInput(String),
    #[error("Not found: {0}")]
    NotFound(String),
    #[error("Privacy guard blocked operation: {0}")]
    PrivacyBlocked(String),
    #[error("Constitutional guard blocked operation: {0}")]
    ConstitutionalBlocked(String),
    #[error("Resource admission guard blocked operation: {0}")]
    ResourceExhausted(String),
    #[error("Integrity mismatch: {0}")]
    IntegrityMismatch(String),
}

pub type Result<T> = std::result::Result<T, ExoError>;

pub fn engine_banner() -> String {
    format!("{ENGINE_NAME}/{ENGINE_VERSION}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banner_contains_engine_name() {
        assert!(engine_banner().starts_with("totalcontrollerai/"));
    }
}
