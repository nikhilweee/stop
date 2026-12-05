//! Interactive UI: tabs of stacked panels. Fetches run on background threads so ssh
//! never blocks input.

use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use clap::ValueEnum;
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::{
        event::{
            self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind,
            KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        },
        execute,
    },
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Row, Table, TableState},
};

use crate::{
    cluster::{self, Cluster, NODE_COLUMNS, NodeClass, PARTITION_COLUMNS},
    config::{self, Config},
    jobs::{self, Job, Squeue},
    logs::{FULL_TAIL_BYTES, LogTarget, Logs, TAIL_BYTES},
    slurm::{Rows, column_widths},
    source::Source,
    table::View,
};

const REFRESH: Duration = Duration::from_secs(5);
/// sacct is slower than squeue and finished jobs change rarely.
const DONE_REFRESH: Duration = Duration::from_secs(30);
/// Window used when `c` reveals finished jobs that `--since 0` hid.
const DEFAULT_SINCE: u64 = 24 * 3600;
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

/// The three tables whose columns and sort the user can pick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Which {
    Jobs,
    Partitions,
    Nodes,
}

impl Which {
    fn title(self) -> &'static str {
        match self {
            Which::Jobs => "Jobs",
            Which::Partitions => "Partitions",
            Which::Nodes => "Nodes",
        }
    }

    fn names(self) -> Vec<&'static str> {
        match self {
            Which::Jobs => jobs::COLUMNS.iter().map(|c| c.name).collect(),
            Which::Partitions => PARTITION_COLUMNS.iter().map(|c| c.name).collect(),
            Which::Nodes => NODE_COLUMNS.iter().map(|c| c.name).collect(),
        }
    }
}

/// Each table's picked columns and sort.
struct Views {
    jobs: View,
    partitions: View,
    nodes: View,
}

impl Views {
    /// Also returns a warning naming any column the config has that stop does not.
    fn new(config: &Config) -> (Self, Option<String>) {
        let (jobs, mut unknown) = View::new(jobs::COLUMNS, &config.jobs);
        let (partitions, u) = View::new(PARTITION_COLUMNS, &config.partitions);
        unknown.extend(u);
        let (nodes, u) = View::new(NODE_COLUMNS, &config.nodes);
        unknown.extend(u);
        let warning = (!unknown.is_empty())
            .then(|| format!("config: unknown columns {}", unknown.join(", ")));
        (
            Self {
                jobs,
                partitions,
                nodes,
            },
            warning,
        )
    }

    fn get(&self, which: Which) -> &View {
        match which {
            Which::Jobs => &self.jobs,
            Which::Partitions => &self.partitions,
            Which::Nodes => &self.nodes,
        }
    }

    fn get_mut(&mut self, which: Which) -> &mut View {
        match which {
            Which::Jobs => &mut self.jobs,
            Which::Partitions => &mut self.partitions,
            Which::Nodes => &mut self.nodes,
        }
    }

    fn config(&self) -> Config {
        Config {
            jobs: self.jobs.save(jobs::COLUMNS),
            partitions: self.partitions.save(PARTITION_COLUMNS),
            nodes: self.nodes.save(NODE_COLUMNS),
        }
    }
}

/// Each table's filter text, by `Which`. Kept for the session only.
#[derive(Default)]
struct Filters([String; 3]);

impl Filters {
    fn get(&self, which: Which) -> &str {
        &self.0[which as usize]
    }

