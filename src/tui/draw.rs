//! Drawing: the panels, tables, details, logs and overlays.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Row, Table},
};

use super::*;
use crate::{
    cluster::NodeClass,
    logs::{wrap, wrapped_rows},
    slurm::column_widths,
    table::Column,
};

impl App {
    pub fn draw(&mut self, frame: &mut Frame) {
        let [title, body, status] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        // Each view fills in what it draws; nothing stale is left to click.
        self.hits = Hits::default();
        self.draw_title(frame, title);
        match self.tab {
            _ if self.full_logs => self.draw_full_logs(frame, body),
            Tab::Jobs => self.draw_jobs(frame, body),
            Tab::Cluster => self.draw_cluster(frame, body),
        }
        if !self.full_logs {
            self.dim_unfocused(frame);
        }

        let error = match self.tab {
            Tab::Jobs => self
                .jobs
                .error
                .as_ref()
                .or(self.done.error.as_ref().filter(|_| self.show_done))
                .or(self.log_error.as_ref()),
            Tab::Cluster => self.cluster.error.as_ref(),
        }
        .or(self.config_error.as_ref());
        // Keys that work everywhere come first, then the ones for this panel.
        let hints = match (self.tab, self.focus) {
            _ if self.full_logs => {
                " esc back  ? help  j/k pgup/pgdn scroll  g top  G follow  v verbatim  w wrap  n numbers"
            }
            (Tab::Jobs, Focus::Top) => {
                " ←/→ tabs  tab panel  / filter  o options  ? help  q quit  enter logs  c finished"
            }
            (Tab::Jobs, Focus::Bottom) => {
                " ←/→ tabs  tab panel  / filter  o options  ? help  q quit  enter fullscreen  w wrap"
            }
            _ => " ←/→ tabs  tab panel  / filter  o options  ? help  q quit",
        };
        let status_line = match (self.typing, error) {
            (Some(which), _) => {
                let prompt = format!(" /{}", self.panes[which].filter);
                frame.set_cursor_position((status.x + prompt.chars().count() as u16, status.y));
                Line::from(prompt)
            }
            (None, Some(e)) => Line::from(format!(" error: {e}")).fg(Color::Red),
            (None, None) => Line::from(hints).dim(),
        };
        frame.render_widget(status_line, status);
        if let Some(options) = &self.options {
            draw_options(frame, options, &self.panes[options.which].view);
        }
        if self.help {
            draw_help(frame);
        }
    }

    /// Fades the panel without focus so the eye lands on the one with it. The top
    /// table keeps its selected row bright: the bottom panel is about that row.
    fn dim_unfocused(&self, frame: &mut Frame) {
        let faded = Style::new().dim();
        let buf = frame.buffer_mut();
        if self.focus == Focus::Top {
            buf.set_style(self.hits.bottom, faded);
            return;
        }
        let area = self.hits.top;
        let top = match self.tab {
            Tab::Jobs => Which::Jobs,
            Tab::Cluster => Which::Partitions,
        };
        let state = &self.panes[top].state;
        let row = state.selected().map(|i| {
            let y = area.y + TABLE_CHROME + i.saturating_sub(state.offset()) as u16;
            y.min(area.bottom())
        });
        let Some(y) = row else {
            buf.set_style(area, faded);
            return;
        };
        let above = Rect {
            height: y - area.y,
            ..area
        };
        let below = Rect {
            y: y + 1,
            height: area.bottom().saturating_sub(y + 1),
            ..area
        };
        buf.set_style(above, faded);
        buf.set_style(below, faded);
    }

