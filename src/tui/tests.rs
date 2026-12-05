use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::Buffer,
    crossterm::event::KeyModifiers,
    style::{Color, Modifier},
};

use super::{draw::BAR_WIDTH, *};
use crate::source::{LineCounts, Source};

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

fn tail(target: &LogTarget) -> Result<Vec<Tail>> {
    fixtures().tail(target, &mut LineCounts::new())
}

/// Whole files, numbered from their first line.
fn tails(texts: &[&str]) -> Vec<Tail> {
    texts
        .iter()
        .map(|t| Tail {
            text: t.to_string(),
            first_line: Some(1),
        })
        .collect()
}

fn job_ids(app: &App) -> Vec<u64> {
    app.keys(Which::Jobs)
        .iter()
        .map(|k| k.parse().unwrap())
        .collect()
}

/// Moves the jobs cursor onto `id`.
fn select(app: &mut App, id: u64) {
    let ids = job_ids(app);
    let at = ids.iter().position(|&i| i == id).unwrap() as isize;
    let cur = app.panes[Which::Jobs].state.selected().unwrap_or(0) as isize;
    app.move_by(at - cur);
    assert_eq!(app.selected_job(), Some(id));
}

fn render(app: &mut App) -> Buffer {
    render_at(app, 140, 30)
}

fn render_at(app: &mut App, width: u16, height: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|f| app.draw(f)).unwrap();
    terminal.backend().buffer().clone()
}

/// The screen as text, one line per row.
fn screen(app: &mut App) -> String {
    lines_of(&render(app))
}

fn lines_of(buf: &Buffer) -> String {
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
    let text = screen(&mut app);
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
    let text = screen(&mut app);
    assert!(text.contains("Job    4123501 sweep_lr"), "{text}");
    assert!(text.contains("(waiting "), "{text}");
}

#[test]
fn selection_survives_refresh() {
    let mut app = app(Tab::Jobs);
    app.on_key(KeyCode::Char('j'));
    app.apply_jobs(fixtures().fetch_jobs());
    assert_eq!(app.selected_job(), Some(4123460));
}

#[test]
fn cluster_tab_shows_partitions_and_nodes() {
    let mut app = app(Tab::Jobs);
    app.on_key(KeyCode::Char('2'));
    let text = screen(&mut app);
    assert!(
        text.contains("Partitions (3)"),
        "the all row is not counted\n{text}"
    );
    assert!(text.contains("> all "), "all is selected first\n{text}");
    assert!(text.contains("All nodes (20)"), "{text}");
    assert!(text.contains("GPU types"), "{text}");
}

#[test]
fn all_row_counts_shared_nodes_once() {
    let mut app = app(Tab::Cluster);
    let buf = render(&mut app);
    let text = lines_of(&buf);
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
    let cpu = screen(&mut app);
    assert!(cpu.contains("Nodes in cpu (8)"), "{cpu}");
    assert!(
        !cpu.contains("gpu,gpu-large"),
        "Partitions column only for all\n{cpu}"
    );
}

#[test]
fn tab_switches_panels_and_arrows_switch_tabs() {
    let mut app = app(Tab::Jobs);
    app.on_key(KeyCode::Tab);
    assert_eq!(app.focus, Focus::Bottom, "details");
    app.on_key(KeyCode::Right);
    assert_eq!((app.tab, app.focus), (Tab::Cluster, Focus::Top));
    app.on_key(KeyCode::Char('j'));
    assert_eq!(
        app.panes[Which::Partitions].selected.as_deref(),
        Some("cpu")
    );
    app.on_key(KeyCode::Tab);
    app.on_key(KeyCode::Char('j'));
    assert_eq!(app.panes[Which::Nodes].state.selected(), Some(1));
    assert_eq!(
        app.panes[Which::Partitions].selected.as_deref(),
        Some("cpu")
    );
    app.on_key(KeyCode::Left);
    assert_eq!((app.tab, app.focus), (Tab::Jobs, Focus::Top));
}

