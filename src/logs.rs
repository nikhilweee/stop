//! Tailing a job's stdout/stderr files, for the Details panel and the full-screen view.

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

use crate::jobs::Job;

/// Bytes read from the end of each log file per refresh in the Details panel.
pub const TAIL_BYTES: u64 = 64 * 1024;
/// The full-screen view has room for, and is opened to read, much more.
pub const FULL_TAIL_BYTES: u64 = 1024 * 1024;

/// Which files to tail, and for which job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogTarget {
    pub job_id: u64,
    /// `(label, path)`, stdout first.
    pub files: Vec<(&'static str, String)>,
    /// How much of the end of each file to read.
    pub bytes: u64,
}

impl LogTarget {
    /// Stdout, plus stderr when it goes to a separate file. None until the job has started,
    /// because Slurm only creates the files then; a job cancelled while queued never does.
    pub fn for_job(job: &Job, bytes: u64) -> Option<Self> {
        if job.is_pending() || job.start_time.value().is_none() {
            return None;
        }
        let mut files = Vec::new();
        if !job.stdout_expanded.is_empty() {
            files.push(("Logs", job.stdout_expanded.clone()));
        }
        if !job.stderr_expanded.is_empty() && job.stderr_expanded != job.stdout_expanded {
            files.push(("Stderr", job.stderr_expanded.clone()));
        }
        (!files.is_empty()).then_some(Self {
            job_id: job.job_id,
            files,
            bytes,
        })
    }
}

/// Tail of one file, ready to draw.
pub struct Section {
    pub label: &'static str,
    /// Progress redraws collapsed and ANSI colors turned into styles.
    pub lines: Vec<Line<'static>>,
    /// Every byte shown, control characters as `^[`-style escapes.
    pub verbatim: Vec<Line<'static>>,
}

impl Section {
    /// Rendered lines, or with control characters spelled out.
    pub fn shown(&self, verbatim: bool) -> &[Line<'static>] {
        if verbatim {
            &self.verbatim
        } else {
            &self.lines
        }
    }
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
            .map(|((label, _), text)| {
                let text = whole_lines(&text, target.bytes);
                Section {
                    label,
                    lines: styled(text),
                    verbatim: text.lines().map(|l| Line::from(verbatim(l))).collect(),
                }
            })
            .collect();
        Self { sections }
    }
}

/// Drops the partial first line of a tail that was cut off at `bytes`.
fn whole_lines(text: &str, bytes: u64) -> &str {
    if text.len() as u64 >= bytes {
        text.split_once('\n').map_or("", |(_, rest)| rest)
    } else {
        text
    }
}

/// Lines as a terminal would leave them: only the last redraw of a `\r` progress bar, with
/// ANSI colors as styles. Styles carry across lines like they do in a terminal.
pub fn styled(text: &str) -> Vec<Line<'static>> {
    let mut style = Style::new();
    text.lines()
        .map(|line| {
            let line = line
                .split('\r')
                .rfind(|s| !s.is_empty())
                .unwrap_or_default();
            Line::from(spans(line, &mut style))
        })
        .collect()
}

/// Splits one line at its escape sequences, applying SGR codes to `style`.
fn spans(line: &str, style: &mut Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut text = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                // CSI: ESC [ params final-byte. Only `m` (SGR) changes how text looks.
                if chars.next_if_eq(&'[').is_none() {
                    continue;
                }
                let mut params = String::new();
                let mut last = None;
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        last = Some(c);
                        break;
                    }
                    params.push(c);
                }
                if last == Some('m') {
                    if !text.is_empty() {
                        spans.push(Span::styled(std::mem::take(&mut text), *style));
                    }
                    *style = sgr(*style, &params);
                }
            }
            '\t' => text.push_str("    "),
            c if c.is_control() => {}
            c => text.push(c),
        }
    }
    if !text.is_empty() {
        spans.push(Span::styled(text, *style));
    }
    spans
}

/// Applies `ESC [ params m`. Underline codes are ignored: stop never underlines.
fn sgr(mut style: Style, params: &str) -> Style {
    let codes: Vec<u16> = params.split(';').map(|p| p.parse().unwrap_or(0)).collect();
    let mut i = 0;
    while i < codes.len() {
        match codes[i] {
            0 => style = Style::new(),
            1 => style = style.add_modifier(Modifier::BOLD),
            2 => style = style.add_modifier(Modifier::DIM),
            3 => style = style.add_modifier(Modifier::ITALIC),
            7 => style = style.add_modifier(Modifier::REVERSED),
            22 => style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => style = style.remove_modifier(Modifier::ITALIC),
            27 => style = style.remove_modifier(Modifier::REVERSED),
            n @ 30..=37 => style = style.fg(Color::Indexed((n - 30) as u8)),
            n @ 90..=97 => style = style.fg(Color::Indexed((n - 90 + 8) as u8)),
            39 => style.fg = None,
            n @ 40..=47 => style = style.bg(Color::Indexed((n - 40) as u8)),
            n @ 100..=107 => style = style.bg(Color::Indexed((n - 100 + 8) as u8)),
            49 => style.bg = None,
            n @ (38 | 48) => {
                let color = match codes.get(i + 1) {
                    Some(5) => {
                        i += 2;
                        codes.get(i).map(|&c| Color::Indexed(c as u8))
                    }
                    Some(2) => {
                        i += 4;
                        let rgb = codes.get(i - 2..=i);
                        rgb.map(|c| Color::Rgb(c[0] as u8, c[1] as u8, c[2] as u8))
                    }
                    _ => None,
                };
                if let Some(color) = color {
                    style = if n == 38 {
                        style.fg(color)
                    } else {
                        style.bg(color)
                    };
                }
            }
            _ => {}
        }
        i += 1;
    }
    style
}

