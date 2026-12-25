//! What the user decides once for every session: one file, `settings.json`.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::config::ControlPaths;
use crate::{ExoError, Result};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    /// Below this free memory the heavy work (builds, tests, benchmarks) goes one at a time.
    pub ram_queue_below_mb: u64,
    /// Heavy works at the same time when there is memory. Without it, by the number of processors.
    pub max_heavy_tasks: Option<usize>,
    /// After how long a call that is still working answers "still running", for the apps that give
    /// up on a tool after a minute. Without it, by the app; 0 is never.
    pub reply_within_secs: Option<u64>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            ram_queue_below_mb: 1_500,
            max_heavy_tasks: None,
            reply_within_secs: None,
        }
    }
}

fn file(paths: &ControlPaths) -> PathBuf {
    paths.state_root.join("settings.json")
}

impl Settings {
    /// What the file says. A missing file is the defaults; a broken one is an error, because
    /// going on with other values than the ones the user wrote would hide it.
    pub fn load(paths: &ControlPaths) -> Result<Self> {
        let path = file(paths);
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(ExoError::Io(e)),
        };
        // Notepad may leave a mark at the start.
        let raw = raw.trim_start_matches('\u{feff}');
        let mut found: Self = serde_json::from_str(raw)
            .map_err(|e| ExoError::InvalidInput(format!("{}: {e}", path.display())))?;
        // Less than this and a call would never have time to answer.
        found.reply_within_secs = found
            .reply_within_secs
            .map(|s| if s == 0 { 0 } else { s.max(2) });
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_decides_within_the_limits_and_a_broken_one_is_told() {
        let root = std::env::temp_dir().join(format!("tca_settings_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths = ControlPaths::from_root(root.clone());
        assert_eq!(Settings::load(&paths).expect("none"), Settings::default());

        fs::create_dir_all(&paths.state_root).expect("folder");
        fs::write(
            file(&paths),
            "\u{feff}{\"maxHeavyTasks\": 2, \"replyWithinSecs\": 1}",
        )
        .expect("write");
        let own = Settings::load(&paths).expect("own");
        assert_eq!(
            (own.max_heavy_tasks, own.reply_within_secs),
            (Some(2), Some(2))
        );
        assert_eq!(own.ram_queue_below_mb, 1_500);

        fs::write(file(&paths), "{ nope").expect("write");
        assert!(Settings::load(&paths).is_err());
        let _ = fs::remove_dir_all(root);
    }
}
