//! Per-client, per-account, per-weekly-quota-cycle persistent usage statistics.
//!
//! Tracks Codex, Google Antigravity and Claude Code token totals using monotonic session
//! watermarks and client-reported weekly reset timestamps. Account identifiers
//! are anonymized with SHA-256 before persistence; credentials are never stored.

use crate::util::{fsx, json};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

pub const WEEK_MS: i64 = 7 * 24 * 3_600_000;
/// 1-minute bucket granularity for unattributed history so any client weekly
/// reset boundary (e.g. 10:49 or 06:14) is sliced accurately without mixing weeks.
pub const UNATTR_BUCKET_MS: i64 = 60_000;
/// Keep unattributed minute buckets for 14 days (2 weekly cycles).
const UNATTR_RETENTION_MS: i64 = 14 * 24 * 3_600_000;
/// Tolerate small server-side rounding jitter on reset timestamps without splitting a cycle.
const RESET_JITTER_MS: i64 = 15 * 60_000;
/// Consider an active account's quota stale if not refreshed within 10 minutes.
pub const QUOTA_STALE_MS: i64 = 10 * 60_000;
/// Keep recent cycles per account so history stays bounded.
const MAX_CYCLES_PER_ACCOUNT: usize = 8;
/// Retain session watermarks for 30 days to survive long tasks and restarts.
const WATERMARK_RETENTION_MS: i64 = 30 * 24 * 3_600_000;
/// Save at most once every 30 seconds on steady-state churn.
const SAVE_INTERVAL_MS: i64 = 30_000;

pub const UNATTRIBUTED_KEY: &str = "unattributed";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientKind {
    Codex,
    Antigravity,
    #[serde(rename = "claude")]
    ClaudeCode,
}

impl ClientKind {
    pub fn prefix(self) -> &'static str {
        match self {
            ClientKind::Codex => "codex",
            ClientKind::Antigravity => "antigravity",
            ClientKind::ClaudeCode => "claude",
        }
    }
}

/// Non-sensitive account identity derived from client-reported account metadata.
/// Credentials/tokens are never placed here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountIdentity {
    /// Anonymized stable key (`"<client>:<sha256_prefix16>"`).
    pub key: String,
    /// Redacted human-friendly label (e.g. `"a***@example.com · Plus"`).
    pub label: String,
    /// Optional plan/tier name (e.g. `"Plus"`, `"Google AI Pro"`).
    pub plan: String,
}

impl AccountIdentity {
    pub fn from_stable_id(client: ClientKind, raw_id: &str, email: Option<&str>, plan: Option<&str>) -> Option<Self> {
        let normalized = raw_id.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return None;
        }
        let digest = sha256_hex(format!("{}:{normalized}", client.prefix()).as_bytes());
        let short_hash = &digest[..16];
        let key = format!("{}:{short_hash}", client.prefix());
        let plan_clean = clean_plan(plan.unwrap_or(""));
        let base_label = email
            .and_then(mask_email)
            .unwrap_or_else(|| format!("#{}", &short_hash[..6]));
        let label = if plan_clean.is_empty() {
            base_label
        } else {
            format!("{base_label} ({plan_clean})")
        };
        Some(Self { key, label, plan: plan_clean })
    }

    pub fn from_codex_account_id(account_id: &str) -> Option<Self> {
        Self::from_stable_id(ClientKind::Codex, account_id, None, None)
    }
}

fn clean_plan(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "plus" => "Plus".into(),
        "pro" | "claude_pro" => "Pro".into(),
        "claude_max" => "Max".into(),
        "claude_ultra" => "Ultra".into(),
        "team" | "claude_team" => "Team".into(),
        "enterprise" | "claude_enterprise" => "Enterprise".into(),
        "free" => "Free".into(),
        "google ai pro" => "Pro".into(),
        "google ai ultra" => "Ultra".into(),
        _ => trimmed.chars().take(24).collect(),
    }
}

/// Masks an email address to preserve distinguishability without storing raw PII.
/// `"alice@example.com"` -> `"a***@example.com"`.
pub fn mask_email(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let (local, domain) = trimmed.split_once('@')?;
    if local.is_empty() || domain.is_empty() || domain.contains(char::is_whitespace) {
        return None;
    }
    let first = local.chars().next()?;
    let domain_clean: String = domain.chars().take(32).collect();
    Some(format!("{first}***@{domain_clean}"))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CycleTotals {
    pub total_tokens: i64,
    pub uncached_input: i64,
    pub cached_input: i64,
    pub output_tokens: i64,
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub cost_known: bool,
}

impl CycleTotals {
    pub fn add(&mut self, delta: CycleTotals) {
        self.total_tokens = self.total_tokens.saturating_add(delta.total_tokens.max(0));
        self.uncached_input = self.uncached_input.saturating_add(delta.uncached_input.max(0));
        self.cached_input = self.cached_input.saturating_add(delta.cached_input.max(0));
        self.output_tokens = self.output_tokens.saturating_add(delta.output_tokens.max(0));
        if delta.cost_known && delta.cost_usd.is_finite() {
            self.cost_usd += delta.cost_usd.max(0.0);
            self.cost_known = true;
        }
    }

    pub fn cost(self) -> Option<f64> {
        self.cost_known.then_some(self.cost_usd)
    }

    pub fn is_zero(self) -> bool {
        self.total_tokens == 0 && self.uncached_input == 0 && self.cached_input == 0 && self.output_tokens == 0
    }
}

/// Single token-usage observation from a session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionCounters {
    pub total_input: i64,
    pub total_cached: i64,
    pub total_output: i64,
    pub total_tokens: i64,
    /// Optional single-call fallback used if compaction resets cumulative counters.
    pub call_input: i64,
    pub call_cached: i64,
    pub call_output: i64,
    pub call_total: i64,
}

