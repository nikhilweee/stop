//! Pieces shared by every Slurm `--json` payload (data_parser v0.0.45, Slurm 26.05),
//! plus the formatting helpers the tables use.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use chrono::{Local, TimeZone};
use serde::Deserialize;

/// Slurm's optional number wrapper: `{"set": bool, "infinite": bool, "number": n}`.
#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(default)]
pub struct SlurmNum {
    pub set: bool,
    pub infinite: bool,
    pub number: i64,
}

impl SlurmNum {
    pub fn value(self) -> Option<i64> {
        (self.set && !self.infinite).then_some(self.number)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Meta {
    pub client: Client,
    pub slurm: SlurmInfo,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Client {
    pub user: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct SlurmInfo {
    pub cluster: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Message {
    pub description: String,
}

/// Slurm reports failures inside an otherwise valid payload.
pub fn check_errors(command: &str, errors: &[Message]) -> Result<()> {
    match errors.first() {
        Some(e) => bail!("{command}: {}", e.description),
        None => Ok(()),
    }
}

/// Seconds since the epoch, falling back to the wall clock when Slurm gave no snapshot time.
pub fn now_or(snapshot: SlurmNum) -> i64 {
    snapshot.value().unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64)
    })
}

/// squeue-style duration: `M:SS`, `H:MM:SS`, or `D-HH:MM:SS`.
pub fn fmt_secs(secs: i64) -> String {
    let (d, h, m, s) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60, secs % 60);
    if d > 0 {
        format!("{d}-{h:02}:{m:02}:{s:02}")
    } else if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Minutes limit as a duration, or `UNLIMITED`.
pub fn fmt_minutes(limit: SlurmNum) -> String {
    if limit.infinite {
        "UNLIMITED".to_string()
    } else {
        limit.value().map_or_else(String::new, |m| fmt_secs(m * 60))
    }
}

/// Local wall time, e.g. `Dec 04 13:18`.
pub fn fmt_wall(ts: SlurmNum) -> Option<String> {
    let t = ts.value().filter(|&t| t > 0)?;
    Some(
        Local
            .timestamp_opt(t, 0)
            .single()
            .map_or_else(|| t.to_string(), |d| d.format("%b %d %H:%M").to_string()),
    )
}

/// Local wall time plus how far it is from `now`, e.g. `Dec 04 13:18 (5:02 ago)`.
pub fn fmt_time(ts: SlurmNum, now: i64) -> String {
    let Some(wall) = fmt_wall(ts) else {
        return "-".to_string();
    };
    let t = ts.number;
    let delta = t - now;
    if delta >= 0 {
        format!("{wall} (in {})", fmt_secs(delta))
    } else {
        format!("{wall} ({} ago)", fmt_secs(-delta))
    }
}

/// Megabytes as whole gigabytes.
pub fn gb(mb: u64) -> u64 {
    mb / 1024
}

pub type Rows = Vec<Vec<String>>;

/// Widest cell per column, header included.
pub fn column_widths(header: &[&str], rows: &Rows) -> Vec<usize> {
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    widths
}

/// Plain-text table for `--once`.
pub fn render_plain(header: &[&str], rows: &Rows) -> String {
    let widths = column_widths(header, rows);
    let line = |cells: &mut dyn Iterator<Item = &str>| {
        let padded: Vec<String> = cells
            .zip(&widths)
            .map(|(c, w)| format!("{c:<w$}"))
            .collect();
        padded.join("  ").trim_end().to_string() + "\n"
    };
    let mut out = line(&mut header.iter().copied());
    for row in rows {
        out += &line(&mut row.iter().map(String::as_str));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(fmt_secs(59), "0:59");
        assert_eq!(fmt_secs(4980), "1:23:00");
        assert_eq!(fmt_secs(86400 + 61), "1-00:01:01");
    }

    #[test]
    fn relative_times() {
        let at = |n| SlurmNum {
            set: true,
            infinite: false,
            number: n,
        };
        assert!(fmt_time(at(1000), 1300).ends_with("(5:00 ago)"));
        assert!(fmt_time(at(1300), 1000).ends_with("(in 5:00)"));
        assert_eq!(fmt_time(SlurmNum::default(), 1000), "-");
    }

    #[test]
    fn plain_table_pads_columns() {
        let rows = vec![vec!["1".into(), "long-name".into()]];
        assert_eq!(
            render_plain(&["ID", "Name"], &rows),
            "ID  Name\n1   long-name\n"
        );
    }
}
