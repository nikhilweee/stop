mod cluster;
mod jobs;
mod logs;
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

    /// Read squeue.json, partitions.json and nodes.json from this directory.
    #[arg(long, value_name = "DIR")]
    fixtures: Option<PathBuf>,

    /// Tab to open on.
    #[arg(long, value_enum, default_value = "jobs")]
    tab: Tab,

    /// Print the tab's main table once as plain text and exit.
    #[arg(long)]
    once: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let source = Source::choose(cli.ssh, cli.fixtures)?;
    if cli.once {
        let table = match cli.tab {
            Tab::Jobs => slurm::render_plain(&jobs::COLUMNS, &source.fetch_jobs()?.rows()),
            Tab::Cluster => slurm::render_plain(
                &cluster::PARTITION_COLUMNS,
                &source.fetch_cluster()?.partition_rows(),
            ),
        };
        print!("{table}");
        return Ok(());
    }
    tui::run(source, cli.tab)
}
