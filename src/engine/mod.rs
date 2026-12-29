//! Unified read-only monitoring engine for Codex, Google Antigravity, and Claude Code.
//!
//! Discovers sessions, parses incremental telemetry, tracks per-account weekly quota cycles
//! and today's token ledger, and publishes immutable `View` snapshots to the UI thread.

pub mod account_stats;
pub mod activity;
pub mod allowance;
pub(crate) mod antigravity;
pub mod antigravity_quota;
pub mod claude;
pub mod claude_quota;
pub mod codex;
pub mod jsonl;
pub mod ledger;
pub mod quota;
mod sleep;
pub mod speed;

use crate::config::Config;
use crate::model::Snapshot;
use crate::paths::HudPaths;
use crate::pricing;
use crate::util::fsx::{self, FileStamp};
use crate::util::time::{self, MIN};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

const PER_TASK_BUDGET: u64 = 256 * 1024;
const GLOBAL_BUDGET: u64 = 4 * 1024 * 1024;
const RUNTIME_FRESH_MS: i64 = 3 * 60 * 1000;
const DELEGATED_FRESH_MS: i64 = 10 * 60 * 1000;
const OPEN_TURN_RETENTION_MS: i64 = 2 * 60 * 60 * 1000;
const CLAUDE_TURN_ACTIVE_MS: i64 = 10 * 60 * 1000;
const MAX_TASKS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    Codex,
    Antigravity,
    ClaudeCode,
}

impl Source {
    pub const ALL: [Source; 3] = [Source::Codex, Source::Antigravity, Source::ClaudeCode];

    pub fn client_kind(self) -> account_stats::ClientKind {
        match self {
            Source::Codex => account_stats::ClientKind::Codex,
            Source::Antigravity => account_stats::ClientKind::Antigravity,
            Source::ClaudeCode => account_stats::ClientKind::ClaudeCode,
        }
    }

    pub fn quota_source(self, provider: &str) -> Option<Source> {
        match self {
            Source::Codex if provider.is_empty() || provider.eq_ignore_ascii_case("openai") => Some(Source::Codex),
            Source::Codex => None,
            Source::Antigravity => Some(Source::Antigravity),
            Source::ClaudeCode => Some(Source::ClaudeCode),
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Source::Codex => "Codex",
            Source::Antigravity => "Antigravity",
            Source::ClaudeCode => "Claude",
        }
    }
}

#[derive(Debug)]
struct Task {
    key: String,
    path: PathBuf,
    source: Source,
    profile: &'static str,
    number: u32,
    started_at: i64,
    session_id: String,
    title: String,
    workspace: String,
    model: String,
    indexed_model: String,
    client: &'static str,
    provider: String,
    account_id: String,
    snapshot: Option<Snapshot>,
    last_accounted: Option<(i64, Option<f64>)>,
    last_cycle_accounted: Option<(i64, i64, i64, i64)>,
    speed: speed::Tracker,
    sleep: Option<sleep::Sleep>,
    stamp: FileStamp,
    last_usage_at: i64,
    last_activity_at: i64,
    last_read_error_at: i64,
    terminal: &'static str,
    terminal_at: i64,
    exit_completed: bool,
    observed_activity: bool,
    active_turn: String,
    turn_open: bool,
    pending_turn: String,
    pending_at: i64,
    pending_due: i64,
    internal: bool,
    identity_found: bool,
    read_blocked: bool,
    runtime_activity_at: i64,
    worker_activity_at: i64,
    dismissed: bool,
    waiting_since: i64,
    allowance: codex::Allowance,
    reader: jsonl::IncrementalReader,
    antigravity: Option<Box<antigravity::Reader>>,
    claude: Option<Box<claude::Session>>,
}

impl Task {
    fn new(key: String, path: PathBuf, source: Source, profile: &'static str, number: u32, stamp: FileStamp) -> Self {
        Self {
            key,
            path,
            source,
            profile,
            number,
            started_at: stamp.create_ms,
            session_id: String::new(),
            title: String::new(),
            workspace: String::new(),
            model: String::new(),
            indexed_model: String::new(),
            client: "unknown",
            provider: String::new(),
            account_id: String::new(),
            snapshot: None,
            last_accounted: None,
            last_cycle_accounted: None,
            speed: speed::Tracker::default(),
            sleep: None,
            stamp,
            last_usage_at: MIN,
            last_activity_at: if matches!(source, Source::Codex | Source::ClaudeCode) { MIN } else { stamp.write_ms },
            last_read_error_at: MIN,
            terminal: "",
            terminal_at: MIN,
            exit_completed: false,
            observed_activity: false,
            active_turn: String::new(),
            turn_open: false,
            pending_turn: String::new(),
            pending_at: MIN,
            pending_due: MIN,
            internal: false,
            identity_found: false,
            read_blocked: false,
            runtime_activity_at: MIN,
            worker_activity_at: MIN,
            dismissed: false,
            waiting_since: MIN,
            allowance: codex::Allowance::default(),
            reader: jsonl::IncrementalReader::default(),
            antigravity: None,
            claude: None,
        }
    }

    fn clear_pending(&mut self) {
        self.pending_turn.clear();
        self.pending_at = MIN;
        self.pending_due = MIN;
    }

    fn clear_terminal(&mut self) {
        self.terminal = "";
        self.terminal_at = MIN;
        self.exit_completed = false;
    }

    fn conversation_key(&self) -> String {
        if self.session_id.trim().is_empty() {
            format!("path\u{1f}{}", self.key)
        } else {
            format!("{}\u{1f}{}\u{1f}{}", self.profile, self.client, self.session_id)
        }
    }

    fn price(&self, snapshot: &mut Snapshot, book: &mut pricing::CostBook, catalog: &pricing::Catalog) {
        let key = self.conversation_key();
        book.adopt_key(&self.key, &key);
        snapshot.cost_usd = book.observe(&key, snapshot, catalog);
    }

    fn activity_reference(&self) -> i64 {
        let activity = self.last_activity_at.max(self.last_usage_at);
        if matches!(self.source, Source::Codex | Source::ClaudeCode) {
            activity
        } else if self.source == Source::Antigravity && activity > 0 {
            activity
        } else {
            activity.max(self.stamp.write_ms)
        }
    }

    fn discovery_reference(&self) -> i64 {
        self.activity_reference().max(self.runtime_activity_at).max(self.worker_activity_at)
    }

    fn has_live_workers(&self, now: i64) -> bool {
        self.worker_activity_at != MIN && now - self.worker_activity_at <= DELEGATED_FRESH_MS
    }

    fn sleeping(&self, now: i64) -> bool {
        self.sleep.as_ref().is_some_and(|s| s.active(now))
    }

    fn observe_allowance(&mut self, reading: codex::Allowance, now: i64) {
        if reading.available() && !quota::future_sample(reading.at, now)
            && (quota::future_sample(self.allowance.at, now) || reading.at >= self.allowance.at)
        {
            self.allowance = reading;
        }
    }
}

/// Immutable projection of one visible task for L2 summaries and L3 detail view.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskView {
    pub key: String,
    pub number: u32,
    pub source: Source,
    pub client: &'static str,
    pub session_id: String,
    pub title: String,
    pub workspace: String,
    pub started_at: i64,
    pub last_activity_at: i64,
    pub last_usage_at: i64,
    pub waiting_since: i64,
    pub status: &'static str,
    pub sleep_until: Option<i64>,
    pub snapshot: Option<Snapshot>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AccountView {
    pub codex: Option<codex::Allowance>,
    pub antigravity: Option<antigravity_quota::Reading>,
    pub claude: Option<antigravity_quota::Reading>,
}

#[derive(Clone, Debug, Default)]
pub struct View {
    pub revision: u64,
    pub configured_clients: Vec<Source>,
    pub tasks: Vec<TaskView>,
    pub overall_status: &'static str,
    pub initial_scan_complete: bool,
    pub paused: bool,
    pub ledger: ledger::LedgerView,
    pub account: AccountView,
    pub account_stats: account_stats::AccountCycleStatsView,
}

#[derive(Default)]
struct NumberPool {
    released: VecDeque<(u32, i64)>,
    next: u32,
}

impl NumberPool {
    fn acquire(&mut self, now: i64) -> u32 {
        if let Some(&(number, available)) = self.released.front()
            && available <= now
        {
            self.released.pop_front();
            return number;
        }
        self.next += 1;
        self.next
    }

    fn release(&mut self, number: u32, now: i64) {
        if number == 0 || self.released.iter().any(|(n, _)| *n == number) || self.released.len() >= 512 {
            return;
        }
        self.released.push_back((number, now + 30_000));
    }
}

#[derive(Default)]
struct ClaudeState {
    usage: claude::UsageLogs,
    account_stamp: Option<Option<FileStamp>>,
    status_stamp: Option<FileStamp>,
    account: Option<account_stats::AccountIdentity>,
    quota: Option<antigravity_quota::Reading>,
    windows: HashMap<String, i64>,
}

#[derive(Clone, Copy)]
struct WorkerTail {
    stamp: FileStamp,
    indexed_at: i64,
    open: bool,
}

pub struct Engine {
    pub paths: HudPaths,
    pub config: Config,
    profiles: Vec<codex::Profile>,
    titles: HashMap<&'static str, codex::TitleIndex>,
    pub ledger: ledger::Ledger,
    pub account_stats: account_stats::AccountCycleTracker,
    history_file_stamps: HashMap<String, FileStamp>,
    last_history_sync: i64,
    antigravity_cost_backfill_attempted: bool,
    tasks: HashMap<String, Task>,
    backlog: HashSet<String>,
    ignored_rollouts: HashMap<String, FileStamp>,
    pool: NumberPool,
    pub revision: u64,
    pub last_usage_at: i64,
    pub last_read_error_at: i64,
    pub paused: bool,
    pub initial_scan_complete: bool,
    recover_sleep: bool,
    pub pricing: pricing::Catalog,
    pub costs: pricing::CostBook,
    pub official_allowance: Option<allowance::Official>,
    pub antigravity_quota: Option<antigravity_quota::Reading>,
    last_full_scan: i64,
    last_activity_query: i64,
    codex_workers: HashMap<PathBuf, WorkerTail>,
    claude: ClaudeState,
}

