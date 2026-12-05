mod cluster;
mod config;
mod jobs;
mod logs;
mod sacct;
mod slurm;
mod source;
mod table;
mod tui;

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;

use source::Source;
use table::View;
use tui::Tab;

/// slurm top: watch your Slurm jobs and the cluster's partitions.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Run Slurm commands on this host over ssh (key auth, BatchMode).
    #[arg(long, value_name = "HOST", conflicts_with = "fixtures")]
    ssh: Option<String>,

    /// Read squeue.json, sacct.json, partitions.json and nodes.json from this directory.
    #[arg(long, value_name = "DIR")]
    fixtures: Option<PathBuf>,

    /// Tab to open on.
    #[arg(long, value_enum, default_value = "jobs")]
    tab: Tab,

    /// Show jobs that ended within this long, e.g. 30m, 24h or 7d. 0 hides them until `c`.
    #[arg(long, value_name = "AGE", default_value = "24h", value_parser = parse_age)]
    since: u64,

    /// Leave the mouse to the terminal, e.g. for selecting text.
    #[arg(long)]
    no_mouse: bool,

    /// Print the tab's main table once as plain text and exit.
    #[arg(long)]
    once: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let source = Source::choose(cli.ssh, cli.fixtures)?;
    let path = config::path();
    if cli.once {
        // Same columns, sort and finished jobs as the TUI; a broken config falls back to the
        // defaults.
        let saved = path
            .as_deref()
            .and_then(|p| config::load(p).map_err(|e| eprintln!("stop: {e:#}")).ok())
            .unwrap_or_default();
        let table = match cli.tab {
            Tab::Jobs => {
                let queue = source.fetch_jobs()?;
                let done = match cli.since {
                    0 => Vec::new(),
                    _ if !saved.show.finished => Vec::new(),
                    secs => source.fetch_done(secs)?,
                };
                let (view, _) = View::new(jobs::COLUMNS, &saved.jobs);
                let listed = queue.listed(&done, &view, "");
                slurm::render_plain(
                    &view.names(jobs::COLUMNS),
                    &view.rows(jobs::COLUMNS, &listed, &queue.now()),
                )
            }
            Tab::Cluster => {
                let cluster = source.fetch_cluster()?;
                let (view, _) = View::new(cluster::PARTITION_COLUMNS, &saved.partitions);
                let partitions = cluster.sorted_partitions(&view, "");
                slurm::render_plain(
                    &view.names(cluster::PARTITION_COLUMNS),
                    &view.rows(cluster::PARTITION_COLUMNS, &partitions, &cluster),
                )
            }
        };
        print!("{table}");
        return Ok(());
    }
    tui::run(source, cli.tab, cli.since, !cli.no_mouse, path)
}

/// `30m`, `24h` or `7d` in seconds; a bare `0` is allowed.
fn parse_age(s: &str) -> Result<u64, String> {
    if s == "0" {
        return Ok(0);
    }
    let unit = match s.chars().last() {
        Some('m') => 60,
        Some('h') => 3600,
        Some('d') => 86400,
        _ => return Err("use a number with m, h or d, like 24h".into()),
    };
    let n: u64 = s[..s.len() - 1]
        .parse()
        .map_err(|_| format!("not a number: {}", &s[..s.len() - 1]))?;
    Ok(n * unit)
}

#[cfg(test)]
mod tests {
    use super::parse_age;

    #[test]
    fn ages() {
        assert_eq!(parse_age("0"), Ok(0));
        assert_eq!(parse_age("30m"), Ok(1800));
        assert_eq!(parse_age("24h"), Ok(86400));
        assert_eq!(parse_age("7d"), Ok(604800));
        assert!(parse_age("24").is_err());
        assert!(parse_age("xh").is_err());
    }
}