    fn draw_title(&mut self, frame: &mut Frame, area: Rect) {
        let (user, cluster) = match (&self.jobs.data, &self.cluster.data) {
            (Some(q), _) => (q.meta.client.user.as_str(), q.meta.slurm.cluster.as_str()),
            (None, Some(c)) => (c.user.as_str(), c.cluster.as_str()),
            (None, None) => ("?", "?"),
        };
        let updated = match self.tab {
            Tab::Jobs => self.jobs.updated(),
            Tab::Cluster => self.cluster.updated(),
        };
        let mut tabs = vec![Span::from(" stop  ").bold()];
        let mut x = area.x + tabs[0].width() as u16;
        self.hits.tabs.clear();
        for (i, tab) in Tab::ALL.iter().enumerate() {
            let label = format!(" {} {} ", i + 1, tab.title());
            let width = label.chars().count() as u16;
            self.hits.tabs.push((x, x + width, *tab));
            x += width + 1;
            tabs.push(if *tab == self.tab {
                // Reversed, so the text takes the terminal's own background: themes often
                // map "black" to something else.
                Span::from(label).fg(Color::Cyan).reversed().bold()
            } else {
                Span::from(label)
            });
            tabs.push(Span::from(" "));
        }
        frame.render_widget(Line::from(tabs), area);
        // Drawn after the tabs so the tabs stay readable if the two ever overlap.
        let info = format!("{user}@{cluster}  [{}]  {updated} ", self.source_label);
        frame.render_widget(Line::from(info).dim().right_aligned(), area);
    }

    /// Jobs table, then the read-only details of the selected job, then its logs.
    fn draw_jobs(&mut self, frame: &mut Frame, area: Rect) {
        let [top, bottom] =
            // Pinned fields take 10 rows of the details panel; the rest goes to logs.
            Layout::vertical([Constraint::Min(JOBS_MIN_HEIGHT), Constraint::Percentage(60)])
                .areas(area);
        let focused_top = self.focus == Focus::Top;
        (self.hits.top, self.hits.bottom) = (top, bottom);

        // Field borrows, so the table state below can still be borrowed mutably.
        let Pane { view, filter, .. } = &self.panes[Which::Jobs];
        let jobs = listed(&self.jobs, &self.done, self.show_done, view, filter);
        let all = listed(&self.jobs, &self.done, self.show_done, view, "");
        let (now, (r, pd)) = self
            .jobs
            .data
            .as_ref()
            .map_or((0, (0, 0)), |q| (q.now(), q.counts()));
        let done = if !self.show_done {
            "· done hidden".to_string()
        } else {
            let n = all.iter().filter(|j| j.is_done()).count();
            format!("· {n} done ({})", fmt_age(self.since))
        };
        let title = format!("Jobs  {r} running · {pd} pending {done}");
        let block = panel(filtered(title, filter, jobs.len(), all.len()), focused_top);
        let no_matches = jobs.is_empty() && !filter.is_empty();
        let grid = Grid {
            view,
            columns: jobs::COLUMNS,
            items: &jobs,
            ctx: &now,
        };
        let (table, header) = data_table(Which::Jobs, grid, top, focused_top, |r, column| {
            if column != "State" {
                return Look::default();
            }
            match jobs[r].state() {
                "RUNNING" => Look::fg(Color::Green),
                "PENDING" => Look::fg(Color::Yellow),
                "COMPLETED" => Look::fg(Color::Gray),
                "CANCELLED" => Look::fg(Color::DarkGray),
                "FAILED" | "TIMEOUT" | "OUT_OF_MEMORY" | "NODE_FAIL" | "BOOT_FAIL" => {
                    Look::fg(Color::Red)
                }
                _ => Look::fg(Color::Gray),
            }
        });
        self.hits.top_header = header;
        let state = &mut self.panes[Which::Jobs].state;
        frame.render_stateful_widget(table.block(block), top, state);
        if no_matches {
            draw_no_matches(frame, top);
        }

        let block = panel("Details".into(), !focused_top);
        let details_area = block.inner(bottom);
        frame.render_widget(block, bottom);

        let job = self.jobs.data.as_ref().zip(state.selected());
        let Some((q, i)) = job else {
            frame.render_widget(Paragraph::new(" No job selected").dim(), details_area);
            return;
        };
        let job = jobs[i];
        let details = q.details(job);
        // Fields stay pinned; only the log lines under the stdout/stderr paths scroll.
        let grid_rows = details.cols.iter().map(Vec::len).max().unwrap_or(0) as u16;
        let [grid, wide, logs_area] = Layout::vertical([
            Constraint::Length(grid_rows),
            Constraint::Length(details.wide.len() as u16),
            Constraint::Fill(1),
        ])
        .areas(details_area);
        // Widths depend only on the terminal, so nothing shifts as the cursor moves.
        let cols = Layout::horizontal([
            Constraint::Length(TIMES_WIDTH),
            Constraint::Fill(1),
            Constraint::Fill(1),
        ])
        .split(grid);
        let labels = [PAIR_LABEL, PAIR_LABEL, SHORT_LABEL];
        for ((col, &area), label) in details.cols.iter().zip(cols.iter()).zip(labels) {
            frame.render_widget(pairs(col, label, area.width), area);
        }
        frame.render_widget(pairs(&details.wide, PAIR_LABEL, wide.width), wide);

        let note = if job.is_pending() {
            Some(" Not started yet; Slurm creates the log files when the job starts.")
        } else if job.start_time.value().is_none() {
            Some(" Never started, so there are no logs.")
        } else {
            None
        };
        if let Some(note) = note {
            frame.render_widget(Paragraph::new(note).dim(), logs_area);
        } else {
            self.hits.logs = logs_area;
            self.draw_logs(frame, logs_area, false);
        }
    }