pub fn path_key(path: &Path) -> String {
    let text = path.to_string_lossy();
    activity::normalize_extended(&text).replace('/', "\\").to_lowercase()
}

fn indexed_rollout(entry: &activity::Activity, sessions: &Path) -> Option<PathBuf> {
    let path = PathBuf::from(activity::normalize_extended(&entry.rollout_path));
    (path_key(&path).starts_with(&format!("{}\\", path_key(sessions)))
        && !entry.session_id.is_empty()
        && codex::session_id_from_path(&path).eq_ignore_ascii_case(&entry.session_id))
        .then_some(path)
}

impl Engine {
    pub fn new(paths: HudPaths, config: Config) -> Self {
        let profiles = codex::profiles(&paths.codex_home);
        let titles = profiles.iter().map(|p| (p.id, codex::TitleIndex::default())).collect();
        let pricing = pricing::Catalog::load(&config.pricing_path, &paths.home);
        let now = time::now_ms();
        let mut account_stats = account_stats::AccountCycleTracker::load(&paths.state_root, now);
        if account_stats.has_overlapping_cycles(account_stats::ClientKind::Codex) {
            account_stats.reset_client_for_resync(account_stats::ClientKind::Codex, now);
        }
        Self {
            ledger: ledger::Ledger::load(&paths.state_root, now),
            account_stats,
            history_file_stamps: HashMap::new(),
            last_history_sync: MIN,
            antigravity_cost_backfill_attempted: false,
            costs: pricing::CostBook::load(&paths.state_root),
            paths,
            config,
            profiles,
            titles,
            tasks: HashMap::new(),
            backlog: HashSet::new(),
            ignored_rollouts: HashMap::new(),
            pool: NumberPool::default(),
            revision: 1,
            last_usage_at: MIN,
            last_read_error_at: MIN,
            paused: false,
            initial_scan_complete: false,
            recover_sleep: true,
            pricing,
            official_allowance: None,
            antigravity_quota: None,
            last_full_scan: MIN,
            last_activity_query: MIN,
            codex_workers: HashMap::new(),
            claude: ClaudeState::default(),
        }
    }

    pub fn watch_roots(&self) -> Vec<(PathBuf, bool)> {
        let mut roots: Vec<(PathBuf, bool)> = Vec::new();
        for profile in &self.profiles {
            roots.push((profile.sessions_root.clone(), true));
            if let Some(parent) = profile.index_path.parent() {
                roots.push((parent.to_path_buf(), false));
            }
        }
        roots.push((claude::projects_dir(&self.paths.claude_home), true));
        roots
    }

    pub fn update_config(&mut self, config: Config) {
        if config.pricing_path != self.config.pricing_path {
            self.pricing = pricing::Catalog::load(&config.pricing_path, &self.paths.home);
            self.antigravity_cost_backfill_attempted = false;
            for task in self.tasks.values_mut() {
                let Some(session) = &mut task.claude else { continue };
                session.reprice(&self.pricing);
                task.snapshot = session.snapshot(self.claude.windows.get(&task.session_id).copied());
            }
        }
        self.config = config;
        self.revision += 1;
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.recover_sleep |= self.paused && !paused;
        self.paused = paused;
        self.revision += 1;
    }

    fn active_window_ms(&self) -> i64 {
        self.config.active_window_minutes.max(1) * 60_000
    }

    // ---------------------------------------------------------------- discovery

