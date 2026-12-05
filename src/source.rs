//! Where Slurm's JSON comes from: local commands, one ssh hop, or fixture files.

use std::{
    env,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};

use crate::{
    cluster::Cluster,
    jobs::{Job, Squeue},
    logs::LogTarget,
    sacct,
};

/// Host to ssh into when `squeue` is not on `PATH` and no flag is given.
pub const SSH_HOST_ENV: &str = "STOP_SSH_HOST";

/// Printed between outputs when several commands share one ssh session.
const SEPARATOR: &str = "\n@@stop-separator@@\n";

#[derive(Debug, Clone, Copy)]
enum Query {
    Jobs,
    /// Jobs that ended in the last this many seconds.
    Done(u64),
    Partitions,
    Nodes,
}

impl Query {
    fn argv(self) -> Vec<String> {
        let argv: &[&str] = match self {
            Query::Jobs => &["squeue", "--me", "--json"],
            // -X: one line per job, not per step. sacct reads seconds when no unit is given.
            Query::Done(secs) => {
                return ["sacct", "-X", "--json", "-S", &format!("now-{secs}")]
                    .map(String::from)
                    .to_vec();
            }
            Query::Partitions => &["scontrol", "show", "partitions", "--json"],
            Query::Nodes => &["scontrol", "show", "nodes", "--json"],
        };
        argv.iter().map(|s| s.to_string()).collect()
    }

    fn fixture(self) -> &'static str {
        match self {
            Query::Jobs => "squeue.json",
            Query::Done(_) => "sacct.json",
            Query::Partitions => "partitions.json",
            Query::Nodes => "nodes.json",
        }
    }
}

#[derive(Debug, Clone)]
pub enum Source {
    Local,
    Ssh(String),
    Fixtures(PathBuf),
}

impl Source {
    /// Explicit flags win; otherwise local `squeue` if present, else `$STOP_SSH_HOST`.
    pub fn choose(ssh: Option<String>, fixtures: Option<PathBuf>) -> Result<Self> {
        Ok(match (ssh, fixtures) {
            (_, Some(dir)) => Source::Fixtures(dir),
            (Some(host), None) => Source::Ssh(host),
            (None, None) if on_path("squeue") => Source::Local,
            (None, None) => match env::var(SSH_HOST_ENV) {
                Ok(host) if !host.is_empty() => Source::Ssh(host),
                _ => bail!("squeue is not on PATH; pass --ssh <host> or set {SSH_HOST_ENV}"),
            },
        })
    }

    pub fn label(&self) -> String {
        match self {
            Source::Local => "local".to_string(),
            Source::Ssh(host) => format!("ssh {host}"),
            Source::Fixtures(dir) => format!("fixtures {}", dir.display()),
        }
    }

    pub fn fetch_jobs(&self) -> Result<Squeue> {
        let [json] = self.query([Query::Jobs])?;
        Squeue::parse(&json)
    }

    /// Jobs that ended within `secs`, newest first.
    pub fn fetch_done(&self, secs: u64) -> Result<Vec<Job>> {
        let [json] = self.query([Query::Done(secs)])?;
        sacct::parse(&json)
    }

    pub fn fetch_cluster(&self) -> Result<Cluster> {
        let [partitions, nodes] = self.query([Query::Partitions, Query::Nodes])?;
        Cluster::parse(&partitions, &nodes)
    }

    /// The last `target.bytes` of each log file. A missing or unreadable file yields its error
    /// text instead of failing the whole fetch, since stdout often exists before stderr.
    pub fn tail(&self, target: &LogTarget) -> Result<Vec<String>> {
        let paths = target.files.iter().map(|(_, p)| p.as_str());
        match self {
            Source::Local => Ok(paths
                .map(|p| tail_file(Path::new(p), target.bytes))
                .collect()),
            // Fixture jobs point at cluster paths; serve their basenames from <dir>/logs.
            Source::Fixtures(dir) => Ok(paths
                .map(|p| {
                    let name = Path::new(p).file_name().unwrap_or_default();
                    tail_file(&dir.join("logs").join(name), target.bytes)
                })
                .collect()),
            Source::Ssh(host) => {
                let remote = paths
                    .map(|p| {
                        let bytes = target.bytes;
                        format!("tail -c {bytes} -- {} 2>&1 || true", shell_quote(p))
                    })
                    .collect::<Vec<_>>()
                    .join(&format!(
                        " ; printf '{}' ; ",
                        SEPARATOR.replace('\n', "\\n")
                    ));
                // `tail` errors are part of the output, so only ssh itself can fail here.
                let out = run(Command::new("ssh")
                    .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", host])
                    .arg(remote))?;
                Ok(out.split(SEPARATOR).map(String::from).collect())
            }
        }
    }

    /// Runs the queries, sharing one ssh round trip when remote.
    fn query<const N: usize>(&self, queries: [Query; N]) -> Result<[String; N]> {
        let outputs: Vec<String> = match self {
            Source::Fixtures(dir) => queries
                .iter()
                .map(|q| {
                    let path = dir.join(q.fixture());
                    fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
                })
                .collect::<Result<_>>()?,
            Source::Local => queries
                .iter()
                .map(|q| {
                    let argv = q.argv();
                    run(Command::new(&argv[0]).args(&argv[1..]))
                })
                .collect::<Result<_>>()?,
            Source::Ssh(host) => {
                let remote = queries
                    .iter()
                    .map(|q| q.argv().join(" "))
                    .collect::<Vec<_>>()
                    .join(&format!(
                        " && printf '{}' && ",
                        SEPARATOR.replace('\n', "\\n")
                    ));
                let out = run(Command::new("ssh")
                    .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", host])
                    .arg(remote))?;
                out.split(SEPARATOR).map(String::from).collect()
            }
        };
        outputs
            .try_into()
            .map_err(|v: Vec<String>| anyhow::anyhow!("expected {N} outputs, got {}", v.len()))
    }
}

fn run(cmd: &mut Command) -> Result<String> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    let out = cmd.output().with_context(|| format!("running {program}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = stderr.trim().lines().last().unwrap_or("no stderr");
        bail!("{program} failed ({}): {msg}", out.status);
    }
    // A byte-count tail can start mid-character.
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn tail_file(path: &Path, tail: u64) -> String {
    let read = || -> std::io::Result<String> {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        file.seek(SeekFrom::Start(len.saturating_sub(tail)))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    read().unwrap_or_else(|e| format!("cannot open {}: {e}", path.display()))
}

/// Single-quotes a path for the remote shell.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn on_path(bin: &str) -> bool {
    env::var_os("PATH")
        .is_some_and(|paths| env::split_paths(&paths).any(|dir| dir.join(bin).is_file()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_paths_for_the_remote_shell() {
        assert_eq!(shell_quote("/a b/it's.out"), r"'/a b/it'\''s.out'");
    }

    #[test]
    fn fixture_logs_resolve_by_basename() {
        let target = LogTarget {
            job_id: 1,
            bytes: crate::logs::TAIL_BYTES,
            files: vec![
                ("stdout", "/home/x/logs/train-4123456.out".into()),
                ("stderr", "/home/x/missing.err".into()),
            ],
        };
        let out = Source::Fixtures("fixtures".into()).tail(&target).unwrap();
        assert!(out[0].contains("saved checkpoint"));
        assert!(out[1].starts_with("cannot open fixtures/logs/missing.err"));
    }
}
