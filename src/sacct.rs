//! `sacct -X --json`: recently finished jobs, converted to the same `Job` the queue uses
//! so the table, details and logs work unchanged.

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::{
    jobs::Job,
    slurm::{Message, SlurmNum, check_errors},
};

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Sacct {
    jobs: Vec<Record>,
    errors: Vec<Message>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Record {
    job_id: u64,
    name: String,
    user: String,
    account: String,
    qos: String,
    partition: String,
    state: State,
    exit_code: ExitCode,
    time: Times,
    nodes: String,
    tres: Tres,
    working_directory: String,
    submit_line: String,
    stdout_expanded: String,
    stderr_expanded: String,
    array: Array,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct State {
    current: Vec<String>,
    reason: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ExitCode {
    status: Vec<String>,
    return_code: SlurmNum,
    signal: Signal,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Signal {
    id: SlurmNum,
    name: String,
}

/// sacct gives plain epoch seconds here, unlike squeue's wrapped numbers.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Times {
    submission: i64,
    start: i64,
    end: i64,
    /// Minutes.
    limit: SlurmNum,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Tres {
    allocated: Vec<TresItem>,
    requested: Vec<TresItem>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct TresItem {
    #[serde(rename = "type")]
    kind: String,
    name: String,
    count: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Array {
    job_id: i64,
    task_id: SlurmNum,
    task: String,
}

/// Wraps an epoch time; 0 and Slurm's NO_VAL (`4294967294` for never-started jobs) are unset.
fn at(t: i64) -> SlurmNum {
    SlurmNum {
        set: t > 0 && t < 0xFFFF_FFF0,
        infinite: false,
        number: t,
    }
}

/// `cpu=8,mem=32768M,node=1,gres/gpu:a100=2`, the squeue TRES string format.
fn tres_str(items: &[TresItem]) -> String {
    items
        .iter()
        .map(|t| {
            let key = if t.name.is_empty() {
                t.kind.clone()
            } else {
                format!("{}/{}", t.kind, t.name)
            };
            let unit = if t.kind == "mem" { "M" } else { "" };
            format!("{key}={}{unit}", t.count)
        })
        .collect::<Vec<_>>()
        .join(",")
}

impl ExitCode {
    fn text(&self) -> String {
        if self.status.iter().any(|s| s == "SIGNALED") {
            let id = self.signal.id.value().unwrap_or(0).to_string();
            // Some clusters fill `name` with the number itself.
            match self.signal.name.as_str() {
                "" => format!("signal {id}"),
                name if name == id => format!("signal {id}"),
                name => format!("SIG{name}"),
            }
        } else {
            self.return_code
                .value()
                .map_or_else(String::new, |c| c.to_string())
        }
    }
}

impl From<Record> for Job {
    fn from(r: Record) -> Self {
        let nodes = r
            .tres
            .allocated
            .iter()
            .find(|t| t.kind == "node")
            .map_or(0, |t| t.count);
        Job {
            job_id: r.job_id,
            array_job_id: at(r.array.job_id),
            array_task_id: r.array.task_id,
            array_task_string: r.array.task,
            name: r.name,
            user_name: r.user,
            account: r.account,
            qos: r.qos,
            partition: r.partition,
            job_state: r.state.current,
            state_reason: r.state.reason,
            submit_time: at(r.time.submission),
            start_time: at(r.time.start),
            end_time: at(r.time.end),
            time_limit: r.time.limit,
            // sacct's placeholder for jobs that never got nodes.
            nodes: if r.nodes == "None assigned" {
                String::new()
            } else {
                r.nodes
            },
            node_count: at(nodes),
            tres_req_str: tres_str(&r.tres.requested),
            tres_alloc_str: tres_str(&r.tres.allocated),
            current_working_directory: r.working_directory,
            submit_line: r.submit_line,
            stdout_expanded: r.stdout_expanded,
            stderr_expanded: r.stderr_expanded,
            exit: r.exit_code.text(),
            ..Default::default()
        }
    }
}

/// Finished jobs, newest end first. sacct also lists queued jobs; squeue owns those.
pub fn parse(json: &str) -> Result<Vec<Job>> {
    let s: Sacct = serde_json::from_str(json).context("parsing sacct --json output")?;
    check_errors("sacct", &s.errors)?;
    let mut jobs: Vec<Job> = s
        .jobs
        .into_iter()
        .map(Job::from)
        .filter(Job::is_done)
        .collect();
    jobs.sort_by_key(|j| std::cmp::Reverse(j.end_time.number));
    Ok(jobs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<Job> {
        parse(include_str!("../fixtures/sacct.json")).unwrap()
    }

    #[test]
    fn keeps_only_finished_jobs_newest_first() {
        let ids: Vec<u64> = fixture().iter().map(|j| j.job_id).collect();
        assert_eq!(ids, [4123420, 4123390, 4123400, 4123380, 4123370]);
    }

    #[test]
    fn converts_fields() {
        let jobs = fixture();
        let eval = jobs.iter().find(|j| j.job_id == 4123390).unwrap();
        assert_eq!(eval.state(), "COMPLETED");
        assert_eq!(eval.exit, "0");
        assert_eq!(eval.gpus(), "4 a100");
        assert!(eval.tres_alloc_str.contains("mem=262144M"));
        let oom = jobs.iter().find(|j| j.job_id == 4123400).unwrap();
        assert_eq!(oom.exit, "SIGKILL");
        let cancelled = jobs.iter().find(|j| j.job_id == 4123420).unwrap();
        assert_eq!(cancelled.start_time.value(), None, "NO_VAL start");
        assert_eq!(cancelled.nodes, "");
    }

    #[test]
    fn exit_codes() {
        let code = |status: &str, rc, sig: i64, name: &str| ExitCode {
            status: vec![status.into()],
            return_code: at(rc),
            signal: Signal {
                id: SlurmNum {
                    set: true,
                    infinite: false,
                    number: sig,
                },
                name: name.into(),
            },
        };
        assert_eq!(code("ERROR", 2, 0, "").text(), "2");
        assert_eq!(code("SIGNALED", 0, 15, "").text(), "signal 15");
        assert_eq!(code("SIGNALED", 0, 125, "125").text(), "signal 125");
    }
}
