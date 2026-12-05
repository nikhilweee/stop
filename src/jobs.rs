//! `squeue --me --json`: the jobs table and the details panel for one job.

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::slurm::{
    Message, Meta, Rows, SlurmNum, check_errors, fmt_minutes, fmt_secs, fmt_time, fmt_wall, now_or,
};

pub const COLUMNS: [&str; 9] = [
    "JobID",
    "Name",
    "Partition",
    "State",
    "Submit",
    "Elapsed/Reason",
    "TimeLimit",
    "Nodes",
    "GPUs",
];

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Squeue {
    pub jobs: Vec<Job>,
    pub last_update: SlurmNum,
    pub meta: Meta,
    pub errors: Vec<Message>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Job {
    pub job_id: u64,
    pub array_job_id: SlurmNum,
    pub array_task_id: SlurmNum,
    pub array_task_string: String,
    pub name: String,
    pub user_name: String,
    pub account: String,
    pub qos: String,
    pub partition: String,
    pub job_state: Vec<String>,
    pub state_reason: String,
    pub submit_time: SlurmNum,
    /// Actual start when running; Slurm's estimate when pending.
    pub start_time: SlurmNum,
    pub end_time: SlurmNum,
    /// Minutes.
    pub time_limit: SlurmNum,
    pub nodes: String,
    pub node_count: SlurmNum,
    pub tres_per_node: String,
    pub tres_req_str: String,
    pub tres_alloc_str: String,
    pub current_working_directory: String,
    /// Batch script path; empty for `--wrap` jobs.
    pub command: String,
    pub submit_line: String,
    pub stdout_expanded: String,
    pub stderr_expanded: String,
    /// Exit code or signal, from sacct; squeue only lists jobs that have not ended.
    #[serde(skip)]
    pub exit: String,
}

/// States a job never leaves. sacct reports these; squeue drops them shortly after.
const ENDED: [&str; 10] = [
    "COMPLETED",
    "FAILED",
    "CANCELLED",
    "TIMEOUT",
    "OUT_OF_MEMORY",
    "NODE_FAIL",
    "PREEMPTED",
    "BOOT_FAIL",
    "DEADLINE",
    "REVOKED",
];

impl Job {
    pub fn state(&self) -> &str {
        self.job_state.first().map_or("UNKNOWN", String::as_str)
    }

    pub fn is_running(&self) -> bool {
        self.state() == "RUNNING"
    }

    pub fn is_pending(&self) -> bool {
        self.state() == "PENDING"
    }

    pub fn is_done(&self) -> bool {
        ENDED.contains(&self.state())
    }

    /// `123_4` for array tasks, `123_[1-10]` for a pending array, else the plain id.
    pub fn id(&self) -> String {
        match self.array_job_id.value().filter(|&a| a > 0) {
            Some(array) => match self.array_task_id.value() {
                Some(task) => format!("{array}_{task}"),
                None => format!("{array}_[{}]", self.array_task_string),
            },
            None => self.job_id.to_string(),
        }
    }

    fn tres(&self) -> &str {
        if self.tres_alloc_str.is_empty() {
            &self.tres_req_str
        } else {
            &self.tres_alloc_str
        }
    }

    /// Total GPUs, preferring the aggregate TRES strings over the per-node request.
    pub fn gpus(&self) -> String {
        let mut total = None;
        let mut typed = None;
        for kv in self.tres().split(',') {
            let Some((key, val)) = kv.split_once('=') else {
                continue;
            };
            if key == "gres/gpu" {
                total = val.parse::<u64>().ok();
            } else if let Some(kind) = key.strip_prefix("gres/gpu:") {
                typed = Some(kind.to_string());
            }
        }
        let total = total.or_else(|| {
            // e.g. "gres/gpu:h100:2" or "gres:gpu:2"; a missing count means 1.
            let spec = self.tres_per_node.split(',').find(|s| s.contains("gpu"))?;
            let per_node = spec.rsplit(':').next()?.parse().unwrap_or(1);
            Some(per_node * self.node_count.value().unwrap_or(1).max(1) as u64)
        });
        match (total, typed) {
            (Some(n), Some(kind)) => format!("{n} {kind}"),
            (Some(n), None) => n.to_string(),
            _ => String::new(),
        }
    }

    fn nodes(&self) -> String {
        if self.nodes.is_empty() {
            self.node_count
                .value()
                .map_or_else(String::new, |n| n.to_string())
        } else {
            self.nodes.clone()
        }
    }

    /// Run time so far, or in total once the job has ended.
    fn elapsed(&self, now: i64) -> Option<i64> {
        let start = self.start_time.value()?;
        let end = if self.is_running() {
            now
        } else if self.is_done() {
            self.end_time.value()?
        } else {
            return None;
        };
        Some((end - start).max(0))
    }

    fn row(&self, now: i64) -> Vec<String> {
        vec![
            self.id(),
            self.name.clone(),
            self.partition.clone(),
            self.state().to_string(),
            fmt_wall(self.submit_time).unwrap_or_else(|| "-".to_string()),
            match self.elapsed(now) {
                Some(secs) => fmt_secs(secs),
                // Cancelled before it started.
                None if self.is_done() => "-".to_string(),
                None => self.state_reason.clone(),
            },
            fmt_minutes(self.time_limit),
            self.nodes(),
            self.gpus(),
        ]
    }
}

/// Label/value pairs for the details panel, grouped by where they are drawn.
pub struct Details {
    /// Three short columns: times with durations, resources, then job, state and nodes.
    pub cols: [Vec<(&'static str, String)>; 3],
    /// Paths and commands that need the full width.
    pub wide: Vec<(&'static str, String)>,
}

/// `1 node · 16 CPU · 128G` and `2 h100` from the TRES string, `-` for whatever is absent.
fn resources(job: &Job) -> [String; 2] {
    let (mut nodes, mut cpus, mut mem) = (None, None, None);
    for kv in job.tres().split(',') {
        match kv.split_once('=') {
            Some(("node", n)) => nodes = n.parse::<i64>().ok(),
            Some(("cpu", n)) => cpus = Some(format!("{n} CPU")),
            Some(("mem", m)) => mem = Some(fmt_mem(m)),
            _ => {}
        }
    }
    let nodes = nodes
        .or(job.node_count.value())
        .map(|n| format!("{n} node{}", if n == 1 { "" } else { "s" }));
    let parts: Vec<String> = [nodes, cpus, mem].into_iter().flatten().collect();
    let dash = |s: String| if s.is_empty() { "-".to_string() } else { s };
    [dash(parts.join(" · ")), dash(job.gpus())]
}

/// Slurm memory like `32768M` or `1.5T` in whole gigabytes when that is exact enough.
fn fmt_mem(m: &str) -> String {
    let (n, unit) = m.split_at(m.len().saturating_sub(1));
    let mb = match (n.parse::<f64>(), unit) {
        (Ok(n), "M") => n,
        (Ok(n), "G") => n * 1024.0,
        (Ok(n), "T") => n * 1024.0 * 1024.0,
        _ => return m.to_string(),
    };
    if mb >= 1024.0 {
        format!("{}G", (mb / 1024.0).round())
    } else {
        format!("{mb}M")
    }
}

/// `~` for the job owner's home under /home, so paths fit the panel.
fn tilde(path: &str, user: &str) -> String {
    if user.is_empty() || !path.starts_with("/home/") {
        return path.to_string();
    }
    let marker = format!("/{user}");
    let mut at = 0;
    for (i, _) in path.match_indices(&marker) {
        let end = i + marker.len();
        if path[end..].is_empty() || path[end..].starts_with('/') {
            at = end;
            break;
        }
    }
    if at == 0 {
        path.to_string()
    } else {
        format!("~{}", &path[at..])
    }
}

/// A log path relative to the workdir when it lives there, else with `~` for home.
fn short_path(path: &str, workdir: &str, user: &str) -> String {
    match path.strip_prefix(workdir).and_then(|p| p.strip_prefix('/')) {
        Some(rel) if !workdir.is_empty() => rel.to_string(),
        _ => tilde(path, user),
    }
}

impl Squeue {
    pub fn parse(json: &str) -> Result<Self> {
        let q: Squeue = serde_json::from_str(json).context("parsing squeue --json output")?;
        check_errors("squeue", &q.errors)?;
        Ok(q)
    }

    /// Running jobs first, then pending, then anything else; by job id within a group.
    pub fn sorted_jobs(&self) -> Vec<&Job> {
        let rank = |j: &Job| {
            if j.is_running() {
                0
            } else if j.is_pending() {
                1
            } else {
                2
            }
        };
        let mut jobs: Vec<&Job> = self.jobs.iter().collect();
        jobs.sort_by_key(|j| (rank(j), j.job_id));
        jobs
    }

    /// The queue, then finished jobs it no longer lists (newest first, as given).
    pub fn with_done<'a>(&'a self, done: &'a [Job]) -> Vec<&'a Job> {
        let mut jobs = self.sorted_jobs();
        let queued: Vec<u64> = jobs.iter().map(|j| j.job_id).collect();
        jobs.extend(done.iter().filter(|j| !queued.contains(&j.job_id)));
        jobs
    }

    pub fn counts(&self) -> (usize, usize) {
        let r = self.jobs.iter().filter(|j| j.is_running()).count();
        let pd = self.jobs.iter().filter(|j| j.is_pending()).count();
        (r, pd)
    }

    /// Times are measured against Slurm's snapshot so fixtures render stably.
    fn now(&self) -> i64 {
        now_or(self.last_update)
    }

    pub fn rows(&self, jobs: &[&Job]) -> Rows {
        let now = self.now();
        jobs.iter().map(|j| j.row(now)).collect()
    }

    pub fn details(&self, job: &Job) -> Details {
        let now = self.now();
        let wall = |t: SlurmNum| fmt_wall(t).unwrap_or_else(|| "-".to_string());
        let since = |from: SlurmNum, to: i64| from.value().map(|f| fmt_secs((to - f).max(0)));
        let waited = || match (job.submit_time.value(), job.start_time.value()) {
            (Some(sub), Some(start)) => format!(" (waited {})", fmt_secs((start - sub).max(0))),
            _ => String::new(),
        };
        let times = if job.is_pending() {
            let waiting =
                since(job.submit_time, now).map_or_else(String::new, |w| format!(" (waiting {w})"));
            vec![
                ("Submit", format!("{}{waiting}", wall(job.submit_time))),
                ("Est. start", fmt_time(job.start_time, now)),
                ("Est. end", fmt_time(job.end_time, now)),
            ]
        } else {
            let ran = job.elapsed(now).map(fmt_secs);
            // Finished jobs have nothing left; running ones count down to their end.
            let left = job
                .end_time
                .value()
                .filter(|_| !job.is_done())
                .map(|e| fmt_secs((e - now).max(0)));
            let end = match (ran, left) {
                (Some(r), Some(l)) => format!("{} (ran {r}, {l} left)", wall(job.end_time)),
                (Some(r), None) => format!("{} (ran {r})", wall(job.end_time)),
                _ => wall(job.end_time),
            };
            vec![
                ("Submit", wall(job.submit_time)),
                ("Start", format!("{}{}", wall(job.start_time), waited())),
                ("End", end),
            ]
        };

        let [nodes_cpu_mem, gpus] = resources(job);
        let resources = vec![
            ("Resources", nodes_cpu_mem),
            ("GPUs", gpus),
            ("Limit", fmt_minutes(job.time_limit)),
        ];

        // The exit code only adds something when the job did not simply succeed; Slurm
        // says "None" when there is no reason to give.
        let state = match (job.exit.as_str(), job.state_reason.as_str()) {
            ("" | "0", "" | "None") => job.state().to_string(),
            ("" | "0", reason) => format!("{} ({reason})", job.state()),
            (sig, _) if sig.starts_with("signal") || sig.starts_with("SIG") => {
                format!("{} ({sig})", job.state())
            }
            (code, _) => format!("{} (exit {code})", job.state()),
        };
        // Names only; the count is in Resources, and a queued job has no nodes yet.
        let nodes = match job.nodes.as_str() {
            "" => "-".to_string(),
            n => n.to_string(),
        };
        let who = vec![
            ("Job", format!("{} {}", job.id(), job.name)),
            ("State", state),
            ("Nodes", nodes),
        ];

        let user = &job.user_name;
        let workdir = &job.current_working_directory;
        let command = if job.command.is_empty() {
            job.submit_line.clone()
        } else {
            short_path(&job.command, workdir, user)
        };
        let out = |p: &str| short_path(p, workdir, user);
        let mut wide = vec![("Workdir", tilde(workdir, user)), ("Command", command)];
        if job.stderr_expanded.is_empty() || job.stderr_expanded == job.stdout_expanded {
            wide.push((
                "Output",
                format!("{} (stdout+stderr)", out(&job.stdout_expanded)),
            ));
        } else {
            wide.push(("Stdout", out(&job.stdout_expanded)));
            wide.push(("Stderr", out(&job.stderr_expanded)));
        }
        Details {
            cols: [times, resources, who],
            wide,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Squeue {
        Squeue::parse(include_str!("../fixtures/squeue.json")).unwrap()
    }

    fn get<'a>(d: &'a Details, key: &str) -> &'a str {
        let mut all = d.cols.iter().flatten().chain(&d.wide);
        &all.find(|(k, _)| *k == key).unwrap().1
    }

    #[test]
    fn parses_fixture() {
        let q = fixture();
        assert_eq!(q.jobs.len(), 4);
        assert_eq!(q.meta.client.user, "alice");
        assert_eq!(q.counts(), (2, 2));
        let ids: Vec<u64> = q.sorted_jobs().iter().map(|j| j.job_id).collect();
        assert_eq!(ids, [4123456, 4123460, 4123501, 4123502]);
    }

    #[test]
    fn row_fields() {
        let q = fixture();
        let rows = q.rows(&q.sorted_jobs());
        // Local time, so only the shape is fixed: `Dec 04 13:18`.
        assert_eq!(rows[0][4].len(), 12, "{}", rows[0][4]);
        assert_eq!(rows[0][5], "1:23:00"); // elapsed vs last_update
        assert_eq!(rows[0][6], "8:00:00");
        assert_eq!(rows[0][8], "2 h100");
        assert_eq!(rows[1][8], "");
        assert_eq!(rows[2][5], "Priority");
        assert_eq!(rows[2][6], "1-00:00:00");
        assert_eq!(rows[3][7], "2");
        assert_eq!(rows[3][8], "4 a100");
    }

    #[test]
    fn running_job_details() {
        let q = fixture();
        let d = q.details(q.sorted_jobs()[0]);
        assert!(get(&d, "Start").ends_with("(waited 9:25)"));
        assert!(get(&d, "End").ends_with("(ran 1:23:00, 6:37:00 left)"));
        assert_eq!(get(&d, "Limit"), "8:00:00");
        assert!(!get(&d, "Submit").contains('('), "no duration on submit");
        assert_eq!(get(&d, "State"), "RUNNING");
        assert_eq!(get(&d, "Nodes"), "node017");
        assert_eq!(get(&d, "Resources"), "1 node · 16 CPU · 128G");
        assert_eq!(get(&d, "GPUs"), "2 h100");
        assert_eq!(get(&d, "Workdir"), "~/projects/isaac");
        assert_eq!(get(&d, "Command"), "train.sbatch");
        assert_eq!(get(&d, "Stdout"), "logs/train-4123456.out");
        assert_eq!(get(&d, "Stderr"), "logs/train-4123456.err");
    }

    #[test]
    fn pending_job_details() {
        let q = fixture();
        let d = q.details(q.sorted_jobs()[3]);
        assert_eq!(get(&d, "Est. start"), "-");
        assert!(get(&d, "Submit").ends_with("(waiting 5:45)"));
        assert_eq!(get(&d, "Limit"), "1:00:00");
        assert_eq!(get(&d, "Resources"), "2 nodes · 32 CPU · 256G");
        assert_eq!(get(&d, "Est. end"), "-");
        assert_eq!(get(&d, "State"), "PENDING (QOSMaxGRESPerUser)");
        assert_eq!(get(&d, "Output"), "slurm-4123502.out (stdout+stderr)");
        assert_eq!(get(&d, "Nodes"), "-");
    }

    #[test]
    fn wrap_jobs_show_submit_line() {
        let q = fixture();
        let d = q.details(q.sorted_jobs()[1]);
        assert!(get(&d, "Command").starts_with("sbatch -p cpu"));
    }

    fn done() -> Vec<Job> {
        crate::sacct::parse(include_str!("../fixtures/sacct.json")).unwrap()
    }

    #[test]
    fn finished_jobs_follow_the_queue() {
        let q = fixture();
        let done = done();
        let ids: Vec<u64> = q.with_done(&done).iter().map(|j| j.job_id).collect();
        assert_eq!(
            ids,
            [
                4123456, 4123460, 4123501, 4123502, 4123420, 4123390, 4123400, 4123380, 4123370
            ]
        );
    }

    #[test]
    fn finished_job_rows_and_details() {
        let q = fixture();
        let done = done();
        let jobs = q.with_done(&done);
        let rows = q.rows(&jobs);
        assert_eq!(rows[4][3], "CANCELLED");
        assert_eq!(rows[4][5], "-", "never started");
        assert_eq!(rows[5][5], "45:00");
        let d = q.details(jobs[5]);
        assert!(get(&d, "Start").ends_with("(waited 1:40)"));
        assert!(
            get(&d, "End").ends_with("(ran 45:00)"),
            "no ago, no time left"
        );
        assert_eq!(get(&d, "Limit"), "2:00:00");
        assert_eq!(
            get(&d, "State"),
            "COMPLETED",
            "exit 0 and reason None are hidden"
        );
        let oom = q.details(jobs[6]);
        assert_eq!(get(&oom, "State"), "OUT_OF_MEMORY (SIGKILL)");
        let failed = q.details(jobs[8]);
        assert_eq!(get(&failed, "State"), "FAILED (exit 1)");
        assert_eq!(get(&failed, "GPUs"), "1 l40s");
    }

    #[test]
    fn short_paths() {
        assert_eq!(tilde("/home/alice", "alice"), "~");
        assert_eq!(tilde("/home/a/alice/x", "alice"), "~/x");
        assert_eq!(tilde("/home/alicex/y", "alice"), "/home/alicex/y");
        assert_eq!(tilde("/scratch/alice/y", "alice"), "/scratch/alice/y");
        assert_eq!(short_path("/w/logs/o.out", "/w", "alice"), "logs/o.out");
        assert_eq!(short_path("/home/alice/o.out", "/w", "alice"), "~/o.out");
    }

    #[test]
    fn memory_sizes() {
        assert_eq!(fmt_mem("32768M"), "32G");
        assert_eq!(fmt_mem("16G"), "16G");
        assert_eq!(fmt_mem("512M"), "512M");
        assert_eq!(fmt_mem("2T"), "2048G");
    }

    #[test]
    fn array_ids() {
        let num = |n| SlurmNum {
            set: true,
            infinite: false,
            number: n,
        };
        let mut job = Job {
            job_id: 11,
            array_job_id: num(10),
            array_task_id: num(3),
            ..Default::default()
        };
        assert_eq!(job.id(), "10_3");
        job.array_task_id = SlurmNum::default();
        job.array_task_string = "1-5".into();
        assert_eq!(job.id(), "10_[1-5]");
    }

    #[test]
    fn gpus_from_tres_per_node_fallback() {
        let job = Job {
            tres_per_node: "gres/gpu:2".into(),
            node_count: SlurmNum {
                set: true,
                infinite: false,
                number: 3,
            },
            ..Default::default()
        };
        assert_eq!(job.gpus(), "6");
    }

    #[test]
    fn parses_empty_squeue() {
        let q = Squeue::parse(include_str!("../fixtures/squeue-empty.json")).unwrap();
        assert!(q.jobs.is_empty());
        assert_eq!(q.meta.slurm.cluster, "demo");
    }
}