#[test]
fn headers_and_active_tab_are_inverted_and_nothing_is_underlined() {
    let buf = render(&mut app(Tab::Cluster));
    let reversed = |y| buf[(0, y)].modifier.contains(Modifier::REVERSED);
    assert!(!reversed(0) && !reversed(1), "title bar and panel rule");
    assert!(reversed(2), "column header");
    assert!(!reversed(3), "selected row");
    let title = lines_of(&buf).lines().next().unwrap().to_string();
    let x = |s: &str| title.find(s).unwrap() as u16;
    let active =
        |c: &ratatui::buffer::Cell| c.fg == Color::Cyan && c.modifier.contains(Modifier::REVERSED);
    assert!(active(&buf[(x("2 Cluster"), 0)]));
    assert!(!active(&buf[(x("1 Jobs"), 0)]));
    for tab in Tab::ALL {
        let buf = render(&mut app(tab));
        let underlined = |c: &ratatui::buffer::Cell| c.modifier.contains(Modifier::UNDERLINED);
        assert!(!buf.content.iter().any(underlined), "{tab:?}");
    }
}

#[test]
fn only_state_cells_are_colored_and_usage_has_bars() {
    let buf = render(&mut app(Tab::Jobs));
    let text = lines_of(&buf);
    let y = text
        .lines()
        .position(|l| l.contains("isaac-train"))
        .unwrap();
    let line = text.lines().nth(y).unwrap();
    let x = |s: &str| line.find(s).unwrap() as u16;
    assert_eq!(buf[(x("RUNNING"), y as u16)].fg, Color::Green);
    assert_eq!(buf[(x("isaac-train"), y as u16)].fg, Color::Reset);

    let mut app = app(Tab::Cluster);
    let text = screen(&mut app);
    let bars = |name: &str| {
        let line = text.lines().find(|l| l.contains(name)).unwrap();
        line.matches('█').count() / BAR_WIDTH
    };
    assert_eq!(bars("cpu "), 1, "CPU-only partition\n{text}");
    assert_eq!(bars("gpu "), 2);
    app.on_key(KeyCode::Char('j'));
    app.on_key(KeyCode::Char('j')); // gpu: every node has GPUs
    let buf = render(&mut app);
    let text = lines_of(&buf);
    let y = text
        .lines()
        .position(|l| l.contains("Nodes in gpu "))
        .unwrap()
        + 2;
    let line = text.lines().nth(y).unwrap();
    assert_eq!(line.matches('█').count(), 3 * BAR_WIDTH, "{line}");
    let name = line.find("node009").unwrap() as u16;
    assert_eq!(
        buf[(name, y as u16)].fg,
        Color::Reset,
        "node name is not state-colored"
    );
}

fn logs_app() -> App {
    let mut app = app(Tab::Jobs);
    app.on_key(KeyCode::Tab);
    let target = app.log_target().expect("running job has logs");
    app.apply_logs(&target, tail(&target));
    app
}

#[test]
fn logs_view_tails_stdout_and_stderr() {
    let text = lines_of(&render(&mut logs_app()));
    // Logs start right under the Stdout/Stderr rows of the one Details panel.
    let lines: Vec<&str> = text.lines().collect();
    let stderr_row = lines
        .iter()
        .position(|l| l.starts_with(" Stderr "))
        .unwrap();
    assert!(lines[stderr_row + 1].starts_with(" Logs ─"), "{text}");
    assert!(
        text.contains("epoch 9 100%  loss 0.338"),
        "progress redraws collapse\n{text}"
    );
    assert!(text.contains("epoch 10  41%"), "newest stdout line\n{text}");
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
    let text = screen(&mut app);
    assert!(!text.contains("epoch 10  41%"), "{text}");
    assert!(
        text.contains("left)"),
        "fields stay pinned while logs scroll"
    );
    app.on_key(KeyCode::Char('G'));
    assert_eq!(app.log_scroll, 0);
    let page = app.page() as usize;
    app.on_key(KeyCode::PageUp);
    assert_eq!(app.log_scroll, page, "pgup leaves follow mode");
    app.on_key(KeyCode::PageDown);
    assert_eq!(app.log_scroll, 0);
}