    /// Each file gets a dim path header and as much of its tail as fits, newest at the bottom.
    fn draw_logs(&mut self, frame: &mut Frame, area: Rect, verbatim: bool) {
        let Some(logs) = &self.logs else {
            frame.render_widget(Paragraph::new(" Loading…").dim(), area);
            return;
        };
        // Stdout usually carries the story; a separate stderr gets a third.
        let weights = [2, 1];
        let areas = Layout::vertical(
            logs.sections
                .iter()
                .zip(weights)
                .map(|(_, w)| Constraint::Fill(w)),
        )
        .split(area);
        let width = area.width as usize;
        // Each section's number gutter, and the room its lines wrap in.
        let layout: Vec<(usize, usize)> = logs
            .sections
            .iter()
            .map(|s| {
                let gutter = match s.first_line.filter(|_| self.numbers) {
                    Some(first) => (first + s.lines.len() as u64).to_string().len() + 1,
                    None => 0,
                };
                // The blank before each line leaves one column less.
                let room = if self.wrap {
                    width.saturating_sub(gutter + 1).max(1)
                } else {
                    usize::MAX
                };
                (gutter, room)
            })
            .collect();
        let body_rows = |a: &Rect| a.height.saturating_sub(1) as usize;
        // Scrolling counts screen rows. Never scroll past a full screen of the longest
        // file's first rows.
        let max_scroll = logs
            .sections
            .iter()
            .zip(areas.iter())
            .zip(&layout)
            .map(|((s, a), &(_, room))| {
                let rows: usize = s
                    .shown(verbatim)
                    .iter()
                    .map(|l| wrapped_rows(l, room))
                    .sum();
                rows.saturating_sub(body_rows(a))
            })
            .max()
            .unwrap_or(0);
        self.log_scroll = self.log_scroll.min(max_scroll);
        for ((section, &area), &(gutter, room)) in
            logs.sections.iter().zip(areas.iter()).zip(&layout)
        {
            let shown = section.shown(verbatim);
            let first = section.first_line.unwrap_or(1);
            // Wrap only from the newest line back to the top of the screen.
            let wanted = self.log_scroll + body_rows(&area);
            let mut rows: Vec<Line> = Vec::new();
            for (i, line) in shown.iter().enumerate().rev() {
                let mut wrapped = wrap(line, room);
                for (r, row) in wrapped.iter_mut().enumerate() {
                    // Only a line's first row carries its number.
                    let number = match r {
                        0 if gutter > 0 => format!(" {:>w$} ", first + i as u64, w = gutter - 1),
                        _ => " ".repeat(gutter + 1),
                    };
                    // Dim rather than gray, so a dimmed panel fades them to the same shade as the rest.
                    let mut spans = vec![Span::from(number).dim()];
                    spans.append(&mut row.spans);
                    *row = Line::from(spans);
                }
                rows.extend(wrapped.into_iter().rev());
                if rows.len() >= wanted {
                    break;
                }
            }
            rows.truncate(wanted);
            let visible = rows.split_off(self.log_scroll.min(rows.len()));
            // The full path is already in the Stdout/Stderr rows above.
            let rule = "─".repeat(width.saturating_sub(section.label.len() + 3));
            let mut lines = vec![Line::from(vec![
                Span::from(format!(" {} ", section.label)).bold(),
                Span::from(rule).fg(Color::DarkGray),
            ])];
            if shown.is_empty() {
                lines.push(Line::from(" (empty)").dim());
            }
            lines.extend(visible.into_iter().rev());
            frame.render_widget(Paragraph::new(lines), area);
        }
    }

