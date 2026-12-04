//! `squeue --me --json`: the jobs table and the details panel for one job.

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::slurm::{
    Message, Meta, Rows, SlurmNum, check_errors, fmt_minutes, fmt_secs, fmt_time, now_or,
};

pub const COLUMNS: [&str; 8] = [
    "JobID",
    "Name",
    "Partition",
    "State",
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
}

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

    fn elapsed(&self, now: i64) -> Option<i64> {
        let start = self.start_time.value().filter(|_| self.is_running())?;
        Some((now - start).max(0))
    }

    fn row(&self, now: i64) -> Vec<String> {
        vec![
            self.id(),
            self.name.clone(),
            self.partition.clone(),
            self.state().to_string(),
            self.elapsed(now)
                .map_or_else(|| self.state_reason.clone(), fmt_secs),
            fmt_minutes(self.time_limit),
            self.nodes(),
            self.gpus(),
        ]
    }
}

/// Label/value pairs for the details panel, grouped by where they are drawn.
pub struct Details {
    pub left: Vec<(&'static str, String)>,
    pub right: Vec<(&'static str, String)>,
    /// Paths and commands that need the full width.
    pub wide: Vec<(&'static str, String)>,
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

    pub fn counts(&self) -> (usize, usize) {
        let r = self.jobs.iter().filter(|j| j.is_running()).count();
        let pd = self.jobs.iter().filter(|j| j.is_pending()).count();
        (r, pd)
    }

    /// Times are measured against Slurm's snapshot so fixtures render stably.
    fn now(&self) -> i64 {
        now_or(self.last_update)
    }

    pub fn rows(&self) -> Rows {
        let now = self.now();
        self.sorted_jobs().iter().map(|j| j.row(now)).collect()
    }

    pub fn details(&self, job: &Job) -> Details {
        let now = self.now();
        let pending = job.is_pending();
        let (start, end) = if pending {
            ("Est. start", "Est. end")
        } else {
            ("Start", "End")
        };
        let mut left = vec![
            ("Submit", fmt_time(job.submit_time, now)),
            (start, fmt_time(job.start_time, now)),
            (end, fmt_time(job.end_time, now)),
        ];
        if let Some(elapsed) = job.elapsed(now) {
            let remaining = job
                .end_time
                .value()
                .map(|e| e - now)
                .or_else(|| job.time_limit.value().map(|m| m * 60 - elapsed));
            left.push(("Elapsed", fmt_secs(elapsed)));
            left.push((
                "Remaining",
                remaining.map_or("-".to_string(), |r| fmt_secs(r.max(0))),
            ));
        } else if let Some(submit) = job.submit_time.value().filter(|_| pending) {
            left.push(("Waiting", fmt_secs((now - submit).max(0))));
            left.push(("TimeLimit", fmt_minutes(job.time_limit)));
        }

        let right = vec![
            ("Job", format!("{} {}", job.id(), job.name)),
            ("State", format!("{} ({})", job.state(), job.state_reason)),
            ("Account", format!("{} / {}", job.account, job.qos)),
            ("Nodes", job.nodes()),
            ("TRES", job.tres().to_string()),
        ];

        let command = if job.command.is_empty() {
            &job.submit_line
        } else {
            &job.command
        };
        let stderr = if job.stderr_expanded.is_empty() {
            "(same as stdout)".to_string()
        } else {
            job.stderr_expanded.clone()
        };
        let wide = vec![
            ("Workdir", job.current_working_directory.clone()),
            ("Command", command.clone()),
            ("Stdout", job.stdout_expanded.clone()),
            ("Stderr", stderr),
        ];
        Details { left, right, wide }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Squeue {
        Squeue::parse(include_str!("../fixtures/squeue.json")).unwrap()
    }

    fn get<'a>(pairs: &'a [(&str, String)], key: &str) -> &'a str {
        &pairs.iter().find(|(k, _)| *k == key).unwrap().1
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
        let rows = fixture().rows();
        assert_eq!(rows[0][4], "1:23:00"); // elapsed vs last_update
        assert_eq!(rows[0][5], "8:00:00");
        assert_eq!(rows[0][7], "2 h100");
        assert_eq!(rows[1][7], "");
        assert_eq!(rows[2][4], "Priority");
        assert_eq!(rows[2][5], "1-00:00:00");
        assert_eq!(rows[3][6], "2");
        assert_eq!(rows[3][7], "4 a100");
    }

    #[test]
    fn running_job_details() {
        let q = fixture();
        let d = q.details(q.sorted_jobs()[0]);
        assert_eq!(get(&d.left, "Elapsed"), "1:23:00");
        assert_eq!(get(&d.left, "Remaining"), "6:37:00");
        assert!(get(&d.left, "Start").ends_with("(1:23:00 ago)"));
        assert_eq!(get(&d.right, "Account"), "research / normal");
        assert!(get(&d.wide, "Command").ends_with("train.sbatch"));
        assert!(get(&d.wide, "Stderr").ends_with("train-4123456.err"));
    }

    #[test]
    fn pending_job_details() {
        let q = fixture();
        let d = q.details(q.sorted_jobs()[3]);
        assert_eq!(get(&d.left, "Est. start"), "-");
        assert_eq!(get(&d.left, "Waiting"), "5:45");
        assert_eq!(get(&d.right, "State"), "PENDING (QOSMaxGRESPerUser)");
        assert_eq!(get(&d.wide, "Stderr"), "(same as stdout)");
    }

    #[test]
    fn wrap_jobs_show_submit_line() {
        let q = fixture();
        let d = q.details(q.sorted_jobs()[1]);
        assert!(get(&d.wide, "Command").starts_with("sbatch -p cpu"));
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
