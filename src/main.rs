mod cluster;
mod jobs;
mod logs;
mod sacct;
mod slurm;
mod source;
mod tui;

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;

use source::Source;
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
    if cli.once {
        let table = match cli.tab {
            Tab::Jobs => {
                let queue = source.fetch_jobs()?;
                let done = match cli.since {
                    0 => Vec::new(),
                    secs => source.fetch_done(secs)?,
                };
                slurm::render_plain(&jobs::COLUMNS, &queue.rows(&queue.with_done(&done)))
            }
            Tab::Cluster => slurm::render_plain(
                &cluster::PARTITION_COLUMNS,
                &source.fetch_cluster()?.partition_rows(),
            ),
        };
        print!("{table}");
        return Ok(());
    }
    tui::run(source, cli.tab, cli.since, !cli.no_mouse)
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