    pub fn full_scan(&mut self, now: i64) -> bool {
        self.last_full_scan = now;
        let mut changed = self.prune(now);
        changed |= self.refresh_titles();
        let cutoff = now - self.active_window_ms().max(RUNTIME_FRESH_MS);
        let mut candidates: Vec<(PathBuf, FileStamp, Source, &'static str)> = Vec::new();

        for profile in self.profiles.clone() {
            let mut files = Vec::new();
            walk_jsonl(&profile.sessions_root, &mut files, 0);
            let mut older = Vec::new();
            for path in files {
                if let Some(stamp) = fsx::stamp(&path) {
                    if stamp.write_ms >= cutoff {
                        candidates.push((path, stamp, Source::Codex, profile.id));
                    } else if self.recover_sleep && stamp.write_ms > now - sleep::MAX_MS {
                        older.push((path, stamp));
                    }
                }
            }
            older.sort_by_key(|(_, stamp)| std::cmp::Reverse(stamp.write_ms));
            for (path, stamp) in older.into_iter().take(MAX_TASKS * 2) {
                if !self.tasks.contains_key(&path_key(&path)) && sleep::pending(&path, now) {
                    candidates.push((path, stamp, Source::Codex, profile.id));
                }
            }
        }

        let claude_logs = claude::list(&claude::projects_dir(&self.paths.claude_home), history_cutoff(now));
        for (path, stamp, kind) in &claude_logs {
            if *kind == claude::LogKind::Session && stamp.write_ms >= cutoff {
                candidates.push((path.clone(), *stamp, Source::ClaudeCode, claude::PROFILE));
            }
        }

        candidates.sort_by_key(|c| std::cmp::Reverse(c.1.write_ms));
        let mut admitted = 0;
        for (path, stamp, source, profile) in candidates {
            if self.ensure_task(&path, stamp, source, profile, now) {
                changed = true;
                admitted += 1;
                if admitted == MAX_TASKS {
                    break;
                }
            }
        }

        changed |= self.refresh_claude_account(now);
        changed |= self.sync_claude_usage(claude_logs, now);
        changed |= self.query_activity(now);
        self.recover_sleep = false;
        changed |= self.prune(now);
        changed |= self.sync_weekly_history(now);
        self.initial_scan_complete = true;
        if changed {
            self.revision += 1;
        }
        changed
    }

    pub fn full_scan_activity(&mut self, now: i64) -> bool {
        self.query_activity(now)
    }

    fn query_activity(&mut self, now: i64) -> bool {
        self.last_activity_query = now;
        let mut changed = false;
        let cutoff = now - self.active_window_ms().max(RUNTIME_FRESH_MS);

        for profile in self.profiles.clone() {
            let since = if self.recover_sleep { cutoff.min(now - sleep::MAX_MS) } else { cutoff };
            for (activity, archived, model) in activity::recent_user_sessions(&profile.database_path, since, MAX_TASKS * 2) {
                if activity.session_id.is_empty() {
                    continue;
                }
                if archived {
                    for task in self.tasks.values_mut().filter(|t| t.profile == profile.id && t.session_id == activity.session_id) {
                        changed |= !task.internal;
                        task.internal = true;
                    }
                    continue;
                }
                let Some(path) = indexed_rollout(&activity, &profile.sessions_root) else { continue };
                let Some(stamp) = fsx::stamp(&path) else { continue };
                if activity.updated_ms < cutoff
                    && !self.tasks.contains_key(&path_key(&path))
                    && (stamp.write_ms > now - sleep::MAX_MS || !sleep::pending(&path, now))
                {
                    continue;
                }
                changed |= self.ensure_task(&path, stamp, Source::Codex, profile.id, now);
                if let Some(task) = self.tasks.get_mut(&path_key(&path)) {
                    if task.internal && task.session_id == activity.session_id {
                        task.internal = false;
                        changed = true;
                    }
                    if task.profile == profile.id
                        && task.session_id == activity.session_id
                        && task.model.is_empty()
                        && task.indexed_model != model.trim()
                    {
                        task.indexed_model = model.trim().to_owned();
                        changed = true;
                    }
                    if activity.updated_ms > task.runtime_activity_at {
                        task.runtime_activity_at = activity.updated_ms;
                        changed = true;
                    }
                }
            }
            changed |= self.scan_codex_workers(&profile, now);
        }

        self.codex_workers.retain(|_, tail| now - tail.indexed_at <= DELEGATED_FRESH_MS);
        changed |= self.scan_antigravity(now, cutoff);
        changed |= self.scan_claude(now);
        if changed {
            self.revision += 1;
        }
        changed
    }

    fn refresh_claude_account(&mut self, now: i64) -> bool {
        use claude_quota::Account;
        const CLIENT: account_stats::ClientKind = account_stats::ClientKind::ClaudeCode;
        let mut changed = false;
        let path = self.paths.claude_account_path();
        let stamp = fsx::stamp(&path);
        if self.claude.account_stamp != Some(stamp) {
            match claude_quota::read_account(&path) {
                Account::SignedIn(identity) => {
                    if self.claude.account.as_ref().is_some_and(|old| old.key != identity.key) {
                        self.claude.quota = None;
                    }
                    changed |= self.account_stats.observe_identity(CLIENT, &identity, now);
                    self.claude.account = Some(identity);
                    self.claude.account_stamp = Some(stamp);
                }
                Account::SignedOut => {
                    changed |= self.account_stats.clear_active(CLIENT);
                    changed |= self.claude.account.take().is_some();
                    self.claude.quota = None;
                    self.claude.account_stamp = Some(stamp);
                }
                Account::Unreadable => {}
            }
            self.claude.status_stamp = None;
        }

        let path = self.paths.claude_status_path();
        let stamp = fsx::stamp(&path);
        if stamp.is_none() || stamp == self.claude.status_stamp {
            return changed;
        }
        let Some(status) = fsx::read_text(&path).ok().and_then(|t| claude_quota::parse_status(&t)) else {
            return changed;
        };
        self.claude.status_stamp = stamp;
        if let Some((session, window)) = status.window
            && self.claude.windows.insert(session.clone(), window) != Some(window)
        {
            if self.claude.windows.len() > 256 {
                self.claude.windows.retain(|id, _| *id == session);
            }
            for task in self.tasks.values_mut().filter(|t| t.source == Source::ClaudeCode && t.session_id == session) {
                task.snapshot = task.claude.as_ref().and_then(|s| s.snapshot(Some(window)));
                changed = true;
            }
        }
        if status.account_key != self.claude.account.as_ref().map(|a| a.key.clone()) {
            return changed;
        }
        let Some(reading) = status.reading else { return changed };
        changed | self.observe_claude_reading(reading, now)
    }

    fn observe_claude_reading(&mut self, reading: antigravity_quota::Reading, now: i64) -> bool {
        if self.claude.quota.is_some_and(|known| known.at > reading.at) {
            return false;
        }
        let changed = self.claude.quota.replace(reading) != Some(reading);
        let window = |w: Option<antigravity_quota::Window>| w.map(|w| (w.remaining, w.reset_at, None));
        changed
            | self.account_stats.observe_quota(
                account_stats::ClientKind::ClaudeCode,
                self.claude.account.as_ref(),
                window(reading.five_hour),
                window(reading.weekly),
                reading.at,
                now,
            )
    }

    pub fn observe_official_claude(&mut self, report: antigravity_quota::OfficialReport, now: i64) -> bool {
        let mut changed = self.refresh_claude_account(now);
        let key = |account: &Option<account_stats::AccountIdentity>| account.as_ref().map(|a| a.key.clone());
        if key(&report.account).is_some() && key(&report.account) == key(&self.claude.account) {
            changed |= self.observe_claude_reading(report.reading, now);
        }
        if changed {
            self.revision += 1;
        }
        changed
    }

    fn claude_used_at(&self) -> i64 {
        self.tasks
            .values()
            .filter(|t| t.source == Source::ClaudeCode)
            .map(|t| t.activity_reference().max(t.worker_activity_at))
            .max()
            .unwrap_or(MIN)
    }

    pub fn claude_quota_outdated(&self) -> bool {
        self.claude_used_at() > self.claude.quota.map_or(MIN, |q| q.at)
    }

    fn sync_claude_usage(&mut self, logs: Vec<(PathBuf, FileStamp, claude::LogKind)>, now: i64) -> bool {
        let projects = claude::projects_dir(&self.paths.claude_home);
        let cutoff = history_cutoff(now);
        let mut readings = Vec::new();
        for (path, stamp, _) in logs {
            self.claude.usage.read(&projects, &path, stamp, &self.account_stats, &mut readings);
        }
        let changed = self.claude.usage.settle(readings, cutoff, &mut self.account_stats, &self.pricing, now);
        self.claude.usage.prune(cutoff);
        changed
    }

    fn on_claude_path(&mut self, projects: &Path, path: &Path, now: i64) -> bool {
        let cutoff = now - self.active_window_ms().max(RUNTIME_FRESH_MS);
        let mut logs = Vec::new();
        if path.parent() == Some(projects) {
            if path.is_dir() {
                claude::list_project(projects, path, cutoff, &mut logs);
            }
        } else if let Some(kind) = claude::classify(projects, path)
            && let Some(stamp) = fsx::stamp(path)
        {
            logs.push((path.to_path_buf(), stamp, kind));
        }
        let mut changed = false;
        for (path, stamp, kind) in &logs {
            if *kind != claude::LogKind::Session {
                continue;
            }
            let key = path_key(path);
            if self.tasks.contains_key(&key) {
                changed |= self.poll_task(&key, now, PER_TASK_BUDGET);
            } else {
                changed |= self.ensure_task(path, *stamp, Source::ClaudeCode, claude::PROFILE, now);
            }
        }
        changed | self.sync_claude_usage(logs, now)
    }

    fn scan_claude(&mut self, now: i64) -> bool {
        let mut changed = self.refresh_claude_account(now);
        let mut pulses: HashMap<String, i64> = HashMap::new();
        for (parent, started_at, at) in self.claude.usage.workers(now - DELEGATED_FRESH_MS) {
            let key = path_key(&parent);
            if !self.tasks.contains_key(&key) {
                let Some(stamp) = fsx::stamp(&parent) else { continue };
                changed |= self.ensure_task(&parent, stamp, Source::ClaudeCode, claude::PROFILE, now);
            }
            let finished = self.tasks.get(&key).and_then(|t| t.claude.as_ref()).and_then(|s| s.finished);
            if finished.is_some_and(|(_, end)| started_at > end) {
                continue;
            }
            let at = at.min(now);
            pulses.entry(key).and_modify(|known| *known = (*known).max(at)).or_insert(at);
        }
        for task in self.tasks.values_mut().filter(|t| t.source == Source::ClaudeCode && t.waiting_since != MIN) {
            if now - task.activity_reference() > OPEN_TURN_RETENTION_MS {
                task.waiting_since = MIN;
                changed = true;
            }
        }
        changed | self.update_worker_activity(Source::ClaudeCode, claude::PROFILE, &pulses)
    }

    fn scan_codex_workers(&mut self, profile: &codex::Profile, now: i64) -> bool {
        let Some(workers) = activity::recent_workers(&profile.database_path, now - DELEGATED_FRESH_MS, MAX_TASKS) else {
            return false;
        };
        let mut pulses: HashMap<String, i64> = HashMap::new();
        let mut changed = false;
        for worker in workers {
            let Some(path) = indexed_rollout(&worker.worker, &profile.sessions_root) else { continue };
            let Some(stamp) = fsx::stamp(&path) else { continue };
            let previous = self.codex_workers.get(&path).copied();
            let indexed_at = worker.worker.updated_ms.min(now);
            let open = if let Some(memo) = previous.filter(|m| m.stamp == stamp && m.indexed_at == indexed_at) {
                memo.open
            } else {
                let known_open = previous.is_some_and(|m| m.open && m.stamp.create_ms == stamp.create_ms && m.stamp.size <= stamp.size);
                let Ok(turn) = codex::worker_turn(&path, known_open, now) else { continue };
                let open = turn.unwrap_or(known_open);
                self.codex_workers.insert(path, WorkerTail { stamp, indexed_at, open });
                open
            };
            if !open {
                continue;
            }
            let Some(root) = indexed_rollout(&worker.root, &profile.sessions_root) else { continue };
            let Some(stamp) = fsx::stamp(&root) else { continue };
            changed |= self.ensure_task(&root, stamp, Source::Codex, profile.id, now);
            pulses.entry(path_key(&root)).and_modify(|at| *at = (*at).max(indexed_at)).or_insert(indexed_at);
        }
        changed | self.update_worker_activity(Source::Codex, profile.id, &pulses)
    }

    fn update_worker_activity(&mut self, source: Source, profile: &str, pulses: &HashMap<String, i64>) -> bool {
        let mut changed = false;
        for task in self.tasks.values_mut().filter(|t| t.source == source && t.profile == profile) {
            let at = pulses.get(&task.key).copied().unwrap_or(MIN);
            changed |= at != task.worker_activity_at;
            task.worker_activity_at = at;
        }
        changed
    }

    fn account_view(&self, now: i64) -> AccountView {
        AccountView {
            codex: codex_allowance(self.tasks.values(), self.official_allowance.as_ref(), now).and_then(|q| q.live(now)),
            antigravity: self.antigravity_quota.and_then(|q| q.live(now)),
            claude: self.claude.quota.and_then(|q| claude_quota::live(q, self.claude_used_at(), now)),
        }
    }

    pub fn activity_query_due(&self, now: i64) -> bool {
        let live = self.tasks.values().any(|t| {
            !t.internal && (t.turn_open || t.has_live_workers(now) || now - t.activity_reference() <= RUNTIME_FRESH_MS)
        });
        now - self.last_activity_query >= if live { 2000 } else { 5000 }
    }

    pub fn full_scan_due(&self, now: i64) -> bool {
        now - self.last_full_scan >= 60_000
    }

    fn refresh_titles(&mut self) -> bool {
        let mut refreshed = Vec::new();
        for profile in &self.profiles {
            if let Some(index) = self.titles.get_mut(profile.id)
                && index.refresh(&profile.index_path)
            {
                refreshed.push(profile.id);
            }
        }
        for task in self.tasks.values_mut() {
            if task.source == Source::Codex && refreshed.contains(&task.profile) {
                task.title = self.titles.get(task.profile).map(|t| t.title(&task.session_id)).unwrap_or_default();
            }
        }
        !refreshed.is_empty()
    }

    pub fn title_backlog(&self) -> bool {
        self.titles.values().any(codex::TitleIndex::has_backlog)
    }

    pub fn on_paths(&mut self, paths: &[PathBuf], now: i64) -> bool {
        let mut changed = false;
        let mut titles = false;
        let claude_projects = claude::projects_dir(&self.paths.claude_home);
        for path in paths {
            if path.starts_with(&claude_projects) {
                changed |= self.on_claude_path(&claude_projects, path, now);
                continue;
            }
            let key = path_key(path);
            if path.is_dir() {
                let profile = self.profiles.iter().find(|p| path.starts_with(&p.sessions_root)).map(|p| p.id);
                if let Some(profile) = profile {
                    let mut files = Vec::new();
                    walk_jsonl(path, &mut files, 0);
                    let cutoff = now - self.active_window_ms().max(RUNTIME_FRESH_MS);
                    for file in files {
                        if let Some(stamp) = fsx::stamp(&file).filter(|s| s.write_ms >= cutoff) {
                            changed |= self.ensure_task(&file, stamp, Source::Codex, profile, now);
                        }
                    }
                }
                continue;
            }
            if self.tasks.contains_key(&key) {
                changed |= self.poll_task(&key, now, PER_TASK_BUDGET);
                continue;
            }
            if path.file_name().is_some_and(|n| n.eq_ignore_ascii_case("session_index.jsonl")) {
                titles = true;
                continue;
            }
            if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("jsonl")) {
                continue;
            }
            let Some(stamp) = fsx::stamp(path) else { continue };
            let profile = self.profiles.iter().find(|p| path.starts_with(&p.sessions_root)).map(|p| p.id);
            if let Some(profile) = profile {
                changed |= self.ensure_task(path, stamp, Source::Codex, profile, now);
            }
        }
        if titles {
            changed |= self.refresh_titles();
        }
        if changed {
            self.revision += 1;
        }
        changed
    }