    fn get_mut(&mut self, which: Which) -> &mut String {
        &mut self.0[which as usize]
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

/// The `o` overlay: one table's columns, with a cursor.
struct Options {
    which: Which,
    /// Position in the view's `order`.
    cursor: usize,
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
    /// Jobs that ended within `since` seconds, from sacct.
    done: Feed<Vec<Job>>,
    show_done: bool,
    since: u64,
    cluster: Feed<Cluster>,
    logs: Option<Logs>,
    log_error: Option<String>,
    /// Lines scrolled back from the end; 0 follows new output.
    log_scroll: usize,
    /// The selected job's logs fill the screen.
    full_logs: bool,
    /// Full-screen logs show raw control characters instead of rendering them.
    verbatim: bool,
    /// The `?` overlay listing every key.
    help: bool,
    options: Option<Options>,
    views: Views,
    filters: Filters,
    /// The table whose filter is being typed in the bottom bar.
    typing: Option<Which>,
    /// Where picks are saved; none in tests.
    config_path: Option<PathBuf>,
    config_error: Option<String>,
    job_table: TableState,
    partition_table: TableState,
    node_table: TableState,
    /// Selections follow the job/partition/node across refreshes and sorts, not the row index.
    selected_job: Option<u64>,
    selected_partition: Option<String>,
    selected_node: Option<String>,
    hits: Hits,
}

/// Where the last frame put things: for mouse hit-tests and page sizes.
#[derive(Default)]
struct Hits {
    /// Column range of each tab label on the title row.
    tabs: Vec<(u16, u16, Tab)>,
    top: Rect,
    bottom: Rect,
    /// Column ranges of each panel's header row, with the column each one shows.
    top_header: Vec<(u16, u16, usize)>,
    bottom_header: Vec<(u16, u16, usize)>,
    /// The scrolling log lines inside Details; empty when none are shown.
    logs: Rect,
}

/// Rows a panel spends on its title rule and column header before the first data row.
const TABLE_CHROME: u16 = 2;
/// Lines one mouse-wheel step scrolls the logs.
const WHEEL_LOG_LINES: isize = 3;

impl App {
    pub fn new(source_label: String, tab: Tab, since: u64) -> Self {
        Self {
            source_label,
            tab,
            focus: Focus::Top,
            jobs: Feed::new(),
            done: Feed::new(),
            show_done: since > 0,
            since: if since > 0 { since } else { DEFAULT_SINCE },
            cluster: Feed::new(),
            logs: None,
            log_error: None,
            log_scroll: 0,
            full_logs: false,
            verbatim: false,
            help: false,
            options: None,
            views: Views::new(&Config::default()).0,
            filters: Filters::default(),
            typing: None,
            config_path: None,
            config_error: None,
            job_table: TableState::default(),
            partition_table: TableState::default(),
            node_table: TableState::default(),
            selected_job: None,
            selected_partition: None,
            selected_node: None,
            hits: Hits::default(),
        }
    }

    /// Takes columns and sorts from the config file, and saves later picks there.
    fn use_config(&mut self, path: PathBuf) {
        let (views, warning) = match config::load(&path) {
            Ok(config) => Views::new(&config),
            Err(e) => (Views::new(&Config::default()).0, Some(format!("{e:#}"))),
        };
        self.views = views;
        self.config_error = warning;
        self.config_path = Some(path);
    }

    fn save_config(&mut self) {
        if let Some(path) = &self.config_path {
            self.config_error = config::save(path, &self.views.config())
                .err()
                .map(|e| format!("{e:#}"));
        }
    }

    /// The table that sort keys and `o` act on: the jobs table on its tab, else the
    /// focused cluster panel.
    fn which(&self) -> Which {
        match (self.tab, self.focus) {
            (Tab::Jobs, _) => Which::Jobs,
            (Tab::Cluster, Focus::Top) => Which::Partitions,
            (Tab::Cluster, Focus::Bottom) => Which::Nodes,
        }
    }

    /// Re-sorts after a pick: the cursor stays on the same job, partition and node.
    fn resort(&mut self) {
        self.reselect_job();
        self.reselect_cluster();
    }

    fn sort_by(&mut self, which: Which, column: usize) {
        self.views.get_mut(which).sort_by(column);
        self.resort();
        self.save_config();
    }

    pub fn apply_jobs(&mut self, result: Result<Squeue>) {
        self.jobs.apply(result);
        self.reselect_job();
    }

    pub fn apply_done(&mut self, result: Result<Vec<Job>>) {
        self.done.apply(result);
        self.reselect_job();
    }

    fn listed(&self) -> Vec<&Job> {
        listed(
            &self.jobs,
            &self.done,
            self.show_done,
            &self.views.jobs,
            self.filters.get(Which::Jobs),
        )
    }

    fn job_ids(&self) -> Vec<u64> {
        self.listed().iter().map(|j| j.job_id).collect()
    }

    fn reselect_job(&mut self) {
        let ids = self.job_ids();
        reselect(&mut self.job_table, &ids, self.selected_job.as_ref());
        self.select_job(self.job_table.selected().map(|i| ids[i]));
    }

    /// Whether sacct should be polled.
    pub fn show_done(&self) -> bool {
        self.show_done
    }

    pub fn since(&self) -> u64 {
        self.since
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
        let jobs = self.listed();
        let job = jobs.iter().find(|j| Some(j.job_id) == self.selected_job)?;
        let bytes = if self.full_logs {
            FULL_TAIL_BYTES
        } else {
            TAIL_BYTES
        };
        LogTarget::for_job(job, bytes)
    }

    /// Ignores tails that arrive after the cursor moved to another job, or after the view
    /// switched between the panel and full screen (which read different amounts).
    pub fn apply_logs(&mut self, target: &LogTarget, result: Result<Vec<String>>) {
        if self.log_target().as_ref() != Some(target) {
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
        self.reselect_cluster();
    }

    fn reselect_cluster(&mut self) {
        let names = self.partition_names();
        reselect(
            &mut self.partition_table,
            &names,
            self.selected_partition.as_ref(),
        );
        self.selected_partition = self.partition_table.selected().map(|i| names[i].clone());
        self.reselect_node();
    }

    fn reselect_node(&mut self) {
        let nodes = self.node_names();
        reselect(&mut self.node_table, &nodes, self.selected_node.as_ref());
        self.selected_node = self.node_table.selected().map(|i| nodes[i].clone());
    }

    /// Partitions as listed.
    fn partition_names(&self) -> Vec<String> {
        self.cluster.data.as_ref().map_or_else(Vec::new, |c| {
            c.sorted_partitions(&self.views.partitions, self.filters.get(Which::Partitions))
                .iter()
                .map(|p| p.name.clone())
                .collect()
        })
    }

    /// Nodes of the selected partition, as listed.
    fn node_names(&self) -> Vec<String> {
        let Some(c) = &self.cluster.data else {
            return Vec::new();
        };
        let parts =
            c.sorted_partitions(&self.views.partitions, self.filters.get(Which::Partitions));
        match self.partition_table.selected().and_then(|i| parts.get(i)) {
            Some(p) => c
                .sorted_nodes(
                    p,
                    &cluster::node_view(&self.views.nodes, p),
                    self.filters.get(Which::Nodes),
                )
                .iter()
                .map(|n| n.name.clone())
                .collect(),
            None => Vec::new(),
        }
    }

    pub fn tab(&self) -> Tab {
        self.tab
    }

    pub fn on_key(&mut self, code: KeyCode) -> Option<Action> {
        if let Some(which) = self.typing {
            self.on_filter_key(which, code);
            return None;
        }
        if self.help {
            if matches!(code, KeyCode::Esc | KeyCode::Char('q' | '?')) {
                self.help = false;
            }
            return None;
        }
        if code == KeyCode::Char('?') {
            self.help = true;
            return None;
        }
        if self.options.is_some() {
            self.on_options_key(code);
            return None;
        }
        if self.full_logs {
            return self.on_full_logs_key(code);
        }
        match code {
            KeyCode::Char('q') => return Some(Action::Quit),
            KeyCode::Char('/') => self.typing = Some(self.which()),
            KeyCode::Esc => {
                let which = self.which();
                self.filters.get_mut(which).clear();
                self.resort();
            }
            KeyCode::Char('o') => {
                self.options = Some(Options {
                    which: self.which(),
                    cursor: 0,
                });
            }
            KeyCode::Char('<' | '>') => {
                let which = self.which();
                let delta = if code == KeyCode::Char('<') { -1 } else { 1 };
                self.views.get_mut(which).shift_sort(delta);
                self.resort();
                self.save_config();
            }
            KeyCode::Char('i') => {
                let which = self.which();
                let sort = self.views.get(which).sort;
                self.sort_by(which, sort);
            }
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
            KeyCode::PageDown => self.move_by(self.page()),
            KeyCode::PageUp => self.move_by(-self.page()),
            KeyCode::Char('G') | KeyCode::End => self.log_scroll = 0,
            // Clamped to the first line when drawn.
            KeyCode::Char('g') | KeyCode::Home => self.log_scroll = usize::MAX,
            KeyCode::Char('c') => {
                self.show_done = !self.show_done;
                self.reselect_job();
            }
            KeyCode::Enter if self.tab == Tab::Jobs && self.log_target().is_some() => {
                self.full_logs = true;
                self.log_scroll = 0;
            }
            _ => {}
        }
        None
    }

    /// The table narrows as each key is typed; enter keeps the filter, esc drops it.
    fn on_filter_key(&mut self, which: Which, code: KeyCode) {
        let filter = self.filters.get_mut(which);
        match code {
            KeyCode::Enter => self.typing = None,
            KeyCode::Esc => {
                filter.clear();
                self.typing = None;
            }
            KeyCode::Backspace => {
                filter.pop();
            }
            KeyCode::Char(c) => filter.push(c),
            _ => {}
        }
        self.resort();
    }

    /// Changes show at once; the file is written when the overlay closes.
    fn on_options_key(&mut self, code: KeyCode) {
        let Some(Options { which, cursor }) = self.options else {
            return;
        };
        let view = self.views.get_mut(which);
        let last = view.order.len() - 1;
        let cursor = match code {
            KeyCode::Esc | KeyCode::Char('q' | 'o') => {
                self.options = None;
                self.save_config();
                return;
            }
            KeyCode::Char('j') | KeyCode::Down => (cursor + 1).min(last),
            KeyCode::Char('k') | KeyCode::Up => cursor.saturating_sub(1),
            KeyCode::Char('J') => view.shift(cursor, 1),
            KeyCode::Char('K') => view.shift(cursor, -1),
            KeyCode::Char('x') => {
                view.toggle(cursor);
                cursor
            }
            KeyCode::Char('s') => {
                let column = view.order[cursor].0;
                view.sort_by(column);
                cursor
            }
            _ => cursor,
        };
        self.options = Some(Options { which, cursor });
        self.resort();
    }

    fn on_full_logs_key(&mut self, code: KeyCode) -> Option<Action> {
        match code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.full_logs = false;
                self.log_scroll = 0;
            }
            KeyCode::Char('r') => return Some(Action::Refresh),
            KeyCode::Char('v') => self.verbatim = !self.verbatim,
            KeyCode::Char('j') | KeyCode::Down => self.scroll_logs(1),
            KeyCode::Char('k') | KeyCode::Up => self.scroll_logs(-1),
            KeyCode::PageDown => self.scroll_logs(self.page()),
            KeyCode::PageUp => self.scroll_logs(-self.page()),
            // Clamped to the first line when drawn.
            KeyCode::Char('g') | KeyCode::Home => self.log_scroll = usize::MAX,
            KeyCode::Char('G') | KeyCode::End => self.log_scroll = 0,
            _ => {}
        }
        None
    }

    /// Down moves toward the newest output, up scrolls back.
    fn scroll_logs(&mut self, delta: isize) {
        self.log_scroll = self.log_scroll.saturating_add_signed(-delta);
    }

    /// Rows visible in the focused panel, as drawn last.
    fn page(&self) -> isize {
        if self.full_logs {
            return (self.hits.logs.height.saturating_sub(1)).max(1) as isize;
        }
        let rows = match (self.tab, self.focus) {
            (_, Focus::Top) => self.hits.top.height.saturating_sub(TABLE_CHROME),
            // Minus the stdout rule above the lines.
            (Tab::Jobs, Focus::Bottom) => self.hits.logs.height.saturating_sub(1),
            (Tab::Cluster, Focus::Bottom) => self.hits.bottom.height.saturating_sub(TABLE_CHROME),
        };
        rows.max(1) as isize
    }

    /// Clicks pick a tab, focus a panel and select the row under the pointer; the wheel
    /// moves whichever panel it is over.
    pub fn on_mouse(&mut self, event: MouseEvent) {
        if self.help || self.options.is_some() {
            return;
        }
        if self.full_logs {
            match event.kind {
                MouseEventKind::ScrollDown => self.scroll_logs(WHEEL_LOG_LINES),
                MouseEventKind::ScrollUp => self.scroll_logs(-WHEEL_LOG_LINES),
                _ => {}
            }
            return;
        }
        let at = Position::new(event.column, event.row);
        let (focus, area) = if self.hits.top.contains(at) {
            (Focus::Top, self.hits.top)
        } else if self.hits.bottom.contains(at) {
            (Focus::Bottom, self.hits.bottom)
        } else {
            if let MouseEventKind::Down(MouseButton::Left) = event.kind
                && let Some(&(.., tab)) = self
                    .hits
                    .tabs
                    .iter()
                    .find(|&&(x0, x1, _)| event.row == 0 && (x0..x1).contains(&event.column))
            {
                self.switch_tab(tab);
            }
            return;
        };
        let logs = self.tab == Tab::Jobs && focus == Focus::Bottom;
        let wheel = if logs { WHEEL_LOG_LINES } else { 1 };
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.focus = focus;
                let header = match focus {
                    Focus::Top => &self.hits.top_header,
                    Focus::Bottom => &self.hits.bottom_header,
                };
                // The header sits right under the panel's title rule.
                if !logs && event.row == area.y + 1 {
                    if let Some(&(.., column)) = header
                        .iter()
                        .find(|&&(x0, x1, _)| (x0..x1).contains(&event.column))
                    {
                        self.sort_by(self.which(), column);
                    }
                } else if !logs && event.row >= area.y + TABLE_CHROME {
                    let row = (event.row - area.y - TABLE_CHROME) as usize;
                    self.select_row(row);
                }
            }
            MouseEventKind::ScrollDown => {
                self.focus = focus;
                self.move_by(wheel);
            }
            MouseEventKind::ScrollUp => {
                self.focus = focus;
                self.move_by(-wheel);
            }
            _ => {}
        }
    }

    /// Selects the `row`th visible row of the focused table, if there is one.
    fn select_row(&mut self, row: usize) {
        let (state, len) = match (self.tab, self.focus) {
            (Tab::Jobs, Focus::Top) => (&self.job_table, self.job_ids().len()),
            (Tab::Cluster, Focus::Top) => (&self.partition_table, self.partition_names().len()),
            (Tab::Cluster, Focus::Bottom) => (&self.node_table, self.node_names().len()),
            (Tab::Jobs, Focus::Bottom) => return,
        };
        let index = state.offset() + row;
        if index < len {
            let current = state.selected().unwrap_or(0);
            self.move_by(index as isize - current as isize);
        }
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
                let ids = self.job_ids();
                step(&mut self.job_table, ids.len(), delta);
                self.select_job(self.job_table.selected().map(|i| ids[i]));
            }
            (Tab::Jobs, Focus::Bottom) => self.scroll_logs(delta),
            (Tab::Cluster, Focus::Top) => {
                let names = self.partition_names();
                let before = self.partition_table.selected();
                step(&mut self.partition_table, names.len(), delta);
                self.selected_partition = self.partition_table.selected().map(|i| names[i].clone());
                if self.partition_table.selected() != before {
                    // A new partition's nodes start at the top.
                    self.node_table = TableState::default();
                    self.selected_node = None;
                    self.reselect_node();
                }
            }
            (Tab::Cluster, Focus::Bottom) => {
                let nodes = self.node_names();
                step(&mut self.node_table, nodes.len(), delta);
                self.selected_node = self.node_table.selected().map(|i| nodes[i].clone());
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
            _ if self.full_logs => self.draw_full_logs(frame, body),
            Tab::Jobs => self.draw_jobs(frame, body),
            Tab::Cluster => self.draw_cluster(frame, body),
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
        let hints = match (self.tab, self.focus) {
            _ if self.full_logs => {
                if self.verbatim {
                    " esc back  j/k pgup/pgdn scroll  g top  G follow  v rendered  ? help"
                } else {
                    " esc back  j/k pgup/pgdn scroll  g top  G follow  v verbatim  ? help"
                }
            }
            (Tab::Jobs, Focus::Bottom) => {
                " ←/→ tabs  tab panel  G follow  enter full screen  / filter  o options  ? help  q quit"
            }
            (Tab::Jobs, Focus::Top) => {
                " ←/→ tabs  tab panel  enter logs  c finished  / filter  o options  ? help  q quit"
            }
            _ => " ←/→ tabs  tab panel  / filter  o options  ? help  q quit",
        };
        let status_line = match (self.typing, error) {
            (Some(which), _) => {
                let prompt = format!(" /{}", self.filters.get(which));
                frame.set_cursor_position((status.x + prompt.chars().count() as u16, status.y));
                Line::from(prompt)
            }
            (None, Some(e)) => Line::from(format!(" error: {e}")).fg(Color::Red),
            (None, None) => Line::from(hints).dim(),
        };
        frame.render_widget(status_line, status);
        if let Some(options) = &self.options {
            draw_options(frame, options, self.views.get(options.which));
        }
        if self.help {
            draw_help(frame);
        }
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
        self.hits = Hits {
            tabs: std::mem::take(&mut self.hits.tabs),
            top,
            bottom,
            ..Hits::default()
        };

        // Field borrows, so the table state below can still be borrowed mutably.
        let view = &self.views.jobs;
        let filter = self.filters.get(Which::Jobs);
        let jobs = listed(&self.jobs, &self.done, self.show_done, view, filter);
        let all = listed(&self.jobs, &self.done, self.show_done, view, "");
        let (rows, (r, pd)) = self.jobs.data.as_ref().map_or_else(
            || (Vec::new(), (0, 0)),
            |q| (view.rows(jobs::COLUMNS, &jobs, &q.now()), q.counts()),
        );
        let done = if !self.show_done {
            "· done hidden".to_string()
        } else {
            let n = all.iter().filter(|j| j.is_done()).count();
            format!("· {n} done ({})", fmt_age(self.since))
        };
        let title = format!("Jobs  {r} running · {pd} pending {done}");
        let block = panel(filtered(title, filter, jobs.len(), all.len()), focused_top);
        let no_matches = jobs.is_empty() && !filter.is_empty();
        let (table, header) = data_table(
            view.header(jobs::COLUMNS),
            &view.names(jobs::COLUMNS),
            rows,
            "Name",
            top,
            focused_top,
            &[],
            |r, column| {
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
            },
        );
        self.hits.top_header = with_columns(header, view.visible());
        frame.render_stateful_widget(table.block(block), top, &mut self.job_table);
        if no_matches {
            draw_no_matches(frame, top);
        }

        let block = panel("Details".into(), !focused_top);
        let details_area = block.inner(bottom);
        frame.render_widget(block, bottom);

        let job = self.jobs.data.as_ref().zip(self.job_table.selected());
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
        // Never scroll past a full screen of the longest file's first lines.
        let max_scroll = logs
            .sections
            .iter()
            .zip(areas.iter())
            .map(|(s, a)| {
                s.lines
                    .len()
                    .saturating_sub(a.height.saturating_sub(1) as usize)
            })
            .max()
            .unwrap_or(0);
        self.log_scroll = self.log_scroll.min(max_scroll);
        for (section, &area) in logs.sections.iter().zip(areas.iter()) {
            let shown = if verbatim {
                &section.verbatim
            } else {
                &section.lines
            };
            let body_rows = area.height.saturating_sub(1) as usize;
            let end = shown.len().saturating_sub(self.log_scroll);
            let start = end.saturating_sub(body_rows);
            // The full path is already in the Stdout/Stderr rows above.
            let rule = "─".repeat((area.width as usize).saturating_sub(section.label.len() + 3));
            let mut lines = vec![Line::from(vec![
                Span::from(format!(" {} ", section.label)).bold(),
                Span::from(rule).fg(Color::DarkGray),
            ])];
            if shown.is_empty() {
                lines.push(Line::from(" (empty)").dim());
            }
            lines.extend(shown[start..end].iter().map(|l| {
                let mut spans = vec![Span::from(" ")];
                spans.extend(l.spans.iter().cloned());
                Line::from(spans)
            }));
            frame.render_widget(Paragraph::new(lines), area);
        }
    }

    /// The selected job's logs across the whole body, titled with the job and stdout path.
    fn draw_full_logs(&mut self, frame: &mut Frame, area: Rect) {
        let jobs = self.listed();
        let title = match jobs.iter().find(|j| Some(j.job_id) == self.selected_job) {
            Some(job) => format!("{} {}  {}", job.id(), job.name, job.stdout_expanded),
            None => "Logs".to_string(),
        };
        let mode = if self.verbatim { "  [verbatim]" } else { "" };
        let block = panel(format!("{title}{mode}"), true);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        self.hits = Hits {
            tabs: std::mem::take(&mut self.hits.tabs),
            logs: inner,
            ..Hits::default()
        };
        self.draw_logs(frame, inner, self.verbatim);
    }

    fn draw_cluster(&mut self, frame: &mut Frame, area: Rect) {
        let [top, bottom] =
            Layout::vertical([Constraint::Percentage(40), Constraint::Fill(1)]).areas(area);
        let focused_top = self.focus == Focus::Top;
        self.hits = Hits {
            tabs: std::mem::take(&mut self.hits.tabs),
            top,
            bottom,
            ..Hits::default()
        };

        let Some(c) = &self.cluster.data else {
            let (table, _) = data_table(
                Vec::new(),
                &[],
                Vec::new(),
                "",
                top,
                focused_top,
                &[],
                |_, _| Look::default(),
            );
            frame.render_widget(table.block(panel("Partitions".into(), focused_top)), top);
            frame.render_widget(panel("Nodes".into(), !focused_top), bottom);
            return;
        };
        let view = &self.views.partitions;
        let filter = self.filters.get(Which::Partitions);
        let parts = c.sorted_partitions(view, filter);
        let rows = view.rows(PARTITION_COLUMNS, &parts, c);
        // The all row is not a partition.
        let total = c.partitions.len().saturating_sub(1);
        let shown = parts.len().saturating_sub(1);
        let block = panel(
            filtered(format!("Partitions ({total})"), filter, shown, total),
            focused_top,
        );
        let (table, header) = data_table(
            view.header(PARTITION_COLUMNS),
            &view.names(PARTITION_COLUMNS),
            rows,
            "GPU types",
            top,
            focused_top,
            &["CPUs", "GPUs"],
            |r, column| {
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
            },
        );
        self.hits.top_header = with_columns(header, view.visible());
        frame.render_stateful_widget(table.block(block), top, &mut self.partition_table);

        let Some(&p) = self.partition_table.selected().and_then(|i| parts.get(i)) else {
            frame.render_widget(panel("Nodes".into(), !focused_top), bottom);
            return;
        };
        let view = cluster::node_view(&self.views.nodes, p);
        let filter = self.filters.get(Which::Nodes);
        let nodes = c.sorted_nodes(p, &view, filter);
        let total = p.nodes.len();
        let title = if p.all {
            format!("All nodes ({total})")
        } else {
            format!("Nodes in {} ({total})", p.name)
        };
        let title = filtered(title, filter, nodes.len(), total);
        // Usage is shown by the bars, so only the State cell carries the state color.
        let (table, header) = data_table(
            view.header(NODE_COLUMNS),
            &view.names(NODE_COLUMNS),
            view.rows(NODE_COLUMNS, &nodes, &()),
            "Reason",
            bottom,
            !focused_top,
            &["CPUs", "Mem(G)", "GPUs"],
            |r, column| {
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
                    "GPUs" => {
                        let (used, total, _) = node.gpus();
                        Look::usage((used, total))
                    }
                    _ => Look::default(),
                }
            },
        );
        self.hits.bottom_header = with_columns(header, view.visible());
        frame.render_stateful_widget(
            table.block(panel(title, !focused_top)),
            bottom,
            &mut self.node_table,
        );
        if nodes.is_empty() && !filter.is_empty() {
            draw_no_matches(frame, bottom);
        }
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

