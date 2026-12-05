//! Background fetches and the event loop that feeds their results to the UI.

use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::Duration,
};

use anyhow::Result;
use ratatui::{
    DefaultTerminal,
    crossterm::{
        event::{
            self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind,
            KeyModifiers,
        },
        execute,
    },
};

use super::{Action, App, Tab};
use crate::{
    cluster::Cluster,
    jobs::Job,
    logs::{LogTarget, Tail},
    source::{LineCounts, Source},
};

const REFRESH: Duration = Duration::from_secs(5);
/// sacct is slower than squeue and finished jobs change rarely.
const DONE_REFRESH: Duration = Duration::from_secs(30);
/// Logs change faster than the queue and are only read while visible.
const LOG_REFRESH: Duration = Duration::from_secs(2);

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
    results: Receiver<(LogTarget, Result<Vec<Tail>>)>,
}

impl Tailer {
    fn spawn(source: Source) -> Self {
        let (targets, targets_rx) = mpsc::channel::<Option<LogTarget>>();
        let (result_tx, results) = mpsc::channel();
        thread::spawn(move || {
            let mut target = None;
            let mut counts = LineCounts::new();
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
                    && result_tx
                        .send((t.clone(), source.tail(t, &mut counts)))
                        .is_err()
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