    fn ensure_task(&mut self, path: &Path, stamp: FileStamp, source: Source, profile: &'static str, now: i64) -> bool {
        let key = path_key(path);
        if self.tasks.contains_key(&key) {
            return false;
        }
        if source == Source::Codex
            && self.ignored_rollouts.get(&key).is_some_and(|old| old.create_ms == stamp.create_ms && old.size <= stamp.size)
        {
            return false;
        }
        let evict = if self.tasks.len() >= MAX_TASKS * 2 {
            let victim = self
                .tasks
                .values()
                .filter(|t| !t.has_live_workers(now) && (t.internal || t.exit_completed || t.dismissed || !t.identity_found))
                .min_by_key(|t| t.discovery_reference());
            Some(match victim {
                Some(t) => t.key.clone(),
                None => return false,
            })
        } else {
            None
        };
        let mut task = Task::new(key.clone(), path.to_path_buf(), source, profile, 0, stamp);
        match source {
            Source::Codex => self.init_codex(&mut task, now),
            Source::Antigravity => {
                task.client = "antigravity-desktop";
                task.provider = "google".into();
                task.session_id = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
                task.antigravity = Some(Box::default());
            }
            Source::ClaudeCode => self.init_claude(&mut task, now),
        }
        if task.internal {
            self.ignore_rollout(&task);
            return false;
        }
        if let Some(victim) = evict {
            self.remove_task(&victim, now);
        }
        task.number = self.pool.acquire(now);
        self.tasks.insert(key, task);
        true
    }

    fn ignore_rollout(&mut self, task: &Task) {
        self.backlog.remove(&task.key);
        if task.source == Source::Codex && self.ignored_rollouts.len() < 2048 {
            self.ignored_rollouts.insert(task.key.clone(), task.stamp);
        }
    }

    fn remove_task(&mut self, key: &str, now: i64) -> bool {
        self.backlog.remove(key);
        let Some(task) = self.tasks.remove(key) else { return false };
        self.pool.release(task.number, now);
        self.revision += 1;
        true
    }

    fn init_codex(&mut self, task: &mut Task, now: i64) {
        let profile = self.profiles.iter().find(|p| p.id == task.profile).cloned();
        let identity = codex::read_identity(&task.path);
        task.read_blocked = fsx::is_read_blocked(&task.path);
        if !identity.found {
            task.reader = jsonl::IncrementalReader::default();
            self.backlog.insert(task.key.clone());
            return;
        }
        task.identity_found = true;
        task.internal = identity.internal;
        task.session_id = identity.session_id.clone();
        task.workspace = identity.workspace.clone();
        task.client = resolve_client(&identity.client, profile.as_ref());
        task.provider = if identity.provider.is_empty() {
            profile.as_ref().map(|p| p.default_provider.to_string()).unwrap_or_default()
        } else {
            identity.provider.clone()
        };
        task.account_id = identity.account_id.clone();
        task.title = self.titles.get(task.profile).map(|t| t.title(&task.session_id)).unwrap_or_default();
        if task.internal {
            return;
        }
        match codex::hydrate(&task.path, now, &task.session_id) {
            Ok(h) => {
                task.reader = jsonl::IncrementalReader::at(h.length);
                if !h.model.is_empty() {
                    task.model = h.model.clone();
                }
                if !h.workspace.is_empty() {
                    task.workspace = h.workspace.clone();
                }
                task.allowance = h.allowance;
                task.last_activity_at = h.last_activity_at.unwrap_or(MIN).min(now);
                task.turn_open = h.turn_open;
                task.active_turn = h.active_turn;
                task.sleep = h.sleep;
                task.speed = speed::hydrate_codex(&task.path, &task.session_id, &task.model, now);
                if let Some(usage) = &h.usage {
                    let mut snapshot = usage.to_snapshot();
                    snapshot.model = h.usage_model;
                    snapshot.workspace = task.workspace.clone();
                    task.allowance.apply(&mut snapshot);
                    task.price(&mut snapshot, &mut self.costs, &self.pricing);
                    task.last_usage_at = snapshot.timestamp;
                    task.snapshot = Some(snapshot);
                    task.observed_activity = true;
                }
                if let Some((status, at)) = h.terminal {
                    task.terminal = status;
                    task.terminal_at = at;
                    if status == "silent" || at + (self.config.terminal_hold_seconds * 1000.0) as i64 <= now {
                        task.exit_completed = true;
                    }
                }
            }
            Err(_) => {
                task.reader.reset();
                task.last_read_error_at = if task.read_blocked { MIN } else { now };
            }
        }
    }

    fn init_claude(&mut self, task: &mut Task, now: i64) {
        task.client = claude::CLIENT;
        task.provider = "anthropic".into();
        task.session_id = task.path.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_ascii_lowercase();
        let mut session = Box::<claude::Session>::default();
        let (catalog, speed) = (&self.pricing, &mut task.speed);
        let read = task.reader.read_appended(&task.path, u64::MAX, |line| {
            if let Some(row) = claude::parse(line) {
                session.apply(row, catalog, speed);
            }
        });
        if let Err(error) = read {
            task.reader.reset();
            task.read_blocked = matches!(error.raw_os_error(), Some(32) | Some(33));
            if !task.read_blocked {
                task.last_read_error_at = now;
            }
            session = Box::default();
        }
        task.speed.refresh(now);
        apply_claude_identity(task, &session);
        if let Some(snapshot) = session.snapshot(self.claude.windows.get(&task.session_id).copied()) {
            task.last_usage_at = snapshot.timestamp.min(now);
            task.snapshot = Some(snapshot);
            task.observed_activity = true;
        }
        if session.found {
            task.last_activity_at = session.at.min(now);
        }
        task.turn_open = session.open;
        if session.waiting() && now - session.at <= OPEN_TURN_RETENTION_MS {
            task.waiting_since = session.at;
        }
        if let Some((status, at)) = session.finished {
            task.terminal = status;
            task.terminal_at = at;
            if at + (self.config.terminal_hold_seconds * 1000.0) as i64 <= now {
                task.exit_completed = true;
            }
        }
        task.claude = Some(session);
    }

    fn scan_antigravity(&mut self, now: i64, cutoff: i64) -> bool {
        use antigravity::Phase;

        let root = antigravity::root(&self.paths.home);
        let summaries = antigravity::summaries(&root);
        let worker_activity = antigravity::worker_activity(&summaries, now - DELEGATED_FRESH_MS);
        let mut candidates: HashMap<_, _> = antigravity::sessions(&root, cutoff).into_iter().collect();
        for (id, summary) in &summaries {
            if summary.parent.is_empty()
                && (summary.at >= cutoff || worker_activity.contains_key(id))
                && let Some(path) = antigravity::session_path(&root, id)
                && let Some(stamp) = fsx::stamp(&path)
            {
                candidates.entry(path).or_insert(stamp);
            }
        }
        for task in self.tasks.values().filter(|t| t.source == Source::Antigravity && t.turn_open) {
            candidates.entry(task.path.clone()).or_insert(task.stamp);
        }
        let mut candidates: Vec<_> = candidates.into_iter().collect();
        candidates.sort_unstable_by_key(|(path, stamp)| {
            let worker_at = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|id| worker_activity.get(id))
                .copied()
                .unwrap_or(MIN);
            std::cmp::Reverse(stamp.write_ms.max(worker_at))
        });

