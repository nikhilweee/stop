//! Interactive UI: tabs of stacked panels. Fetches run on background threads so ssh
//! never blocks input.

use std::{
    ops::{Index, IndexMut},
    path::PathBuf,
    time::Instant,
};

use anyhow::Result;
use clap::ValueEnum;
use ratatui::{
    crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind},
    layout::{Position, Rect},
    widgets::TableState,
};

use crate::{
    cluster::{self, Cluster, NODE_COLUMNS, PARTITION_COLUMNS, PartitionSummary},
    config::{self, Config, Show},
    jobs::{self, Job, Squeue},
    logs::{FULL_TAIL_BYTES, LogTarget, Logs, TAIL_BYTES, Tail},
    table::View,
};

mod draw;
#[cfg(test)]
mod tests;
mod workers;

pub use workers::run;

/// Window used when `c` reveals finished jobs that `--since 0` hid.
const DEFAULT_SINCE: u64 = 24 * 3600;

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

    /// The column that absorbs spare width, and the columns drawn with usage bars.
    fn layout(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Which::Jobs => ("Name", &[]),
            Which::Partitions => ("GPU types", &["CPUs", "GPUs"]),
            // Reason is mostly empty, so it gives up width first.
            Which::Nodes => ("Reason", &["CPUs", "Mem(G)", "GPUs"]),
        }
    }

    /// This table's picks from `config`, and any column names it did not recognise.
    fn view(self, config: &Config) -> (View, Vec<String>) {
        match self {
            Which::Jobs => View::new(jobs::COLUMNS, &config.jobs),
            Which::Partitions => View::new(PARTITION_COLUMNS, &config.partitions),
            Which::Nodes => View::new(NODE_COLUMNS, &config.nodes),
        }
    }
}

/// One table: the user's columns, sort and filter, and its cursor.
struct Pane {
    view: View,
    /// Kept for the session only.
    filter: String,
    state: TableState,
    /// Key of the selected row, so the cursor follows it across refreshes, sorts and
    /// filters instead of staying on a row index.
    selected: Option<String>,
}

/// The three tables, indexed by `Which`.
struct Panes([Pane; 3]);

impl Panes {
    fn new() -> Self {
        Self(WHICH.map(|which| Pane {
            view: which.view(&Config::default()).0,
            filter: String::new(),
            state: TableState::default(),
            selected: None,
        }))
    }

    /// Takes each table's picks from `config`, warning about columns stop does not have.
    fn pick(&mut self, config: &Config) -> Option<String> {
        let mut unknown = Vec::new();
        for which in WHICH {
            let (view, u) = which.view(config);
            self[which].view = view;
            unknown.extend(u);
        }
        (!unknown.is_empty()).then(|| format!("config: unknown columns {}", unknown.join(", ")))
    }

    fn config(&self, show: Show) -> Config {
        Config {
            show,
            jobs: self[Which::Jobs].view.save(jobs::COLUMNS),
            partitions: self[Which::Partitions].view.save(PARTITION_COLUMNS),
            nodes: self[Which::Nodes].view.save(NODE_COLUMNS),
        }
    }
}

impl Index<Which> for Panes {
    type Output = Pane;

    fn index(&self, which: Which) -> &Pane {
        &self.0[which as usize]
    }
}

impl IndexMut<Which> for Panes {
    fn index_mut(&mut self, which: Which) -> &mut Pane {
        &mut self.0[which as usize]
    }
}

