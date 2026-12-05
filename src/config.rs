//! `~/.config/stop/config.toml`: the columns and sort the user picked for each table, and
//! which optional things are shown.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::table::Saved;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub show: Show,
    pub jobs: Saved,
    pub partitions: Saved,
    pub nodes: Saved,
}

/// The `c`, `w` and `n` toggles.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Show {
    /// Jobs that ended recently, below the queue.
    pub finished: bool,
    /// Long log lines wrap instead of being cut at the edge.
    pub wrap: bool,
    pub line_numbers: bool,
}

impl Default for Show {
    fn default() -> Self {
        Self {
            finished: true,
            wrap: true,
            line_numbers: true,
        }
    }
}

/// `$XDG_CONFIG_HOME/stop/config.toml`, else under `~/.config`.
pub fn path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("stop").join("config.toml"))
}

/// A missing file is the defaults; a broken one is an error, and the caller falls back.
pub fn load(path: &Path) -> Result<Config> {
    match fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("config {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e).with_context(|| format!("reading config {}", path.display())),
    }
}

pub fn save(path: &Path, config: &Config) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let text = toml::to_string(config)?;
    fs::write(path, text).with_context(|| format!("writing config {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("stop-config-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("stop").join("config.toml")
    }

    #[test]
    fn round_trip() {
        let path = temp("round-trip");
        assert_eq!(load(&path).unwrap(), Config::default(), "missing file");
        let config = Config {
            jobs: Saved {
                columns: vec!["JobID".into(), "State".into()],
                sort: "State".into(),
                reverse: true,
            },
            ..Config::default()
        };
        save(&path, &config).unwrap();
        assert_eq!(load(&path).unwrap(), config);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("[jobs]"), "{text}");
    }

    #[test]
    fn broken_and_partial_files() {
        let path = temp("broken");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "[jobs\n").unwrap();
        assert!(load(&path).is_err());
        fs::write(&path, "[nodes]\nsort = \"Load\"\n[show]\nwrap = false\n").unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.nodes.sort, "Load");
        let show = Show {
            wrap: false,
            ..Show::default()
        };
        assert_eq!(config.show, show, "unset toggles stay on");
        assert!(config.nodes.columns.is_empty() && config.jobs == Saved::default());
    }
}