#[test]
fn logs_from_a_previous_job_are_dropped() {
    let mut app = logs_app();
    let old = app.log_target().unwrap();
    app.on_key(KeyCode::Tab);
    app.on_key(KeyCode::Char('j'));
    assert!(app.logs.is_none(), "moving the cursor clears logs");
    app.apply_logs(&old, Ok(tails(&["stale"])));
    assert!(app.logs.is_none());
}

#[test]
fn queued_and_never_started_jobs_have_no_logs() {
    let mut app = app(Tab::Jobs);
    select(&mut app, 4123501);
    assert!(app.log_target().is_none());
    assert!(screen(&mut app).contains("Not started yet"));
    select(&mut app, 4123420);
    assert!(app.log_target().is_none());
    assert!(screen(&mut app).contains("Never started"));
}

#[test]
fn c_hides_and_shows_finished_jobs() {
    let mut app = app(Tab::Jobs);
    let shown = screen(&mut app);
    assert!(
        shown.contains("2 running · 2 pending · 5 done (24h)"),
        "{shown}"
    );
    assert!(shown.contains("OUT_OF_MEMORY"), "{shown}");
    app.on_key(KeyCode::Char('c'));
    let hidden = screen(&mut app);
    assert!(hidden.contains("· done hidden"), "{hidden}");
    assert!(!hidden.contains("eval-checkpoint"), "{hidden}");
    app.on_key(KeyCode::Char('c'));
    assert!(screen(&mut app).contains("eval-checkpoint"));
}

#[test]
fn hidden_finished_job_moves_the_cursor_back_into_the_queue() {
    let mut app = app(Tab::Jobs);
    select(&mut app, 4123420);
    app.on_key(KeyCode::Char('c'));
    assert_eq!(app.selected_job(), Some(4123502), "last queued job");
}

#[test]
fn finished_jobs_show_exit_and_logs() {
    let mut app = app(Tab::Jobs);
    select(&mut app, 4123390);
    let target = app.log_target().expect("finished job has logs");
    app.apply_logs(&target, tail(&target));
    let text = screen(&mut app);
    assert!(text.contains("(ran 45:00)"), "{text}");
    assert!(text.contains("success rate 0.84"), "{text}");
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
    let text = screen(app);
    text.lines().position(|l| l.contains(needle)).unwrap() as u16
}

#[test]
fn page_keys_move_a_screenful() {
    let mut app = app(Tab::Jobs);
    // Short enough that the 9 jobs span more than one page.
    render_at(&mut app, 140, 20);
    select(&mut app, 4123370);
    let page = app.page() as usize;
    assert!(page > 1 && page < 9, "page {page}");
    app.on_key(KeyCode::PageDown);
    assert_eq!(app.panes[Which::Jobs].state.selected(), Some(page));
    app.on_key(KeyCode::PageDown);
    assert_eq!(
        app.panes[Which::Jobs].state.selected(),
        Some(8),
        "clamped to the last job"
    );
    app.on_key(KeyCode::PageUp);
    assert_eq!(app.panes[Which::Jobs].state.selected(), Some(8 - page));
}

#[test]
fn clicking_tab_labels_switches_tabs() {
    let mut app = app(Tab::Jobs);
    let title = screen(&mut app).lines().next().unwrap().to_string();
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
    assert_eq!(app.selected_job(), Some(4123501));
    // Clicks on the header or past the last row change nothing.
    let header = row_of(&mut app, "JobID");
    app.on_mouse(click(10, header));
    assert_eq!(app.selected_job(), Some(4123501));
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
    assert_eq!(
        app.panes[Which::Partitions].selected.as_deref(),
        Some("gpu-large")
    );
    let y = row_of(&mut app, "node019");
    app.on_mouse(click(5, y));
    assert_eq!(
        (app.focus, app.panes[Which::Nodes].state.selected()),
        (Focus::Bottom, Some(2))
    );
    app.on_mouse(mouse(MouseEventKind::ScrollDown, 5, y));
    assert_eq!(app.panes[Which::Nodes].state.selected(), Some(3));
}

