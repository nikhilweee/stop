//! Tailing a job's stdout/stderr files for the Logs view.

use crate::jobs::Job;

/// Bytes read from the end of each log file per refresh.
pub const TAIL_BYTES: u64 = 64 * 1024;

/// Which files to tail, and for which job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogTarget {
    pub job_id: u64,
    /// `(label, path)`, stdout first.
    pub files: Vec<(&'static str, String)>,
}

impl LogTarget {
    /// Stdout, plus stderr when it goes to a separate file. None until the job has started,
    /// because Slurm only creates the files then.
    pub fn for_job(job: &Job) -> Option<Self> {
        if job.is_pending() {
            return None;
        }
        let mut files = Vec::new();
        if !job.stdout_expanded.is_empty() {
            files.push(("stdout", job.stdout_expanded.clone()));
        }
        if !job.stderr_expanded.is_empty() && job.stderr_expanded != job.stdout_expanded {
            files.push(("stderr", job.stderr_expanded.clone()));
        }
        (!files.is_empty()).then_some(Self {
            job_id: job.job_id,
            files,
        })
    }
}

/// Tail of one file, cleaned up for display.
pub struct Section {
    pub label: &'static str,
    pub lines: Vec<String>,
}

pub struct Logs {
    pub sections: Vec<Section>,
}

impl Logs {
    pub fn new(target: &LogTarget, contents: Vec<String>) -> Self {
        let sections = target
            .files
            .iter()
            .zip(contents)
            .map(|((label, _), text)| Section {
                label,
                lines: clean(&text),
            })
            .collect();
        Self { sections }
    }
}

/// Splits a tail into displayable lines: drops the partial first line of a cut-off tail,
/// keeps only the last redraw of `\r` progress bars, and strips ANSI escapes and controls.
pub fn clean(text: &str) -> Vec<String> {
    let text = if text.len() as u64 >= TAIL_BYTES {
        text.split_once('\n').map_or("", |(_, rest)| rest)
    } else {
        text
    };
    text.lines()
        .map(|line| {
            let line = line
                .split('\r')
                .rfind(|s| !s.is_empty())
                .unwrap_or_default();
            strip_ansi(line)
        })
        .collect()
}

fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                // CSI: ESC [ params final-byte
                if chars.next_if_eq(&'[').is_some() {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
            }
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_progress_bars_and_colors() {
        let text = "epoch 1\r 10%\r 50%\r100%\n\x1b[32mok\x1b[0m\tdone\n";
        assert_eq!(clean(text), ["100%", "ok    done"]);
    }

    #[test]
    fn drops_partial_first_line_of_full_tail() {
        let mut text = "partial".to_string();
        text.push('\n');
        text.push_str(&"x".repeat(TAIL_BYTES as usize));
        let lines = clean(&text);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with('x'));
    }

    #[test]
    fn targets_skip_pending_and_shared_stderr() {
        let job = Job {
            job_id: 7,
            job_state: vec!["RUNNING".into()],
            stdout_expanded: "/o".into(),
            stderr_expanded: "/o".into(),
            ..Default::default()
        };
        let target = LogTarget::for_job(&job).unwrap();
        assert_eq!(target.files, [("stdout", "/o".to_string())]);
        let pending = Job {
            job_state: vec!["PENDING".into()],
            ..job
        };
        assert!(LogTarget::for_job(&pending).is_none());
    }
}