/// Pairs each header range with the column it shows.
fn with_columns(ranges: Vec<(u16, u16)>, visible: Vec<usize>) -> Vec<(u16, u16, usize)> {
    ranges
        .into_iter()
        .zip(visible)
        .map(|((x0, x1), c)| (x0, x1, c))
        .collect()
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
        ],
    ),
    (
        "Full-screen logs",
        &[
            ("v", "rendered or verbatim"),
            ("esc or q", "go back"),
            ("j/k pgup/pgdn g G", "scroll as in details"),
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

/// The queue and, when shown, finished jobs, filtered and sorted: the rows of the Jobs table.
fn listed<'a>(
    jobs: &'a Feed<Squeue>,
    done: &'a Feed<Vec<Job>>,
    show_done: bool,
    view: &View,
    filter: &str,
) -> Vec<&'a Job> {
    let Some(q) = &jobs.data else {
        return Vec::new();
    };
    let done = match &done.data {
        Some(done) if show_done => done.as_slice(),
        _ => &[],
    };
    let mut listed = q.with_done(done);
    view.filter(jobs::COLUMNS, &mut listed, &q.now(), filter);
    view.sort(jobs::COLUMNS, &mut listed, &q.now());
    listed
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

/// Content-sized columns with an inverted header; the `stretch` column absorbs spare
/// width, or the last one when it is hidden. Columns in `bars` get room for a usage bar
/// after their text. Also returns where each header cell is on screen, for clicks.
#[allow(clippy::too_many_arguments)]
fn data_table(
    header: Vec<String>,
    names: &[&str],
    rows: Rows,
    stretch: &str,
    area: Rect,
    focused: bool,
    bars: &[&str],
    mut look: impl FnMut(usize, &str) -> Look,
) -> (Table<'static>, Vec<(u16, u16)>) {
    let labels: Vec<&str> = header.iter().map(String::as_str).collect();
    let text_widths = column_widths(&labels, &rows);
    let stretch = names
        .iter()
        .position(|n| *n == stretch)
        .unwrap_or(names.len().saturating_sub(1));
    let widths: Vec<Constraint> = text_widths
        .iter()
        .zip(names)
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
                .zip(names)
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
    let ranges = fitted.iter().map(|r| (r.x, r.x + r.width)).collect();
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

/// Fetches on start, every `every`, and on `trigger`; stops when the UI hangs up.
struct Refresher<T> {
    trigger: Sender<()>,
    results: Receiver<Result<T>>,
}

impl<T: Send + 'static> Refresher<T> {
    fn spawn(every: Duration, fetch: impl Fn() -> Result<T> + Send + 'static) -> Self {
        let (trigger, trigger_rx) = mpsc::channel::<()>();
        let (result_tx, results) = mpsc::channel();
        thread::spawn(move || {
            loop {
                if result_tx.send(fetch()).is_err() {
                    return;
                }
                match trigger_rx.recv_timeout(every) {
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

pub fn run(
    source: Source,
    tab: Tab,
    since: u64,
    mouse: bool,
    config: Option<PathBuf>,
) -> Result<()> {
    // ratatui::init installs a panic hook that restores the terminal.
    let mut terminal = ratatui::init();
    if mouse {
        execute!(std::io::stdout(), EnableMouseCapture)?;
        // Chained in front of ratatui's hook, which does not know about the mouse.
        let restore = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = execute!(std::io::stdout(), DisableMouseCapture);
            restore(info);
        }));
    }
    let mut app = App::new(source.label(), tab, since);
    if let Some(path) = config {
        app.use_config(path);
    }
    let result = event_loop(&mut terminal, source, app);
    if mouse {
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
    }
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

fn event_loop(terminal: &mut DefaultTerminal, source: Source, mut app: App) -> Result<()> {
    let jobs = {
        let source = source.clone();
        Refresher::spawn(REFRESH, move || source.fetch_jobs())
    };
    // Polled only while shown; dropping it stops the thread.
    let mut done: Option<Refresher<Vec<Job>>> = None;
    // Cluster data is only fetched once its tab has been opened.
    let mut cluster: Option<Refresher<Cluster>> = None;
    let tailer = Tailer::spawn(source.clone());
    let mut tailing: Option<LogTarget> = None;
    loop {
        if app.tab() == Tab::Cluster && cluster.is_none() {
            let source = source.clone();
            cluster = Some(Refresher::spawn(REFRESH, move || source.fetch_cluster()));
        }
        if app.show_done() != done.is_some() {
            done = app.show_done().then(|| {
                let (source, since) = (source.clone(), app.since());
                Refresher::spawn(DONE_REFRESH, move || source.fetch_done(since))
            });
        }
        if let Some(d) = &done {
            while let Ok(result) = d.results.try_recv() {
                app.apply_done(result);
            }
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
        let key = match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => key,
            Event::Mouse(m) => {
                app.on_mouse(m);
                continue;
            }
            _ => continue,
        };
        // Raw mode swallows SIGINT, so ctrl+c arrives as a key.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Ok(());
        }
        match app.on_key(key.code) {
            Some(Action::Quit) => return Ok(()),
            Some(Action::Refresh) => {
                let _ = match (app.tab(), &cluster) {
                    (Tab::Cluster, Some(c)) => c.trigger.send(()),
                    _ => jobs.trigger.send(()),
                };
                if let (Tab::Jobs, Some(d)) = (app.tab(), &done) {
                    let _ = d.trigger.send(());
                }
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
        let mut app = App::new("fixtures".into(), tab, DEFAULT_SINCE);
        app.apply_jobs(fixtures().fetch_jobs());
        app.apply_done(fixtures().fetch_done(DEFAULT_SINCE));
        app.apply_cluster(fixtures().fetch_cluster());
        app
    }

    /// Moves the jobs cursor onto `id`.
    fn select(app: &mut App, id: u64) {
        let ids = app.job_ids();
        let at = ids.iter().position(|&i| i == id).unwrap() as isize;
        let cur = app.job_table.selected().unwrap_or(0) as isize;
        app.move_by(at - cur);
        assert_eq!(app.selected_job, Some(id));
    }

    fn render(app: &mut App) -> Buffer {
        render_rows(app, 30)
    }

    fn render_width(app: &mut App, width: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, 30)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn render_rows(app: &mut App, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(140, height)).unwrap();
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
        assert!(
            text.contains("Jobs  2 running · 2 pending · 5 done (24h)"),
            "{text}"
        );
        assert!(text.contains("> 4123456"), "{text}");
        assert!(text.contains("QOSMaxGRESPerUser"), "{text}");
        assert!(text.contains("(ran 1:23:00, 6:37:00 left)"), "{text}");
        assert!(text.contains("logs/train-4123456.out"), "{text}");
    }

    #[test]
    fn details_follow_the_cursor() {
        let mut app = app(Tab::Jobs);
        app.on_key(KeyCode::Char('j'));
        app.on_key(KeyCode::Down);
        let text = text(&render(&mut app));
        assert!(text.contains("Job    4123501 sweep_lr"), "{text}");
        assert!(text.contains("(waiting "), "{text}");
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
        assert!(
            text.contains("Partitions (3)"),
            "the all row is not counted\n{text}"
        );
        assert!(text.contains("> all "), "all is selected first\n{text}");
        assert!(text.contains("All nodes (20)"), "{text}");
        assert!(text.contains("Partitions"), "{text}");
        let header = text.lines().find(|l| l.contains("Reason")).unwrap();
        assert!(header.contains("Partitions"), "{text}");
        assert!(text.contains("GPU types"), "{text}");
    }

    #[test]
    fn all_row_counts_shared_nodes_once() {
        let mut app = app(Tab::Cluster);
        let buf = render(&mut app);
        let text = text(&buf);
        let (y, line) = text
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains("> all "))
            .unwrap();
        // 20 nodes although cpu (8), gpu (12) and gpu-large (4) add up to 24.
        let cells: Vec<&str> = line.split(' ').filter(|c| !c.is_empty()).collect();
        assert_eq!(&cells[2..7], ["20", "4", "8", "5", "3"], "{line}");
        assert!(line.contains("a100,h100,l40s"), "{line}");
        let x = line.find("all").unwrap() as u16;
        assert!(buf[(x, y as u16)].modifier.contains(Modifier::DIM));
        app.on_key(KeyCode::Char('j'));
        let cpu = super::tests::text(&render(&mut app));
        assert!(cpu.contains("Nodes in cpu (8)"), "{cpu}");
        assert!(
            !cpu.contains("gpu,gpu-large"),
            "Partitions column only for all\n{cpu}"
        );
    }

    #[test]
    fn tab_key_moves_cursor_between_cluster_panels() {
        let mut app = app(Tab::Cluster);
        app.on_key(KeyCode::Char('j'));
        assert_eq!(app.selected_partition.as_deref(), Some("cpu"));
        app.on_key(KeyCode::Tab);
        app.on_key(KeyCode::Char('j'));
        assert_eq!(app.node_table.selected(), Some(1));
        assert_eq!(app.selected_partition.as_deref(), Some("cpu"));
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
        app.on_key(KeyCode::Char('j'));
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
        // Logs start right under the Stdout/Stderr rows of the one Details panel.
        let lines: Vec<&str> = text.lines().collect();
        let stderr_row = lines
            .iter()
            .position(|l| l.starts_with(" Stderr "))
            .unwrap();
        assert!(lines[stderr_row + 1].starts_with(" Logs ─"), "{text}");
        assert!(
            text.contains("epoch 1 100%  loss 0.812"),
            "progress redraws collapse\n{text}"
        );
        assert!(text.contains("saved checkpoint"), "{text}");
        assert!(text.contains(" Stderr ─"), "{text}");
        assert!(
            text.contains("clipped to 1.0"),
            "newest stderr line\n{text}"
        );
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
            text.contains("left)"),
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
    fn c_hides_and_shows_finished_jobs() {
        let mut app = app(Tab::Jobs);
        let shown = text(&render(&mut app));
        assert!(
            shown.contains("2 running · 2 pending · 5 done (24h)"),
            "{shown}"
        );
        assert!(shown.contains("OUT_OF_MEMORY"), "{shown}");
        app.on_key(KeyCode::Char('c'));
        let hidden = text(&render(&mut app));
        assert!(hidden.contains("· done hidden"), "{hidden}");
        assert!(!hidden.contains("eval-checkpoint"), "{hidden}");
        app.on_key(KeyCode::Char('c'));
        assert!(text(&render(&mut app)).contains("eval-checkpoint"));
    }

    #[test]
    fn hidden_finished_job_moves_the_cursor_back_into_the_queue() {
        let mut app = app(Tab::Jobs);
        select(&mut app, 4123420);
        app.on_key(KeyCode::Char('c'));
        assert_eq!(app.selected_job, Some(4123502), "last queued job");
    }

    #[test]
    fn finished_jobs_show_exit_and_logs() {
        let mut app = app(Tab::Jobs);
        select(&mut app, 4123390);
        let target = app.log_target().expect("finished job has logs");
        app.apply_logs(&target, fixtures().tail(&target));
        let text = text(&render(&mut app));
        assert!(text.contains("(ran 45:00)"), "{text}");
        assert!(text.contains("success rate 0.84"), "{text}");
    }

    #[test]
    fn jobs_cancelled_while_queued_have_no_logs() {
        let mut app = app(Tab::Jobs);
        select(&mut app, 4123420);
        assert!(app.log_target().is_none());
        assert!(text(&render(&mut app)).contains("Never started"));
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn click(column: u16, row: u16) -> MouseEvent {
        mouse(MouseEventKind::Down(MouseButton::Left), column, row)
    }

    /// Screen row of the first line containing `needle`.
    fn row_of(app: &mut App, needle: &str) -> u16 {
        let text = text(&render(app));
        text.lines().position(|l| l.contains(needle)).unwrap() as u16
    }

    #[test]
    fn page_keys_move_a_screenful() {
        let mut app = app(Tab::Jobs);
        // Short enough that the 9 jobs span more than one page.
        render_rows(&mut app, 20);
        select(&mut app, 4123370);
        let page = app.page() as usize;
        assert!(page > 1 && page < 9, "page {page}");
        app.on_key(KeyCode::PageDown);
        assert_eq!(app.job_table.selected(), Some(page));
        app.on_key(KeyCode::PageDown);
        assert_eq!(app.job_table.selected(), Some(8), "clamped to the last job");
        app.on_key(KeyCode::PageUp);
        assert_eq!(app.job_table.selected(), Some(8 - page));
    }

    #[test]
    fn page_up_in_logs_leaves_follow_mode() {
        let mut app = logs_app();
        render(&mut app);
        let page = app.page() as usize;
        app.on_key(KeyCode::PageUp);
        assert_eq!(app.log_scroll, page);
        app.on_key(KeyCode::PageDown);
        assert_eq!(app.log_scroll, 0);
    }

    #[test]
    fn clicking_tab_labels_switches_tabs() {
        let mut app = app(Tab::Jobs);
        let title = text(&render(&mut app)).lines().next().unwrap().to_string();
        let x = title.find("2 Cluster").unwrap() as u16;
        app.on_mouse(click(x, 0));
        assert_eq!(app.tab, Tab::Cluster);
        render(&mut app);
        app.on_mouse(click(title.find("1 Jobs").unwrap() as u16, 0));
        assert_eq!(app.tab, Tab::Jobs);
    }

    #[test]
    fn clicking_a_job_selects_it() {
        let mut app = app(Tab::Jobs);
        let y = row_of(&mut app, "sweep_lr ");
        app.on_mouse(click(10, y));
        assert_eq!(app.selected_job, Some(4123501));
        // Clicks on the header or past the last row change nothing.
        let header = row_of(&mut app, "JobID");
        app.on_mouse(click(10, header));
        assert_eq!(app.selected_job, Some(4123501));
    }

    #[test]
    fn clicking_details_focuses_it_and_the_wheel_scrolls_logs() {
        let mut app = logs_app();
        app.focus = Focus::Top;
        let y = row_of(&mut app, " Stdout ");
        app.on_mouse(click(5, y));
        assert_eq!(app.focus, Focus::Bottom);
        app.on_mouse(mouse(MouseEventKind::ScrollUp, 5, y));
        assert_eq!(app.log_scroll, WHEEL_LOG_LINES as usize);
    }

    #[test]
    fn clicking_partitions_and_nodes_selects_them() {
        let mut app = app(Tab::Cluster);
        let y = row_of(&mut app, "gpu-large ");
        app.on_mouse(click(5, y));
        assert_eq!(app.selected_partition.as_deref(), Some("gpu-large"));
        let y = row_of(&mut app, "node019");
        app.on_mouse(click(5, y));
        assert_eq!(
            (app.focus, app.node_table.selected()),
            (Focus::Bottom, Some(2))
        );
        app.on_mouse(mouse(MouseEventKind::ScrollDown, 5, y));
        assert_eq!(app.node_table.selected(), Some(3));
    }

    fn full_logs_app() -> App {
        let mut app = logs_app();
        app.focus = Focus::Top;
        app.on_key(KeyCode::Enter);
        assert!(app.full_logs);
        let target = app.log_target().unwrap();
        assert_eq!(target.bytes, FULL_TAIL_BYTES);
        app.apply_logs(&target, fixtures().tail(&target));
        app
    }

    #[test]
    fn enter_opens_full_screen_logs_and_esc_returns() {
        let mut app = full_logs_app();
        let text = text(&render(&mut app));
        assert!(
            text.contains("4123456 isaac-train  /home/alice/projects/isaac/logs/train-4123456.out"),
            "{text}"
        );
        assert!(!text.contains("left)"), "details are hidden\n{text}");
        assert!(text.contains("saved checkpoint"), "{text}");
        assert!(text.contains("esc back"), "{text}");
        app.on_key(KeyCode::Char('j')); // scrolls logs, not the job table
        assert_eq!(app.selected_job, Some(4123456));
        app.on_key(KeyCode::Esc);
        assert!(!app.full_logs);
        assert_eq!((app.focus, app.selected_job), (Focus::Top, Some(4123456)));
        assert_eq!(app.log_target().unwrap().bytes, TAIL_BYTES);
        assert_eq!(app.on_key(KeyCode::Esc), None, "esc never quits");
    }

    #[test]
    fn full_screen_logs_render_colors_and_toggle_verbatim() {
        let mut app = full_logs_app();
        let buf = render(&mut app);
        let text = text(&buf);
        let (y, line) = text
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains("[ok]"))
            .unwrap();
        let x = line.find("[ok]").unwrap() as u16;
        assert_eq!(buf[(x, y as u16)].fg, Color::Indexed(2), "ANSI green");
        assert!(text.contains("epoch 1 100%  loss 0.812"), "{text}");
        app.on_key(KeyCode::Char('v'));
        let raw = text_of(&mut app, 30);
        assert!(raw.contains("^[[32m[ok]^[[0m"), "{raw}");
        assert!(raw.contains("epoch 1  10%^Mepoch 1  50%^M"), "{raw}");
        assert!(raw.contains("[verbatim]"), "{raw}");
    }

    #[test]
    fn full_screen_logs_scroll_to_top_and_back() {
        let mut app = full_logs_app();
        render_rows(&mut app, 6);
        app.on_key(KeyCode::Char('g'));
        let top = text_of(&mut app, 6);
        assert!(top.contains("loading config"), "{top}");
        assert!(!top.contains("saved checkpoint"), "{top}");
        app.on_key(KeyCode::Char('G'));
        assert!(text_of(&mut app, 6).contains("saved checkpoint"));
        app.on_key(KeyCode::PageUp);
        assert!(app.log_scroll > 0);
    }

    fn text_of(app: &mut App, height: u16) -> String {
        text(&render_rows(app, height))
    }

    #[test]
    fn detail_columns_stay_put_between_jobs() {
        let mut app = app(Tab::Jobs);
        let column_of = |app: &mut App, label: &str| {
            let text = text(&render(app));
            let line = text
                .lines()
                .find(|l| l.contains(label))
                .unwrap()
                .to_string();
            line.find(label).unwrap()
        };
        let cpus = column_of(&mut app, " Resources ");
        let state = column_of(&mut app, " Job    ");
        for _ in 0..8 {
            app.on_key(KeyCode::Char('j'));
            assert_eq!(column_of(&mut app, " Resources "), cpus);
            assert_eq!(column_of(&mut app, " Job    "), state);
        }
    }

    #[test]
    fn question_mark_opens_and_closes_help() {
        let mut app = app(Tab::Jobs);
        app.on_key(KeyCode::Char('j'));
        app.on_key(KeyCode::Char('?'));
        let buf = render(&mut app);
        let text = text(&buf);
        assert!(text.contains("Keyboard shortcuts"), "{text}");
        assert!(text.contains("Full-screen logs"), "{text}");
        let (y, line) = text
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains("Keyboard shortcuts"))
            .unwrap();
        let x = line.find("Keyboard").unwrap() as u16;
        assert!(buf[(x, y as u16)].modifier.contains(Modifier::REVERSED));
        // Keys go to the overlay, not the view under it.
        app.on_key(KeyCode::Char('j'));
        assert_eq!(app.selected_job, Some(4123460));
        assert_eq!(
            app.on_key(KeyCode::Char('q')),
            None,
            "q closes help, not stop"
        );
        assert!(!app.help);
        app.on_key(KeyCode::Char('?'));
        app.on_key(KeyCode::Esc);
        assert!(!app.help);
        let closed = render(&mut app);
        assert!(!super::tests::text(&closed).contains("Keyboard shortcuts"));
    }

    #[test]
    fn hints_use_lower_case_key_names() {
        let text = text(&render(&mut app(Tab::Jobs)));
        let status = text.lines().last().unwrap();
        assert!(
            status.contains("tab panel") && status.contains("? help"),
            "{status}"
        );
        assert!(
            !status.contains("Tab") && !status.contains("Enter"),
            "{status}"
        );
    }

    #[test]
    fn all_nodes_put_partitions_before_reason_and_cut_with_ellipsis() {
        let mut app = app(Tab::Cluster);
        let header = |text: &str| {
            text.lines()
                .find(|l| l.contains("Reason"))
                .unwrap()
                .to_string()
        };
        let wide = text(&render(&mut app));
        let h = header(&wide);
        assert!(
            h.find("Partitions").unwrap() < h.find("Reason").unwrap(),
            "{h}"
        );
        // Narrow enough that the text columns are cut.
        let narrow = text(&render_width(&mut app, 100));
        assert!(narrow.contains('…'), "{narrow}");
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
        let mut app = App::new("fixtures".into(), Tab::Cluster, DEFAULT_SINCE);
        app.apply_cluster(Source::Fixtures("missing-dir".into()).fetch_cluster());
        let text = text(&render(&mut app));
        assert!(
            text.contains("error: reading missing-dir/partitions.json"),
            "{text}"
        );
    }

    /// The header row of the panel titled `title`, and its screen row.
    fn header_of(app: &mut App, title: &str) -> (u16, String) {
        let text = text(&render(app));
        let y = text.lines().position(|l| l.contains(title)).unwrap() + 1;
        (y as u16, text.lines().nth(y).unwrap().to_string())
    }

    #[test]
    fn clicking_a_header_sorts_and_clicking_again_reverses() {
        let mut app = app(Tab::Jobs);
        let (y, header) = header_of(&mut app, "Jobs  2 running");
        assert!(header.contains("JobID ↑"), "{header}");
        let x = header.find("State").unwrap() as u16;
        app.on_mouse(click(x, y));
        let (_, header) = header_of(&mut app, "Jobs  2 running");
        assert!(
            header.contains("State ↑") && !header.contains('↓'),
            "{header}"
        );
        assert_eq!(app.selected_job, Some(4123456), "cursor stays on its job");
        assert_eq!(app.listed()[0].job_id, 4123456, "running first");
        app.on_mouse(click(x, y));
        assert!(header_of(&mut app, "Jobs  2 running").1.contains("State ↓"));
        assert!(app.listed()[0].is_done(), "end states first");
    }

    #[test]
    fn angle_brackets_move_the_sort_and_i_reverses_it() {
        let mut app = app(Tab::Cluster);
        app.on_key(KeyCode::Char('>'));
        assert_eq!(app.views.partitions.sort, 1);
        app.on_key(KeyCode::Char('<'));
        app.on_key(KeyCode::Char('<'));
        assert_eq!(
            app.views.partitions.sort,
            PARTITION_COLUMNS.len() - 1,
            "wraps"
        );
        app.on_key(KeyCode::Tab);
        app.on_key(KeyCode::Char('i'));
        assert!(app.views.nodes.reverse && !app.views.partitions.reverse);
        assert_eq!(app.node_names()[0], "node020");
        assert_eq!(
            app.selected_node.as_deref(),
            Some("node001"),
            "cursor follows"
        );
        assert!(header_of(&mut app, "All nodes").1.contains("Node ↓"));
    }

    #[test]
    fn options_toggle_reorder_and_save_columns() {
        let dir = std::env::temp_dir().join(format!("stop-tui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.toml");
        let mut app = app(Tab::Jobs);
        app.use_config(path.clone());
        app.on_key(KeyCode::Char('o'));
        let text = text(&render(&mut app));
        assert!(text.contains("Jobs columns"), "{text}");
        assert!(text.contains("[x] JobID ↑"), "{text}");
        assert!(text.contains("[ ] Account"), "{text}");
        app.on_key(KeyCode::Char('j')); // Name
        app.on_key(KeyCode::Char('x'));
        app.on_key(KeyCode::Char('J'));
        app.on_key(KeyCode::Enter); // does nothing here
        app.on_key(KeyCode::Char('s'));
        assert_eq!(app.selected_job, Some(4123456), "keys go to the overlay");
        let header = header_of(&mut app, "Jobs  2 running").1;
        assert!(!header.contains("Name"), "{header}");
        app.on_key(KeyCode::Esc);
        assert!(app.options.is_none());
        let saved = config::load(&path).unwrap().jobs;
        assert_eq!(saved.columns[..2], ["JobID", "Partition"]);
        assert!(!saved.columns.contains(&"Name".to_string()));
        assert_eq!((saved.sort.as_str(), saved.reverse), ("Name", false));
        let mut again = super::tests::app(Tab::Jobs);
        again.use_config(path);
        let (old, new) = (&app.views.jobs, &again.views.jobs);
        assert_eq!(
            (new.visible(), new.sort, new.reverse),
            (old.visible(), old.sort, old.reverse),
            "picks survive a restart"
        );
    }

    #[test]
    fn broken_config_warns_and_uses_defaults() {
        let dir = std::env::temp_dir().join(format!("stop-broken-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[jobs]\ncolumns = [\"JobID\", \"Bogus\"]\n").unwrap();
        let mut app = app(Tab::Jobs);
        app.use_config(path.clone());
        let status = text(&render(&mut app)).lines().last().unwrap().to_string();
        assert!(status.contains("unknown columns Bogus"), "{status}");
        assert_eq!(app.views.jobs.visible(), [0]);
        std::fs::write(&path, "[jobs").unwrap();
        app.use_config(path);
        assert_eq!(app.views.jobs.visible().len(), 9, "defaults");
        assert!(app.config_error.is_some());
    }

    #[test]
    fn help_fits_a_small_terminal() {
        let mut app = app(Tab::Jobs);
        app.on_key(KeyCode::Char('?'));
        let mut terminal = Terminal::new(TestBackend::new(140, 24)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let text = text(terminal.backend().buffer());
        for group in ["Global", "Tables", "Mouse", "Full-screen logs"] {
            assert!(text.contains(group), "{group}\n{text}");
        }
        assert!(text.contains("pick columns and sort"), "{text}");
    }

    fn type_filter(app: &mut App, text: &str) {
        app.on_key(KeyCode::Char('/'));
        for c in text.chars() {
            app.on_key(KeyCode::Char(c));
        }
    }

    #[test]
    fn slash_filters_the_jobs_table_as_you_type() {
        let mut app = app(Tab::Jobs);
        type_filter(&mut app, "GPU fail");
        let text = text(&render(&mut app));
        let status = text.lines().last().unwrap();
        assert!(status.starts_with(" /GPU fail"), "{status}");
        assert_eq!(app.job_ids(), [4123370], "both words, any column, any case");
        assert!(text.contains("[/GPU fail] 1 of 9"), "{text}");
        assert!(
            text.contains("2 running · 2 pending · 5 done"),
            "totals stay\n{text}"
        );
        assert_eq!(app.selected_job, Some(4123370), "cursor moves to a match");
        app.on_key(KeyCode::Char('x'));
        assert!(text_of(&mut app, 30).contains("No matches"));
        app.on_key(KeyCode::Backspace);
        app.on_key(KeyCode::Enter);
        assert_eq!(app.typing, None);
        app.on_key(KeyCode::Char('q'));
        assert_eq!(
            app.filters.get(Which::Jobs),
            "GPU fail",
            "q is not typed once applied"
        );
        assert_eq!(app.on_key(KeyCode::Esc), None, "esc clears, never quits");
        assert_eq!(app.job_ids().len(), 9);
        assert_eq!(app.selected_job, Some(4123370), "cursor stays put");
    }

    #[test]
    fn esc_while_typing_drops_the_filter() {
        let mut app = app(Tab::Jobs);
        type_filter(&mut app, "q?o");
        assert_eq!(
            app.filters.get(Which::Jobs),
            "q?o",
            "keys are text while typing"
        );
        assert!(!app.help && app.options.is_none());
        app.on_key(KeyCode::Esc);
        assert_eq!((app.typing, app.filters.get(Which::Jobs)), (None, ""));
    }

    #[test]
    fn cluster_filters_keep_all_and_persist_across_partitions() {
        let mut app = app(Tab::Cluster);
        type_filter(&mut app, "large");
        app.on_key(KeyCode::Enter);
        assert_eq!(app.partition_names(), ["all", "gpu-large"]);
        assert!(text_of(&mut app, 30).contains("Partitions (3)  [/large] 1 of 3"));
        app.on_key(KeyCode::Tab);
        type_filter(&mut app, "h100");
        app.on_key(KeyCode::Enter);
        let all = app.node_names().len();
        app.on_key(KeyCode::Tab);
        app.on_key(KeyCode::Char('j'));
        assert_eq!(app.selected_partition.as_deref(), Some("gpu-large"));
        assert_eq!(app.filters.get(Which::Nodes), "h100");
        assert!(app.node_names().len() <= all);
        let text = text_of(&mut app, 30);
        assert!(text.contains("[/h100]"), "{text}");
        let status = text.lines().last().unwrap();
        assert!(
            status.contains("/ filter") && !status.contains("refresh"),
            "{status}"
        );
    }
}