fn full_logs_app() -> App {
    let mut app = logs_app();
    app.focus = Focus::Top;
    app.on_key(KeyCode::Enter);
    assert!(app.full_logs);
    let target = app.log_target().unwrap();
    assert_eq!(target.bytes, FULL_TAIL_BYTES);
    app.apply_logs(&target, tail(&target));
    app
}

#[test]
fn enter_opens_full_screen_logs_and_esc_returns() {
    let mut app = full_logs_app();
    let text = screen(&mut app);
    assert!(
        text.contains("4123456 isaac-train  /home/alice/projects/isaac/logs/train-4123456.out"),
        "{text}"
    );
    assert!(!text.contains("left)"), "details are hidden\n{text}");
    assert!(text.contains("saved checkpoint"), "{text}");
    assert!(text.contains("esc back"), "{text}");
    app.on_key(KeyCode::Char('j')); // scrolls logs, not the job table
    assert_eq!(app.selected_job(), Some(4123456));
    app.on_key(KeyCode::Esc);
    assert!(!app.full_logs);
    assert_eq!((app.focus, app.selected_job()), (Focus::Top, Some(4123456)));
    assert_eq!(app.log_target().unwrap().bytes, TAIL_BYTES);
    assert_eq!(app.on_key(KeyCode::Esc), None, "esc never quits");
}

#[test]
fn full_screen_logs_render_colors_and_toggle_verbatim() {
    let mut app = full_logs_app();
    let buf = render(&mut app);
    let text = lines_of(&buf);
    let (y, line) = text
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains("[ok]"))
        .unwrap();
    let x = line.find("[ok]").unwrap() as u16;
    assert_eq!(buf[(x, y as u16)].fg, Color::Indexed(2), "ANSI green");
    assert!(text.contains("epoch 1 100%  loss 0.812"), "{text}");
    app.on_key(KeyCode::Char('v'));
    let raw = lines_of(&render_at(&mut app, 140, 30));
    assert!(raw.contains("^[[32m[ok]^[[0m"), "{raw}");
    assert!(raw.contains("epoch 1  10%^Mepoch 1  50%^M"), "{raw}");
    assert!(raw.contains("[verbatim]"), "{raw}");
}

#[test]
fn full_screen_logs_scroll_to_top_and_back() {
    let mut app = full_logs_app();
    render_at(&mut app, 140, 6);
    app.on_key(KeyCode::Char('g'));
    let top = lines_of(&render_at(&mut app, 140, 6));
    assert!(top.contains("loading config"), "{top}");
    assert!(!top.contains("epoch 10  41%"), "{top}");
    app.on_key(KeyCode::Char('G'));
    assert!(lines_of(&render_at(&mut app, 140, 6)).contains("epoch 10  41%"));
    app.on_key(KeyCode::PageUp);
    assert!(app.log_scroll > 0);
}