    /// The selected job's logs across the whole body, titled with the job and stdout path.
    fn draw_full_logs(&mut self, frame: &mut Frame, area: Rect) {
        let jobs = self.listed();
        let title = match jobs.iter().find(|j| Some(j.job_id) == self.selected_job()) {
            Some(job) => format!("{} {}  {}", job.id(), job.name, job.stdout_expanded),
            None => "Logs".to_string(),
        };
        let verbatim = if self.verbatim { "  [verbatim]" } else { "" };
        let nowrap = if self.wrap { "" } else { "  [no wrap]" };
        let block = panel(format!("{title}{verbatim}{nowrap}"), true);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        self.hits.logs = inner;
        self.draw_logs(frame, inner, self.verbatim);
    }

    fn draw_cluster(&mut self, frame: &mut Frame, area: Rect) {
        let [top, bottom] =
            Layout::vertical([Constraint::Percentage(40), Constraint::Fill(1)]).areas(area);
        let focused_top = self.focus == Focus::Top;
        (self.hits.top, self.hits.bottom) = (top, bottom);

        let Some(c) = &self.cluster.data else {
            frame.render_widget(panel("Partitions".into(), focused_top), top);
            frame.render_widget(panel("Nodes".into(), !focused_top), bottom);
            return;
        };
        let Pane { view, filter, .. } = &self.panes[Which::Partitions];
        let parts = c.sorted_partitions(view, filter);
        // The all row is not a partition.
        let total = c.partitions.len().saturating_sub(1);
        let shown = parts.len().saturating_sub(1);
        let block = panel(
            filtered(format!("Partitions ({total})"), filter, shown, total),
            focused_top,
        );
        let grid = Grid {
            view,
            columns: PARTITION_COLUMNS,
            items: &parts,
            ctx: c,
        };
        let (table, header) = data_table(Which::Partitions, grid, top, focused_top, |r, column| {
            let p = parts[r];
            match column {
                "Partition" if p.all => Look {
                    style: Style::new().dim(),
                    usage: None,
                },
                "State" if p.state.is_empty() => Look::default(),
                "State" => Look::fg(if p.state == "UP" {
                    Color::Green
                } else {
                    Color::Red
                }),
                "CPUs" => Look::usage(c.usage(p).cpus),
                "GPUs" => Look::usage(c.usage(p).gpus),
                _ => Look::default(),
            }
        });
        self.hits.top_header = header;
        let state = &mut self.panes[Which::Partitions].state;
        frame.render_stateful_widget(table.block(block), top, state);

        let Some(&p) = state.selected().and_then(|i| parts.get(i)) else {
            frame.render_widget(panel("Nodes".into(), !focused_top), bottom);
            return;
        };
        let Pane { view, filter, .. } = &self.panes[Which::Nodes];
        let view = cluster::node_view(view, p);
        let nodes = c.sorted_nodes(p, &view, filter);
        let no_matches = nodes.is_empty() && !filter.is_empty();
        let total = p.nodes.len();
        let title = if p.all {
            format!("All nodes ({total})")
        } else {
            format!("Nodes in {} ({total})", p.name)
        };
        let title = filtered(title, filter, nodes.len(), total);
        // Usage is shown by the bars, so only the State cell carries the state color.
        let grid = Grid {
            view: &view,
            columns: NODE_COLUMNS,
            items: &nodes,
            ctx: &(),
        };
        let (table, header) = data_table(Which::Nodes, grid, bottom, !focused_top, |r, column| {
            let node = nodes[r];
            match column {
                "State" => Look::fg(match node.class() {
                    NodeClass::Idle => Color::Green,
                    NodeClass::Mixed => Color::Yellow,
                    NodeClass::Allocated => Color::Red,
                    NodeClass::Unavailable => Color::DarkGray,
                }),
                "CPUs" => Look::usage((node.alloc_cpus, node.cpus)),
                "Mem(G)" => Look::usage((node.alloc_memory, node.real_memory)),
                "GPUs" => Look::usage(node.gpu_usage()),
                _ => Look::default(),
            }
        });
        self.hits.bottom_header = header;
        frame.render_stateful_widget(
            table.block(panel(title, !focused_top)),
            bottom,
            &mut self.panes[Which::Nodes].state,
        );
        if no_matches {
            draw_no_matches(frame, bottom);
        }
    }
}