/// `cat -v`: control characters as `^X`, DEL as `^?`. Tabs become four blanks to keep columns.
pub fn verbatim(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        match c {
            '\t' => out.push_str("    "),
            '\x7f' => out.push_str("^?"),
            c if (c as u32) < 0x20 => {
                out.push('^');
                out.push((c as u8 + 64) as char);
            }
            c => out.push(c),
        }
    }
    out
}

/// Splits a line into rows of at most `width` columns, keeping each span's style, so
/// long log lines wrap instead of being cut at the panel's edge.
pub fn wrap(line: &Line<'static>, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut rows = vec![Line::default()];
    let mut used = 0;
    for span in &line.spans {
        let mut chunk = String::new();
        for c in span.content.chars() {
            let w = Span::raw(c.to_string()).width();
            if used + w > width && used > 0 {
                let row = rows.last_mut().unwrap();
                row.spans
                    .push(Span::styled(std::mem::take(&mut chunk), span.style));
                rows.push(Line::default());
                used = 0;
            }
            chunk.push(c);
            used += w;
        }
        if !chunk.is_empty() {
            rows.last_mut()
                .unwrap()
                .spans
                .push(Span::styled(chunk, span.style));
        }
    }
    rows
}

/// How many rows `wrap` makes of `line`, without building them.
pub fn wrapped_rows(line: &Line, width: usize) -> usize {
    line.width().div_ceil(width.max(1)).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::slurm::SlurmNum;

    fn plain(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.to_string()).collect()
    }

    #[test]
    fn collapses_progress_bars_and_keeps_text() {
        let text = "epoch 1\r 10%\r 50%\r100%\n\x1b[32mok\x1b[0m\tdone\n";
        assert_eq!(plain(&styled(text)), ["100%", "ok    done"]);
    }

    #[test]
    fn ansi_colors_become_styles() {
        let lines = styled("\x1b[1;31merr\x1b[0m ok \x1b[4;38;5;208mx\x1b[39m\nstill");
        let spans = &lines[0].spans;
        assert_eq!(spans[0].style.fg, Some(Color::Indexed(1)));
        assert!(spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(spans[1].style, Style::new(), "reset");
        assert_eq!(spans[2].style.fg, Some(Color::Indexed(208)));
        assert!(
            !spans[2].style.add_modifier.contains(Modifier::UNDERLINED),
            "underline is ignored"
        );
        let rgb = styled("\x1b[48;2;1;2;3mbg");
        assert_eq!(rgb[0].spans[0].style.bg, Some(Color::Rgb(1, 2, 3)));
        // Non-SGR sequences such as cursor moves vanish.
        assert_eq!(plain(&styled("a\x1b[2Kb")), ["ab"]);
    }

    #[test]
    fn verbatim_shows_control_characters() {
        assert_eq!(verbatim("\x1b[32mok\x1b[0m 50%\r"), "^[[32mok^[[0m 50%^M");
        assert_eq!(verbatim("a\tb\x7f"), "a    b^?");
    }

    #[test]
    fn drops_partial_first_line_of_full_tail() {
        let text = format!("partial\n{}", "x".repeat(TAIL_BYTES as usize));
        assert!(whole_lines(&text, TAIL_BYTES).starts_with('x'));
        assert_eq!(whole_lines("short\n", TAIL_BYTES), "short\n");
    }

    #[test]
    fn targets_skip_unstarted_and_shared_stderr() {
        let job = Job {
            job_id: 7,
            job_state: vec!["RUNNING".into()],
            start_time: SlurmNum {
                set: true,
                infinite: false,
                number: 100,
            },
            stdout_expanded: "/o".into(),
            stderr_expanded: "/o".into(),
            ..Default::default()
        };
        let target = LogTarget::for_job(&job, TAIL_BYTES).unwrap();
        assert_eq!(target.files, [("Logs", "/o".to_string())]);
        let pending = Job {
            job_state: vec!["PENDING".into()],
            ..job
        };
        assert!(LogTarget::for_job(&pending, TAIL_BYTES).is_none());
        let never_started = Job {
            job_state: vec!["CANCELLED".into()],
            start_time: SlurmNum::default(),
            ..pending
        };
        assert!(LogTarget::for_job(&never_started, TAIL_BYTES).is_none());
    }

    #[test]
    fn wrap_keeps_styles_across_rows() {
        let red = Style::new().fg(Color::Red);
        let line = Line::from(vec![Span::raw("abcd"), Span::styled("efghij", red)]);
        let rows = wrap(&line, 4);
        let text: Vec<String> = rows.iter().map(ToString::to_string).collect();
        assert_eq!(text, ["abcd", "efgh", "ij"]);
        assert_eq!(rows[1].spans[0].style, red);
        assert_eq!(rows.len(), wrapped_rows(&line, 4));
        assert_eq!(
            wrap(&Line::default(), 4).len(),
            1,
            "a blank line still takes a row"
        );
        assert_eq!(wrapped_rows(&Line::default(), 4), 1);
    }
}
