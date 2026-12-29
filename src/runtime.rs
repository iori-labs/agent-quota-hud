//! Background engine thread: owns the monitoring engine, reacts to filesystem
//! watcher events and UI commands, refreshes quotas for Codex / Antigravity / Claude,
//! and publishes immutable View snapshots to the UI thread.

use crate::config::Config;
use crate::engine::{self, Engine, Source, View, allowance, antigravity_quota, claude_quota};
use crate::paths::HudPaths;
use crate::util::time;
use crate::watch;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub enum Command {
    Paths(Vec<PathBuf>),
    Rescan,
    Config(Box<Config>),
    Dismiss(String),
    Pause(bool),
    RefreshAccounts,
    ClaimUnattributed(Option<engine::account_stats::ClientKind>),
    OfficialCodex(u64, Option<allowance::OfficialReport>),
    OfficialAntigravity(u64, Option<antigravity_quota::OfficialReport>),
    OfficialClaude(u64, Option<antigravity_quota::OfficialReport>),
    Quit,
}

pub struct Shared {
    view: Mutex<Arc<View>>,
}

impl Shared {
    pub fn view(&self) -> Arc<View> {
        self.view.lock().unwrap().clone()
    }
}

pub struct Handle {
    pub tx: Sender<Command>,
    pub shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Handle {
    pub fn send(&self, command: Command) {
        let _ = self.tx.send(command);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.tx.send(Command::Quit);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn spawn(paths: HudPaths, config: Config, notify: impl Fn() + Send + 'static) -> Handle {
    let (tx, rx) = channel::<Command>();
    let stop = Arc::new(AtomicBool::new(false));
    let engine = Engine::new(paths.clone(), config);
    let initial_view = View { configured_clients: engine.configured_clients(), ..Default::default() };
    let shared = Arc::new(Shared { view: Mutex::new(Arc::new(initial_view)) });
    let mut roots = engine.watch_roots();
    roots.push((paths.state_root.clone(), false));

    let watch_tx = tx.clone();
    watch::spawn(roots, stop.clone(), move |event| {
        let command = match event {
            watch::WatchEvent::Paths(paths) => {
                let paths: Vec<PathBuf> = paths
                    .into_iter()
                    .filter(|p| {
                        p.is_dir()
                            || p.extension().is_some_and(|e| e.eq_ignore_ascii_case("jsonl") || e.eq_ignore_ascii_case("json"))
                    })
                    .collect();
                if paths.is_empty() {
                    return;
                }
                Command::Paths(paths)
            }
            watch::WatchEvent::Overflow => Command::Rescan,
        };
        let _ = watch_tx.send(command);
    });

    let thread_shared = shared.clone();
    let self_tx = tx.clone();
    let worker = std::thread::Builder::new()
        .name("quota-hud-engine".into())
        .stack_size(1024 * 1024)
        .spawn(move || run(engine, rx, self_tx, thread_shared, notify))
        .expect("engine thread");

    Handle { tx, shared, stop, worker: Some(worker) }
}

#[derive(Default)]
struct Request {
    serial: u64,
    running: bool,
}

impl Request {
    fn recover_clock(&mut self, last: &mut i64, next: &mut i64, now: i64) {
        if engine::quota::future_sample(*last, now) {
            self.running = false;
            *last = time::MIN;
            *next = now;
        }
    }

    fn start(&mut self) -> u64 {
        self.serial = self.serial.wrapping_add(1);
        self.running = true;
        self.serial
    }

    fn invalidate(&mut self) {
        self.running = false;
    }

    fn finish(&mut self, ticket: u64) -> bool {
        if !self.running || self.serial != ticket {
            return false;
        }
        self.running = false;
        true
    }
}

fn run(mut engine: Engine, rx: Receiver<Command>, self_tx: Sender<Command>, shared: Arc<Shared>, notify: impl Fn()) {
    let paths = engine.paths.clone();
    let mut last_view: Option<View> = None;
    let mut responsive_until = 0i64;

    let now = time::now_ms();
    let mut codex_req = Request::default();
    let mut codex_next = now + 800;
    let mut codex_last = time::MIN;

    let mut agy_req = Request::default();
    let mut agy_next = now + 800;
    let mut agy_last = time::MIN;
    let mut agy_was_active = false;

    let mut claude_req = Request::default();
    let mut claude_next = now + 2_500;
    let mut claude_last = time::MIN;
    let mut claude_retry_after = time::MIN;

    engine.full_scan(now);
    engine.poll_backlog(now);

    loop {
        let now = time::now_ms();
        let cadence = if engine.paused {
            1500
        } else if now < responsive_until || engine.has_backlog() {
            250
        } else if engine.busiest_status(now) != "idle" {
            800
        } else {
            1500
        };

        let mut commands = Vec::new();
        match rx.recv_timeout(Duration::from_millis(cadence)) {
            Ok(cmd) => commands.push(cmd),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                let ts = time::now_ms();
                engine.ledger.save(ts);
                engine.account_stats.save(ts);
                engine.costs.save(ts, true);
                return;
            }
        }
        while let Ok(cmd) = rx.try_recv() {
            commands.push(cmd);
        }

        let now = time::now_ms();
        codex_req.recover_clock(&mut codex_last, &mut codex_next, now);
        agy_req.recover_clock(&mut agy_last, &mut agy_next, now);
        claude_req.recover_clock(&mut claude_last, &mut claude_next, now);

        let mut changed_paths = Vec::new();
        let mut rescan = false;
        let mut manual_refresh = false;

        for cmd in commands {
            match cmd {
                Command::Quit => {
                    engine.ledger.save(now);
                    engine.account_stats.save(now);
                    engine.costs.save(now, true);
                    return;
                }
                Command::Paths(paths_changed) => {
                    for path in paths_changed {
                        if path == paths.codex_home.join("auth.json") {
                            codex_req.invalidate();
                            codex_next = now.max(codex_last + 5_000);
                            engine.official_allowance = Some(allowance::Official { at: now, ..Default::default() });
                            engine.account_stats.invalidate_active(engine::account_stats::ClientKind::Codex);
                        } else if !path.starts_with(&paths.state_root)
                            && (path.is_dir()
                                || path
                                    .extension()
                                    .is_some_and(|e| e.eq_ignore_ascii_case("jsonl") || e.eq_ignore_ascii_case("json")))
                        {
                            changed_paths.push(path);
                        }
                    }
                }
                Command::Rescan => rescan = true,
                Command::Config(cfg) => engine.update_config(*cfg),
                Command::Dismiss(key) => engine.dismiss(&key),
                Command::Pause(p) => engine.set_paused(p),
                Command::RefreshAccounts => {
                    manual_refresh = true;
                    codex_next = codex_next.min(now.max(codex_last + 5_000));
                    agy_next = agy_next.min(now.max(agy_last + 3_000));
                    claude_next = claude_next.min(now.max(claude_last + claude_quota::QUERY_GAP_MS));
                    claude_retry_after = claude_retry_after.min(claude_next);
                }
                Command::ClaimUnattributed(client) => {
                    if engine.claim_unattributed(client, now) {
                        engine.account_stats.save(now);
                    }
                }
                Command::OfficialCodex(ticket, report) => {
                    if codex_req.finish(ticket) {
                        if let Some(report) = report {
                            engine.observe_official_codex(report, now);
                        }
                    }
                }
                Command::OfficialAntigravity(ticket, report) => {
                    if agy_req.finish(ticket) {
                        if let Some(report) = report {
                            engine.observe_official_antigravity(report, now);
                        }
                    }
                }
                Command::OfficialClaude(ticket, report) => {
                    if claude_req.finish(ticket) {
                        if let Some(report) = report {
                            engine.observe_official_claude(report, now);
                        } else {
                            claude_retry_after = now + claude_quota::QUERY_RETRY_MS;
                        }
                    }
                }
            }
        }

        if !engine.paused {
            if rescan || engine.full_scan_due(now) {
                engine.full_scan(now);
            } else {
                if !changed_paths.is_empty() {
                    engine.on_paths(&changed_paths, now);
                    responsive_until = now + 8_000;
                }
                if engine.activity_query_due(now) {
                    engine.full_scan_activity(now);
                }
                engine.poll_hot(now);
            }
            if engine.has_backlog() {
                engine.poll_backlog(now);
            }
            engine.advance(now);
            engine.sync_weekly_history(now);

            let view_snapshot = engine.view(now);
            let codex_active = view_snapshot
                .tasks
                .iter()
                .any(|t| t.source == Source::Codex && matches!(t.status, "active" | "listening" | "waiting"));
            let agy_active = view_snapshot
                .tasks
                .iter()
                .any(|t| t.source == Source::Antigravity && matches!(t.status, "active" | "listening" | "waiting"));

            // Trigger an immediate refresh when any client's 5h or weekly window has just reset.
            let window_just_reset = |stats: &engine::account_stats::ClientStatsView| -> bool {
                stats.active.as_ref().is_some_and(|a| {
                    a.five_hour_reset_at.is_some_and(|at| at <= now)
                        || a.weekly_reset_at.is_some_and(|at| at <= now)
                })
            };
            if window_just_reset(&view_snapshot.account_stats.codex) && now - codex_last >= 5_000 {
                codex_next = codex_next.min(now);
            }
            if window_just_reset(&view_snapshot.account_stats.antigravity) && now - agy_last >= 5_000 {
                agy_next = agy_next.min(now);
            }
            if window_just_reset(&view_snapshot.account_stats.claude) && now - claude_last >= claude_quota::QUERY_GAP_MS {
                claude_next = claude_next.min(now);
            }

            // Codex official app-server quota poll (only when Codex is configured)
            let codex_interval = if codex_active { 30_000 } else { 120_000 };
            if engine.is_configured(Source::Codex)
                && !codex_req.running
                && (now >= codex_next || (codex_last != time::MIN && now - codex_last >= codex_interval))
            {
                let ticket = codex_req.start();
                codex_last = now;
                codex_next = now + codex_interval;
                let tx = self_tx.clone();
                let codex_home = paths.codex_home.clone();
                let _ = std::thread::Builder::new().name("codex-quota".into()).spawn(move || {
                    let report = allowance::read_report(codex_home);
                    let _ = tx.send(Command::OfficialCodex(ticket, report));
                });
            }

            // Antigravity local RPC quota poll (only when Antigravity is configured)
            if agy_active && !agy_was_active {
                agy_next = agy_next.min(now + 1_500);
            }
            agy_was_active = agy_active;
            let agy_interval = if agy_active { 8_000 } else { 120_000 };
            if engine.is_configured(Source::Antigravity)
                && !agy_req.running
                && (now >= agy_next || (agy_last != time::MIN && now - agy_last >= agy_interval))
            {
                let ticket = agy_req.start();
                agy_last = now;
                agy_next = now + agy_interval;
                let tx = self_tx.clone();
                let home = paths.home.clone();
                let _ = std::thread::Builder::new().name("agy-quota".into()).spawn(move || {
                    let report = antigravity_quota::read_report(&home);
                    let _ = tx.send(Command::OfficialAntigravity(ticket, report));
                });
            }

            // Claude Code background `/usage` quota poll (only when Claude Code is configured)
            let claude_interval = if engine.claude_quota_outdated() {
                claude_quota::QUERY_ACTIVE_MS
            } else {
                claude_quota::QUERY_IDLE_MS
            };
            let claude_due = manual_refresh
                || now >= claude_next
                || (claude_last != time::MIN && now - claude_last >= claude_interval);
            if engine.is_configured(Source::ClaudeCode) && !claude_req.running && claude_due && now >= claude_retry_after {
                let ticket = claude_req.start();
                claude_last = now;
                claude_next = now + claude_interval;
                let tx = self_tx.clone();
                let p = paths.clone();
                let _ = std::thread::Builder::new().name("claude-quota".into()).spawn(move || {
                    let report = claude_quota::read_report(&p);
                    let _ = tx.send(Command::OfficialClaude(ticket, report));
                });
            }
        }

        engine.ledger.save(now);
        engine.account_stats.save(now);
        engine.costs.save(now, false);

        let view = engine.view(now);
        let changed = last_view.as_ref().is_none_or(|prev| {
            prev.revision != view.revision
                || prev.configured_clients != view.configured_clients
                || prev.overall_status != view.overall_status
                || prev.paused != view.paused
                || prev.tasks != view.tasks
                || prev.account != view.account
                || prev.ledger != view.ledger
                || prev.account_stats != view.account_stats
        });
        if changed {
            *shared.view.lock().unwrap() = Arc::new(view.clone());
            last_view = Some(view);
            notify();
        }
    }
}