/// `title  [/gpu] 3 of 9` while a filter is set.
fn filtered(title: String, filter: &str, shown: usize, total: usize) -> String {
    if filter.is_empty() {
        title
    } else {
        format!("{title}  [/{filter}] {shown} of {total}")
    }
}

/// Under the header of a table the filter emptied.
fn draw_no_matches(frame: &mut Frame, area: Rect) {
    let line = Rect {
        y: area.y + TABLE_CHROME,
        height: 1,
        ..area
    }
    .intersection(area);
    frame.render_widget(Paragraph::new(" No matches").dim(), line);
}

/// Every key by where it works, for the `?` overlay. `G` stays upper case: it is shift+g.
const HELP: &[(&str, &[(&str, &str)])] = &[
    (
        "Global",
        &[
            ("←/→ or h/l", "switch tabs"),
            ("1/2", "jump to jobs or cluster"),
            ("tab", "switch panels"),
            ("r", "refresh now"),
            ("?", "show or hide this help"),
            ("q or ctrl+c", "quit"),
        ],
    ),
    (
        "Tables",
        &[
            ("j/k or ↓/↑", "move the cursor"),
            ("pgup/pgdn", "move a page"),
            ("c", "show or hide finished jobs"),
            ("enter", "open full-screen logs"),
            ("< >", "sort by previous/next column"),
            ("i", "reverse the sort"),
            ("o", "pick columns and sort"),
            ("/", "filter rows, enter to keep"),
            ("esc", "clear the filter"),
        ],
    ),
    (
        "Logs in details",
        &[
            ("j/k or ↓/↑", "scroll a line"),
            ("pgup/pgdn", "scroll a page"),
            ("g or home", "jump to the top"),
            ("G or end", "follow new output"),
            ("w", "wrap long lines or cut them"),
            ("n", "show or hide line numbers"),
        ],
    ),
    (
        "Full-screen logs",
        &[
            ("v", "rendered or verbatim"),
            ("esc or q", "go back"),
            ("j/k pgup/pgdn g G w n", "as in details"),
        ],
    ),
    (
        "Mouse",
        &[
            ("click", "pick a tab, panel or row"),
            ("click a header", "sort by it, again to reverse"),
            ("wheel", "scroll the panel under it"),
            ("fn/option/shift+drag", "select text, by terminal"),
        ],
    ),
];