#[test]
fn detail_columns_stay_put_between_jobs() {
    let mut app = app(Tab::Jobs);
    let column_of = |app: &mut App, label: &str| {
        let text = screen(app);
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
    let text = lines_of(&buf);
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
    assert_eq!(app.selected_job(), Some(4123460));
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
    assert!(!lines_of(&closed).contains("Keyboard shortcuts"));
}

#[test]
fn hints_use_lower_case_key_names() {
    let text = lines_of(&render(&mut app(Tab::Jobs)));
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
    let wide = screen(&mut app);
    let h = header(&wide);
    assert!(
        h.find("Partitions").unwrap() < h.find("Reason").unwrap(),
        "{h}"
    );
    // Narrow enough that the text columns are cut.
    let narrow = lines_of(&render_at(&mut app, 100, 30));
    assert!(narrow.contains('…'), "{narrow}");
}

#[test]
fn fetch_error_shows_in_status_line() {
    let mut app = App::new("fixtures".into(), Tab::Cluster, DEFAULT_SINCE);
    app.apply_cluster(Source::Fixtures("missing-dir".into()).fetch_cluster());
    let text = screen(&mut app);
    assert!(
        text.contains("error: reading missing-dir/partitions.json"),
        "{text}"
    );
}

/// The header row of the panel titled `title`, and its screen row.
fn header_of(app: &mut App, title: &str) -> (u16, String) {
    let text = screen(app);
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
    assert_eq!(app.selected_job(), Some(4123456), "cursor stays on its job");
    assert_eq!(app.listed()[0].job_id, 4123456, "running first");
    app.on_mouse(click(x, y));
    assert!(header_of(&mut app, "Jobs  2 running").1.contains("State ↓"));
    assert!(app.listed()[0].is_done(), "end states first");
}

#[test]
fn angle_brackets_move_the_sort_and_i_reverses_it() {
    let mut app = app(Tab::Cluster);
    app.on_key(KeyCode::Char('>'));
    assert_eq!(app.panes[Which::Partitions].view.sort, 1);
    app.on_key(KeyCode::Char('<'));
    app.on_key(KeyCode::Char('<'));
    assert_eq!(
        app.panes[Which::Partitions].view.sort,
        PARTITION_COLUMNS.len() - 1,
        "wraps"
    );
    app.on_key(KeyCode::Tab);
    app.on_key(KeyCode::Char('i'));
    assert!(app.panes[Which::Nodes].view.reverse && !app.panes[Which::Partitions].view.reverse);
    assert_eq!(app.keys(Which::Nodes)[0], "node020");
    assert_eq!(
        app.panes[Which::Nodes].selected.as_deref(),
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
    let text = screen(&mut app);
    assert!(text.contains("Jobs columns"), "{text}");
    assert!(text.contains("[x] JobID ↑"), "{text}");
    assert!(text.contains("[ ] Account"), "{text}");
    app.on_key(KeyCode::Char('j')); // Name
    app.on_key(KeyCode::Char('x'));
    app.on_key(KeyCode::Char('J'));
    app.on_key(KeyCode::Enter); // does nothing here
    app.on_key(KeyCode::Char('s'));
    assert_eq!(app.selected_job(), Some(4123456), "keys go to the overlay");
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
    let (old, new) = (&app.panes[Which::Jobs].view, &again.panes[Which::Jobs].view);
    assert_eq!(
        (new.visible(), new.sort, new.reverse),
        (old.visible(), old.sort, old.reverse),
        "picks survive a restart"
    );
}

#[test]
fn toggles_survive_a_restart() {
    let dir = std::env::temp_dir().join(format!("stop-toggles-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("config.toml");
    let mut app = app(Tab::Jobs);
    app.use_config(path.clone());
    assert!(app.show_done && app.wrap && app.numbers, "on by default");
    app.on_key(KeyCode::Char('c'));
    app.on_key(KeyCode::Tab);
    app.on_key(KeyCode::Char('w'));
    app.on_key(KeyCode::Char('n'));
    let show = config::load(&path).unwrap().show;
    assert!(
        !show.finished && !show.wrap && !show.line_numbers,
        "{show:?}"
    );

    let mut again = super::tests::app(Tab::Jobs);
    again.use_config(path.clone());
    assert!(!again.show_done && !again.wrap && !again.numbers);
    // Saved as shown, `--since 0` still starts with finished jobs hidden.
    again.on_key(KeyCode::Char('c'));
    let mut hidden = App::new("fixtures".into(), Tab::Jobs, 0);
    hidden.use_config(path);
    assert!(!hidden.show_done);
}

#[test]
fn broken_config_warns_and_uses_defaults() {
    let dir = std::env::temp_dir().join(format!("stop-broken-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "[jobs]\ncolumns = [\"JobID\", \"Bogus\"]\n").unwrap();
    let mut app = app(Tab::Jobs);
    app.use_config(path.clone());
    let status = screen(&mut app).lines().last().unwrap().to_string();
    assert!(status.contains("unknown columns Bogus"), "{status}");
    assert_eq!(app.panes[Which::Jobs].view.visible(), [0]);
    std::fs::write(&path, "[jobs").unwrap();
    app.use_config(path);
    assert_eq!(app.panes[Which::Jobs].view.visible().len(), 9, "defaults");
    assert!(app.config_error.is_some());
}

#[test]
fn help_fits_a_small_terminal() {
    let mut app = app(Tab::Jobs);
    app.on_key(KeyCode::Char('?'));
    let text = lines_of(&render_at(&mut app, 140, 24));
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
    let text = screen(&mut app);
    let status = text.lines().last().unwrap();
    assert!(status.starts_with(" /GPU fail"), "{status}");
    assert_eq!(job_ids(&app), [4123370], "both words, any column, any case");
    assert!(text.contains("[/GPU fail] 1 of 9"), "{text}");
    assert!(
        text.contains("2 running · 2 pending · 5 done"),
        "totals stay\n{text}"
    );
    assert_eq!(app.selected_job(), Some(4123370), "cursor moves to a match");
    app.on_key(KeyCode::Char('x'));
    assert!(lines_of(&render_at(&mut app, 140, 30)).contains("No matches"));
    app.on_key(KeyCode::Backspace);
    app.on_key(KeyCode::Enter);
    assert_eq!(app.typing, None);
    app.on_key(KeyCode::Char('q'));
    assert_eq!(
        app.panes[Which::Jobs].filter,
        "GPU fail",
        "q is not typed once applied"
    );
    assert_eq!(app.on_key(KeyCode::Esc), None, "esc clears, never quits");
    assert_eq!(job_ids(&app).len(), 9);
    assert_eq!(app.selected_job(), Some(4123370), "cursor stays put");
}

#[test]
fn esc_while_typing_drops_the_filter() {
    let mut app = app(Tab::Jobs);
    type_filter(&mut app, "q?o");
    assert_eq!(
        app.panes[Which::Jobs].filter,
        "q?o",
        "keys are text while typing"
    );
    assert!(!app.help && app.options.is_none());
    app.on_key(KeyCode::Esc);
    assert_eq!(
        (app.typing, app.panes[Which::Jobs].filter.as_str()),
        (None, "")
    );
}

#[test]
fn cluster_filters_keep_all_and_persist_across_partitions() {
    let mut app = app(Tab::Cluster);
    type_filter(&mut app, "large");
    app.on_key(KeyCode::Enter);
    assert_eq!(app.keys(Which::Partitions), ["all", "gpu-large"]);
    assert!(lines_of(&render_at(&mut app, 140, 30)).contains("Partitions (3)  [/large] 1 of 3"));
    app.on_key(KeyCode::Tab);
    type_filter(&mut app, "h100");
    app.on_key(KeyCode::Enter);
    let all = app.keys(Which::Nodes).len();
    app.on_key(KeyCode::Tab);
    app.on_key(KeyCode::Char('j'));
    assert_eq!(
        app.panes[Which::Partitions].selected.as_deref(),
        Some("gpu-large")
    );
    assert_eq!(app.panes[Which::Nodes].filter, "h100");
    assert!(app.keys(Which::Nodes).len() <= all);
    let text = lines_of(&render_at(&mut app, 140, 30));
    assert!(text.contains("[/h100]"), "{text}");
    let status = text.lines().last().unwrap();
    assert!(
        status.contains("/ filter") && !status.contains("refresh"),
        "{status}"
    );
}

#[test]
fn long_log_lines_wrap_and_scroll_by_row() {
    let mut app = full_logs_app();
    let target = app.log_target().unwrap();
    let long = format!("START {} END", "x".repeat(200));
    app.apply_logs(&target, Ok(tails(&[&format!("first\n{long}\n"), ""])));
    let text = lines_of(&render_at(&mut app, 80, 30));
    assert!(text.contains("START") && text.contains("END"), "{text}");
    assert!(text.contains("first"), "{text}");
    // Scrolling moves by screen rows: one row back hides the last third of the line.
    let short = lines_of(&render_at(&mut app, 80, 8));
    assert!(short.contains("END") && !short.contains("first"), "{short}");
    app.on_key(KeyCode::Char('k'));
    let back = lines_of(&render_at(&mut app, 80, 8));
    assert!(!back.contains("END") && back.contains("xxx"), "{back}");
    app.on_key(KeyCode::Char('w'));
    let cut = lines_of(&render_at(&mut app, 120, 30));
    assert!(cut.contains("[no wrap]") && cut.contains("START"), "{cut}");
    assert!(!cut.contains("END"), "cut at the edge\n{cut}");
}

#[test]
fn unfocused_panel_is_dimmed_but_the_selected_row() {
    let dim = |buf: &Buffer, y: u16| buf[(0, y)].modifier.contains(Modifier::DIM);
    for (tab, top) in [(Tab::Jobs, Which::Jobs), (Tab::Cluster, Which::Partitions)] {
        let mut app = app(tab);
        let buf = render(&mut app);
        let (area, bottom) = (app.hits.top, app.hits.bottom);
        let rows = (area.y + TABLE_CHROME)..area.bottom();
        assert!(!rows.clone().any(|y| dim(&buf, y)), "{tab:?} top focused");
        assert!(dim(&buf, bottom.y), "{tab:?} bottom faded");

        app.on_key(KeyCode::Tab);
        let buf = render(&mut app);
        let cursor = area.y + TABLE_CHROME + app.panes[top].state.selected().unwrap() as u16;
        let bright: Vec<u16> = rows.filter(|&y| !dim(&buf, y)).collect();
        assert_eq!(bright, [cursor], "{tab:?} only the cursor row stays bright");
        assert!(!dim(&buf, bottom.y), "{tab:?} bottom focused");
    }
}

#[test]
fn log_lines_carry_their_file_line_number() {
    let mut app = logs_app();
    let target = app.log_target().unwrap();
    let long = format!("START {} END", "x".repeat(200));
    let tail = Tail {
        text: format!("ninety-nine\n{long}\n"),
        first_line: Some(99),
    };
    app.apply_logs(&target, Ok(vec![tail, Tail::default()]));
    let text = screen(&mut app);
    let lines: Vec<&str> = text.lines().collect();
    let at = lines
        .iter()
        .position(|l| l.contains("ninety-nine"))
        .unwrap();
    // The gutter fits 100; a wrapped row leaves it blank.
    assert!(lines[at].starts_with("  99 ninety-nine"), "{text}");
    assert!(lines[at + 1].starts_with(" 100 START"), "{text}");
    assert!(lines[at + 2].starts_with("     xxx"), "{text}");

    app.on_key(KeyCode::Char('n'));
    let text = screen(&mut app);
    assert!(
        text.contains("\n ninety-nine") && !text.contains(" 99 "),
        "{text}"
    );
}

#[test]
fn hints_lead_with_the_keys_that_work_everywhere() {
    let common = " ←/→ tabs  tab panel  / filter  o options  ? help  q quit";
    let status = |app: &mut App| screen(app).lines().last().unwrap().trim_end().to_string();
    let mut app = app(Tab::Jobs);
    assert_eq!(
        status(&mut app),
        format!("{common}  enter logs  c finished")
    );
    app.on_key(KeyCode::Tab);
    assert_eq!(
        status(&mut app),
        format!("{common}  enter fullscreen  w wrap")
    );
    app.on_key(KeyCode::Right);
    assert_eq!(status(&mut app), common);
}