/// In the order selections depend on: nodes follow the selected partition.
const WHICH: [Which; 3] = [Which::Jobs, Which::Partitions, Which::Nodes];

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
    /// Long log lines wrap instead of being cut at the panel's edge.
    wrap: bool,
    /// Log lines carry their line number in the file.
    numbers: bool,
    /// The `?` overlay listing every key.
    help: bool,
    options: Option<Options>,
    panes: Panes,
    /// The table whose filter is being typed in the bottom bar.
    typing: Option<Which>,
    /// Where picks are saved; none in tests.
    config_path: Option<PathBuf>,
    config_error: Option<String>,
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
            wrap: true,
            numbers: true,
            help: false,
            options: None,
            panes: Panes::new(),
            typing: None,
            config_path: None,
            config_error: None,
            hits: Hits::default(),
        }
    }

    /// Takes columns, sorts and toggles from the config file, and saves later picks there.
    fn use_config(&mut self, path: PathBuf) {
        let (config, error) = match config::load(&path) {
            Ok(config) => (config, None),
            Err(e) => (Config::default(), Some(format!("{e:#}"))),
        };
        self.config_error = self.panes.pick(&config).or(error);
        self.config_path = Some(path);
        // `--since 0` still starts with finished jobs hidden.
        self.show_done &= config.show.finished;
        self.wrap = config.show.wrap;
        self.numbers = config.show.line_numbers;
        self.resort();
    }

    fn save_config(&mut self) {
        let Some(path) = &self.config_path else {
            return;
        };
        let config = self.panes.config(Show {
            finished: self.show_done,
            wrap: self.wrap,
            line_numbers: self.numbers,
        });
        self.config_error = config::save(path, &config).err().map(|e| format!("{e:#}"));
    }

    fn toggle_wrap(&mut self) {
        self.wrap = !self.wrap;
        self.save_config();
    }

    fn toggle_numbers(&mut self) {
        self.numbers = !self.numbers;
        self.save_config();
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

    /// Re-lists every table after new data or a pick: each cursor stays on its row.
    fn resort(&mut self) {
        for which in WHICH {
            self.reselect(which);
        }
    }

    fn reselect(&mut self, which: Which) {
        let keys = self.keys(which);
        let pane = &mut self.panes[which];
        reselect(&mut pane.state, &keys, pane.selected.as_ref());
        let key = pane.state.selected().map(|i| keys[i].clone());
        self.select(which, key);
    }

    /// A new job clears the old one's logs; a new partition starts its nodes at the top.
    fn select(&mut self, which: Which, key: Option<String>) {
        if key == self.panes[which].selected {
            return;
        }
        self.panes[which].selected = key;
        match which {
            Which::Jobs => {
                self.logs = None;
                self.log_error = None;
                self.log_scroll = 0;
            }
            Which::Partitions => {
                self.panes[Which::Nodes].state = TableState::default();
                self.panes[Which::Nodes].selected = None;
                self.reselect(Which::Nodes);
            }
            Which::Nodes => {}
        }
    }

    fn sort_by(&mut self, which: Which, column: usize) {
        self.panes[which].view.sort_by(column);
        self.resort();
        self.save_config();
    }

    pub fn apply_jobs(&mut self, result: Result<Squeue>) {
        self.jobs.apply(result);
        self.resort();
    }

    pub fn apply_done(&mut self, result: Result<Vec<Job>>) {
        self.done.apply(result);
        self.resort();
    }

    pub fn apply_cluster(&mut self, result: Result<Cluster>) {
        self.cluster.apply(result);
        self.resort();
    }

    fn listed(&self) -> Vec<&Job> {
        let pane = &self.panes[Which::Jobs];
        listed(
            &self.jobs,
            &self.done,
            self.show_done,
            &pane.view,
            &pane.filter,
        )
    }

    fn partitions(&self) -> Vec<&PartitionSummary> {
        let pane = &self.panes[Which::Partitions];
        self.cluster
            .data
            .as_ref()
            .map_or_else(Vec::new, |c| c.sorted_partitions(&pane.view, &pane.filter))
    }

    fn selected_partition(&self) -> Option<&PartitionSummary> {
        let i = self.panes[Which::Partitions].state.selected()?;
        self.partitions().get(i).copied()
    }

    /// Row keys of a table as listed: job ids, partition and node names.
    fn keys(&self, which: Which) -> Vec<String> {
        match which {
            Which::Jobs => self.listed().iter().map(|j| j.job_id.to_string()).collect(),
            Which::Partitions => self.partitions().iter().map(|p| p.name.clone()).collect(),
            Which::Nodes => match (&self.cluster.data, self.selected_partition()) {
                (Some(c), Some(p)) => {
                    let pane = &self.panes[Which::Nodes];
                    c.sorted_nodes(p, &cluster::node_view(&pane.view, p), &pane.filter)
                        .iter()
                        .map(|n| n.name.clone())
                        .collect()
                }
                _ => Vec::new(),
            },
        }
    }

    fn selected_job(&self) -> Option<u64> {
        self.panes[Which::Jobs].selected.as_ref()?.parse().ok()
    }

    /// Whether sacct should be polled.
    pub fn show_done(&self) -> bool {
        self.show_done
    }

    pub fn since(&self) -> u64 {
        self.since
    }

    /// The files to tail right now: only while the Jobs tab is on screen.
    pub fn log_target(&self) -> Option<LogTarget> {
        if self.tab != Tab::Jobs {
            return None;
        }
        let jobs = self.listed();
        let job = jobs
            .iter()
            .find(|j| Some(j.job_id) == self.selected_job())?;
        let bytes = if self.full_logs {
            FULL_TAIL_BYTES
        } else {
            TAIL_BYTES
        };
        LogTarget::for_job(job, bytes)
    }

    /// Ignores tails that arrive after the cursor moved to another job, or after the view
    /// switched between the panel and full screen (which read different amounts).
    pub fn apply_logs(&mut self, target: &LogTarget, result: Result<Vec<Tail>>) {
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
                self.panes[which].filter.clear();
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
                self.panes[which].view.shift_sort(delta);
                self.resort();
                self.save_config();
            }
            KeyCode::Char('i') => {
                let which = self.which();
                let sort = self.panes[which].view.sort;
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
            KeyCode::Char('w') => self.toggle_wrap(),
            KeyCode::Char('n') => self.toggle_numbers(),
            KeyCode::Char('j') | KeyCode::Down => self.move_by(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_by(-1),
            KeyCode::PageDown => self.move_by(self.page()),
            KeyCode::PageUp => self.move_by(-self.page()),
            KeyCode::Char('G') | KeyCode::End => self.log_scroll = 0,
            // Clamped to the first line when drawn.
            KeyCode::Char('g') | KeyCode::Home => self.log_scroll = usize::MAX,
            KeyCode::Char('c') => {
                self.show_done = !self.show_done;
                self.save_config();
                self.resort();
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
        let filter = &mut self.panes[which].filter;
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
        let view = &mut self.panes[which].view;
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
            KeyCode::Char('w') => self.toggle_wrap(),
            KeyCode::Char('n') => self.toggle_numbers(),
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
        if self.tab == Tab::Jobs && self.focus == Focus::Bottom {
            return;
        }
        let which = self.which();
        let state = &self.panes[which].state;
        let index = state.offset() + row;
        if index < self.keys(which).len() {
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
        if self.tab == Tab::Jobs && self.focus == Focus::Bottom {
            self.scroll_logs(delta);
            return;
        }
        let which = self.which();
        let keys = self.keys(which);
        let state = &mut self.panes[which].state;
        step(state, keys.len(), delta);
        let key = state.selected().map(|i| keys[i].clone());
        self.select(which, key);
    }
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
    q.listed(done, view, filter)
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