/// Centered list of every key over whatever view is open. Groups go side by side when
/// one column would not fit the terminal's height.
fn draw_help(frame: &mut Frame) {
    let key_width = HELP
        .iter()
        .flat_map(|(_, keys)| keys.iter().map(|(k, _)| k.chars().count()))
        .max()
        .unwrap_or(0);
    let groups: Vec<Vec<Line>> = HELP
        .iter()
        .map(|(group, keys)| {
            let mut lines = vec![
                Line::from(""),
                Line::from(format!(" {group}")).bold().fg(Color::Cyan),
            ];
            lines.extend(keys.iter().map(|(key, action)| {
                Line::from(vec![
                    Span::from(format!("   {key:<key_width$}  ")).bold(),
                    Span::from(*action),
                ])
            }));
            lines
        })
        .collect();
    let total: usize = groups.iter().map(Vec::len).sum();
    // Title and border take three rows.
    let columns = if total + 3 <= frame.area().height as usize {
        1
    } else {
        2
    };
    // Split the groups where the taller side is shortest.
    let split = if columns == 1 {
        groups.len()
    } else {
        (1..groups.len())
            .min_by_key(|&k| {
                let left: usize = groups[..k].iter().map(Vec::len).sum();
                left.max(total - left)
            })
            .unwrap_or(groups.len())
    };
    let mut stacks: Vec<Vec<Line>> = vec![Vec::new(), Vec::new()];
    for (i, group) in groups.into_iter().enumerate() {
        stacks[usize::from(i >= split)].extend(group);
    }
    stacks.retain(|s| !s.is_empty());
    let widths: Vec<usize> = stacks
        .iter()
        .map(|s| s.iter().map(Line::width).max().unwrap_or(0) + 2)
        .collect();
    let rows = stacks.iter().map(Vec::len).max().unwrap_or(0);
    let mut lines = vec![Line::from(" Keyboard shortcuts  (esc, q or ? to close)")];
    for r in 0..rows {
        let mut spans = Vec::new();
        for (stack, &w) in stacks.iter().zip(&widths) {
            let line = stack.get(r).cloned().unwrap_or_default();
            let pad = w.saturating_sub(line.width());
            let style = line.style;
            spans.extend(line.spans.into_iter().map(|s| s.patch_style(style)));
            spans.push(Span::from(" ".repeat(pad)));
        }
        lines.push(Line::from(spans));
    }
    modal(frame, lines);
}

/// The `o` overlay: every column of one table, shown ones ticked, the sort one arrowed.
fn draw_options(frame: &mut Frame, options: &Options, view: &View) {
    let names = options.which.names();
    let mut lines = vec![
        Line::from(format!(
            " {} columns  (esc to close)",
            options.which.title()
        )),
        Line::from(""),
    ];
    for (pos, &(column, shown)) in view.order.iter().enumerate() {
        let tick = if shown { "x" } else { " " };
        let arrow = if column == view.sort {
            view.arrow()
        } else {
            ""
        };
        let line = Line::from(format!(" [{tick}] {} {arrow} ", names[column]));
        lines.push(if pos == options.cursor {
            line.bg(Color::DarkGray).bold()
        } else if shown {
            line
        } else {
            line.dim()
        });
    }
    lines.push(Line::from(""));
    for hint in [" x show or hide  J/K reorder", " s sort, again to reverse"] {
        lines.push(Line::from(hint).dim());
    }
    modal(frame, lines);
}

