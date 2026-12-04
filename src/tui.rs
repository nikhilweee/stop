//! Interactive UI: tabs of stacked panels. Fetches run on background threads so ssh
//! never blocks input.

use std::{
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use clap::ValueEnum;
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEventKind},
    layout::{Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Row, Table, TableState},
};

use crate::{
    cluster::{Cluster, NODE_COLUMNS, NodeClass, PARTITION_COLUMNS},
    jobs::{self, Squeue},
    logs::{LogTarget, Logs},
    slurm::{Rows, column_widths},
    source::Source,
};

const REFRESH: Duration = Duration::from_secs(5);
/// Logs change faster than the queue and are only read while visible.
const LOG_REFRESH: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Tab {
    Jobs,
    Cluster,
}

impl Tab {
    const ALL: [Tab; 2] = [Tab::Jobs, Tab::Cluster];

    fn title(self) -> &'static str {
        match self {
            Tab::Jobs => "Jobs",
            Tab::Cluster => "Cluster",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Top,
    Bottom,
}

/// Latest result of one background fetch.
struct Feed<T> {
    data: Option<T>,
    error: Option<String>,
    last_ok: Option<Instant>,
}

impl<T> Feed<T> {
    fn new() -> Self {
        Self {
            data: None,
            error: None,
            last_ok: None,
        }
    }

