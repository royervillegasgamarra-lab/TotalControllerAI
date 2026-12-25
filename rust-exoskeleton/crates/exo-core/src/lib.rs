//! Core governance, workspaces, privacy guards, SHA-256 checkpoints, episodic memory, and Six Clocks telemetry.

pub mod admission;
pub mod audit;
pub mod base64;
pub mod checkpoint;
pub mod config;
pub mod git_info;
pub mod governance;
pub mod memory;
pub mod place;
pub mod policy;
pub mod privacy;
pub mod proc;
pub mod results;
pub mod risk;
pub mod settings;
pub mod shelf;
pub mod task;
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
    #[error("Cancelled by the client")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, ExoError>;

/// First 12 hex digits of the running executable's SHA-256: tells two builds of the same version
/// apart in every measurement.
pub fn engine_binary_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        std::env::current_exe()
            .ok()
            .and_then(|exe| git_info::sha256_file(&exe))
            .map_or_else(|| "unknown".to_string(), |hash| hash[..12].to_string())
    })
}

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