        let mut changed = false;
        let mut pulses = HashMap::new();
        for (path, stamp) in candidates.into_iter().take(MAX_TASKS) {
            let key = path_key(&path);
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else { continue };
            let summary = summaries.get(&id.to_ascii_lowercase());
            if summary.is_some_and(|s| !s.parent.is_empty()) {
                if let Some(task) = self.tasks.get_mut(&key) {
                    changed |= !task.internal;
                    task.internal = true;
                }
                continue;
            }
            self.ensure_task(&path, stamp, Source::Antigravity, "antigravity", now);
            if let Some(at) = worker_activity.get(&id.to_ascii_lowercase()) {
                pulses.insert(key.clone(), (*at).min(now));
            }
            let Some(task) = self.tasks.get_mut(&key) else { continue };
            let Some(agy) = &mut task.antigravity else { continue };
            if task.identity_found
                && !task.internal
                && !task.turn_open
                && agy.caught_up
                && task.stamp == stamp
                && summary.is_some_and(|s| s.at <= agy.at && s.phase == Some(agy.phase) && s.title == task.title)
            {
                continue;
            }
            let previous = (agy.phase, agy.input, agy.at, agy.generating);
            if agy.read(&path, summary, now, &mut task.speed).is_none() {
                if task.turn_open && (matches!(path.try_exists(), Ok(false)) || now - agy.at > OPEN_TURN_RETENTION_MS) {
                    agy.phase = Phase::Idle;
                    agy.generating = false;
                    task.turn_open = false;
                    task.waiting_since = MIN;
                    task.dismissed = true;
                    changed = true;
                }
                continue;
            }
            if agy.input < 0 {
                continue;
            }
            let initial = !task.identity_found || task.internal;
            task.identity_found = true;
            task.internal = false;
            let phase = agy.phase;
            let settled = agy.settled;
            let at = agy.at;
            let new_input = agy.input > previous.1;
            let state_changed = previous != (phase, agy.input, at, agy.generating);
            task.speed.tool("antigravity-outside-model", !agy.generating);
            task.speed.refresh(now);
            let title_changed = summary.is_some_and(|s| task.title != s.title);
            if let Some(s) = summary {
                task.title.clone_from(&s.title);
            }
            let identity_changed = task.model != agy.model || task.workspace != agy.workspace;
            task.model.clone_from(&agy.model);
            task.workspace.clone_from(&agy.workspace);
            task.stamp = stamp;
            task.started_at = if agy.created() > 0 { agy.created() } else { task.started_at };
            task.last_activity_at = at;
            let mut snapshot = agy.snapshot();
            if let Some(s) = snapshot.as_mut() {
                task.price(s, &mut self.costs, &self.pricing);
            }
            let usage_changed = task.snapshot != snapshot;
            if usage_changed {
                if let Some(s) = &snapshot
                    && task.last_usage_at != s.timestamp
                {
                    self.last_usage_at = self.last_usage_at.max(s.timestamp);
                    task.last_usage_at = s.timestamp;
                }
                task.snapshot = snapshot;
            }
            let open = matches!(phase, Phase::Active | Phase::Waiting);
            let previously_open = matches!(previous.0, Phase::Active | Phase::Waiting);
            if open && (initial || new_input || !previously_open) {
                turn_started(task, now);
            }
            task.turn_open = open;
            if phase == Phase::Waiting {
                if task.waiting_since == MIN {
                    task.waiting_since = at;
                }
            } else {
                task.waiting_since = MIN;
            }
            if !open && settled && (initial || previously_open || new_input) {
                if initial {
                    task.terminal = "completed";
                    task.terminal_at = at;
                    if at + (self.config.terminal_hold_seconds * 1000.0) as i64 <= now {
                        task.exit_completed = true;
                    }
                } else {
                    if new_input && !previously_open {
                        turn_started(task, now);
                        task.turn_open = false;
                    }
                    begin_completion(task, String::new(), at, now, &self.config);
                }
            }
            changed |= initial || state_changed || identity_changed || usage_changed || title_changed;
        }
        changed | self.update_worker_activity(Source::Antigravity, "antigravity", &pulses)
    }

    // ------------------------------------------------------------------ polling

    pub fn has_backlog(&self) -> bool {
        !self.backlog.is_empty()
    }

    pub fn poll_hot(&mut self, now: i64) -> bool {
        let window = self.active_window_ms();
        let keys: Vec<String> = self
            .tasks
            .values()
            .filter(|t| t.source != Source::Antigravity && !t.internal && (t.discovery_reference() >= now - window || t.turn_open))
            .map(|t| t.key.clone())
            .collect();
        let mut changed = false;
        let mut budget = GLOBAL_BUDGET;
        for key in keys {
            if budget == 0 {
                self.backlog.insert(key);
                continue;
            }
            changed |= self.poll_task(&key, now, PER_TASK_BUDGET.min(budget));
            budget = budget.saturating_sub(self.tasks.get(&key).map(|t| t.reader.last_read_bytes).unwrap_or(0));
        }
        changed
    }

    fn poll_task(&mut self, key: &str, now: i64, budget: u64) -> bool {
        self.backlog.remove(key);
        let Some(task) = self.tasks.get_mut(key) else { return false };
        task.reader.last_read_bytes = 0;
        if task.internal {
            return false;
        }
        let Some(stamp) = fsx::stamp(&task.path) else {
            if matches!(task.path.try_exists(), Ok(false)) {
                return self.remove_task(key, now);
            }
            return false;
        };
        if stamp.create_ms != task.stamp.create_ms || stamp.size < task.reader.offset {
            let path = task.path.clone();
            let (source, profile) = (task.source, task.profile);
            self.remove_task(key, now);
            self.ignored_rollouts.remove(key);
            self.ensure_task(&path, stamp, source, profile, now);
            return true;
        }
        if stamp.size == task.reader.offset && stamp.write_ms <= task.stamp.write_ms && !task.reader.has_unread {
            return false;
        }
        let grew = stamp.size > task.reader.offset || stamp.write_ms > task.stamp.write_ms;
        task.stamp = stamp;
        let mut records: Vec<Vec<u8>> = Vec::new();
        let source = task.source;
        let result = task.reader.read_appended(&task.path, budget, |line| records.push(line.to_vec()));
        let restarted = match result {
            Ok(restarted) => restarted,
            Err(error) => {
                let blocked = matches!(error.raw_os_error(), Some(32) | Some(33));
                task.read_blocked = blocked;
                if !blocked {
                    task.last_read_error_at = now;
                    self.last_read_error_at = now;
                }
                return true;
            }
        };
        task.read_blocked = false;
        if task.reader.has_unread {
            self.backlog.insert(key.to_string());
        } else {
            self.backlog.remove(key);
        }
        let mut changed = grew || restarted;
        match source {
            Source::Codex => {
                if restarted {
                    task.snapshot = None;
                    task.model.clear();
                    task.indexed_model.clear();
                    task.active_turn.clear();
                    task.sleep = None;
                    task.allowance = codex::Allowance::default();
                    task.last_activity_at = MIN;
                    task.last_usage_at = MIN;
                    task.turn_open = false;
                    task.clear_pending();
                    task.clear_terminal();
                    task.speed = speed::Tracker::default();
                }
                for line in &records {
                    if !task.identity_found {
                        if let Some(identity) = codex::parse_identity(line) {
                            task.identity_found = true;
                            task.internal = identity.internal;
                            task.session_id = identity.session_id;
                            if task.workspace.is_empty() {
                                task.workspace = identity.workspace;
                            }
                            let profile = self.profiles.iter().find(|p| p.id == task.profile);
                            task.client = resolve_client(&identity.client, profile);
                            if !identity.provider.is_empty() {
                                task.provider = identity.provider;
                            }
                            if !identity.account_id.is_empty() {
                                task.account_id = identity.account_id;
                            }
                            task.title = self.titles.get(task.profile).map(|t| t.title(&task.session_id)).unwrap_or_default();
                            changed = true;
                            if task.internal {
                                let excluded = self.tasks.remove(key).unwrap();
                                self.pool.release(excluded.number, now);
                                self.ignore_rollout(&excluded);
                                return true;
                            }
                        }
                        continue;
                    }
                    if task.terminal.is_empty()
                        && task.pending_due == MIN
                        && let Some(at) = sleep::observe(&mut task.sleep, line, now)
                    {
                        task.last_activity_at = task.last_activity_at.max(at.min(now));
                        task.turn_open = true;
                        changed = true;
                    }
                    if let Some(event) = speed::codex_event(line, &task.session_id) {
                        if let speed::Event::Native(response) = &event {
                            if !task.active_turn.is_empty() && !response.turn_id.is_empty() && task.active_turn != response.turn_id {
                                continue;
                            }
                            if !response.model.is_empty() && task.model != response.model {
                                task.model.clone_from(&response.model);
                            }
                            task.speed.observe(event);
                            continue;
                        }
                        task.speed.observe(event);
                    }
                    if let Some(record) = codex::parse_record(line, now) {
                        changed |= apply_codex(task, record, now, &self.config, &self.pricing, &mut self.costs);
                        self.last_usage_at = self.last_usage_at.max(task.last_usage_at);
                    }
                }
            }
            Source::ClaudeCode => {
                if restarted {
                    task.claude = None;
                    task.snapshot = None;
                    task.last_activity_at = MIN;
                    task.last_usage_at = MIN;
                    task.turn_open = false;
                    task.waiting_since = MIN;
                    task.clear_pending();
                    task.clear_terminal();
                    task.speed = speed::Tracker::default();
                }
                let window = self.claude.windows.get(&task.session_id).copied();
                changed |= apply_claude(task, &records, window, now, &self.config, &self.pricing);
                self.last_usage_at = self.last_usage_at.max(task.last_usage_at);
            }
            Source::Antigravity => {}
        }
        if changed {
            self.revision += 1;
        }
        changed
    }

    pub fn poll_backlog(&mut self, now: i64) -> bool {
        let keys: Vec<String> = self.backlog.iter().cloned().collect();
        let mut changed = false;
        for key in keys {
            changed |= self.poll_task(&key, now, PER_TASK_BUDGET);
        }
        changed
    }

    // ---------------------------------------------------------------- lifecycle

    pub fn advance(&mut self, now: i64) -> bool {
        let mut changed = false;
        let config = self.config.clone();
        self.ledger.roll_day(now);
        let keys: Vec<String> = self.tasks.keys().cloned().collect();
        for key in keys {
            let task = self.tasks.get_mut(&key).unwrap();
            if task.sleep.is_some() && !task.sleeping(now) {
                task.sleep = None;
                changed = true;
            }
            changed |= confirm_completion(task, now);
            task.speed.refresh(now);
            changed |= update_exit(task, now, &config);
            if task.internal || !task.identity_found {
                continue;
            }
            let Some(snapshot) = &task.snapshot else { continue };
            let counters = (snapshot.task_total, snapshot.cost_usd);
            if task.last_accounted != Some(counters) {
                self.ledger.observe(&task.conversation_key(), counters.0, counters.1, task.started_at, snapshot.timestamp, now);
                task.last_accounted = Some(counters);
            }
            let cycle_sig = (snapshot.task_input, snapshot.task_cached, snapshot.task_output, snapshot.task_total);
            if task.last_cycle_accounted != Some(cycle_sig) {
                if task.source == Source::Codex && task.source.quota_source(&task.provider) == Some(Source::Codex) {
                    let explicit = account_stats::AccountIdentity::from_codex_account_id(&task.account_id);
                    if let (Some(id), Some(reset_at)) = (
                        &explicit,
                        task.allowance
                            .windows
                            .iter()
                            .flatten()
                            .find(|w| w.minutes == Some(quota::WEEK))
                            .and_then(|w| w.reset_at),
                    ) {
                        self.account_stats.observe_rollout_reset_anchor(account_stats::ClientKind::Codex, id, reset_at, now);
                    }
                    let session_key = format!("codex:{}", task.conversation_key());
                    let model = if !task.model.is_empty() { task.model.as_str() } else { snapshot.model.as_str() };
                    let pricing = &self.pricing;
                    let ts = snapshot.timestamp;
                    changed |= self.account_stats.observe_cumulative(
                        account_stats::ClientKind::Codex,
                        &session_key,
                        explicit.as_ref(),
                        account_stats::SessionCounters {
                            total_input: snapshot.task_input,
                            total_cached: snapshot.task_cached,
                            total_output: snapshot.task_output,
                            total_tokens: snapshot.task_total,
                            call_input: snapshot.input,
                            call_cached: snapshot.cached,
                            call_output: snapshot.output,
                            call_total: snapshot.call_total,
                        },
                        ts,
                        now,
                        |d_in, d_cached, d_out, prompt_in| {
                            pricing.call(
                                model,
                                pricing::Tokens { input: d_in, cached: d_cached, output: d_out, ..Default::default() },
                                prompt_in,
                                ts,
                            )
                        },
                    );
                } else if task.source == Source::Antigravity {
                    let session_key = format!("agy:{}", task.session_id);
                    let after_idx = self.account_stats.watermark(&session_key).map_or(-1, |w| w.last_step_idx);
                    if let Some(steps) = antigravity::read_settled_steps(&task.path, after_idx) {
                        for step in steps {
                            let step_model = if !step.model.is_empty() { step.model.as_str() } else { snapshot.model.as_str() };
                            let d_in = step.uncached.saturating_add(step.cached);
                            let step_cost = self.pricing.call(
                                step_model,
                                pricing::Tokens { input: d_in, cached: step.cached, output: step.output, ..Default::default() },
                                d_in,
                                step.end_at,
                            );
                            changed |= self.account_stats.observe_step(
                                account_stats::ClientKind::Antigravity,
                                &session_key,
                                step.idx,
                                None,
                                step.uncached,
                                step.cached,
                                step.output,
                                step_cost,
                                step.end_at,
                                now,
                            );
                        }
                    }
                }
                task.last_cycle_accounted = Some(cycle_sig);
            }
        }
        // Propagate fresh Codex rollout quota readings into account_stats so L1 stays up-to-date
        // even between official app-server polls.
        if let Some(live_codex) = codex_allowance(self.tasks.values(), self.official_allowance.as_ref(), now).and_then(|q| q.live(now)) {
            let five_hour = live_codex
                .windows
                .iter()
                .flatten()
                .find(|w| w.minutes == Some(quota::FIVE_HOURS))
                .map(|w| (w.remaining, w.reset_at, None));
            let weekly = live_codex
                .windows
                .iter()
                .flatten()
                .find(|w| w.minutes == Some(quota::WEEK))
                .map(|w| (w.remaining, w.reset_at, None));
            changed |= self.account_stats.observe_quota(
                account_stats::ClientKind::Codex,
                None,
                five_hour,
                weekly,
                live_codex.at,
                now,
            );
        }
        changed |= self.prune(now);
        if changed {
            self.revision += 1;
        }
        changed
    }

    fn prune(&mut self, now: i64) -> bool {
        let window = self.active_window_ms();
        self.ignored_rollouts.retain(|_, stamp| now - stamp.write_ms <= window.max(RUNTIME_FRESH_MS));
        let config = self.config.clone();
        let stale: Vec<String> = self
            .tasks
            .values()
            .filter(|t| {
                let idle_for = now - t.discovery_reference();
                let visible = is_visible(t, now, &config);
                let retained = visible
                    || t.has_live_workers(now)
                    || idle_for <= window
                    || (t.turn_open && idle_for < OPEN_TURN_RETENTION_MS);
                !retained
            })
            .map(|t| t.key.clone())
            .collect();
        for key in &stale {
            self.remove_task(key, now);
        }
        !stale.is_empty()
    }

    pub fn dismiss(&mut self, key: &str) {
        if let Some(task) = self.tasks.get_mut(key)
            && !task.dismissed
        {
            task.dismissed = true;
            self.revision += 1;
        }
    }

    // ------------------------------------------------------------------- views

    fn visible_keys(&self, now: i64) -> Vec<String> {
        let mut best: HashMap<String, &Task> = HashMap::new();
        for task in self.tasks.values() {
            if !is_visible(task, now, &self.config) {
                continue;
            }
            let conversation = task.conversation_key();
            match best.get(&conversation) {
                Some(existing)
                    if (existing.stamp.write_ms, existing.runtime_activity_at, existing.last_usage_at)
                        >= (task.stamp.write_ms, task.runtime_activity_at, task.last_usage_at) => {}
                _ => {
                    best.insert(conversation, task);
                }
            }
        }
        let mut keys: Vec<(u32, String)> = best.values().map(|t| (t.number, t.key.clone())).collect();
        keys.sort();
        keys.into_iter().map(|(_, k)| k).collect()
    }

    fn status(&self, task: &Task, now: i64) -> &'static str {
        status_of(task, self.paused, now, &self.config)
    }

    pub fn is_configured(&self, source: Source) -> bool {
        let has_tasks = self.tasks.values().any(|t| t.source == source && !t.internal);
        if has_tasks {
            return true;
        }
        match source {
            Source::Codex => {
                self.official_allowance.is_some()
                    || self.paths.codex_home.join("auth.json").is_file()
                    || self.paths.codex_home.join("state_5.sqlite").is_file()
                    || dir_has_entries(&self.paths.codex_home.join("sessions"))
            }
            Source::Antigravity => {
                let root = antigravity::root(&self.paths.home);
                self.antigravity_quota.is_some()
                    || root.join("conversation_summaries.db").is_file()
                    || dir_has_entries(&root.join("daemon"))
                    || dir_has_entries(&root.join("conversations"))
            }
            Source::ClaudeCode => {
                self.claude.account.is_some()
                    || self.claude.quota.is_some()
                    || self.paths.claude_status_path().is_file()
                    || matches!(
                        claude_quota::read_account(&self.paths.claude_account_path()),
                        claude_quota::Account::SignedIn(_)
                    )
                    || dir_has_entries(&claude::projects_dir(&self.paths.claude_home))
            }
        }
    }

    pub fn configured_clients(&self) -> Vec<Source> {
        Source::ALL.into_iter().filter(|&s| self.is_configured(s)).collect()
    }

    pub fn view(&self, now: i64) -> View {
        let keys = self.visible_keys(now);
        let tasks: Vec<TaskView> = keys
            .iter()
            .map(|k| {
                let t = &self.tasks[k];
                let status = self.status(t, now);
                TaskView {
                    key: t.key.clone(),
                    number: t.number,
                    source: t.source,
                    client: t.client,
                    session_id: t.session_id.clone(),
                    title: t.title.clone(),
                    workspace: if t.workspace.is_empty() {
                        t.snapshot.as_ref().map(|s| s.workspace.clone()).unwrap_or_default()
                    } else {
                        t.workspace.clone()
                    },
                    started_at: t.started_at,
                    last_activity_at: t.discovery_reference(),
                    last_usage_at: t.last_usage_at,
                    waiting_since: t.waiting_since,
                    status,
                    sleep_until: t.sleep.as_ref().filter(|s| matches!(status, "sleeping" | "active") && s.active(now)).map(|s| s.until),
                    snapshot: t.snapshot.as_ref().map(|s| {
                        let mut s = s.clone();
                        if t.source == Source::Codex {
                            if !t.model.is_empty() && s.model != t.model {
                                s.model.clone_from(&t.model);
                            } else if s.model.is_empty() {
                                s.model.clone_from(&t.indexed_model);
                            }
                        }
                        let speed = t.speed.reading(if t.sleeping(now) { "sleeping" } else { status });
                        s.average_tps = speed.value;
                        s.average_tps_samples = speed.samples;
                        s.average_tps_at = speed.at;
                        s.average_tps_basis = speed.basis;
                        s
                    }),
                }
            })
            .collect();
        let account = self.account_view(now);
        let overall_status = self.overall_status(&keys, now);
        let mut account_stats = self.account_stats.view(now);
        if self.claude.quota.is_some() && account.claude.is_none() {
            let stats = &mut account_stats.claude;
            for shown in stats.active.iter_mut().chain(stats.accounts.iter_mut().filter(|a| a.is_active)) {
                shown.quota_stale = true;
            }
        }
        View {
            revision: self.revision,
            configured_clients: self.configured_clients(),
            tasks,
            overall_status,
            initial_scan_complete: self.initial_scan_complete,
            paused: self.paused,
            ledger: self.ledger.view(now),
            account,
            account_stats,
        }
    }

    fn overall_status(&self, keys: &[String], now: i64) -> &'static str {
        if self.paused {
            return "paused";
        }
        let mut completed = false;
        let mut waiting = false;
        for key in keys {
            match self.status(&self.tasks[key], now) {
                "aborted" => return "aborted",
                "waiting" => waiting = true,
                "completed" => completed = true,
                _ => {}
            }
        }
        if waiting {
            return "waiting";
        }
        if keys.iter().any(|k| self.status(&self.tasks[k], now) == "active") {
            return "active";
        }
        if keys.iter().any(|k| self.status(&self.tasks[k], now) == "sleeping") {
            return "sleeping";
        }
        if completed {
            return "completed";
        }
        "idle"
    }

    pub fn busiest_status(&self, now: i64) -> &'static str {
        let keys = self.visible_keys(now);
        let statuses: Vec<&str> = keys.iter().map(|k| self.status(&self.tasks[k], now)).collect();
        if self.has_backlog() || self.title_backlog() {
            "busy"
        } else if statuses.iter().any(|s| matches!(*s, "active" | "listening" | "waiting"))
            || self.tasks.values().any(|t| t.pending_due != MIN)
        {
            "active"
        } else {
            "idle"
        }
    }

    pub fn claim_unattributed(&mut self, client: Option<account_stats::ClientKind>, now: i64) -> bool {
        let targets: &[account_stats::ClientKind] = match &client {
            Some(c) => std::slice::from_ref(c),
            None => &[
                account_stats::ClientKind::Codex,
                account_stats::ClientKind::Antigravity,
                account_stats::ClientKind::ClaudeCode,
            ],
        };
        let mut changed = false;
        for &c in targets {
            if self.account_stats.claim_current_cycle_unattributed(c, now).is_some() {
                changed = true;
            }
        }
        if changed {
            self.revision += 1;
        }
        changed
    }

    pub fn observe_official_codex(&mut self, report: allowance::OfficialReport, now: i64) -> bool {
        let mut changed = false;
        if self.official_allowance.as_ref() != Some(&report.allowance) {
            self.official_allowance = Some(report.allowance);
            changed = true;
        }
        let five_hour = report
            .allowance
            .windows
            .iter()
            .flatten()
            .find(|w| w.minutes == Some(quota::FIVE_HOURS))
            .map(|w| (w.remaining, w.reset_at, None));
        let weekly = report
            .allowance
            .windows
            .iter()
            .flatten()
            .find(|w| w.minutes == Some(quota::WEEK))
            .map(|w| (w.remaining, w.reset_at, None));
        changed |= self.account_stats.observe_quota(
            account_stats::ClientKind::Codex,
            report.account.as_ref(),
            five_hour,
            weekly,
            report.allowance.at,
            now,
        );
        if changed {
            if self.account_stats.has_overlapping_cycles(account_stats::ClientKind::Codex) {
                self.account_stats.reset_client_for_resync(account_stats::ClientKind::Codex, now);
                self.history_file_stamps.clear();
            }
            self.last_history_sync = MIN;
            self.sync_weekly_history(now);
            self.revision += 1;
        }
        changed
    }

    pub fn observe_official_antigravity(&mut self, report: antigravity_quota::OfficialReport, now: i64) -> bool {
        let mut changed = false;
        if self.antigravity_quota != Some(report.reading) {
            self.antigravity_quota = Some(report.reading);
            changed = true;
        }
        let five_hour = report.reading.five_hour.map(|w| (w.remaining, w.reset_at, None));
        let weekly = report.reading.weekly.map(|w| (w.remaining, w.reset_at, None));
        changed |= self.account_stats.observe_quota(
            account_stats::ClientKind::Antigravity,
            report.account.as_ref(),
            five_hour,
            weekly,
            report.reading.at,
            now,
        );
        if changed {
            if self.account_stats.has_overlapping_cycles(account_stats::ClientKind::Codex) {
                self.account_stats.reset_client_for_resync(account_stats::ClientKind::Codex, now);
                self.history_file_stamps.clear();
            }
            self.last_history_sync = MIN;
            self.sync_weekly_history(now);
            self.revision += 1;
        }
        changed
    }

    pub fn sync_weekly_history(&mut self, now: i64) -> bool {
        if self.last_history_sync != MIN && now - self.last_history_sync < 15_000 {
            return false;
        }
        self.last_history_sync = now;
        let cutoff = history_cutoff(now);
        let mut changed = false;

        for profile in self.profiles.clone() {
            let mut files = Vec::new();
            walk_jsonl(&profile.sessions_root, &mut files, 0);
            let mut scans = Vec::new();
            for path in files {
                let Some(stamp) = fsx::stamp(&path) else { continue };
                if stamp.write_ms < cutoff {
                    continue;
                }
                let key = path_key(&path);
                if self.history_file_stamps.get(&key) == Some(&stamp) {
                    continue;
                }
                let Some(scan) = codex::scan_usage_history(&path, now) else { continue };
                self.history_file_stamps.insert(key, stamp);
                if !scan.identity.found || scan.identity.internal {
                    continue;
                }
                let provider = if scan.identity.provider.is_empty() {
                    profile.default_provider
                } else {
                    scan.identity.provider.as_str()
                };
                if Source::Codex.quota_source(provider) != Some(Source::Codex) {
                    continue;
                }
                scans.push((path, scan));
            }

            // Pass 1: establish the newest weekly reset anchor per explicit account first
            // so older rollouts cannot create a stale overlapping cycle before newer data.
            let mut newest_anchors: HashMap<String, (account_stats::AccountIdentity, i64)> = HashMap::new();
            for (_, scan) in &scans {
                let Some(id) = account_stats::AccountIdentity::from_codex_account_id(&scan.identity.account_id) else {
                    continue;
                };
                if let Some(reset_at) = scan
                    .records
                    .iter()
                    .rev()
                    .filter_map(|r| {
                        r.usage
                            .allowance
                            .windows
                            .iter()
                            .flatten()
                            .find(|w| w.minutes == Some(quota::WEEK))
                            .and_then(|w| w.reset_at)
                    })
                    .next()
                {
                    newest_anchors
                        .entry(id.key.clone())
                        .and_modify(|(_, best)| {
                            if reset_at > *best {
                                *best = reset_at;
                            }
                        })
                        .or_insert((id, reset_at));
                }
            }
            for (_, (id, reset_at)) in newest_anchors {
                changed |= self
                    .account_stats
                    .observe_rollout_reset_anchor(account_stats::ClientKind::Codex, &id, reset_at, now);
            }
            if self.account_stats.has_overlapping_cycles(account_stats::ClientKind::Codex) {
                self.account_stats.reset_client_for_resync(account_stats::ClientKind::Codex, now);
                changed = true;
            }

            // Pass 2: file every session's cumulative counters cleanly into the aligned cycles.
            for (path, scan) in scans {
                let explicit = account_stats::AccountIdentity::from_codex_account_id(&scan.identity.account_id);
                let client = resolve_client(&scan.identity.client, Some(&profile));
                let conv_key = if scan.identity.session_id.trim().is_empty() {
                    format!("codex:path\u{1f}{}", path_key(&path))
                } else {
                    format!("codex:{}\u{1f}{}\u{1f}{}", profile.id, client, scan.identity.session_id)
                };
                for rec in scan.records {
                    let usage = rec.usage;
                    let model = rec.model;
                    let pricing = &self.pricing;
                    changed |= self.account_stats.observe_cumulative(
                        account_stats::ClientKind::Codex,
                        &conv_key,
                        explicit.as_ref(),
                        account_stats::SessionCounters {
                            total_input: usage.task_input,
                            total_cached: usage.task_cached,
                            total_output: usage.task_output,
                            total_tokens: usage.task_total,
                            call_input: usage.input,
                            call_cached: usage.cached,
                            call_output: usage.output,
                            call_total: usage.input.saturating_add(usage.output),
                        },
                        usage.at,
                        now,
                        |d_in, d_cached, d_out, prompt_in| {
                            pricing.call(
                                &model,
                                pricing::Tokens { input: d_in, cached: d_cached, output: d_out, ..Default::default() },
                                prompt_in,
                                usage.at,
                            )
                        },
                    );
                }
            }
        }

        let root = antigravity::root(&self.paths.home);
        if !self.antigravity_cost_backfill_attempted
            && self.account_stats.has_unpriced_client_totals(account_stats::ClientKind::Antigravity)
        {
            self.antigravity_cost_backfill_attempted = true;
            let backfill_cutoff = now - 14 * 24 * 3_600_000;
            let mut priced_steps: Vec<(i64, i64, f64)> = Vec::new();
            for (path, _) in antigravity::sessions(&root, backfill_cutoff) {
                let Some(id) = path.file_stem().and_then(|s| s.to_str()) else { continue };
                let session_key = format!("agy:{}", id.to_ascii_lowercase());
                let Some(max_idx) = self.account_stats.watermark(&session_key).map(|w| w.last_step_idx) else {
                    continue;
                };
                if max_idx < 0 {
                    continue;
                }
                if let Some(steps) = antigravity::read_settled_steps(&path, -1) {
                    for step in steps {
                        if step.idx > max_idx || step.end_at < backfill_cutoff {
                            continue;
                        }
                        let d_in = step.uncached.saturating_add(step.cached);
                        let total = d_in.saturating_add(step.output);
                        if let Some(cost) = self.pricing.call(
                            &step.model,
                            pricing::Tokens { input: d_in, cached: step.cached, output: step.output, ..Default::default() },
                            d_in,
                            step.end_at,
                        ) {
                            priced_steps.push((step.end_at, total, cost));
                        }
                    }
                }
            }
            changed |= self
                .account_stats
                .backfill_client_costs(account_stats::ClientKind::Antigravity, &priced_steps, now);
        }
        for (path, stamp) in antigravity::sessions(&root, cutoff) {
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else { continue };
            let id_lower = id.to_ascii_lowercase();
            let key = path_key(&path);
            if self.history_file_stamps.get(&key) == Some(&stamp) {
                continue;
            }
            let session_key = format!("agy:{id_lower}");
            let after_idx = self.account_stats.watermark(&session_key).map_or(-1, |w| w.last_step_idx);
            if let Some(steps) = antigravity::read_settled_steps(&path, after_idx) {
                self.history_file_stamps.insert(key, stamp);
                for step in steps {
                    let d_in = step.uncached.saturating_add(step.cached);
                    let step_cost = self.pricing.call(
                        &step.model,
                        pricing::Tokens { input: d_in, cached: step.cached, output: step.output, ..Default::default() },
                        d_in,
                        step.end_at,
                    );
                    changed |= self.account_stats.observe_step(
                        account_stats::ClientKind::Antigravity,
                        &session_key,
                        step.idx,
                        None,
                        step.uncached,
                        step.cached,
                        step.output,
                        step_cost,
                        step.end_at,
                        now,
                    );
                }
            }
        }

        self.history_file_stamps.retain(|_, stamp| stamp.write_ms >= cutoff);
        if changed {
            self.account_stats.save(now);
            self.revision += 1;
        }
        changed
    }
}