    /// Keeps the last good data on error so a flaky fetch doesn't blank the screen.
    fn apply(&mut self, result: Result<T>) {
        match result {
            Ok(data) => {
                self.data = Some(data);
                self.error = None;
                self.last_ok = Some(Instant::now());
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    fn updated(&self) -> String {
        self.last_ok.map_or("waiting for first fetch".into(), |t| {
            format!("updated {}s ago", t.elapsed().as_secs())
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Quit,
    Refresh,
}

pub struct App {
    source_label: String,
    tab: Tab,
    focus: Focus,
    jobs: Feed<Squeue>,
    cluster: Feed<Cluster>,
    logs: Option<Logs>,
    log_error: Option<String>,
    /// Lines scrolled back from the end; 0 follows new output.
    log_scroll: usize,
    job_table: TableState,
    partition_table: TableState,
    node_table: TableState,
    /// Selections follow the job/partition across refreshes, not the row index.
    selected_job: Option<u64>,
    selected_partition: Option<String>,
}

impl App {
    pub fn new(source_label: String, tab: Tab) -> Self {
        Self {
            source_label,
            tab,
            focus: Focus::Top,
            jobs: Feed::new(),
            cluster: Feed::new(),
            logs: None,
            log_error: None,
            log_scroll: 0,
            job_table: TableState::default(),
            partition_table: TableState::default(),
            node_table: TableState::default(),
            selected_job: None,
            selected_partition: None,
        }
    }

    pub fn apply_jobs(&mut self, result: Result<Squeue>) {
        self.jobs.apply(result);
        let Some(q) = &self.jobs.data else { return };
        let ids: Vec<u64> = q.sorted_jobs().iter().map(|j| j.job_id).collect();
        reselect(&mut self.job_table, &ids, self.selected_job.as_ref());
        self.select_job(self.job_table.selected().map(|i| ids[i]));
    }

    fn select_job(&mut self, id: Option<u64>) {
        if id != self.selected_job {
            self.logs = None;
            self.log_error = None;
            self.log_scroll = 0;
        }
        self.selected_job = id;
    }

    /// The files to tail right now: only while the Jobs tab is on screen.
    pub fn log_target(&self) -> Option<LogTarget> {
        if self.tab != Tab::Jobs {
            return None;
        }
        let q = self.jobs.data.as_ref()?;
        let job = q
            .jobs
            .iter()
            .find(|j| Some(j.job_id) == self.selected_job)?;
        LogTarget::for_job(job)
    }

    /// Ignores tails that arrive after the cursor moved to another job.
    pub fn apply_logs(&mut self, target: &LogTarget, result: Result<Vec<String>>) {
        if Some(target.job_id) != self.selected_job {
            return;
        }
        match result {
            Ok(contents) => {
                self.logs = Some(Logs::new(target, contents));
                self.log_error = None;
            }
            Err(e) => self.log_error = Some(format!("{e:#}")),
        }
    }

    pub fn apply_cluster(&mut self, result: Result<Cluster>) {
        self.cluster.apply(result);
        let Some(c) = &self.cluster.data else { return };
        let names: Vec<String> = c.partitions.iter().map(|p| p.name.clone()).collect();
        reselect(
            &mut self.partition_table,
            &names,
            self.selected_partition.as_ref(),
        );
        self.selected_partition = self.partition_table.selected().map(|i| names[i].clone());
        let nodes = self.selected_partition_nodes();
        clamp(&mut self.node_table, nodes);
    }

    fn selected_partition_nodes(&self) -> usize {
        match (&self.cluster.data, self.partition_table.selected()) {
            (Some(c), Some(i)) => c.nodes_of(i).len(),
            _ => 0,
        }
    }

    pub fn tab(&self) -> Tab {
        self.tab
    }

    pub fn on_key(&mut self, code: KeyCode) -> Option<Action> {
        match code {
            KeyCode::Char('q') | KeyCode::Esc => return Some(Action::Quit),
            KeyCode::Char('r') => return Some(Action::Refresh),
            KeyCode::Char('1') => self.switch_tab(Tab::Jobs),
            KeyCode::Char('2') => self.switch_tab(Tab::Cluster),
            KeyCode::Char('l') | KeyCode::Right => self.cycle_tab(1),
            KeyCode::Char('h') | KeyCode::Left => self.cycle_tab(-1),
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    Focus::Top => Focus::Bottom,
                    Focus::Bottom => Focus::Top,
                };
            }
            KeyCode::Char('j') | KeyCode::Down => self.move_by(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_by(-1),
            KeyCode::Char('G') | KeyCode::End => self.log_scroll = 0,
            _ => {}
        }
        None
    }

    fn switch_tab(&mut self, tab: Tab) {
        self.tab = tab;
        self.focus = Focus::Top;
    }

    fn cycle_tab(&mut self, delta: isize) {
        let i = Tab::ALL.iter().position(|&t| t == self.tab).unwrap() as isize;
        let n = Tab::ALL.len() as isize;
        self.switch_tab(Tab::ALL[(i + delta).rem_euclid(n) as usize]);
    }

    fn move_by(&mut self, delta: isize) {
        match (self.tab, self.focus) {
            (Tab::Jobs, Focus::Top) => {
                let Some(q) = &self.jobs.data else { return };
                let ids: Vec<u64> = q.sorted_jobs().iter().map(|j| j.job_id).collect();
                step(&mut self.job_table, ids.len(), delta);
                self.select_job(self.job_table.selected().map(|i| ids[i]));
            }
            // Down moves toward the newest output, up scrolls back.
            (Tab::Jobs, Focus::Bottom) => {
                self.log_scroll = self.log_scroll.saturating_add_signed(-delta);
            }
            (Tab::Cluster, Focus::Top) => {
                let Some(c) = &self.cluster.data else { return };
                let before = self.partition_table.selected();
                step(&mut self.partition_table, c.partitions.len(), delta);
                self.selected_partition = self
                    .partition_table
                    .selected()
                    .map(|i| c.partitions[i].name.clone());
                if self.partition_table.selected() != before {
                    let nodes = self.selected_partition_nodes();
                    self.node_table = TableState::default();
                    clamp(&mut self.node_table, nodes);
                }
            }
            (Tab::Cluster, Focus::Bottom) => {
                let nodes = self.selected_partition_nodes();
                step(&mut self.node_table, nodes, delta);
            }
        }
    }

    pub fn draw(&mut self, frame: &mut Frame) {
        let [title, body, status] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        self.draw_title(frame, title);
        match self.tab {
            Tab::Jobs => self.draw_jobs(frame, body),
            Tab::Cluster => self.draw_cluster(frame, body),
        }

        let error = match self.tab {
            Tab::Jobs => self.jobs.error.as_ref().or(self.log_error.as_ref()),
            Tab::Cluster => self.cluster.error.as_ref(),
        };
        let hints = match (self.tab, self.focus) {
            (Tab::Jobs, Focus::Bottom) => {
                " ←/→ tabs  Tab panel  j/k scroll  G follow  r refresh  q quit"
            }
            _ => " ←/→ tabs  Tab panel  j/k move  r refresh  q quit",
        };
        let status_line = match error {
            Some(e) => Line::from(format!(" error: {e}")).fg(Color::Red),
            None => Line::from(hints).dim(),
        };
        frame.render_widget(status_line, status);
    }

    fn draw_title(&self, frame: &mut Frame, area: Rect) {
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
        for (i, tab) in Tab::ALL.iter().enumerate() {
            let label = format!(" {} {} ", i + 1, tab.title());
            tabs.push(if *tab == self.tab {
                Span::from(label).fg(Color::Black).bg(Color::Cyan).bold()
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

        let (rows, (r, pd)) = self
            .jobs
            .data
            .as_ref()
            .map_or_else(|| (Vec::new(), (0, 0)), |q| (q.rows(), q.counts()));
        let block = panel(format!("Jobs  R:{r} PD:{pd}"), focused_top);
        let table = data_table(&jobs::COLUMNS, rows, 1, focused_top, &[], |_, row, c| {
            if c != 3 {
                return Look::default();
            }
            Look::fg(match row[3].as_str() {
                "RUNNING" => Color::Green,
                "PENDING" => Color::Yellow,
                _ => Color::Gray,
            })
        })
        .block(block);
        frame.render_stateful_widget(table, top, &mut self.job_table);

        let block = panel("Details".into(), !focused_top);
        let details_area = block.inner(bottom);
        frame.render_widget(block, bottom);

        let job = self.jobs.data.as_ref().zip(self.job_table.selected());
        let Some((q, i)) = job else {
            frame.render_widget(Paragraph::new(" No job selected").dim(), details_area);
            return;
        };
        let job = q.sorted_jobs()[i];
        let details = q.details(job);
        // Fields stay pinned; only the log lines under the stdout/stderr paths scroll.
        let side_rows = details.left.len().max(details.right.len()) as u16;
        let [sides, wide, logs_area] = Layout::vertical([
            Constraint::Length(side_rows),
            Constraint::Length(details.wide.len() as u16),
            Constraint::Fill(1),
        ])
        .areas(details_area);
        let [left, right] =
            Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                .areas(sides);
        frame.render_widget(pairs(&details.left), left);
        frame.render_widget(pairs(&details.right), right);
        frame.render_widget(pairs(&details.wide), wide);

        if job.is_pending() {
            let msg = " Not started yet; Slurm creates the log files when the job starts.";
            frame.render_widget(Paragraph::new(msg).dim(), logs_area);
        } else {
            self.draw_logs(frame, logs_area);
        }
    }

    /// Each file gets a dim path header and as much of its tail as fits, newest at the bottom.
    fn draw_logs(&mut self, frame: &mut Frame, area: Rect) {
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
        // Never scroll past the start of the longest file.
        let longest = logs
            .sections
            .iter()
            .map(|s| s.lines.len())
            .max()
            .unwrap_or(0);
        self.log_scroll = self.log_scroll.min(longest.saturating_sub(1));
        for (section, &area) in logs.sections.iter().zip(areas.iter()) {
            let body_rows = area.height.saturating_sub(1) as usize;
            let end = section.lines.len().saturating_sub(self.log_scroll);
            let start = end.saturating_sub(body_rows);
            // The full path is already in the Stdout/Stderr rows above.
            let rule = "─".repeat((area.width as usize).saturating_sub(section.label.len() + 3));
            let mut lines = vec![Line::from(vec![
                Span::from(format!(" {} ", section.label)).bold(),
                Span::from(rule).fg(Color::DarkGray),
            ])];
            if section.lines.is_empty() {
                lines.push(Line::from(" (empty)").dim());
            }
            lines.extend(
                section.lines[start..end]
                    .iter()
                    .map(|l| Line::from(format!(" {l}"))),
            );
            frame.render_widget(Paragraph::new(lines), area);
        }
    }

    fn draw_cluster(&mut self, frame: &mut Frame, area: Rect) {
        let [top, bottom] =
            Layout::vertical([Constraint::Percentage(40), Constraint::Fill(1)]).areas(area);
        let focused_top = self.focus == Focus::Top;

        let rows = self
            .cluster
            .data
            .as_ref()
            .map_or_else(Vec::new, Cluster::partition_rows);
        let block = panel(format!("Partitions ({})", rows.len()), focused_top);
        let table = data_table(
            &PARTITION_COLUMNS,
            rows,
            9,
            focused_top,
            &[7, 8],
            |r, row, c| match (c, &self.cluster.data) {
                (1, _) => Look::fg(if row[1] == "UP" {
                    Color::Green
                } else {
                    Color::Red
                }),
                (7, Some(cluster)) => Look::usage(cluster.usage(r).cpus),
                (8, Some(cluster)) => Look::usage(cluster.usage(r).gpus),
                _ => Look::default(),
            },
        )
        .block(block);
        frame.render_stateful_widget(table, top, &mut self.partition_table);

        let selected = self
            .cluster
            .data
            .as_ref()
            .zip(self.partition_table.selected());
        let (title, rows, nodes) = match selected {
            Some((c, i)) => {
                let nodes = c.nodes_of(i);
                let title = format!("Nodes in {} ({})", c.partitions[i].name, nodes.len());
                (title, c.node_rows(i), nodes)
            }
            None => ("Nodes".into(), Vec::new(), Vec::new()),
        };
        // Usage is shown by the bars, so only the State cell carries the state color.
        let table = data_table(
            &NODE_COLUMNS,
            rows,
            7,
            !focused_top,
            &[2, 4, 5],
            |r, _, c| {
                let node = nodes[r];
                match c {
                    1 => Look::fg(match node.class() {
                        NodeClass::Idle => Color::Green,
                        NodeClass::Mixed => Color::Yellow,
                        NodeClass::Allocated => Color::Red,
                        NodeClass::Unavailable => Color::DarkGray,
                    }),
                    2 => Look::usage((node.alloc_cpus, node.cpus)),
                    4 => Look::usage((node.alloc_memory, node.real_memory)),
                    5 => {
                        let (used, total, _) = node.gpus();
                        Look::usage((used, total))
                    }
                    _ => Look::default(),
                }
            },
        )
        .block(panel(title, !focused_top));
        frame.render_stateful_widget(table, bottom, &mut self.node_table);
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

const BAR_WIDTH: usize = 10;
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

/// Content-sized columns with an inverted header; `stretch` absorbs spare width.
/// Columns in `bar_cols` get room for a usage bar after their text.
fn data_table(
    header: &[&'static str],
    rows: Rows,
    stretch: usize,
    focused: bool,
    bar_cols: &[usize],
    mut look: impl FnMut(usize, &[String], usize) -> Look,
) -> Table<'static> {
    let text_widths = column_widths(header, &rows);
    let widths: Vec<Constraint> = text_widths
        .iter()
        .enumerate()
        .map(|(i, &w)| {
            let w = if bar_cols.contains(&i) {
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
    let rows: Vec<Row> = rows
        .iter()
        .enumerate()
        .map(|(r, row)| {
            let cells: Vec<Line> = row
                .iter()
                .enumerate()
                .map(|(c, text)| {
                    let Look { style, usage } = look(r, row, c);
                    match usage.filter(|&(_, total)| total > 0) {
                        Some((used, total)) => {
                            let w = text_widths[c];
                            let mut spans = vec![Span::styled(format!("{text:<w$} "), style)];
                            spans.extend(usage_bar(used, total));
                            Line::from(spans)
                        }
                        None => Line::styled(text.clone(), style),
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
    Table::new(rows, widths)
        .header(Row::new(header.to_vec()).style(Style::new().bold().reversed()))
        .row_highlight_style(highlight)
        .highlight_symbol("> ")
}

fn pairs(pairs: &[(&str, String)]) -> Paragraph<'static> {
    let lines: Vec<Line> = pairs
        .iter()
        .map(|(k, v)| {
            Line::from(vec![
                Span::from(format!(" {k:<11}")).dim(),
                Span::from(v.clone()),
            ])
        })
        .collect();
    Paragraph::new(lines)
}

/// Restores the selection to `key` if it still exists, else clamps the old index.
fn reselect<K: PartialEq>(state: &mut TableState, keys: &[K], key: Option<&K>) {
    match key.and_then(|k| keys.iter().position(|x| x == k)) {
        Some(i) => state.select(Some(i)),
        None => clamp(state, keys.len()),
    }
}

fn clamp(state: &mut TableState, len: usize) {
    let sel = state.selected().map(|i| i.min(len.saturating_sub(1)));
    state.select(if len == 0 { None } else { sel.or(Some(0)) });
}

fn step(state: &mut TableState, len: usize, delta: isize) {
    if len == 0 {
        return;
    }
    let cur = state.selected().unwrap_or(0) as isize;
    state.select(Some((cur + delta).clamp(0, len as isize - 1) as usize));
}

/// Fetches on start, every `REFRESH`, and on `trigger`; stops when the UI hangs up.
struct Refresher<T> {
    trigger: Sender<()>,
    results: Receiver<Result<T>>,
}

impl<T: Send + 'static> Refresher<T> {
    fn spawn(fetch: impl Fn() -> Result<T> + Send + 'static) -> Self {
        let (trigger, trigger_rx) = mpsc::channel::<()>();
        let (result_tx, results) = mpsc::channel();
        thread::spawn(move || {
            loop {
                if result_tx.send(fetch()).is_err() {
                    return;
                }
                match trigger_rx.recv_timeout(REFRESH) {
                    Ok(()) | Err(RecvTimeoutError::Timeout) => {
                        // Collapse repeated `r` presses into one fetch.
                        while trigger_rx.try_recv().is_ok() {}
                    }
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        });
        Self { trigger, results }
    }
}

pub fn run(source: Source, tab: Tab) -> Result<()> {
    // ratatui::init installs a panic hook that restores the terminal.
    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, source, tab);
    ratatui::restore();
    result
}

/// Tails whatever target it was last given, every `LOG_REFRESH` and on each new target.
struct Tailer {
    targets: Sender<Option<LogTarget>>,
    results: Receiver<(LogTarget, Result<Vec<String>>)>,
}

impl Tailer {
    fn spawn(source: Source) -> Self {
        let (targets, targets_rx) = mpsc::channel::<Option<LogTarget>>();
        let (result_tx, results) = mpsc::channel();
        thread::spawn(move || {
            let mut target = None;
            loop {
                match targets_rx.recv_timeout(LOG_REFRESH) {
                    Ok(t) => {
                        // Only the latest target matters when the cursor moved quickly.
                        target = targets_rx.try_iter().last().unwrap_or(t);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                if let Some(t) = &target
                    && result_tx.send((t.clone(), source.tail(t))).is_err()
                {
                    return;
                }
            }
        });
        Self { targets, results }
    }
}

fn event_loop(terminal: &mut DefaultTerminal, source: Source, tab: Tab) -> Result<()> {
    let mut app = App::new(source.label(), tab);
    let jobs = {
        let source = source.clone();
        Refresher::spawn(move || source.fetch_jobs())
    };
    // Cluster data is only fetched once its tab has been opened.
    let mut cluster: Option<Refresher<Cluster>> = None;
    let tailer = Tailer::spawn(source.clone());
    let mut tailing: Option<LogTarget> = None;
    loop {
        if app.tab() == Tab::Cluster && cluster.is_none() {
            let source = source.clone();
            cluster = Some(Refresher::spawn(move || source.fetch_cluster()));
        }
        while let Ok(result) = jobs.results.try_recv() {
            app.apply_jobs(result);
        }
        if let Some(c) = &cluster {
            while let Ok(result) = c.results.try_recv() {
                app.apply_cluster(result);
            }
        }
        let wanted = app.log_target();
        if wanted != tailing {
            let _ = tailer.targets.send(wanted.clone());
            tailing = wanted;
        }
        while let Ok((target, result)) = tailer.results.try_recv() {
            app.apply_logs(&target, result);
        }
        terminal.draw(|f| app.draw(f))?;
        // Short poll keeps the "updated Ns ago" counter and new results flowing.
        if !event::poll(Duration::from_millis(250))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match app.on_key(key.code) {
            Some(Action::Quit) => return Ok(()),
            Some(Action::Refresh) => {
                let _ = match (app.tab(), &cluster) {
                    (Tab::Cluster, Some(c)) => c.trigger.send(()),
                    _ => jobs.trigger.send(()),
                };
                // Re-sending the target makes the tailer fetch now.
                if tailing.is_some() {
                    let _ = tailer.targets.send(tailing.clone());
                }
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer, style::Modifier};

    use super::*;

    fn fixtures() -> Source {
        Source::Fixtures("fixtures".into())
    }

    fn app(tab: Tab) -> App {
        let mut app = App::new("fixtures".into(), tab);
        app.apply_jobs(fixtures().fetch_jobs());
        app.apply_cluster(fixtures().fetch_cluster());
        app
    }

    fn render(app: &mut App) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn text(buf: &Buffer) -> String {
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    + "\n"
            })
            .collect()
    }

    #[test]
    fn jobs_tab_shows_table_and_details() {
        let mut app = app(Tab::Jobs);
        let text = text(&render(&mut app));
        let title = text.lines().next().unwrap();
        assert!(title.starts_with(" stop   1 Jobs   2 Cluster "), "{title}");
        assert!(title.ends_with("updated 0s ago "), "{title}");
        assert!(text.contains("alice@demo"), "{text}");
        assert!(text.contains("Jobs  R:2 PD:2"), "{text}");
        assert!(text.contains("> 4123456"), "{text}");
        assert!(text.contains("QOSMaxGRESPerUser"), "{text}");
        assert!(text.contains("Remaining  6:37:00"), "{text}");
        assert!(text.contains("logs/train-4123456.out"), "{text}");
    }

    #[test]
    fn details_follow_the_cursor() {
        let mut app = app(Tab::Jobs);
        app.on_key(KeyCode::Char('j'));
        app.on_key(KeyCode::Down);
        let text = text(&render(&mut app));
        assert!(text.contains("Job        4123501 sweep_lr"), "{text}");
        assert!(text.contains("Waiting"), "{text}");
    }

    #[test]
    fn selection_survives_refresh() {
        let mut app = app(Tab::Jobs);
        app.on_key(KeyCode::Char('j'));
        app.apply_jobs(fixtures().fetch_jobs());
        assert_eq!(app.selected_job, Some(4123460));
    }

    #[test]
    fn cluster_tab_shows_partitions_and_nodes() {
        let mut app = app(Tab::Jobs);
        app.on_key(KeyCode::Char('2'));
        let text = text(&render(&mut app));
        assert!(text.contains("Partitions (3)"), "{text}");
        assert!(text.contains("> cpu "), "{text}");
        assert!(text.contains("Nodes in cpu "), "{text}");
        assert!(text.contains("GPU types"), "{text}");
    }

    #[test]
    fn tab_key_moves_cursor_between_cluster_panels() {
        let mut app = app(Tab::Cluster);
        app.on_key(KeyCode::Char('j'));
        assert_eq!(app.selected_partition.as_deref(), Some("gpu"));
        app.on_key(KeyCode::Tab);
        app.on_key(KeyCode::Char('j'));
        assert_eq!(app.node_table.selected(), Some(1));
        assert_eq!(app.selected_partition.as_deref(), Some("gpu"));
        app.on_key(KeyCode::Char('1'));
        assert_eq!(app.focus, Focus::Top);
    }

    #[test]
    fn only_table_headers_are_inverted() {
        let mut app = app(Tab::Jobs);
        let buf = render(&mut app);
        let reversed = |y| buf[(0, y)].modifier.contains(Modifier::REVERSED);
        assert!(!reversed(0), "title bar");
        assert!(!reversed(1), "panel rule");
        assert!(reversed(2), "column header");
        assert!(!reversed(3), "selected row");
    }

    #[test]
    fn active_tab_is_inverted_cyan() {
        let buf = render(&mut app(Tab::Cluster));
        let title = text(&buf).lines().next().unwrap().to_string();
        let jobs = title.find("1 Jobs").unwrap() as u16;
        let cluster = title.find("2 Cluster").unwrap() as u16;
        assert_eq!(buf[(cluster, 0)].bg, Color::Cyan);
        assert_ne!(buf[(jobs, 0)].bg, Color::Cyan);
    }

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

    #[test]
    fn node_rows_have_bars_and_colored_state_only() {
        let mut app = app(Tab::Cluster);
        app.on_key(KeyCode::Char('j')); // gpu: every node has GPUs
        let buf = render(&mut app);
        let text = text(&buf);
        let (y, line) = text
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains("Nodes in gpu "))
            .map(|(y, _)| (y + 2, text.lines().nth(y + 2).unwrap()))
            .unwrap();
        assert_eq!(line.matches('█').count(), 3 * BAR_WIDTH, "{line}");
        let name_x = line.find("node009").unwrap() as u16;
        assert_eq!(
            buf[(name_x, y as u16)].fg,
            Color::Reset,
            "node name is not state-colored"
        );
    }

    #[test]
    fn only_job_state_cell_is_colored() {
        let buf = render(&mut app(Tab::Jobs));
        let text = text(&buf);
        let (y, line) = text
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains("isaac-train"))
            .unwrap();
        let x = |s: &str| line.find(s).unwrap() as u16;
        assert_eq!(buf[(x("RUNNING"), y as u16)].fg, Color::Green);
        assert_eq!(buf[(x("isaac-train"), y as u16)].fg, Color::Reset);
    }

    #[test]
    fn partition_rows_have_cpu_and_gpu_bars() {
        let text = text(&render(&mut app(Tab::Cluster)));
        let bars = |name: &str| {
            let line = text.lines().find(|l| l.contains(name)).unwrap();
            line.matches('█').count() / BAR_WIDTH
        };
        assert_eq!(bars("cpu "), 1, "CPU-only partition\n{text}");
        assert_eq!(bars("gpu "), 2);
    }

    #[test]
    fn left_right_always_switch_main_tabs() {
        let mut app = app(Tab::Jobs);
        app.on_key(KeyCode::Tab);
        app.on_key(KeyCode::Right);
        assert_eq!((app.tab, app.focus), (Tab::Cluster, Focus::Top));
        app.on_key(KeyCode::Tab);
        app.on_key(KeyCode::Left);
        assert_eq!((app.tab, app.focus), (Tab::Jobs, Focus::Top));
    }

    #[test]
    fn tab_toggles_jobs_and_details() {
        let mut app = app(Tab::Jobs);
        app.on_key(KeyCode::Tab);
        assert_eq!(app.focus, Focus::Bottom, "details");
        app.on_key(KeyCode::Tab);
        assert_eq!(app.focus, Focus::Top, "back to jobs");
    }

    fn logs_app() -> App {
        let mut app = app(Tab::Jobs);
        app.on_key(KeyCode::Tab);
        let target = app.log_target().expect("running job has logs");
        app.apply_logs(&target, fixtures().tail(&target));
        app
    }

    #[test]
    fn logs_view_tails_stdout_and_stderr() {
        let text = text(&render(&mut logs_app()));
        assert!(!text.contains(" Logs "), "no separate logs panel\n{text}");
        // Logs start right under the Stdout/Stderr rows of the one Details panel.
        let lines: Vec<&str> = text.lines().collect();
        let stderr_row = lines
            .iter()
            .position(|l| l.starts_with(" Stderr "))
            .unwrap();
        assert!(lines[stderr_row + 1].starts_with(" stdout ─"), "{text}");
        assert!(
            text.contains("epoch 1 100%  loss 0.812"),
            "progress redraws collapse\n{text}"
        );
        assert!(text.contains("saved checkpoint"), "{text}");
        assert!(text.contains(" stderr ─"), "{text}");
        assert!(text.contains("clipped to 1.0"), "newest stderr line\n{text}");
    }

    #[test]
    fn logs_scroll_back_and_follow() {
        let mut app = logs_app();
        app.on_key(KeyCode::Char('k'));
        app.on_key(KeyCode::Up);
        assert_eq!(app.log_scroll, 2);
        let text = text(&render(&mut app));
        assert!(!text.contains("saved checkpoint"), "{text}");
        assert!(
            text.contains("Remaining"),
            "fields stay pinned while logs scroll"
        );
        app.on_key(KeyCode::Char('G'));
        assert_eq!(app.log_scroll, 0);
    }

    #[test]
    fn logs_from_a_previous_job_are_dropped() {
        let mut app = logs_app();
        let old = app.log_target().unwrap();
        app.on_key(KeyCode::Tab);
        app.on_key(KeyCode::Char('j'));
        assert!(app.logs.is_none(), "moving the cursor clears logs");
        app.apply_logs(&old, Ok(vec!["stale".into()]));
        assert!(app.logs.is_none());
    }

    #[test]
    fn pending_jobs_have_no_logs_yet() {
        let mut app = app(Tab::Jobs);
        for _ in 0..2 {
            app.on_key(KeyCode::Char('j'));
        }
        assert!(app.log_target().is_none());
        assert!(text(&render(&mut app)).contains("Not started yet"));
    }

    #[test]
    fn nothing_is_underlined() {
        for tab in Tab::ALL {
            let buf = render(&mut app(tab));
            assert!(
                buf.content
                    .iter()
                    .all(|c| !c.modifier.contains(Modifier::UNDERLINED)),
                "{tab:?}"
            );
        }
    }

    #[test]
    fn fetch_error_shows_in_status_line() {
        let mut app = App::new("fixtures".into(), Tab::Cluster);
        app.apply_cluster(Source::Fixtures("missing-dir".into()).fetch_cluster());
        let text = text(&render(&mut app));
        assert!(
            text.contains("error: reading missing-dir/partitions.json"),
            "{text}"
        );
    }
}
