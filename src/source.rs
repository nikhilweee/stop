//! Where Slurm's JSON comes from: local commands, one ssh hop, or fixture files.

use std::{
    collections::HashMap,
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
    logs::{LogTarget, Tail},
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
            // The bundled demo needs no folder name; any other folder is worth showing.
            Source::Fixtures(dir) if dir == Path::new("fixtures") => "fixtures".to_string(),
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

    /// The last `target.bytes` of each log file, cut to whole lines and numbered. A missing
    /// or unreadable file yields its error text instead of failing the whole fetch, since
    /// stdout often exists before stderr. `counts` carries line counts between calls.
    pub fn tail(&self, target: &LogTarget, counts: &mut LineCounts) -> Result<Vec<Tail>> {
        let paths: Vec<&str> = target.files.iter().map(|(_, p)| p.as_str()).collect();
        counts.retain(|p, _| paths.contains(&p.as_str()));
        let from = |p: &str| counts.get(p).map_or(0, |c| c.0);
        let raws: Vec<Result<Raw, String>> = match self {
            Source::Local => paths
                .iter()
                .map(|p| tail_file(Path::new(p), target.bytes, from(p)))
                .collect(),
            // Fixture jobs point at cluster paths; serve their basenames from <dir>/logs.
            Source::Fixtures(dir) => paths
                .iter()
                .map(|p| {
                    let name = Path::new(p).file_name().unwrap_or_default();
                    tail_file(&dir.join("logs").join(name), target.bytes, from(p))
                })
                .collect(),
            Source::Ssh(host) => {
                let script = paths
                    .iter()
                    .map(|p| tail_script(p, target.bytes, from(p)))
                    .collect::<Vec<_>>()
                    .join(&format!("printf '{}'\n", SEPARATOR.replace('\n', "\\n")));
                // Through sh, since the login shell may not be a POSIX one.
                let out = run(Command::new("ssh")
                    .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", host])
                    .arg(format!("sh -c {}", shell_quote(&script))))?;
                out.split(SEPARATOR).map(parse_raw).collect()
            }
        };
        Ok(paths
            .iter()
            .zip(raws)
            .map(|(p, raw)| match raw {
                Ok(raw) => raw.finish(p, counts),
                Err(text) => Tail {
                    text,
                    first_line: None,
                },
            })
            .collect())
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

/// Newlines counted so far per log file: `(offset, newlines before it)`. Kept between
/// refreshes, so only what was written since the last one is read again.
pub type LineCounts = HashMap<String, (u64, u64)>;

/// One file's tail as read, before it is cut to whole lines. The text starts one byte before
/// `start`, so a newline there shows the first line is whole.
struct Raw {
    /// Where the last `bytes` begin.
    start: u64,
    /// Where counting resumed: the cached offset, or 0 if the file shrank.
    from: u64,
    /// Newlines between `from` and the text.
    newlines: u64,
    text: String,
}

impl Raw {
    fn finish(self, path: &str, counts: &mut LineCounts) -> Tail {
        let base = match counts.get(path) {
            Some(&(at, n)) if at == self.from => n,
            _ => 0,
        };
        let before = base + self.newlines;
        counts.insert(path.into(), (self.start.saturating_sub(1), before));
        if self.start == 0 {
            return Tail {
                text: self.text,
                first_line: Some(1),
            };
        }
        // Drop the partial first line, up to and including its newline.
        let text = self.text.split_once('\n').map_or("", |(_, rest)| rest);
        Tail {
            text: text.into(),
            first_line: Some(before + 2),
        }
    }
}

fn tail_file(path: &Path, bytes: u64, from: u64) -> Result<Raw, String> {
    let read = || -> std::io::Result<Raw> {
        let mut file = File::open(path)?;
        let start = file.metadata()?.len().saturating_sub(bytes);
        let at = start.saturating_sub(1);
        let from = if from > at { 0 } else { from };
        file.seek(SeekFrom::Start(from))?;
        let mut newlines = 0;
        let mut chunk = vec![0; 1 << 16];
        let mut counted = (&mut file).take(at - from);
        loop {
            let n = counted.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            newlines += chunk[..n].iter().filter(|&&b| b == b'\n').count() as u64;
        }
        let mut rest = Vec::new();
        file.read_to_end(&mut rest)?;
        Ok(Raw {
            start,
            from,
            newlines,
            text: String::from_utf8_lossy(&rest).into_owned(),
        })
    };
    read().map_err(|e| format!("cannot open {}: {e}", path.display()))
}

/// The same as `tail_file`, on the remote host: a `start from newlines` line, then the text.
fn tail_script(path: &str, bytes: u64, from: u64) -> String {
    let f = shell_quote(path);
    format!(
        "if s=$({{ wc -c < {f}; }} 2>&1); then \
         e=$((s>{bytes}?s-{bytes}:0)); a=$((e>0?e-1:0)); o={from}; [ $o -gt $a ] && o=0; \
         echo $e $o $(tail -c +$((o+1)) -- {f} | head -c $((a-o)) | wc -l); \
         tail -c +$((a+1)) -- {f}; else echo -; echo \"$s\"; fi\n"
    )
}

fn parse_raw(out: &str) -> Result<Raw, String> {
    let (head, text) = out.split_once('\n').unwrap_or((out, ""));
    let nums: Vec<u64> = head
        .split_whitespace()
        .filter_map(|n| n.parse().ok())
        .collect();
    match nums[..] {
        [start, from, newlines] => Ok(Raw {
            start,
            from,
            newlines,
            text: text.into(),
        }),
        _ => Err(text.trim_end().into()),
    }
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
    fn labels_name_the_source() {
        let fixtures = |dir: &str| Source::Fixtures(dir.into()).label();
        assert_eq!(fixtures("fixtures"), "fixtures");
        assert_eq!(fixtures("../demo"), "fixtures ../demo");
        assert_eq!(Source::Ssh("login".into()).label(), "ssh login");
    }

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
        let out = Source::Fixtures("fixtures".into())
            .tail(&target, &mut LineCounts::new())
            .unwrap();
        assert!(out[0].text.contains("saved checkpoint"));
        assert_eq!(out[0].first_line, Some(1));
        assert!(
            out[1]
                .text
                .starts_with("cannot open fixtures/logs/missing.err")
        );
        assert_eq!(out[1].first_line, None);
    }

    /// Reads `path` the local way and through the remote shell script; both must agree.
    fn both_ways(path: &Path, bytes: u64, local: &mut LineCounts, remote: &mut LineCounts) -> Tail {
        let key = path.to_str().unwrap();
        let from = |c: &LineCounts| c.get(key).map_or(0, |c| c.0);
        let a = tail_file(path, bytes, from(local))
            .unwrap()
            .finish(key, local);
        let script = tail_script(key, bytes, from(remote));
        let out = run(Command::new("sh").arg("-c").arg(script)).unwrap();
        let b = parse_raw(&out).unwrap().finish(key, remote);
        assert_eq!(a, b, "local and remote");
        a
    }

    #[test]
    fn tails_are_numbered_by_their_line_in_the_file() {
        let dir = env::temp_dir().join(format!("stop-tail-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("job.out");
        let lines = |r: std::ops::Range<u32>| r.map(|i| format!("line {i}\n")).collect::<String>();
        let (mut local, mut remote) = (LineCounts::new(), LineCounts::new());

        fs::write(&path, lines(1..4)).unwrap();
        let tail = both_ways(&path, 1024, &mut local, &mut remote);
        assert_eq!(
            (tail.first_line, tail.text.as_str()),
            (Some(1), "line 1\nline 2\nline 3\n")
        );

        // "line 1000\n" is 10 bytes: the last 25 cut into line 998, which is dropped.
        fs::write(&path, lines(1..1001)).unwrap();
        let tail = both_ways(&path, 25, &mut local, &mut remote);
        assert_eq!(
            (tail.first_line, tail.text.as_str()),
            (Some(999), "line 999\nline 1000\n")
        );

        // Appending counts only the new bytes, from where the last count stopped.
        let mut text = lines(1..1001);
        text += &lines(1001..1003);
        fs::write(&path, &text).unwrap();
        let tail = both_ways(&path, 15, &mut local, &mut remote);
        assert_eq!(
            (tail.first_line, tail.text.as_str()),
            (Some(1002), "line 1002\n")
        );

        // A tail that starts right after a newline keeps that whole line.
        let tail = both_ways(&path, 30, &mut local, &mut remote);
        assert_eq!(tail.first_line, Some(1000));
        assert!(tail.text.starts_with("line 1000\n"), "{}", tail.text);

        // A file that shrank is counted again from its start.
        fs::write(&path, lines(1..6)).unwrap();
        let tail = both_ways(&path, 10, &mut local, &mut remote);
        assert_eq!((tail.first_line, tail.text.as_str()), (Some(5), "line 5\n"));
        fs::remove_dir_all(&dir).unwrap();
    }
}