/// A bordered box in the middle of the screen; the first line is its title bar.
fn modal(frame: &mut Frame, mut lines: Vec<Line<'static>>) {
    let inner_width = lines.iter().map(Line::width).max().unwrap_or(0) as u16 + 2;
    let (width, height) = (inner_width + 2, lines.len() as u16 + 2);
    let area = frame.area();
    let rect = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width: width.min(area.width),
        height: height.min(area.height),
    };
    frame.render_widget(Clear, rect);
    // Stretch the title bar across the box.
    lines[0] = Line::from(format!(
        "{:<w$}",
        lines[0].to_string(),
        w = inner_width as usize
    ))
    .bold()
    .reversed();
    let block = Block::bordered().border_style(Style::new().fg(Color::DarkGray));
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

/// `--since` style: `30m`, `24h`, `7d`.
fn fmt_age(secs: u64) -> String {
    // 24h reads better than 1d.
    if secs >= 2 * 86400 && secs.is_multiple_of(86400) {
        format!("{}d", secs / 86400)
    } else if secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else {
        format!("{}m", secs / 60)
    }
}

/// Rule, header and a few jobs, even on short terminals.
const JOBS_MIN_HEIGHT: u16 = 6;

/// Panels are separated by a titled rule; the focused one is highlighted.
fn panel(title: String, focused: bool) -> Block<'static> {
    let color = if focused {
        Color::Cyan
    } else {
        Color::DarkGray
    };
    Block::new()
        .borders(Borders::TOP)
        .border_style(Style::new().fg(color))
        .title(Span::from(format!(" {title} ")).fg(color).bold())
}

/// How one cell is drawn: its text style, and a usage bar when `(used, total)` is given.
#[derive(Default)]
struct Look {
    style: Style,
    usage: Option<(u64, u64)>,
}

impl Look {
    fn fg(color: Color) -> Self {
        Self {
            style: Style::new().fg(color),
            usage: None,
        }
    }

    fn usage(used_total: (u64, u64)) -> Self {
        Self {
            usage: Some(used_total),
            ..Self::default()
        }
    }
}

pub(super) const BAR_WIDTH: usize = 10;
const STRETCH_MIN: u16 = 12;
/// 256-color grey, darker than the DarkGray used for the selected row's background.
const EMPTY_BAR: Color = Color::Indexed(238);

/// Filled cells colored by load: green under 60%, yellow under 80%, red above.
fn usage_bar(used: u64, total: u64) -> Vec<Span<'static>> {
    let ratio = used as f64 / total as f64;
    let filled = ((ratio * BAR_WIDTH as f64).round() as usize).min(BAR_WIDTH);
    let color = if ratio < 0.6 {
        Color::Green
    } else if ratio < 0.8 {
        Color::Yellow
    } else {
        Color::Red
    };
    vec![
        Span::from("█".repeat(filled)).fg(color),
        // Same glyph as the filled part: fonts draw shade blocks (░) at a different height.
        Span::from("█".repeat(BAR_WIDTH - filled)).fg(EMPTY_BAR),
    ]
}

/// One table's rows: the items, their columns and the user's pick of them.
struct Grid<'a, T, C> {
    view: &'a View,
    columns: &'a [Column<T, C>],
    items: &'a [&'a T],
    ctx: &'a C,
}