fn history_cutoff(now: i64) -> i64 {
    now - 31 * 24 * 3_600_000
}

fn resolve_client(value: &str, profile: Option<&codex::Profile>) -> &'static str {
    match value {
        "desktop" => "desktop",
        "vscode" => "vscode",
        "cli" => "cli",
        _ => profile.map(|p| p.default_client).unwrap_or("unknown"),
    }
}

fn codex_allowance<'a>(
    tasks: impl Iterator<Item = &'a Task>,
    official: Option<&'a allowance::Official>,
    now: i64,
) -> Option<codex::Allowance> {
    tasks
        .filter(|t| !t.internal && t.source.quota_source(&t.provider) == Some(Source::Codex))
        .map(|t| &t.allowance)
        .chain(official)
        .filter(|a| a.available() && !quota::future_sample(a.at, now))
        .max_by_key(|a| a.at)
        .copied()
}

fn apply_codex(
    task: &mut Task,
    record: codex::Record,
    now: i64,
    config: &Config,
    pricing: &pricing::Catalog,
    costs: &mut pricing::CostBook,
) -> bool {
    match record {
        codex::Record::Context { model, workspace } => {
            if !model.is_empty() {
                task.model = model;
            }
            if !workspace.is_empty() {
                task.workspace = workspace;
            }
        }
        codex::Record::Progress(at) => {
            task.last_activity_at = task.last_activity_at.max(at.min(now));
        }
        codex::Record::Started { turn_id, at } => {
            task.active_turn = turn_id;
            task.sleep = None;
            task.turn_open = true;
            task.clear_pending();
            task.clear_terminal();
            task.dismissed = false;
            task.last_activity_at = at.min(now);
            task.observed_activity = true;
        }
        codex::Record::Completed { turn_id, at, silent } => {
            if task.active_turn.is_empty() || task.active_turn == turn_id {
                task.sleep = None;
                if silent {
                    task.clear_pending();
                    task.turn_open = false;
                    task.terminal = "silent";
                    task.terminal_at = at;
                    task.exit_completed = true;
                } else {
                    begin_completion(task, turn_id, at, now, config);
                }
            }
        }
        codex::Record::Aborted { at } => {
            task.sleep = None;
            task.clear_pending();
            task.turn_open = false;
            task.terminal = "aborted";
            task.terminal_at = at;
            task.exit_completed = false;
        }
        codex::Record::Allowance(a) => {
            task.observe_allowance(a, now);
            if let Some(snapshot) = task.snapshot.as_mut() {
                task.allowance.apply(snapshot);
            }
        }
        codex::Record::Usage(usage) => {
            task.observe_allowance(usage.allowance, now);
            let mut snapshot = usage.to_snapshot();
            snapshot.model = task.model.clone();
            snapshot.workspace = task.workspace.clone();
            task.allowance.apply(&mut snapshot);
            task.price(&mut snapshot, costs, pricing);
            task.snapshot = Some(snapshot);
            task.last_usage_at = usage.at.min(now);
            task.last_read_error_at = MIN;
            task.observed_activity = true;
        }
    }
    true
}