impl SessionCounters {
    pub fn normalized(self) -> Self {
        let total_input = self.total_input.max(0);
        let total_cached = self.total_cached.clamp(0, total_input);
        let total_output = self.total_output.max(0);
        let total_tokens = total_input.saturating_add(total_output);
        let call_input = self.call_input.max(0);
        let call_cached = self.call_cached.clamp(0, call_input);
        let call_output = self.call_output.max(0);
        let call_total = call_input.saturating_add(call_output);
        Self { total_input, total_cached, total_output, total_tokens, call_input, call_cached, call_output, call_total }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredWindow {
    pub remaining: f64,
    pub reset_at: Option<i64>,
    pub updated_at: i64,
    /// Only populated when a client reports a reliable absolute limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub absolute_limit: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WeeklyCycle {
    pub cycle_id: String,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub totals: CycleTotals,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccountRecord {
    pub client: ClientKind,
    pub account_key: String,
    pub label: String,
    #[serde(default)]
    pub plan: String,
    #[serde(default)]
    pub unattributed: bool,
    pub five_hour: Option<StoredWindow>,
    pub weekly: Option<StoredWindow>,
    pub quota_updated_at: Option<i64>,
    pub current_cycle_id: Option<String>,
    #[serde(default)]
    pub cycles: Vec<WeeklyCycle>,
    /// Local calendar daily totals (`"YYYY-MM-DD" -> totals`), retained for recent 8 days.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub daily_totals: BTreeMap<String, CycleTotals>,
    /// Minute-level timestamped buckets for unattributed history (`bucket_ms -> totals`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unattributed_buckets: BTreeMap<i64, CycleTotals>,
    /// Minute-level usage waiting for this account's first weekly reset time.
    /// Only Claude Code: its logs never carry one, so until the status line
    /// bridge reports it the view shows a rolling week.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unscheduled_buckets: BTreeMap<i64, CycleTotals>,
    pub last_seen_at: i64,
}

impl AccountRecord {
    fn new(client: ClientKind, account_key: String, label: String, plan: String, unattributed: bool, now: i64) -> Self {
        Self {
            client,
            account_key,
            label,
            plan,
            unattributed,
            five_hour: None,
            weekly: None,
            quota_updated_at: None,
            current_cycle_id: None,
            cycles: Vec::new(),
            daily_totals: BTreeMap::new(),
            unattributed_buckets: BTreeMap::new(),
            unscheduled_buckets: BTreeMap::new(),
            last_seen_at: now,
        }
    }

    fn current_cycle(&self) -> Option<&WeeklyCycle> {
        let id = self.current_cycle_id.as_deref()?;
        self.cycles.iter().find(|c| c.cycle_id == id)
    }

    fn active_or_latest_cycle(&self, now: i64) -> Option<&WeeklyCycle> {
        if let Some(current) = self.current_cycle() {
            return Some(current);
        }
        self.cycles
            .iter()
            .filter(|c| c.start_ms.zip(c.end_ms).is_some_and(|(s, e)| now >= s && now < e + RESET_JITTER_MS))
            .max_by_key(|c| c.end_ms.unwrap_or(0))
            .or_else(|| self.cycles.iter().max_by_key(|c| c.updated_at))
    }

    /// The weekly window containing `now`. Claude Code can go without a fresh
    /// report for days, so its last known reset is projected forward; with no
    /// report at all the window is the last seven days.
    fn weekly_window(&self, now: i64) -> Option<(i64, i64)> {
        if self.client != ClientKind::ClaudeCode {
            return self.active_or_latest_cycle(now).and_then(|c| c.start_ms.zip(c.end_ms));
        }
        let Some(anchor) = self.current_cycle().and_then(|c| c.end_ms) else {
            return Some((now.saturating_sub(WEEK_MS), now.saturating_add(1)));
        };
        let end = anchor + ((now - anchor).div_euclid(WEEK_MS) + 1) * WEEK_MS;
        Some((end - WEEK_MS, end))
    }

    /// Registers or aligns a client-reported weekly reset timestamp.
    fn sync_weekly_reset(&mut self, reset_at: i64, now: i64) -> bool {
        let changed = self.align_weekly_reset(reset_at, now);
        if self.current_cycle().is_some_and(|c| c.end_ms.is_some()) {
            // The week boundary is known now: file the waiting usage by time.
            for (at, totals) in std::mem::take(&mut self.unscheduled_buckets) {
                self.add_to_cycle(at, totals, now);
            }
        }
        changed
    }

    fn align_weekly_reset(&mut self, reset_at: i64, now: i64) -> bool {
        if reset_at <= 0 {
            return false;
        }
        let start_ms = reset_at.saturating_sub(WEEK_MS);
        // Check if an existing cycle matches within jitter tolerance.
        if let Some(existing) = self.cycles.iter_mut().find(|c| {
            c.end_ms.is_some_and(|e| (e - reset_at).abs() <= RESET_JITTER_MS)
        }) {
            let changed = existing.end_ms != Some(reset_at)
                || self.current_cycle_id.as_deref() != Some(existing.cycle_id.as_str());
            existing.end_ms = Some(reset_at);
            existing.start_ms = Some(start_ms);
            self.current_cycle_id = Some(existing.cycle_id.clone());
            return changed;
        }
        let cycle_id = format!("reset:{reset_at}");
        self.cycles.push(WeeklyCycle {
            cycle_id: cycle_id.clone(),
            start_ms: Some(start_ms),
            end_ms: Some(reset_at),
            totals: CycleTotals::default(),
            updated_at: now,
        });
        self.current_cycle_id = Some(cycle_id);
        self.trim_cycles();
        true
    }

    fn add_delta(&mut self, event_at: i64, delta: CycleTotals, now: i64) {
        if delta.is_zero() {
            return;
        }
        self.last_seen_at = self.last_seen_at.max(now);
        if self.unattributed && event_at > 0 {
            let bucket = event_at.div_euclid(UNATTR_BUCKET_MS) * UNATTR_BUCKET_MS;
            self.unattributed_buckets.entry(bucket).or_default().add(delta);
            let cutoff = now.saturating_sub(UNATTR_RETENTION_MS);
            self.unattributed_buckets.retain(|&ts, _| ts >= cutoff);
            return;
        }
        if event_at > 0 && now.saturating_sub(event_at) <= 90 * 86_400_000 {
            let day = crate::util::time::local_day_key(event_at);
            self.daily_totals.entry(day).or_default().add(delta);
            self.trim_daily();
        }
        if self.client == ClientKind::ClaudeCode && event_at > 0 && self.current_cycle().is_none_or(|c| c.end_ms.is_none()) {
            let bucket = event_at.div_euclid(UNATTR_BUCKET_MS) * UNATTR_BUCKET_MS;
            self.unscheduled_buckets.entry(bucket).or_default().add(delta);
            let cutoff = now.saturating_sub(UNATTR_RETENTION_MS);
            self.unscheduled_buckets.retain(|&ts, _| ts >= cutoff);
            return;
        }
        self.add_to_cycle(event_at, delta, now);
    }

    fn add_to_cycle(&mut self, event_at: i64, delta: CycleTotals, now: i64) {
        // 0. Always check the authoritative current cycle first so an older overlapping
        //    cycle can never intercept usage that belongs to the active weekly window.
        if let Some(cur_id) = self.current_cycle_id.as_deref()
            && let Some(cycle) = self.cycles.iter_mut().find(|c| {
                c.cycle_id == cur_id
                    && c.start_ms.zip(c.end_ms).is_some_and(|(s, e)| event_at >= s && event_at < e)
            })
        {
            cycle.totals.add(delta);
            cycle.updated_at = cycle.updated_at.max(now);
            return;
        }
        // 1. Strict half-open match `[start_ms, end_ms)` across remaining cycles (newest first).
        if let Some(cycle) = self.cycles.iter_mut().rev().find(|c| {
            c.start_ms.zip(c.end_ms).is_some_and(|(s, e)| event_at >= s && event_at < e)
        }) {
            cycle.totals.add(delta);
            cycle.updated_at = cycle.updated_at.max(now);
            return;
        }
        // 2. If we know a reference weekly anchor (e.g. current cycle), project an exact
        //    previous/future 7-day cycle so older history never leaks into the active cycle.
        if let Some(anchor_end) = self.current_cycle().and_then(|c| c.end_ms) {
            let mut target_end = anchor_end;
            if event_at < anchor_end - WEEK_MS {
                let steps = ((anchor_end - WEEK_MS - event_at) / WEEK_MS) + 1;
                target_end = anchor_end.saturating_sub(steps.saturating_mul(WEEK_MS));
            } else if event_at >= anchor_end {
                let steps = ((event_at - anchor_end) / WEEK_MS) + 1;
                target_end = anchor_end.saturating_add(steps.saturating_mul(WEEK_MS));
            }
            let target_start = target_end.saturating_sub(WEEK_MS);
            if let Some(existing) = self.cycles.iter_mut().find(|c| {
                c.end_ms.is_some_and(|e| (e - target_end).abs() <= RESET_JITTER_MS)
            }) {
                existing.totals.add(delta);
                existing.updated_at = existing.updated_at.max(now);
                return;
            }
            let cycle_id = format!("projected:{target_end}");
            self.cycles.push(WeeklyCycle {
                cycle_id,
                start_ms: Some(target_start),
                end_ms: Some(target_end),
                totals: delta,
                updated_at: now,
            });
            self.trim_cycles();
            return;
        }
        // 3. No reset timestamp has been reported yet for this account (or unattributed).
        let cycle_id = "unscheduled";
        if let Some(cycle) = self.cycles.iter_mut().find(|c| c.cycle_id == cycle_id) {
            cycle.totals.add(delta);
            cycle.updated_at = cycle.updated_at.max(now);
        } else {
            self.cycles.push(WeeklyCycle {
                cycle_id: cycle_id.into(),
                start_ms: None,
                end_ms: None,
                totals: delta,
                updated_at: now,
            });
            if self.current_cycle_id.is_none() {
                self.current_cycle_id = Some(cycle_id.into());
            }
        }
    }

    fn trim_daily(&mut self) {
        while self.daily_totals.len() > 90 {
            if let Some(oldest) = self.daily_totals.keys().next().cloned() {
                self.daily_totals.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn trim_cycles(&mut self) {
        if self.cycles.len() <= MAX_CYCLES_PER_ACCOUNT {
            return;
        }
        let current = self.current_cycle_id.clone();
        self.cycles.sort_by_key(|c| c.end_ms.unwrap_or(c.updated_at));
        while self.cycles.len() > MAX_CYCLES_PER_ACCOUNT {
            if let Some(pos) = self.cycles.iter().position(|c| Some(&c.cycle_id) != current.as_ref()) {
                self.cycles.remove(pos);
            } else {
                break;
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionWatermark {
    pub client: ClientKind,
    pub last_input: i64,
    pub last_cached: i64,
    pub last_output: i64,
    pub last_total: i64,
    pub last_event_at: i64,
    /// Used by Antigravity SQLite step tracking (monotonic `steps.idx`).
    #[serde(default)]
    pub last_step_idx: i64,
    #[serde(default)]
    pub account_key: Option<String>,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedStore {
    version: u32,
    active_codex: Option<String>,
    active_antigravity: Option<String>,
    #[serde(default)]
    active_claude: Option<String>,
    #[serde(default)]
    accounts: Vec<AccountRecord>,
    #[serde(default)]
    watermarks: HashMap<String, SessionWatermark>,
}

/// View of one account's current cycle and quota state for HUD & tooltips.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AccountSummaryView {
    pub account_key: String,
    pub label: String,
    pub plan: String,
    pub is_active: bool,
    pub unattributed: bool,
    pub five_hour_remaining: Option<f64>,
    pub five_hour_reset_at: Option<i64>,
    pub five_hour_expired: bool,
    pub weekly_remaining: Option<f64>,
    pub weekly_reset_at: Option<i64>,
    pub weekly_expired: bool,
    pub quota_updated_at: Option<i64>,
    pub quota_stale: bool,
    pub cycle_start_ms: Option<i64>,
    pub cycle_end_ms: Option<i64>,
    pub totals: CycleTotals,
    pub today_totals: CycleTotals,
    pub daily_totals: BTreeMap<String, CycleTotals>,
    pub weekly_absolute_limit: Option<f64>,
    pub five_hour_absolute_limit: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClientStatsView {
    pub client: ClientKind,
    /// Currently signed-in account (top main bubble displays only this account).
    pub active: Option<AccountSummaryView>,
    /// All known accounts for this client (active first, then historical, then unattributed).
    pub accounts: Vec<AccountSummaryView>,
    /// Sum of current-cycle token totals across all accounts of this client.
    pub combined_totals: CycleTotals,
    /// Sum of local-day today's totals across all accounts of this client.
    pub combined_today_totals: CycleTotals,
    /// Sum of per-day totals across all accounts of this client (`YYYY-MM-DD` -> totals).
    pub combined_daily_totals: BTreeMap<String, CycleTotals>,
    /// Unattributed totals falling inside the active account's current weekly cycle
    /// (available for explicit user-confirmed claiming).
    pub claimable_unattributed: Option<CycleTotals>,
    /// Weighted remaining % only when every signed-in account provides reliable absolute limits.
    pub weighted_weekly_remaining: Option<f64>,
    pub weighted_five_hour_remaining: Option<f64>,
}

impl Default for ClientStatsView {
    fn default() -> Self {
        Self {
            client: ClientKind::Codex,
            active: None,
            accounts: Vec::new(),
            combined_totals: CycleTotals::default(),
            combined_today_totals: CycleTotals::default(),
            combined_daily_totals: BTreeMap::new(),
            claimable_unattributed: None,
            weighted_weekly_remaining: None,
            weighted_five_hour_remaining: None,
        }
    }
}

pub fn sum_daily_range(daily: &BTreeMap<String, CycleTotals>, start_day: &str, end_day: &str) -> CycleTotals {
    let mut sum = CycleTotals::default();
    if start_day > end_day {
        return sum;
    }
    for (day, totals) in daily {
        if day.as_str() >= start_day && day.as_str() <= end_day {
            sum.add(*totals);
        }
    }
    sum
}

#[derive(Clone, Debug, PartialEq)]
pub struct AccountCycleStatsView {
    pub codex: ClientStatsView,
    pub antigravity: ClientStatsView,
    pub claude: ClientStatsView,
}

impl Default for AccountCycleStatsView {
    fn default() -> Self {
        Self {
            codex: ClientStatsView { client: ClientKind::Codex, ..Default::default() },
            antigravity: ClientStatsView { client: ClientKind::Antigravity, ..Default::default() },
            claude: ClientStatsView { client: ClientKind::ClaudeCode, ..Default::default() },
        }
    }
}

pub struct AccountCycleTracker {
    path: PathBuf,
    active_codex: Option<String>,
    active_antigravity: Option<String>,
    active_claude: Option<String>,
    /// Timestamp when the current active account was confirmed during this run
    /// (prevents attributing pre-existing unattributed history to the current account).
    active_codex_since: Option<i64>,
    active_antigravity_since: Option<i64>,
    active_claude_since: Option<i64>,
    accounts: HashMap<(ClientKind, String), AccountRecord>,
    watermarks: HashMap<String, SessionWatermark>,
    dirty: bool,
    last_save: i64,
}

impl AccountCycleTracker {
    pub fn load(state_root: &Path, now: i64) -> Self {
        let path = state_root.join("account-cycles.json");
        let mut tracker = Self {
            path: path.clone(),
            active_codex: None,
            active_antigravity: None,
            active_claude: None,
            active_codex_since: None,
            active_antigravity_since: None,
            active_claude_since: None,
            accounts: HashMap::new(),
            watermarks: HashMap::new(),
            dirty: false,
            last_save: now,
        };
        let Ok(text) = fsx::read_text(&path) else {
            return tracker;
        };
        let Ok(store) = serde_json::from_str::<PersistedStore>(&text) else {
            return tracker;
        };
        if !matches!(store.version, 1..=6) {
            return tracker;
        }
        tracker.active_codex = store.active_codex;
        tracker.active_antigravity = store.active_antigravity;
        // v6 only adds the Claude Code slot; v5 documents load unchanged.
        tracker.active_claude = store.active_claude;
        let migrating_pre_v3 = store.version < 3;
        let migrating_pre_v5 = store.version < 5;
        for mut record in store.accounts {
            if migrating_pre_v3 {
                // v1/v2 lacked daily_totals and API cost_usd. Keep account identities, quotas and
                // cycle anchors, then reset totals/watermarks so sync_weekly_history rebuilds
                // exact cycle tokens, today's tokens and API cost from local logs on startup.
                if record.unattributed {
                    continue;
                }
                record.cycles.iter_mut().for_each(|c| c.totals = CycleTotals::default());
                record.daily_totals.clear();
            } else if migrating_pre_v5 && record.client == ClientKind::Antigravity {
                // v3 lacked Gemini pricing and v4 backfill could mix unconsumed steps into the
                // daily average; reset only Antigravity cost flags so exact watermark-bounded
                // backfill recomputes costs without altering any account ownership or token totals.
                for c in &mut record.cycles {
                    c.totals.cost_usd = 0.0;
                    c.totals.cost_known = false;
                }
                for t in record.daily_totals.values_mut() {
                    t.cost_usd = 0.0;
                    t.cost_known = false;
                }
                for t in record.unattributed_buckets.values_mut() {
                    t.cost_usd = 0.0;
                    t.cost_known = false;
                }
            }
            if record.unattributed {
                let cutoff = now.saturating_sub(UNATTR_RETENTION_MS);
                record.unattributed_buckets.retain(|&ts, _| ts >= cutoff);
            }
            tracker.accounts.insert((record.client, record.account_key.clone()), record);
        }
        if !migrating_pre_v3 {
            for (k, wm) in store.watermarks {
                if now.saturating_sub(wm.updated_at) <= WATERMARK_RETENTION_MS {
                    tracker.watermarks.insert(k, wm);
                }
            }
        }
        if migrating_pre_v3 || migrating_pre_v5 {
            tracker.dirty = true;
        }
        tracker
    }

    pub fn active_account(&self, client: ClientKind) -> Option<&str> {
        match client {
            ClientKind::Codex => self.active_codex.as_deref(),
            ClientKind::Antigravity => self.active_antigravity.as_deref(),
            ClientKind::ClaudeCode => self.active_claude.as_deref(),
        }
    }

    pub fn active_confirmed_since(&self, client: ClientKind) -> Option<i64> {
        match client {
            ClientKind::Codex => self.active_codex_since,
            ClientKind::Antigravity => self.active_antigravity_since,
            ClientKind::ClaudeCode => self.active_claude_since,
        }
    }

    /// Called when auth state changed (e.g. `auth.json` updated) before the new account is read.
    pub fn invalidate_active(&mut self, client: ClientKind) {
        match client {
            ClientKind::Codex => {
                self.active_codex_since = None;
            }
            ClientKind::Antigravity => {
                self.active_antigravity_since = None;
            }
            ClientKind::ClaudeCode => {
                self.active_claude_since = None;
            }
        }
    }

    /// The client is signed out (or uses an API key): later usage has no
    /// account until one is reported again.
    pub fn clear_active(&mut self, client: ClientKind) -> bool {
        self.invalidate_active(client);
        let slot = match client {
            ClientKind::Codex => &mut self.active_codex,
            ClientKind::Antigravity => &mut self.active_antigravity,
            ClientKind::ClaudeCode => &mut self.active_claude,
        };
        let changed = slot.take().is_some();
        self.dirty |= changed;
        changed
    }

    pub fn watermark(&self, session_key: &str) -> Option<&SessionWatermark> {
        self.watermarks.get(session_key)
    }

    /// Returns true if any account of `client` has a historical cycle that overlaps
    /// its authoritative current cycle (e.g., after a server-side reset boundary shift).
    pub fn has_overlapping_cycles(&self, client: ClientKind) -> bool {
        self.accounts.values().filter(|r| r.client == client && !r.unattributed).any(|r| {
            let Some(cur) = r.current_cycle() else { return false };
            let Some((cur_s, cur_e)) = cur.start_ms.zip(cur.end_ms) else { return false };
            r.cycles.iter().any(|other| {
                other.cycle_id != cur.cycle_id
                    && other
                        .start_ms
                        .zip(other.end_ms)
                        .is_some_and(|(os, oe)| oe > cur_s + RESET_JITTER_MS && os < cur_e - RESET_JITTER_MS)
            })
        })
    }

    /// Clears corrupted overlapping cycles and session watermarks for `client` while
    /// preserving each account's identity, latest quota windows, and authoritative current
    /// weekly reset boundary so the next history sync cleanly recomputes every cycle.
    pub fn reset_client_for_resync(&mut self, client: ClientKind, now: i64) -> bool {
        let prefix = match client {
            ClientKind::Codex => "codex:",
            ClientKind::Antigravity => "agy:",
            ClientKind::ClaudeCode => "claude:",
        };
        let mut changed = false;
        let before = self.watermarks.len();
        self.watermarks.retain(|k, _| !k.starts_with(prefix));
        changed |= self.watermarks.len() != before;

        for record in self.accounts.values_mut().filter(|r| r.client == client) {
            if record.unattributed {
                if !record.unattributed_buckets.is_empty() || !record.cycles.is_empty() {
                    record.unattributed_buckets.clear();
                    record.cycles.clear();
                    changed = true;
                }
                continue;
            }
            let cur_reset = record
                .weekly
                .and_then(|w| w.reset_at)
                .or_else(|| record.current_cycle().and_then(|c| c.end_ms));
            record.cycles.clear();
            record.daily_totals.clear();
            record.current_cycle_id = None;
            if let Some(reset_at) = cur_reset {
                record.sync_weekly_reset(reset_at, now);
            }
            changed = true;
        }
        if changed {
            self.dirty = true;
        }
        changed
    }

    /// Updates active account identity and quota readings from a client report.
    #[allow(clippy::too_many_arguments)]
    pub fn observe_quota(
        &mut self,
        client: ClientKind,
        identity: Option<&AccountIdentity>,
        five_hour: Option<(f64, Option<i64>, Option<f64>)>,
        weekly: Option<(f64, Option<i64>, Option<f64>)>,
        at: i64,
        now: i64,
    ) -> bool {
        let Some(identity) = identity else {
            return false;
        };
        let check_clock = client != ClientKind::ClaudeCode;
        if check_clock && super::quota::future_sample(at, now) {
            return false;
        }
        let mut changed = self.observe_identity(client, identity, now);
        let Some(record) = self.accounts.get_mut(&(client, identity.key.clone())) else {
            return changed;
        };
        if record.quota_updated_at.is_none_or(|prev| {
            at >= prev || (check_clock && super::quota::future_sample(prev, now))
        }) {
            let next_five = five_hour.map(|(remaining, reset_at, absolute_limit)| StoredWindow {
                remaining: remaining.clamp(0.0, 100.0),
                reset_at,
                updated_at: at,
                absolute_limit,
            });
            let next_weekly = weekly.map(|(remaining, reset_at, absolute_limit)| StoredWindow {
                remaining: remaining.clamp(0.0, 100.0),
                reset_at,
                updated_at: at,
                absolute_limit,
            });
            if record.five_hour != next_five {
                record.five_hour = next_five;
                changed = true;
            }
            if record.weekly != next_weekly {
                record.weekly = next_weekly;
                changed = true;
            }
            if record.quota_updated_at != Some(at) {
                record.quota_updated_at = Some(at);
                changed = true;
            }
            if let Some(reset_at) = next_weekly.and_then(|w| w.reset_at) {
                changed |= record.sync_weekly_reset(reset_at, now);
            }
        }
        if changed {
            self.dirty = true;
        }
        changed
    }

    /// Marks `identity` as the signed-in account without touching its quota.
    pub fn observe_identity(&mut self, client: ClientKind, identity: &AccountIdentity, now: i64) -> bool {
        let mut changed = false;
        let active_slot = match client {
            ClientKind::Codex => &mut self.active_codex,
            ClientKind::Antigravity => &mut self.active_antigravity,
            ClientKind::ClaudeCode => &mut self.active_claude,
        };
        let since_slot = match client {
            ClientKind::Codex => &mut self.active_codex_since,
            ClientKind::Antigravity => &mut self.active_antigravity_since,
            ClientKind::ClaudeCode => &mut self.active_claude_since,
        };
        if active_slot.as_deref() != Some(identity.key.as_str()) {
            *active_slot = Some(identity.key.clone());
            *since_slot = Some(now);
            changed = true;
        } else if since_slot.is_none() {
            *since_slot = Some(now);
        }

        let record = self
            .accounts
            .entry((client, identity.key.clone()))
            .or_insert_with(|| {
                changed = true;
                AccountRecord::new(
                    client,
                    identity.key.clone(),
                    identity.label.clone(),
                    identity.plan.clone(),
                    false,
                    now,
                )
            });

        // Upgrade label if a richer label (e.g. masked email + plan) arrives over a hash fallback.
        if (!identity.label.starts_with('#') || record.label.starts_with('#')) && record.label != identity.label {
            record.label.clone_from(&identity.label);
            changed = true;
        }
        if !identity.plan.is_empty() && record.plan != identity.plan {
            record.plan.clone_from(&identity.plan);
            changed = true;
        }
        record.last_seen_at = record.last_seen_at.max(now);
        if changed {
            self.dirty = true;
        }
        changed
    }

    /// Observes a Codex quota reading from a rollout that carries an explicit account ID,
    /// without switching the active signed-in account.
    pub fn observe_rollout_reset_anchor(
        &mut self,
        client: ClientKind,
        identity: &AccountIdentity,
        weekly_reset_at: i64,
        now: i64,
    ) -> bool {
        if weekly_reset_at <= 0 {
            return false;
        }
        let record = self
            .accounts
            .entry((client, identity.key.clone()))
            .or_insert_with(|| {
                AccountRecord::new(
                    client,
                    identity.key.clone(),
                    identity.label.clone(),
                    identity.plan.clone(),
                    false,
                    now,
                )
            });
        // Only establish a reset anchor if this account has none yet, or if newer.
        let current_end = record.current_cycle().and_then(|c| c.end_ms).unwrap_or(0);
        if weekly_reset_at > current_end + RESET_JITTER_MS || record.current_cycle_id.is_none() {
            let changed = record.sync_weekly_reset(weekly_reset_at, now);
            if changed {
                self.dirty = true;
            }
            return changed;
        }
        false
    }

    /// Observes cumulative session counters (Codex) and attributes the delta.
    ///
    /// - Handles duplicate events (identical totals or out-of-order timestamps).
    /// - Handles context compaction / counter resets cleanly without negative deltas.
    /// - Handles cross-cycle long-running sessions by routing each delta using `event_at`.
    /// - Never guesses account ownership for pre-existing unattributed history.
    #[allow(clippy::too_many_arguments)]
    pub fn observe_cumulative(
        &mut self,
        client: ClientKind,
        session_key: &str,
        explicit_account: Option<&AccountIdentity>,
        counters: SessionCounters,
        event_at: i64,
        now: i64,
        price_delta: impl FnOnce(i64, i64, i64, i64) -> Option<f64>,
    ) -> bool {
        let c = counters.normalized();
        if c.total_tokens <= 0 {
            return false;
        }
        let prev = self.watermarks.get(session_key).cloned();
        let mut delta = match &prev {
            Some(wm) => {
                // Ignore duplicate or out-of-order replay events.
                if event_at < wm.last_event_at {
                    return false;
                }
                if c.total_input == wm.last_input
                    && c.total_cached == wm.last_cached
                    && c.total_output == wm.last_output
                    && c.total_tokens == wm.last_total
                {
                    return false;
                }
                let monotone = c.total_input >= wm.last_input
                    && c.total_cached >= wm.last_cached
                    && c.total_output >= wm.last_output
                    && c.total_tokens >= wm.last_total;
                if monotone {
                    let d_in = c.total_input - wm.last_input;
                    let d_cached = (c.total_cached - wm.last_cached).min(d_in);
                    let d_uncached = (d_in - d_cached).max(0);
                    let d_out = c.total_output - wm.last_output;
                    CycleTotals {
                        total_tokens: d_in.saturating_add(d_out),
                        uncached_input: d_uncached,
                        cached_input: d_cached,
                        output_tokens: d_out,
                        cost_usd: 0.0,
                        cost_known: false,
                    }
                } else if event_at > wm.last_event_at {
                    // Context compaction or counter reset: use single-call delta if valid,
                    // otherwise take the post-reset counter as the new increment.
                    if c.call_total > 0 && c.call_total <= c.total_tokens {
                        let d_uncached = (c.call_input - c.call_cached).max(0);
                        CycleTotals {
                            total_tokens: c.call_input.saturating_add(c.call_output),
                            uncached_input: d_uncached,
                            cached_input: c.call_cached,
                            output_tokens: c.call_output,
                            cost_usd: 0.0,
                            cost_known: false,
                        }
                    } else {
                        let d_uncached = (c.total_input - c.total_cached).max(0);
                        CycleTotals {
                            total_tokens: c.total_tokens,
                            uncached_input: d_uncached,
                            cached_input: c.total_cached,
                            output_tokens: c.total_output,
                            cost_usd: 0.0,
                            cost_known: false,
                        }
                    }
                } else {
                    // Counter decreased without a newer timestamp: ignore stale/partial snapshot.
                    return false;
                }
            }
            None => {
                let d_uncached = (c.total_input - c.total_cached).max(0);
                CycleTotals {
                    total_tokens: c.total_tokens,
                    uncached_input: d_uncached,
                    cached_input: c.total_cached,
                    output_tokens: c.total_output,
                    cost_usd: 0.0,
                    cost_known: false,
                }
            }
        };

        let target_key = self.resolve_account_key(client, explicit_account, prev.as_ref(), event_at, now);
        if !delta.is_zero() {
            let d_in = delta.uncached_input.saturating_add(delta.cached_input);
            let prompt_in = if c.call_input > 0 { c.call_input } else { d_in };
            if let Some(cost) = price_delta(d_in, delta.cached_input, delta.output_tokens, prompt_in)
                && cost.is_finite()
            {
                delta.cost_usd = cost.max(0.0);
                delta.cost_known = true;
            }
            self.credit_account(client, &target_key, explicit_account, event_at, delta, now);
        }

        self.watermarks.insert(
            session_key.to_string(),
            SessionWatermark {
                client,
                last_input: c.total_input,
                last_cached: c.total_cached,
                last_output: c.total_output,
                last_total: c.total_tokens,
                last_event_at: event_at,
                last_step_idx: prev.as_ref().map_or(-1, |w| w.last_step_idx),
                account_key: Some(target_key),
                updated_at: now,
            },
        );
        self.dirty = true;
        !delta.is_zero()
    }

    /// Observes a single indexed response step (Antigravity SQLite `steps.idx`).
    /// Strictly deduplicated by `step_idx > watermark.last_step_idx`.
    #[allow(clippy::too_many_arguments)]
    pub fn observe_step(
        &mut self,
        client: ClientKind,
        session_key: &str,
        step_idx: i64,
        explicit_account: Option<&AccountIdentity>,
        uncached: i64,
        cached: i64,
        output: i64,
        cost_usd: Option<f64>,
        event_at: i64,
        now: i64,
    ) -> bool {
        let uncached = uncached.max(0);
        let cached = cached.max(0);
        let output = output.max(0);
        let total = uncached.saturating_add(cached).saturating_add(output);
        if total <= 0 || event_at <= 0 {
            return false;
        }
        let prev = self.watermarks.get(session_key).cloned();
        if prev.as_ref().is_some_and(|wm| step_idx <= wm.last_step_idx) {
            return false;
        }
        let cost = cost_usd.filter(|v| v.is_finite());
        let delta = CycleTotals {
            total_tokens: total,
            uncached_input: uncached,
            cached_input: cached,
            output_tokens: output,
            cost_usd: cost.unwrap_or(0.0).max(0.0),
            cost_known: cost.is_some(),
        };
        let target_key = self.resolve_account_key(client, explicit_account, prev.as_ref(), event_at, now);
        self.credit_account(client, &target_key, explicit_account, event_at, delta, now);

        let mut next = prev.unwrap_or(SessionWatermark {
            client,
            last_input: 0,
            last_cached: 0,
            last_output: 0,
            last_total: 0,
            last_event_at: 0,
            last_step_idx: -1,
            account_key: None,
            updated_at: now,
        });
        next.last_input = next.last_input.saturating_add(uncached + cached);
        next.last_cached = next.last_cached.saturating_add(cached);
        next.last_output = next.last_output.saturating_add(output);
        next.last_total = next.last_total.saturating_add(total);
        next.last_event_at = next.last_event_at.max(event_at);
        next.last_step_idx = step_idx;
        next.account_key = Some(target_key);
        next.updated_at = now;
        self.watermarks.insert(session_key.to_string(), next);
        self.dirty = true;
        true
    }

    /// Credits one response (Claude Code) that the caller has already
    /// deduplicated by message ID. Unlike `observe_step` there is no index: a
    /// moved, copied or rewritten log keeps its messages but not their lines,
    /// so the watermark is the latest event time of the session. A response
    /// without tokens only advances that watermark.
    #[allow(clippy::too_many_arguments)]
    pub fn observe_response(
        &mut self,
        client: ClientKind,
        session_key: &str,
        explicit_account: Option<&AccountIdentity>,
        uncached: i64,
        cached: i64,
        output: i64,
        cost_usd: Option<f64>,
        event_at: i64,
        now: i64,
    ) -> bool {
        if event_at <= 0 {
            return false;
        }
        let (uncached, cached, output) = (uncached.max(0), cached.max(0), output.max(0));
        let total = uncached.saturating_add(cached).saturating_add(output);
        let prev = self.watermarks.get(session_key).cloned();
        if total == 0 && prev.as_ref().is_some_and(|wm| wm.last_event_at >= event_at) {
            return false;
        }
        let mut next = prev.clone().unwrap_or(SessionWatermark {
            client,
            last_input: 0,
            last_cached: 0,
            last_output: 0,
            last_total: 0,
            last_event_at: 0,
            last_step_idx: -1,
            account_key: None,
            updated_at: now,
        });
        if total > 0 {
            let cost = cost_usd.filter(|v| v.is_finite());
            let delta = CycleTotals {
                total_tokens: total,
                uncached_input: uncached,
                cached_input: cached,
                output_tokens: output,
                cost_usd: cost.unwrap_or(0.0).max(0.0),
                cost_known: cost.is_some(),
            };
            let target_key = self.resolve_account_key(client, explicit_account, prev.as_ref(), event_at, now);
            self.credit_account(client, &target_key, explicit_account, event_at, delta, now);
            next.last_input = next.last_input.saturating_add(uncached + cached);
            next.last_cached = next.last_cached.saturating_add(cached);
            next.last_output = next.last_output.saturating_add(output);
            next.last_total = next.last_total.saturating_add(total);
            next.account_key = Some(target_key);
        }
        next.last_event_at = next.last_event_at.max(event_at);
        next.updated_at = now;
        self.watermarks.insert(session_key.to_string(), next);
        self.dirty = true;
        total > 0
    }

    /// Determines which account owns an increment:
    /// 1. Explicit client-reported session account ID (e.g. Codex `creator_account_id`) always wins.
    /// 2. Live event occurring at or after we confirmed the active signed-in account goes to the active account.
    /// 3. Pre-existing session watermark that already has a non-unattributed account (only if active isn't switched).
    /// 4. Otherwise mark as `unattributed` — NEVER guess ownership of legacy history!
    fn resolve_account_key(
        &self,
        client: ClientKind,
        explicit: Option<&AccountIdentity>,
        prev: Option<&SessionWatermark>,
        event_at: i64,
        _now: i64,
    ) -> String {
        if let Some(id) = explicit {
            return id.key.clone();
        }
        if let (Some(active), Some(since)) = (self.active_account(client), self.active_confirmed_since(client))
            && event_at >= since.saturating_sub(2_000)
        {
            return active.to_string();
        }
        if let Some(saved) = prev.and_then(|wm| wm.account_key.as_deref())
            && saved != UNATTRIBUTED_KEY
        {
            // Only reuse persisted ownership for subsequent live increments if no active switch occurred.
            if self.active_account(client).is_none_or(|a| a == saved) && event_at >= prev.map_or(0, |w| w.last_event_at) {
                return saved.to_string();
            }
        }
        UNATTRIBUTED_KEY.to_string()
    }

    fn credit_account(
        &mut self,
        client: ClientKind,
        account_key: &str,
        identity: Option<&AccountIdentity>,
        event_at: i64,
        delta: CycleTotals,
        now: i64,
    ) {
        let unattributed = account_key == UNATTRIBUTED_KEY;
        let record = self
            .accounts
            .entry((client, account_key.to_string()))
            .or_insert_with(|| {
                let (label, plan) = if unattributed {
                    (String::new(), String::new())
                } else if let Some(id) = identity {
                    (id.label.clone(), id.plan.clone())
                } else {
                    let suffix = account_key.split(':').nth(1).unwrap_or(account_key);
                    (format!("#{}", &suffix[..suffix.len().min(6)]), String::new())
                };
                AccountRecord::new(client, account_key.to_string(), label, plan, unattributed, now)
            });
        if let Some(id) = identity
            && !unattributed
            && (!id.label.starts_with('#') || record.label.starts_with('#'))
        {
            record.label.clone_from(&id.label);
            if !id.plan.is_empty() {
                record.plan.clone_from(&id.plan);
            }
        }
        record.add_delta(event_at, delta, now);
    }

    /// Explicitly merges unattributed usage falling within the active account's
    /// current weekly cycle into that account, after user confirmation.
    /// Never touches unattributed history outside the current weekly cycle.
    pub fn claim_current_cycle_unattributed(&mut self, client: ClientKind, now: i64) -> Option<CycleTotals> {
        let active_key = self.active_account(client)?.to_string();
        let (cycle_start, cycle_end) = {
            let active = self.accounts.get(&(client, active_key.clone()))?;
            if client == ClientKind::ClaudeCode {
                active.weekly_window(now)?
            } else {
                let cycle = active.current_cycle()?;
                (cycle.start_ms?, cycle.end_ms?)
            }
        };
        let (claimed, claimed_buckets) = {
            let unattr = self.accounts.get_mut(&(client, UNATTRIBUTED_KEY.to_string()))?;
            let mut sum = CycleTotals::default();
            let mut moved = Vec::new();
            let keys: Vec<i64> = unattr
                .unattributed_buckets
                .range(cycle_start..cycle_end)
                .map(|(&ts, _)| ts)
                .collect();
            for ts in keys {
                if let Some(t) = unattr.unattributed_buckets.remove(&ts) {
                    sum.add(t);
                    moved.push((ts, t));
                }
            }
            (sum, moved)
        };
        if claimed.is_zero() {
            return None;
        }
        if client == ClientKind::ClaudeCode {
            if let Some(active) = self.accounts.get_mut(&(client, active_key)) {
                for (ts, t) in claimed_buckets {
                    active.add_delta(ts, t, now);
                }
            }
        } else if let Some(active) = self.accounts.get_mut(&(client, active_key)) {
            if let Some(cycle) = active
                .current_cycle_id
                .as_deref()
                .and_then(|id| active.cycles.iter_mut().find(|c| c.cycle_id == id))
            {
                cycle.totals.add(claimed);
                cycle.updated_at = cycle.updated_at.max(now);
            }
            for (ts, t) in claimed_buckets {
                if ts > 0 && now.saturating_sub(ts) <= 8 * 86_400_000 {
                    let day = crate::util::time::local_day_key(ts);
                    active.daily_totals.entry(day).or_default().add(t);
                }
            }
            active.trim_daily();
            active.last_seen_at = active.last_seen_at.max(now);
        }
        self.dirty = true;
        self.save(now);
        Some(claimed)
    }

    /// Returns true if any non-zero cycle, daily total or unattributed bucket for `client`
    /// is still missing an API cost estimate (e.g. recorded before model prices were added).
    pub fn has_unpriced_client_totals(&self, client: ClientKind) -> bool {
        self.accounts.values().any(|rec| {
            rec.client == client
                && (rec.cycles.iter().any(|c| c.totals.total_tokens > 0 && !c.totals.cost_known)
                    || rec.daily_totals.values().any(|t| t.total_tokens > 0 && !t.cost_known)
                    || rec.unattributed_buckets.values().any(|t| t.total_tokens > 0 && !t.cost_known))
        })
    }

    /// Losslessly backfills missing API costs for `client` using `(event_at, total_tokens, cost_usd)`
    /// observations from local logs, without altering any account ownership or token totals.
    pub fn backfill_client_costs(
        &mut self,
        client: ClientKind,
        priced_steps: &[(i64, i64, f64)],
        now: i64,
    ) -> bool {
        if priced_steps.is_empty() || !self.has_unpriced_client_totals(client) {
            return false;
        }
        let mut by_bucket: HashMap<i64, (i64, f64)> = HashMap::new();
        let mut by_day: HashMap<String, (i64, f64)> = HashMap::new();
        for &(at, tokens, cost) in priced_steps {
            if at <= 0 || tokens <= 0 || !cost.is_finite() || cost < 0.0 {
                continue;
            }
            let bucket = at.div_euclid(UNATTR_BUCKET_MS) * UNATTR_BUCKET_MS;
            let entry = by_bucket.entry(bucket).or_insert((0, 0.0));
            entry.0 = entry.0.saturating_add(tokens);
            entry.1 += cost;

            let day = crate::util::time::local_day_key(at);
            let day_entry = by_day.entry(day).or_insert((0, 0.0));
            day_entry.0 = day_entry.0.saturating_add(tokens);
            day_entry.1 += cost;
        }

        let mut changed = false;
        let mut unattr_by_day: HashMap<String, (i64, f64)> = HashMap::new();
        let mut unattr_buckets_snapshot: Vec<(i64, i64, f64)> = Vec::new();
        if let Some(unattr) = self.accounts.get_mut(&(client, UNATTRIBUTED_KEY.to_string())) {
            for (&bucket_ms, totals) in &mut unattr.unattributed_buckets {
                if totals.total_tokens > 0 && !totals.cost_known {
                    if let Some(&(db_tokens, db_cost)) = by_bucket.get(&bucket_ms)
                        && db_tokens > 0
                    {
                        let ratio = (totals.total_tokens as f64 / db_tokens as f64).min(1.0);
                        totals.cost_usd = (db_cost * ratio).max(0.0);
                        totals.cost_known = true;
                        changed = true;
                    }
                }
                if totals.total_tokens > 0 && totals.cost_known {
                    let day = crate::util::time::local_day_key(bucket_ms);
                    let entry = unattr_by_day.entry(day).or_insert((0, 0.0));
                    entry.0 = entry.0.saturating_add(totals.total_tokens);
                    entry.1 += totals.cost_usd;
                    unattr_buckets_snapshot.push((bucket_ms, totals.total_tokens, totals.cost_usd));
                }
            }
        }

        for rec in self.accounts.values_mut().filter(|r| r.client == client && !r.unattributed) {
            for (day, totals) in &mut rec.daily_totals {
                if totals.total_tokens <= 0 || totals.cost_known {
                    continue;
                }
                let Some(&(db_tokens, db_cost)) = by_day.get(day) else { continue };
                if db_tokens <= 0 {
                    continue;
                }
                let (u_tokens, u_cost) = unattr_by_day.get(day).copied().unwrap_or((0, 0.0));
                let rem_tokens = db_tokens.saturating_sub(u_tokens);
                let rem_cost = (db_cost - u_cost).max(0.0);
                let estimated = if rem_tokens > 0
                    && (rem_tokens - totals.total_tokens).abs() <= (rem_tokens / 25).max(2_000)
                {
                    rem_cost * (totals.total_tokens as f64 / rem_tokens as f64)
                } else {
                    db_cost * (totals.total_tokens as f64 / db_tokens as f64)
                };
                if estimated.is_finite() {
                    totals.cost_usd = estimated.max(0.0);
                    totals.cost_known = true;
                    changed = true;
                }
            }
            for cycle in &mut rec.cycles {
                if cycle.totals.total_tokens <= 0 || cycle.totals.cost_known {
                    continue;
                }
                // Prefer exact sum of attributed daily totals when they account for this cycle.
                let (Some(start), Some(end)) = (cycle.start_ms, cycle.end_ms) else { continue };
                let start_day = crate::util::time::local_day_key(start);
                let end_day = crate::util::time::local_day_key(end.saturating_sub(1));
                let mut daily_tokens = 0i64;
                let mut daily_cost = 0.0f64;
                for (day, dt) in &rec.daily_totals {
                    if day.as_str() >= start_day.as_str() && day.as_str() <= end_day.as_str() && dt.cost_known {
                        daily_tokens = daily_tokens.saturating_add(dt.total_tokens);
                        daily_cost += dt.cost_usd;
                    }
                }
                let estimated = if daily_tokens > 0
                    && (daily_tokens - cycle.totals.total_tokens).abs() <= (cycle.totals.total_tokens / 25).max(2_000)
                {
                    Some(daily_cost * (cycle.totals.total_tokens as f64 / daily_tokens as f64))
                } else {
                    let mut db_cycle_tokens = 0i64;
                    let mut db_cycle_cost = 0.0f64;
                    for &(at, tokens, cost) in priced_steps {
                        if at >= start && at < end && tokens > 0 && cost.is_finite() && cost >= 0.0 {
                            db_cycle_tokens = db_cycle_tokens.saturating_add(tokens);
                            db_cycle_cost += cost;
                        }
                    }
                    let mut u_cycle_tokens = 0i64;
                    let mut u_cycle_cost = 0.0f64;
                    for &(bucket_ms, tokens, cost) in &unattr_buckets_snapshot {
                        if bucket_ms >= start && bucket_ms < end {
                            u_cycle_tokens = u_cycle_tokens.saturating_add(tokens);
                            u_cycle_cost += cost;
                        }
                    }
                    let rem_tokens = db_cycle_tokens.saturating_sub(u_cycle_tokens);
                    let rem_cost = (db_cycle_cost - u_cycle_cost).max(0.0);
                    if rem_tokens > 0 && (rem_tokens - cycle.totals.total_tokens).abs() <= (rem_tokens / 25).max(2_000) {
                        Some(rem_cost * (cycle.totals.total_tokens as f64 / rem_tokens as f64))
                    } else if db_cycle_tokens > 0 {
                        Some(db_cycle_cost * (cycle.totals.total_tokens as f64 / db_cycle_tokens as f64))
                    } else {
                        None
                    }
                };
                if let Some(cost) = estimated.filter(|v| v.is_finite()) {
                    cycle.totals.cost_usd = cost.max(0.0);
                    cycle.totals.cost_known = true;
                    cycle.updated_at = cycle.updated_at.max(now);
                    changed = true;
                }
            }
        }
        if changed {
            self.dirty = true;
            self.save(now);
        }
        changed
    }

    pub fn view(&self, now: i64) -> AccountCycleStatsView {
        AccountCycleStatsView {
            codex: self.client_view(ClientKind::Codex, now),
            antigravity: self.client_view(ClientKind::Antigravity, now),
            claude: self.client_view(ClientKind::ClaudeCode, now),
        }
    }

    fn client_view(&self, client: ClientKind, now: i64) -> ClientStatsView {
        let active_key = self.active_account(client);
        let active_window: Option<(i64, i64)> = active_key
            .and_then(|key| self.accounts.get(&(client, key.to_string())))
            .and_then(|r| r.weekly_window(now));

        let mut accounts: Vec<AccountSummaryView> = self
            .accounts
            .values()
            .filter(|r| r.client == client)
            .map(|r| summarize_record(r, active_key == Some(r.account_key.as_str()), active_window, now))
            .filter(|a| {
                a.is_active
                    || !a.totals.is_zero()
                    || a.five_hour_remaining.is_some()
                    || a.weekly_remaining.is_some()
                    || a.quota_updated_at.is_some()
            })
            .collect();

        accounts.sort_by(|a, b| {
            // Active first, then attributed accounts (newest activity first), then unattributed last.
            b.is_active
                .cmp(&a.is_active)
                .then_with(|| a.unattributed.cmp(&b.unattributed))
                .then_with(|| b.totals.total_tokens.cmp(&a.totals.total_tokens))
                .then_with(|| a.account_key.cmp(&b.account_key))
        });

        let mut combined_totals = CycleTotals::default();
        let mut combined_today_totals = CycleTotals::default();
        let mut combined_daily_totals: BTreeMap<String, CycleTotals> = BTreeMap::new();
        for acc in &accounts {
            combined_totals.add(acc.totals);
            combined_today_totals.add(acc.today_totals);
            for (day, t) in &acc.daily_totals {
                combined_daily_totals.entry(day.clone()).or_default().add(*t);
            }
        }

        // Weighted remaining % ONLY when every signed-in/known attributed account has a reliable
        // non-expired reading AND a positive absolute limit.
        let attributed: Vec<&AccountSummaryView> = accounts.iter().filter(|a| !a.unattributed).collect();
        let weighted_weekly_remaining = weighted_average(&attributed, |a| {
            if a.weekly_expired || a.quota_stale {
                return None;
            }
            Some((a.weekly_remaining?, a.weekly_absolute_limit.filter(|v| *v > 0.0)?))
        });
        let weighted_five_hour_remaining = weighted_average(&attributed, |a| {
            if a.five_hour_expired || a.quota_stale {
                return None;
            }
            Some((a.five_hour_remaining?, a.five_hour_absolute_limit.filter(|v| *v > 0.0)?))
        });

        let active = accounts.iter().find(|a| a.is_active).cloned();
        let claimable_unattributed = if active.is_some() && active_window.is_some() {
            accounts
                .iter()
                .find(|a| a.unattributed && !a.totals.is_zero())
                .map(|a| a.totals)
        } else {
            None
        };
        ClientStatsView {
            client,
            active,
            accounts,
            combined_totals,
            combined_today_totals,
            combined_daily_totals,
            claimable_unattributed,
            weighted_weekly_remaining,
            weighted_five_hour_remaining,
        }
    }

    pub fn maybe_save(&mut self, now: i64) {
        if !self.dirty || (0..SAVE_INTERVAL_MS).contains(&now.saturating_sub(self.last_save)) {
            return;
        }
        self.save(now);
    }

    pub fn save(&mut self, now: i64) {
        self.last_save = now;
        self.watermarks.retain(|_, wm| now.saturating_sub(wm.updated_at) <= WATERMARK_RETENTION_MS);
        let cutoff = now.saturating_sub(UNATTR_RETENTION_MS);
        for rec in self.accounts.values_mut() {
            if rec.unattributed {
                rec.unattributed_buckets.retain(|&ts, _| ts >= cutoff);
            }
            rec.unscheduled_buckets.retain(|&ts, _| ts >= cutoff);
        }
        let store = PersistedStore {
            version: 6,
            active_codex: self.active_codex.clone(),
            active_antigravity: self.active_antigravity.clone(),
            active_claude: self.active_claude.clone(),
            accounts: self.accounts.values().cloned().collect(),
            watermarks: self.watermarks.clone(),
        };
        let Ok(value) = serde_json::to_value(&store) else {
            return;
        };
        self.dirty = fsx::write_atomic(&self.path, json::to_pretty(&value).as_bytes()).is_err();
    }
}

fn summarize_record(
    record: &AccountRecord,
    is_active: bool,
    active_window: Option<(i64, i64)>,
    now: i64,
) -> AccountSummaryView {
    let five_expired = record
        .five_hour
        .and_then(|w| w.reset_at)
        .is_some_and(|at| at <= now);
    let week_expired = record
        .weekly
        .and_then(|w| w.reset_at)
        .is_some_and(|at| at <= now);
    // Claude limits are read rarely while idle; the engine also marks them
    // stale when Claude was used since the last reading.
    let stale_after = if record.client == ClientKind::ClaudeCode { super::claude_quota::IDLE_STALE_MS } else { QUOTA_STALE_MS };
    let quota_stale = !is_active
        || record
            .quota_updated_at
            .is_some_and(|at| now.saturating_sub(at) > stale_after
                || (record.client != ClientKind::ClaudeCode && super::quota::future_sample(at, now)));

    let today_key = crate::util::time::local_day_key(now);
    let (cycle_start_ms, cycle_end_ms, totals, today_totals) = if record.unattributed {
        let mut today_sum = CycleTotals::default();
        if let Some((start, end)) = active_window {
            let mut sum = CycleTotals::default();
            for (&ts, t) in record.unattributed_buckets.range(start..end) {
                sum.add(*t);
                if crate::util::time::local_day_key(ts) == today_key {
                    today_sum.add(*t);
                }
            }
            (Some(start), Some(end), sum, today_sum)
        } else {
            let mut sum = CycleTotals::default();
            let fallback_start = now.saturating_sub(WEEK_MS);
            for (&ts, t) in record.unattributed_buckets.range(fallback_start..) {
                sum.add(*t);
                if crate::util::time::local_day_key(ts) == today_key {
                    today_sum.add(*t);
                }
            }
            (None, None, sum, today_sum)
        }
    } else if record.client == ClientKind::ClaudeCode {
        let today_sum = record.daily_totals.get(&today_key).copied().unwrap_or_default();
        let (start, end) = record.weekly_window(now).unwrap_or((now, now));
        if record.current_cycle().is_some_and(|c| c.end_ms.is_some()) {
            let mut sum = CycleTotals::default();
            for cycle in record.cycles.iter().filter(|c| c.end_ms.is_some_and(|e| (e - end).abs() <= RESET_JITTER_MS)) {
                sum.add(cycle.totals);
            }
            (Some(start), Some(end), sum, today_sum)
        } else {
            let mut sum = CycleTotals::default();
            for (_, totals) in record.unscheduled_buckets.range(start..end) {
                sum.add(*totals);
            }
            (None, None, sum, today_sum)
        }
    } else {
        let today_sum = record.daily_totals.get(&today_key).copied().unwrap_or_default();
        match record.active_or_latest_cycle(now) {
            Some(c) => (c.start_ms, c.end_ms, c.totals, today_sum),
            None => (None, None, CycleTotals::default(), today_sum),
        }
    };

    let daily_totals = if record.unattributed {
        let mut map: BTreeMap<String, CycleTotals> = BTreeMap::new();
        for (&ts, t) in &record.unattributed_buckets {
            let day = crate::util::time::local_day_key(ts);
            map.entry(day).or_default().add(*t);
        }
        map
    } else {
        record.daily_totals.clone()
    };

    AccountSummaryView {
        account_key: record.account_key.clone(),
        label: record.label.clone(),
        plan: record.plan.clone(),
        is_active,
        unattributed: record.unattributed,
        five_hour_remaining: record.five_hour.map(|w| w.remaining),
        five_hour_reset_at: record.five_hour.and_then(|w| w.reset_at),
        five_hour_expired: five_expired,
        weekly_remaining: record.weekly.map(|w| w.remaining),
        weekly_reset_at: record.weekly.and_then(|w| w.reset_at),
        weekly_expired: week_expired,
        quota_updated_at: record.quota_updated_at,
        quota_stale,
        cycle_start_ms,
        cycle_end_ms,
        totals,
        today_totals,
        daily_totals,
        weekly_absolute_limit: record.weekly.and_then(|w| w.absolute_limit),
        five_hour_absolute_limit: record.five_hour.and_then(|w| w.absolute_limit),
    }
}

fn weighted_average<F>(accounts: &[&AccountSummaryView], extract: F) -> Option<f64>
where
    F: Fn(&AccountSummaryView) -> Option<(f64, f64)>,
{
    if accounts.len() < 2 {
        return None;
    }
    let mut numerator = 0.0;
    let mut denom = 0.0;
    for acc in accounts {
        let (pct, weight) = extract(acc)?;
        numerator += pct * weight;
        denom += weight;
    }
    (denom > 0.0).then_some((numerator / denom).clamp(0.0, 100.0))
}

/// Pure-Rust SHA-256 implementation (zero external crate dependency) for anonymizing account IDs.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(out, "{word:08x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hud-account-stats-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sha256_matches_standard_vector_and_masks_email() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(mask_email("alice@example.com").as_deref(), Some("a***@example.com"));
        let id = AccountIdentity::from_stable_id(ClientKind::Codex, "acct-123", Some("alice@example.com"), Some("plus")).unwrap();
        assert!(id.key.starts_with("codex:"));
        assert!(!id.key.contains("acct-123"));
        assert!(!id.key.contains("alice"));
        assert_eq!(id.label, "a***@example.com (Plus)");
    }

    #[test]
    fn clock_rollback_replaces_future_quota_after_restart() {
        let now = 1_798_000_000_000;
        let ahead = now + 8 * 3_600_000;
        for client in [ClientKind::Codex, ClientKind::Antigravity] {
            let dir = temp_dir(client.prefix());
            let acc = AccountIdentity::from_stable_id(client, "sample", None, None).unwrap();
            let mut tracker = AccountCycleTracker::load(&dir, ahead);
            tracker.observe_quota(client, Some(&acc), Some((34.0, Some(now - 1), None)),
                Some((90.0, Some(now + WEEK_MS), None)), ahead, ahead);
            tracker.save(ahead);
            let mut tracker = AccountCycleTracker::load(&dir, now);
            assert!(tracker.client_view(client, now).active.unwrap().quota_stale);
            tracker.observe_quota(client, Some(&acc), Some((89.0, Some(now + 60_000), None)),
                Some((98.0, Some(now + WEEK_MS), None)), now, now);
            // Neither delayed results nor replies from before the clock change can win.
            for at in [now - 1, ahead] {
                tracker.observe_quota(client, Some(&acc), None, None, at, now);
            }
            tracker.save(now);
            let tracker = AccountCycleTracker::load(&dir, now);
            let active = tracker.client_view(client, now).active.unwrap();
            assert!(!active.quota_stale && !active.five_hour_expired);
            assert_eq!(active.five_hour_remaining, Some(89.0));
            assert_eq!(active.five_hour_reset_at, Some(now + 60_000));
            assert_eq!(active.weekly_remaining, Some(98.0));
            assert_eq!(active.weekly_reset_at, Some(now + WEEK_MS));
            assert!(tracker.client_view(client, now + 60_000).active.unwrap().five_hour_expired);
        }
    }

    #[test]
    fn single_account_dedup_compaction_and_restart_recovery() {
        let dir = temp_dir("single");
        let t0 = 1_798_000_000_000i64;
        let reset = t0 + 3 * 24 * 3_600_000;
        let acc = AccountIdentity::from_stable_id(ClientKind::Codex, "acc-a", Some("a@example.com"), Some("plus")).unwrap();

        let mut tracker = AccountCycleTracker::load(&dir, t0);
        tracker.observe_quota(ClientKind::Codex, Some(&acc), Some((80.0, Some(t0 + 3_600_000), None)), Some((84.0, Some(reset), None)), t0, t0);

        // First usage event.
        tracker.observe_cumulative(
            ClientKind::Codex,
            "sess-1",
            Some(&acc),
            SessionCounters { total_input: 1000, total_cached: 700, total_output: 200, total_tokens: 1200, call_input: 1000, call_cached: 700, call_output: 200, call_total: 1200 },
            t0 + 1000,
            t0 + 1000,
            |_, _, _, _| Some(0.12),
        );
        // Duplicate event must be ignored.
        assert!(!tracker.observe_cumulative(
            ClientKind::Codex,
            "sess-1",
            Some(&acc),
            SessionCounters { total_input: 1000, total_cached: 700, total_output: 200, total_tokens: 1200, call_input: 1000, call_cached: 700, call_output: 200, call_total: 1200 },
            t0 + 2000,
            t0 + 2000,
            |_, _, _, _| Some(0.12),
        ));
        // Out-of-order replay must be ignored.
        assert!(!tracker.observe_cumulative(
            ClientKind::Codex,
            "sess-1",
            Some(&acc),
            SessionCounters { total_input: 500, total_cached: 300, total_output: 100, total_tokens: 600, ..Default::default() },
            t0 + 500,
            t0 + 2500,
            |_, _, _, _| Some(0.05),
        ));
        // Normal increment.
        tracker.observe_cumulative(
            ClientKind::Codex,
            "sess-1",
            Some(&acc),
            SessionCounters { total_input: 1500, total_cached: 1100, total_output: 350, total_tokens: 1850, call_input: 500, call_cached: 400, call_output: 150, call_total: 650 },
            t0 + 3000,
            t0 + 3000,
            |_, _, _, _| Some(0.08),
        );
        // Context compaction counter reset (newer timestamp, lower cumulative totals).
        tracker.observe_cumulative(
            ClientKind::Codex,
            "sess-1",
            Some(&acc),
            SessionCounters { total_input: 400, total_cached: 100, total_output: 50, total_tokens: 450, call_input: 400, call_cached: 100, call_output: 50, call_total: 450 },
            t0 + 4000,
            t0 + 4000,
            |_, _, _, _| Some(0.05),
        );

        let view = tracker.view(t0 + 4000);
        let active = view.codex.active.as_ref().unwrap();
        assert_eq!(active.totals.total_tokens, 2300); // 1850 + 450
        assert_eq!(active.totals.uncached_input, 700); // (1500-1100)=400 + (400-100)=300
        assert_eq!(active.totals.output_tokens, 400); // 350 + 50
        assert!((active.totals.cost().unwrap() - 0.25).abs() < 1e-9);
        assert_eq!(active.today_totals.total_tokens, 2300);
        assert!((active.today_totals.cost().unwrap() - 0.25).abs() < 1e-9);

        // Save, reload, replay same event -> must not double count.
        tracker.save(t0 + 4000);
        let mut reloaded = AccountCycleTracker::load(&dir, t0 + 5000);
        assert!(!reloaded.observe_cumulative(
            ClientKind::Codex,
            "sess-1",
            Some(&acc),
            SessionCounters { total_input: 400, total_cached: 100, total_output: 50, total_tokens: 450, ..Default::default() },
            t0 + 4000,
            t0 + 5000,
            |_, _, _, _| Some(0.05),
        ));
        let rv = reloaded.view(t0 + 5000).codex.active.unwrap();
        assert_eq!(rv.totals.total_tokens, 2300);
        assert!((rv.totals.cost().unwrap() - 0.25).abs() < 1e-9);
        // Next calendar day must reset today's tokens & cost while keeping cycle totals.
        let tomorrow = reloaded.view(t0 + 24 * 3_600_000 + 5000).codex.active.unwrap();
        assert_eq!(tomorrow.totals.total_tokens, 2300);
        assert_eq!(tomorrow.today_totals.total_tokens, 0);
        assert_eq!(tomorrow.today_totals.cost(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_account_switch_weekly_rollover_cross_cycle_and_unattributed() {
        let dir = temp_dir("multi");
        let t0 = 1_798_000_000_000i64;
        let reset_a = t0 + 2 * 24 * 3_600_000;
        let reset_b = t0 + 5 * 24 * 3_600_000;
        let acc_a = AccountIdentity::from_stable_id(ClientKind::Codex, "acc-a", Some("alpha@example.com"), Some("plus")).unwrap();
        let acc_b = AccountIdentity::from_stable_id(ClientKind::Codex, "acc-b", Some("beta@example.com"), Some("pro")).unwrap();

        let mut tracker = AccountCycleTracker::load(&dir, t0);
        tracker.observe_quota(ClientKind::Codex, Some(&acc_a), Some((90.0, Some(t0 + 10_000), None)), Some((85.0, Some(reset_a), None)), t0, t0);
        tracker.observe_cumulative(
            ClientKind::Codex,
            "s-a",
            Some(&acc_a),
            SessionCounters { total_input: 1000, total_cached: 600, total_output: 100, total_tokens: 1100, ..Default::default() },
            t0 + 100,
            t0 + 100,
            |_, _, _, _| None,
        );

        // Pre-existing legacy record without account ownership MUST stay unattributed.
        tracker.observe_cumulative(
            ClientKind::Codex,
            "legacy",
            None,
            SessionCounters { total_input: 500, total_cached: 200, total_output: 50, total_tokens: 550, ..Default::default() },
            t0 - 100_000,
            t0 + 200,
            |_, _, _, _| None,
        );

        // Switch to account B with a different weekly reset time.
        tracker.observe_quota(ClientKind::Codex, Some(&acc_b), Some((70.0, Some(t0 + 60_000), None)), Some((92.0, Some(reset_b), None)), t0 + 300, t0 + 300);
        tracker.observe_cumulative(
            ClientKind::Codex,
            "s-b",
            Some(&acc_b),
            SessionCounters { total_input: 2000, total_cached: 1500, total_output: 300, total_tokens: 2300, ..Default::default() },
            t0 + 400,
            t0 + 400,
            |_, _, _, _| None,
        );

        let v = tracker.view(t0 + 500);
        // Top display only shows active account B.
        assert_eq!(v.codex.active.as_ref().unwrap().account_key, acc_b.key);
        assert_eq!(v.codex.active.as_ref().unwrap().totals.total_tokens, 2300);
        // Hover shows B (active), A (historical/stale), and unattributed.
        assert_eq!(v.codex.accounts.len(), 3);
        assert_eq!(v.codex.combined_totals.total_tokens, 1100 + 550 + 2300);
        assert_eq!(v.codex.combined_totals.uncached_input, 400 + 300 + 500);
        assert_eq!(v.codex.combined_totals.output_tokens, 100 + 50 + 300);
        // No absolute limits -> weighted remaining must be None.
        assert_eq!(v.codex.weighted_weekly_remaining, None);
        let hist_a = v.codex.accounts.iter().find(|a| a.account_key == acc_a.key).unwrap();
        assert!(!hist_a.is_active && hist_a.quota_stale);
        let unattr = v.codex.accounts.iter().find(|a| a.unattributed).unwrap();
        assert_eq!(unattr.totals.total_tokens, 550);

        // Cross-cycle rollover on account B: after reset_b passes and client reports reset_b + WEEK_MS,
        // a continuing long-running session attributes only the new increment to the new cycle.
        let t_next = reset_b + 5_000;
        let reset_b_next = reset_b + WEEK_MS;
        tracker.observe_quota(ClientKind::Codex, Some(&acc_b), Some((99.0, Some(t_next + 3_600_000), None)), Some((98.0, Some(reset_b_next), None)), t_next, t_next);
        tracker.observe_cumulative(
            ClientKind::Codex,
            "s-b",
            Some(&acc_b),
            SessionCounters { total_input: 2600, total_cached: 1900, total_output: 400, total_tokens: 3000, ..Default::default() },
            t_next + 100,
            t_next + 100,
            |_, _, _, _| None,
        );
        let v2 = tracker.view(t_next + 200);
        let active_b = v2.codex.active.as_ref().unwrap();
        assert_eq!(active_b.cycle_end_ms, Some(reset_b_next));
        assert_eq!(active_b.totals.total_tokens, 700); // Only post-reset delta!
        assert_eq!(active_b.totals.uncached_input, 200);
        assert_eq!(active_b.totals.output_tokens, 100);
        // Account A's old weekly quota is now expired!
        let hist_a2 = v2.codex.accounts.iter().find(|a| a.account_key == acc_a.key).unwrap();
        assert!(hist_a2.weekly_expired);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn antigravity_step_dedup_and_weighted_limit_only_when_complete() {
        let dir = temp_dir("agy");
        let t0 = 1_798_000_000_000i64;
        let reset = t0 + 4 * 24 * 3_600_000;
        let g1 = AccountIdentity::from_stable_id(ClientKind::Antigravity, "u1@example.com", Some("u1@example.com"), Some("Google AI Pro")).unwrap();
        let g2 = AccountIdentity::from_stable_id(ClientKind::Antigravity, "u2@example.com", Some("u2@example.com"), Some("Google AI Ultra")).unwrap();
        let mut tracker = AccountCycleTracker::load(&dir, t0);
        tracker.observe_quota(ClientKind::Antigravity, Some(&g1), Some((90.0, Some(t0 + 60_000), Some(100.0))), Some((80.0, Some(reset), Some(1000.0))), t0, t0);
        // Step before active confirmation -> unattributed.
        assert!(tracker.observe_step(ClientKind::Antigravity, "conv-old", 1, None, 100, 400, 50, None, t0 - 60_000, t0));
        // Duplicate step index ignored.
        assert!(!tracker.observe_step(ClientKind::Antigravity, "conv-old", 1, None, 100, 400, 50, None, t0 - 60_000, t0 + 10));
        // Live step after confirmation -> attributed to g1.
        assert!(tracker.observe_step(ClientKind::Antigravity, "conv-live", 2, None, 200, 800, 100, Some(0.04), t0 + 5_000, t0 + 5_000));
        let v = tracker.view(t0 + 6_000);
        assert_eq!(v.antigravity.active.as_ref().unwrap().totals.total_tokens, 1100);
        assert_eq!(v.antigravity.accounts.iter().find(|a| a.unattributed).unwrap().totals.total_tokens, 550);

        // Second account logged in with different absolute limit -> historical g1 is stale so weighted stays None.
        tracker.observe_quota(ClientKind::Antigravity, Some(&g2), Some((50.0, Some(t0 + 60_000), Some(300.0))), Some((60.0, Some(reset), Some(3000.0))), t0 + 7_000, t0 + 7_000);
        assert_eq!(tracker.view(t0 + 7_000).antigravity.weighted_weekly_remaining, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unattributed_filters_to_current_cycle_and_explicit_claim_is_scoped_and_idempotent() {
        let dir = temp_dir("claim");
        let now = 1_798_000_000_000i64;
        let cycle_end = now + 5 * 24 * 3_600_000;
        let cycle_start = cycle_end - WEEK_MS;
        let g1 = AccountIdentity::from_stable_id(ClientKind::Antigravity, "u1@example.com", Some("u1@example.com"), Some("Pro")).unwrap();

        let mut tracker = AccountCycleTracker::load(&dir, now);
        tracker.observe_quota(ClientKind::Antigravity, Some(&g1), Some((90.0, Some(now + 60_000), None)), Some((88.0, Some(cycle_end), None)), now, now);

        // Previous-week unattributed step MUST NOT appear in current-cycle unattributed or be claimed.
        assert!(tracker.observe_step(ClientKind::Antigravity, "prev-week", 1, None, 10_000, 90_000, 5_000, Some(1.0), cycle_start - 3_600_000, now));
        // Current-week unattributed step before confirmation (same calendar day).
        assert!(tracker.observe_step(ClientKind::Antigravity, "cur-week", 2, None, 2_000, 18_000, 1_000, Some(0.25), now - 60_000, now));
        // Live step after confirmation -> attributed directly to g1.
        assert!(tracker.observe_step(ClientKind::Antigravity, "cur-week", 3, None, 500, 4_500, 200, Some(0.05), now + 10_000, now + 10_000));

        let v1 = tracker.view(now + 10_000);
        assert_eq!(v1.antigravity.active.as_ref().unwrap().totals.total_tokens, 5_200);
        // Only the 21,000 from current week is in unattributed / claimable (previous week's 105,000 is excluded!).
        assert_eq!(v1.antigravity.claimable_unattributed.unwrap().total_tokens, 21_000);
        assert_eq!(v1.antigravity.combined_totals.total_tokens, 26_200);

        // Explicit user-confirmed claim merges current-cycle unattributed into g1 (both cycle & daily totals!).
        let claimed = tracker.claim_current_cycle_unattributed(ClientKind::Antigravity, now + 20_000).unwrap();
        assert_eq!(claimed.total_tokens, 21_000);
        assert_eq!(claimed.uncached_input, 2_000);
        assert_eq!(claimed.output_tokens, 1_000);
        assert!((claimed.cost().unwrap() - 0.25).abs() < 1e-9);

        // Second claim is a no-op (idempotent).
        assert!(tracker.claim_current_cycle_unattributed(ClientKind::Antigravity, now + 25_000).is_none());

        let v2 = tracker.view(now + 25_000);
        let active2 = v2.antigravity.active.as_ref().unwrap();
        assert_eq!(active2.totals.total_tokens, 26_200);
        assert_eq!(active2.today_totals.total_tokens, 26_200);
        assert!((active2.totals.cost().unwrap() - 0.30).abs() < 1e-9);
        assert!((active2.today_totals.cost().unwrap() - 0.30).abs() < 1e-9);
        assert_eq!(v2.antigravity.claimable_unattributed, None);
        assert_eq!(v2.antigravity.combined_totals.total_tokens, 26_200);

        // Persisted state survives restart with claimed totals intact.
        let reloaded = AccountCycleTracker::load(&dir, now + 30_000);
        let v3 = reloaded.view(now + 30_000);
        assert_eq!(v3.antigravity.active.as_ref().unwrap().totals.total_tokens, 26_200);
        assert_eq!(v3.antigravity.claimable_unattributed, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backfill_prices_antigravity_history_without_changing_ownership() {
        let dir = temp_dir("backfill");
        let now = 1_798_000_000_000i64;
        let cycle_end = now + 5 * 24 * 3_600_000;
        let g1 = AccountIdentity::from_stable_id(ClientKind::Antigravity, "u1@example.com", Some("u1@example.com"), Some("Pro")).unwrap();
        let mut tracker = AccountCycleTracker::load(&dir, now);
        tracker.observe_quota(ClientKind::Antigravity, Some(&g1), Some((90.0, Some(now + 60_000), None)), Some((88.0, Some(cycle_end), None)), now, now);
        // Simulate pre-pricing records: 1 unattributed step before confirmation, 1 attributed step after.
        assert!(tracker.observe_step(ClientKind::Antigravity, "s1", 1, None, 100_000, 900_000, 10_000, None, now - 120_000, now));
        assert!(tracker.observe_step(ClientKind::Antigravity, "s1", 2, None, 200_000, 800_000, 20_000, None, now + 5_000, now + 5_000));
        assert!(tracker.has_unpriced_client_totals(ClientKind::Antigravity));
        assert_eq!(tracker.view(now + 6_000).antigravity.active.unwrap().totals.cost(), None);

        let steps = vec![
            (now - 120_000, 1_010_000, 0.585),
            (now + 5_000, 1_020_000, 1.020),
        ];
        assert!(tracker.backfill_client_costs(ClientKind::Antigravity, &steps, now + 10_000));
        assert!(!tracker.has_unpriced_client_totals(ClientKind::Antigravity));
        let v = tracker.view(now + 10_000);
        let active = v.antigravity.active.as_ref().unwrap();
        assert_eq!(active.totals.total_tokens, 1_020_000); // Ownership & tokens untouched
        assert!((active.totals.cost().unwrap() - 1.020).abs() < 1e-6);
        assert!((active.today_totals.cost().unwrap() - 1.020).abs() < 1e-6);
        let unattr = v.antigravity.accounts.iter().find(|a| a.unattributed).unwrap();
        assert_eq!(unattr.totals.total_tokens, 1_010_000);
        assert!((unattr.totals.cost().unwrap() - 0.585).abs() < 1e-6);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_v5_to_v6_without_data_loss() {
        let dir = temp_dir("v5-v6");
        let now = 1_798_000_000_000i64;
        let end = now + 3 * 24 * 3_600_000;
        let codex = AccountIdentity::from_stable_id(ClientKind::Codex, "c", Some("c@example.com"), Some("plus")).unwrap();
        let mut tracker = AccountCycleTracker::load(&dir, now);
        tracker.observe_quota(ClientKind::Codex, Some(&codex), Some((50.0, Some(now + 60_000), None)), Some((40.0, Some(end), None)), now, now);
        tracker.observe_quota(ClientKind::Antigravity, AccountIdentity::from_stable_id(ClientKind::Antigravity, "g", None, None).as_ref(), None, Some((80.0, Some(end), None)), now, now);
        assert!(tracker.observe_step(ClientKind::Antigravity, "s", 1, None, 100, 200, 30, Some(0.5), now + 1000, now + 1000));
        tracker.save(now + 2000);
        // Turn the saved document into what 4.7.2-local.2 wrote.
        let path = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|e| e == "json")).unwrap();
        let mut doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["version"], 6);
        doc["version"] = serde_json::json!(5);
        doc.as_object_mut().unwrap().remove("active_claude");
        std::fs::write(&path, doc.to_string()).unwrap();

        let mut reloaded = AccountCycleTracker::load(&dir, now + 3000);
        let (before, after) = (tracker.view(now + 3000), reloaded.view(now + 3000));
        assert_eq!(after.codex.active.as_ref().unwrap().label, before.codex.active.as_ref().unwrap().label);
        assert_eq!(after.antigravity.active.as_ref().unwrap().totals, before.antigravity.active.as_ref().unwrap().totals);
        assert_eq!(after.antigravity.active.as_ref().unwrap().totals.total_tokens, 330);
        assert!(after.claude.active.is_none() && after.claude.accounts.is_empty());
        // The third slot is independent of the other two.
        let claude = AccountIdentity::from_stable_id(ClientKind::ClaudeCode, "u", Some("u@example.com"), Some("claude_max")).unwrap();
        assert!(reloaded.observe_identity(ClientKind::ClaudeCode, &claude, now + 4000));
        reloaded.save(now + 5000);
        let view = AccountCycleTracker::load(&dir, now + 6000).view(now + 6000);
        assert_eq!(view.claude.active.unwrap().label, "u***@example.com (Max)");
        assert!(view.codex.active.is_some() && view.antigravity.active.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_usage_rolls_over_seven_days_until_a_reset_is_known() {
        let dir = temp_dir("claude-week");
        let now = 1_798_000_000_000i64;
        let day = 24 * 3_600_000;
        let who = AccountIdentity::from_stable_id(ClientKind::ClaudeCode, "u", None, None).unwrap();
        let mut tracker = AccountCycleTracker::load(&dir, now);
        tracker.observe_identity(ClientKind::ClaudeCode, &who, now);
        let credit = |tracker: &mut AccountCycleTracker, session: &str, at: i64, tokens: i64| {
            tracker.observe_response(ClientKind::ClaudeCode, session, Some(&who), tokens, 0, 0, Some(1.0), at, now)
        };
        assert!(credit(&mut tracker, "claude:a", now - 6 * day, 100));
        assert!(credit(&mut tracker, "claude:a", now - 2 * day, 20));
        assert!(credit(&mut tracker, "claude:b", now - 1000, 3));
        let active = tracker.view(now).claude.active.unwrap();
        assert_eq!((active.totals.total_tokens, active.cycle_end_ms), (123, None));
        assert_eq!(active.totals.cost(), Some(3.0));
        assert_eq!(tracker.view(now + 2 * day).claude.active.unwrap().totals.total_tokens, 23);
        // The first report files the waiting usage into the right weeks.
        let reset = now + 3 * day;
        tracker.observe_quota(ClientKind::ClaudeCode, Some(&who), None, Some((60.0, Some(reset), None)), now, now);
        let active = tracker.view(now).claude.active.unwrap();
        assert_eq!((active.totals.total_tokens, active.cycle_start_ms, active.cycle_end_ms), (23, Some(reset - WEEK_MS), Some(reset)));
        // Nothing reported for days: the window still moves on.
        let later = reset + day;
        let active = tracker.view(later).claude.active.unwrap();
        assert_eq!((active.totals.total_tokens, active.cycle_end_ms), (0, Some(reset + WEEK_MS)));
        assert!(credit(&mut tracker, "claude:b", later, 7));
        assert_eq!(tracker.view(later).claude.active.unwrap().totals.total_tokens, 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn overlapping_reset_prioritizes_current_cycle_and_resyncs_cleanly() {
        let dir = temp_dir("overlap-resync");
        let now = 1_798_517_000_000i64;
        let old_reset = now + 6 * 86_400_000;
        let shifted_reset = old_reset + 23 * 3_600_000;
        let new_start = shifted_reset - WEEK_MS;
        let acc = AccountIdentity::from_stable_id(ClientKind::Codex, "shift-user", Some("u@example.com"), Some("Plus")).unwrap();

        let mut tracker = AccountCycleTracker::load(&dir, now);
        tracker.observe_quota(
            ClientKind::Codex,
            Some(&acc),
            Some((50.0, Some(now + 3_600_000), None)),
            Some((90.0, Some(old_reset), None)),
            now - 10_000,
            now - 10_000,
        );
        tracker.observe_cumulative(
            ClientKind::Codex,
            "codex:s1",
            Some(&acc),
            SessionCounters { total_input: 1000, total_cached: 800, total_output: 200, total_tokens: 1200, ..Default::default() },
            new_start + 60_000,
            now - 5_000,
            |_, _, _, _| Some(0.5),
        );
        tracker.observe_quota(
            ClientKind::Codex,
            Some(&acc),
            Some((50.0, Some(now + 3_600_000), None)),
            Some((84.0, Some(shifted_reset), None)),
            now,
            now,
        );
        assert!(tracker.has_overlapping_cycles(ClientKind::Codex));

        tracker.observe_cumulative(
            ClientKind::Codex,
            "codex:s2",
            Some(&acc),
            SessionCounters { total_input: 500, total_cached: 400, total_output: 100, total_tokens: 600, ..Default::default() },
            now,
            now,
            |_, _, _, _| Some(0.25),
        );
        assert_eq!(tracker.view(now).codex.active.unwrap().totals.total_tokens, 600);

        assert!(tracker.reset_client_for_resync(ClientKind::Codex, now));
        assert!(!tracker.has_overlapping_cycles(ClientKind::Codex));
        assert!(tracker.watermark("codex:s1").is_none());

        tracker.observe_cumulative(
            ClientKind::Codex,
            "codex:s1",
            Some(&acc),
            SessionCounters { total_input: 1000, total_cached: 800, total_output: 200, total_tokens: 1200, ..Default::default() },
            new_start + 60_000,
            now,
            |_, _, _, _| Some(0.5),
        );
        let view = tracker.view(now);
        let active = view.codex.active.unwrap();
        assert_eq!(active.totals.total_tokens, 1200);
        let day = crate::util::time::local_day_key(new_start + 60_000);
        assert_eq!(sum_daily_range(&active.daily_totals, &day, &day).total_tokens, 1200);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