/// Content-sized columns with an inverted header; the table's stretch column absorbs
/// spare width, or the last one when it is hidden. Bar columns get room for a usage bar
/// after their text. Also returns where each header cell is on screen with the column
/// it shows, for clicks.
fn data_table<T, C>(
    which: Which,
    grid: Grid<T, C>,
    area: Rect,
    focused: bool,
    mut look: impl FnMut(usize, &str) -> Look,
) -> (Table<'static>, Vec<(u16, u16, usize)>) {
    let Grid {
        view,
        columns,
        items,
        ctx,
    } = grid;
    let (stretch, bars) = which.layout();
    let header = view.header(columns);
    let names = view.names(columns);
    let rows = view.rows(columns, items, ctx);
    let labels: Vec<&str> = header.iter().map(String::as_str).collect();
    let text_widths = column_widths(&labels, &rows);
    let stretch = names
        .iter()
        .position(|n| *n == stretch)
        .unwrap_or(names.len().saturating_sub(1));
    let widths: Vec<Constraint> = text_widths
        .iter()
        .zip(&names)
        .enumerate()
        .map(|(i, (&w, name))| {
            let w = if bars.contains(name) {
                w + 1 + BAR_WIDTH
            } else {
                w
            } as u16;
            if i == stretch {
                // Gives up width first on narrow terminals so bars stay whole.
                Constraint::Min(w.min(STRETCH_MIN))
            } else {
                Constraint::Length(w)
            }
        })
        .collect();
    // Lay the columns out the way the table will, so a cut cell can end in "…" instead
    // of a hard clip. The two columns on the left hold the "> " cursor.
    let room = Rect::new(area.x + 2, area.y, area.width.saturating_sub(2), 1);
    let fitted = Layout::horizontal(widths.clone()).spacing(1).split(room);
    let rows: Vec<Row> = rows
        .iter()
        .enumerate()
        .map(|(r, row)| {
            let cells: Vec<Line> = row
                .iter()
                .zip(&names)
                .enumerate()
                .map(|(c, (text, name))| {
                    let Look { style, usage } = look(r, name);
                    match usage.filter(|&(_, total)| total > 0) {
                        Some((used, total)) => {
                            let w = text_widths[c];
                            let mut spans = vec![Span::styled(format!("{text:<w$} "), style)];
                            spans.extend(usage_bar(used, total));
                            Line::from(spans)
                        }
                        None => {
                            let fit = fitted.get(c).map_or(usize::MAX, |r| r.width as usize);
                            Line::styled(ellipsize(text, fit), style)
                        }
                    }
                })
                .collect();
            Row::new(cells)
        })
        .collect();
    let highlight = if focused {
        Style::new().bg(Color::DarkGray).bold()
    } else {
        Style::new().bold()
    };
    let ranges = fitted
        .iter()
        .zip(view.visible())
        .map(|(r, c)| (r.x, r.x + r.width, c))
        .collect();
    let table = Table::new(rows, widths)
        .header(Row::new(header).style(Style::new().bold().reversed()))
        .row_highlight_style(highlight)
        .highlight_symbol("> ");
    (table, ranges)
}

/// Fits a label plus `Dec 04 07:29 (ran 12:34:56, 12:34:56 left)` and a gap. Multi-day
/// durations are rare enough to be cut.
const TIMES_WIDTH: u16 = 56;

/// Width of a detail label, counting the blank before it. Fits `Est. start`.
const PAIR_LABEL: usize = 12;
/// Labels in the job column are short (`State`), so they take less.
const SHORT_LABEL: usize = 8;

/// Dim labels and their values, each value cut with `…` to fit `width`.
fn pairs(pairs: &[(&str, String)], label: usize, width: u16) -> Paragraph<'static> {
    // One column of gap before the next block.
    let room = (width as usize).saturating_sub(label + 1);
    let lines: Vec<Line> = pairs
        .iter()
        .map(|(k, v)| {
            Line::from(vec![
                Span::from(format!(" {k:<w$}", w = label - 1)).dim(),
                Span::from(ellipsize(v, room)),
            ])
        })
        .collect();
    Paragraph::new(lines)
}

fn ellipsize(s: &str, room: usize) -> String {
    if s.chars().count() <= room {
        return s.to_string();
    }
    let mut cut: String = s.chars().take(room.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_bar_thresholds() {
        let color = |used, total| usage_bar(used, total)[0].style.fg;
        assert_eq!(color(59, 100), Some(Color::Green));
        assert_eq!(color(60, 100), Some(Color::Yellow));
        assert_eq!(color(79, 100), Some(Color::Yellow));
        assert_eq!(color(80, 100), Some(Color::Red));
        let full: String = usage_bar(96, 96)
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(full, "█".repeat(BAR_WIDTH));
    }
}