fn turn_started(task: &mut Task, now: i64) {
    task.turn_open = true;
    task.clear_pending();
    task.clear_terminal();
    task.dismissed = false;
    task.waiting_since = MIN;
    task.last_usage_at = task.last_usage_at.max(now);
    task.last_activity_at = task.last_activity_at.max(now);
    task.observed_activity = true;
}

fn apply_claude_identity(task: &mut Task, session: &claude::Session) {
    task.identity_found = session.found;
    if task.title != session.title() {
        task.title = session.title().to_string();
    }
    let workspace = session.workspace();
    if !workspace.is_empty() {
        task.workspace = workspace;
    }
    if task.model != session.model {
        task.model.clone_from(&session.model);
    }
    if session.created_at > 0 {
        task.started_at = session.created_at;
    }
}

fn apply_claude(
    task: &mut Task,
    lines: &[Vec<u8>],
    window: Option<i64>,
    now: i64,
    config: &Config,
    pricing: &pricing::Catalog,
) -> bool {
    let mut session = task.claude.take().unwrap_or_default();
    let mut any = false;
    let mut usage = false;
    for line in lines {
        let Some(row) = claude::parse(line) else { continue };
        let was_waiting = session.waiting();
        let change = session.apply(row, pricing, &mut task.speed);
        any |= change.any;
        usage |= change.usage;
        let at = session.at.min(now);
        if change.started {
            turn_started(task, at);
        }
        if let Some(status) = change.finished {
            task.waiting_since = MIN;
            if status == "completed" {
                begin_completion(task, String::new(), at, now, config);
            } else {
                task.clear_pending();
                task.turn_open = false;
                task.terminal = status;
                task.terminal_at = at;
                task.exit_completed = false;
            }
        } else if session.waiting() && !was_waiting {
            task.waiting_since = at;
        } else if !session.waiting() {
            task.waiting_since = MIN;
        }
    }
    apply_claude_identity(task, &session);
    if session.found {
        task.last_activity_at = task.last_activity_at.max(session.at.min(now));
    }
    if usage && let Some(snapshot) = session.snapshot(window) {
        task.last_usage_at = snapshot.timestamp.min(now);
        task.snapshot = Some(snapshot);
        task.last_read_error_at = MIN;
        task.observed_activity = true;
    } else if let Some(snapshot) = &mut task.snapshot {
        snapshot.workspace.clone_from(&task.workspace);
    }
    task.speed.refresh(now);
    task.claude = Some(session);
    any
}

fn begin_completion(task: &mut Task, turn_id: String, at: i64, now: i64, config: &Config) {
    if task.pending_due != MIN {
        return;
    }
    task.pending_turn = turn_id;
    task.pending_at = at;
    task.pending_due = now + config.completion_grace_seconds * 1000;
    if config.completion_grace_seconds == 0 {
        confirm_completion(task, now);
    }
}

fn confirm_completion(task: &mut Task, now: i64) -> bool {
    if task.pending_due == MIN || task.pending_due > now || task.has_live_workers(now) {
        return false;
    }
    if !task.pending_turn.is_empty() && !task.active_turn.is_empty() && task.pending_turn != task.active_turn {
        task.clear_pending();
        return false;
    }
    task.terminal = "completed";
    task.terminal_at = if task.pending_at == MIN { now } else { task.pending_at };
    task.turn_open = false;
    task.waiting_since = MIN;
    task.exit_completed = false;
    task.clear_pending();
    true
}

fn update_exit(task: &mut Task, now: i64, config: &Config) -> bool {
    if task.terminal.is_empty() || task.terminal_at == MIN {
        if task.exit_completed {
            task.exit_completed = false;
            return true;
        }
        return false;
    }
    if task.has_live_workers(now)
        || task.exit_completed
        || task.terminal_at + (config.terminal_hold_seconds * 1000.0) as i64 > now
    {
        return false;
    }
    task.exit_completed = true;
    true
}

fn status_of(task: &Task, paused: bool, now: i64, config: &Config) -> &'static str {
    if paused {
        return "paused";
    }
    if task.has_live_workers(now) {
        return if task.waiting_since != MIN { "waiting" } else { "active" };
    }
    if !task.terminal.is_empty() && task.terminal_at != MIN && !task.exit_completed {
        return task.terminal;
    }
    if task.waiting_since != MIN {
        return "waiting";
    }
    if task.sleeping(now) {
        return "sleeping";
    }
    if let Some(agy) = &task.antigravity {
        return match agy.phase {
            antigravity::Phase::Active => "active",
            antigravity::Phase::Error => "error",
            _ => "idle",
        };
    }
    let turn_active_ms = if task.source == Source::Codex { RUNTIME_FRESH_MS } else { CLAUDE_TURN_ACTIVE_MS };
    if (task.turn_open || (task.source == Source::Codex && task.last_activity_at != MIN))
        && now - task.activity_reference() <= turn_active_ms
    {
        return "active";
    }
    if task.last_read_error_at != MIN && (now - task.last_read_error_at) as f64 <= config.error_hold_seconds * 1000.0 {
        return "error";
    }
    if task.read_blocked {
        return "listening";
    }
    let Some(snapshot) = &task.snapshot else { return "idle" };
    let reference = if task.last_usage_at != MIN { task.last_usage_at } else { snapshot.timestamp };
    let age = (now - reference) as f64 / 1000.0;
    if age <= config.active_seconds {
        "active"
    } else if age <= config.idle_seconds {
        "listening"
    } else {
        "idle"
    }
}

fn is_visible(task: &Task, now: i64, config: &Config) -> bool {
    if !task.identity_found || task.internal || task.dismissed {
        return false;
    }
    if task.has_live_workers(now) {
        return true;
    }
    if !task.terminal.is_empty() && task.terminal_at != MIN {
        return !task.exit_completed;
    }
    if task.waiting_since != MIN || task.sleeping(now) {
        return true;
    }
    let idle_for = now - task.activity_reference();
    if idle_for <= config.active_window_minutes.max(1) * 60_000 {
        return true;
    }
    task.turn_open && idle_for <= OPEN_TURN_RETENTION_MS
}

fn dir_has_entries(dir: &Path) -> bool {
    std::fs::read_dir(dir).ok().and_then(|mut it| it.next()).is_some()
}

fn walk_jsonl(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 6 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        let path = entry.path();
        if kind.is_dir() {
            walk_jsonl(&path, out, depth + 1);
        } else if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("jsonl")) {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_account_prefers_newest_valid_reading() {
        use serde_json::json;
        let reading = |at, five_hour: Option<f64>, weekly: Option<f64>| {
            let doc = json!({
                "primary": five_hour.map(|pct| json!({"usedPercent": 100.0 - pct, "windowDurationMins": 300})),
                "secondary": weekly.map(|pct| json!({"usedPercent": 100.0 - pct, "windowDurationMins": 10080})),
            });
            codex::Allowance::parse(&doc, at).unwrap()
        };
        let mut t1 = Task::new("1".into(), PathBuf::new(), Source::Codex, codex::DEFAULT_PROFILE, 1, FileStamp::default());
        t1.allowance = reading(1000, Some(80.0), Some(70.0));
        let mut t2 = Task::new("2".into(), PathBuf::new(), Source::Codex, codex::DEFAULT_PROFILE, 2, FileStamp::default());
        t2.allowance = reading(2000, Some(60.0), Some(68.0));
        let got = codex_allowance([&t1, &t2].into_iter(), None, 5000).unwrap();
        assert_eq!(got.five_hour(), Some(60.0));
        assert_eq!(got.weekly(), Some(68.0));
    }
}
