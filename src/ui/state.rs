//! Pure UI state machine for the three-tier progressive HUD:
//! L1 (Minimal Quota Card) -> L2 (Overview + Task Summary) -> L3 (Single Task Detail)
//! with step-by-step auto-collapse (L3 -> L2 -> L1), layered pinning, and debounced
//! activity-based client ordering.

use crate::config::Config;
use crate::engine::{Source, TaskView, View};

const ORDER_DEBOUNCE_MS: i64 = 5_000;
const FADE_HINT_WINDOW_MS: i64 = 2_500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    All,
    Client(Source),
}

impl Scope {
    pub fn matches(self, source: Source) -> bool {
        match self {
            Scope::All => true,
            Scope::Client(s) => s == source,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Level {
    L1,
    L2 { scope: Scope },
    L3 { scope: Scope, task_key: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PinnedFloor {
    None,
    L2,
    L3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrowDir {
    Down,
    Up,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientActivity {
    Waiting,
    Running,
    Sleeping,
    Idle,
}

impl ClientActivity {
    pub fn rank(self) -> u8 {
        match self {
            ClientActivity::Waiting => 3,
            ClientActivity::Running => 2,
            ClientActivity::Sleeping => 1,
            ClientActivity::Idle => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TickOutcome {
    pub level_changed: bool,
    /// Present during the final `FADE_HINT_WINDOW_MS` before stepping back (`1.0` -> `0.0`).
    pub countdown_fraction: Option<f32>,
}

pub struct HudState {
    pub level: Level,
    pub pinned_floor: PinnedFloor,
    pub grow_dir: GrowDir,
    /// Ordered list of locally configured clients only (0..=3).
    pub client_order: Vec<Source>,
    last_order_change_ms: i64,
    pub hovering: bool,
    pub dragging: bool,
    pub menu_open: bool,
    countdown_start_ms: Option<i64>,
    pub show_completed: bool,
    pub list_scroll: f32,
}

impl Default for HudState {
    fn default() -> Self {
        Self {
            level: Level::L1,
            pinned_floor: PinnedFloor::None,
            grow_dir: GrowDir::Down,
            client_order: Vec::new(),
            last_order_change_ms: i64::MIN / 2,
            hovering: false,
            dragging: false,
            menu_open: false,
            countdown_start_ms: None,
            show_completed: false,
            list_scroll: 0.0,
        }
    }
}

impl HudState {
    pub fn is_expanded(&self) -> bool {
        !matches!(self.level, Level::L1)
    }

    pub fn is_pinned_at_current(&self) -> bool {
        match self.level {
            Level::L1 => false,
            Level::L2 { .. } => self.pinned_floor >= PinnedFloor::L2,
            Level::L3 { .. } => self.pinned_floor == PinnedFloor::L3,
        }
    }

    pub fn current_scope(&self) -> Scope {
        match &self.level {
            Level::L1 => Scope::All,
            Level::L2 { scope } | Level::L3 { scope, .. } => *scope,
        }
    }

    /// Called when the user clicks a client row on L1.
    pub fn click_l1_client(&mut self, source: Source, preferred_grow: GrowDir) {
        let target = Scope::Client(source);
        match &self.level {
            Level::L1 => {
                self.grow_dir = preferred_grow;
                self.level = Level::L2 { scope: target };
                self.list_scroll = 0.0;
                self.countdown_start_ms = None;
            }
            Level::L2 { scope } if *scope == target => {
                self.collapse_to_l1();
            }
            Level::L2 { .. } | Level::L3 { .. } => {
                self.level = Level::L2 { scope: target };
                if self.pinned_floor == PinnedFloor::L3 {
                    self.pinned_floor = PinnedFloor::None;
                }
                self.list_scroll = 0.0;
                self.countdown_start_ms = None;
            }
        }
    }

    /// Called when the user clicks the L1 expansion handle / blank area.
    pub fn toggle_l1_overview(&mut self, preferred_grow: GrowDir) {
        if self.is_expanded() {
            self.collapse_to_l1();
        } else {
            self.grow_dir = preferred_grow;
            self.level = Level::L2 { scope: Scope::All };
            self.list_scroll = 0.0;
            self.countdown_start_ms = None;
        }
    }

    pub fn select_scope(&mut self, scope: Scope) {
        if matches!(self.level, Level::L2 { .. } | Level::L3 { .. }) {
            self.level = Level::L2 { scope };
            if self.pinned_floor == PinnedFloor::L3 {
                self.pinned_floor = PinnedFloor::None;
            }
            self.list_scroll = 0.0;
            self.countdown_start_ms = None;
        }
    }

    pub fn open_task(&mut self, task_key: String) {
        let scope = self.current_scope();
        self.level = Level::L3 { scope, task_key };
        self.countdown_start_ms = None;
    }

    /// Step back one level (`L3 -> L2`, `L2 -> L1`).
    pub fn step_back(&mut self) {
        match &self.level {
            Level::L1 => {}
            Level::L2 { .. } => self.collapse_to_l1(),
            Level::L3 { scope, .. } => {
                let s = *scope;
                self.level = Level::L2 { scope: s };
                if self.pinned_floor == PinnedFloor::L3 {
                    self.pinned_floor = PinnedFloor::None;
                }
                self.countdown_start_ms = None;
            }
        }
    }

    /// Immediately fold to L1 and clear any view pin.
    pub fn collapse_to_l1(&mut self) {
        self.level = Level::L1;
        self.pinned_floor = PinnedFloor::None;
        self.countdown_start_ms = None;
        self.list_scroll = 0.0;
    }

    /// Layered pin toggle:
    /// - At L2: toggles between `PinnedFloor::L2` and `PinnedFloor::None`.
    /// - At L3: toggles between `PinnedFloor::L3` and `PinnedFloor::None`.
    pub fn toggle_pin(&mut self) {
        match self.level {
            Level::L1 => {}
            Level::L2 { .. } => {
                self.pinned_floor = if self.pinned_floor >= PinnedFloor::L2 {
                    PinnedFloor::None
                } else {
                    PinnedFloor::L2
                };
            }
            Level::L3 { .. } => {
                self.pinned_floor = if self.pinned_floor == PinnedFloor::L3 {
                    PinnedFloor::None
                } else {
                    PinnedFloor::L3
                };
            }
        }
        self.countdown_start_ms = None;
    }

    pub fn set_hover(&mut self, hovering: bool, now_ms: i64) {
        let changed = self.hovering != hovering;
        self.hovering = hovering;
        if hovering {
            self.countdown_start_ms = None;
        } else if (changed || self.countdown_start_ms.is_none())
            && self.should_auto_step_down()
            && !self.dragging
            && !self.menu_open
        {
            self.countdown_start_ms = Some(now_ms);
        }
    }

    pub fn set_dragging(&mut self, dragging: bool, now_ms: i64) {
        self.dragging = dragging;
        if dragging {
            self.countdown_start_ms = None;
        } else if !self.hovering && !self.menu_open && self.should_auto_step_down() {
            self.countdown_start_ms = Some(now_ms);
        }
    }

    pub fn set_menu_open(&mut self, open: bool, now_ms: i64) {
        self.menu_open = open;
        if open {
            self.countdown_start_ms = None;
        } else if !self.hovering && !self.dragging && self.should_auto_step_down() {
            self.countdown_start_ms = Some(now_ms);
        }
    }

    fn should_auto_step_down(&self) -> bool {
        match self.level {
            Level::L1 => false,
            Level::L2 { .. } => self.pinned_floor == PinnedFloor::None,
            Level::L3 { .. } => self.pinned_floor < PinnedFloor::L3,
        }
    }

    fn current_timeout_ms(&self, cfg: &Config) -> Option<i64> {
        let secs = match self.level {
            Level::L1 => return None,
            Level::L2 { .. } => {
                if self.pinned_floor >= PinnedFloor::L2 {
                    return None;
                }
                cfg.l2_auto_collapse_secs
            }
            Level::L3 { .. } => {
                if self.pinned_floor == PinnedFloor::L3 {
                    return None;
                }
                cfg.l3_auto_collapse_secs
            }
        };
        (secs > 0).then_some((secs as i64) * 1000)
    }

    /// Reconciles L3 task existence, configured client membership, and activity-based L1 ordering.
    pub fn sync_with_view(&mut self, view: &View, now_ms: i64) -> bool {
        let mut changed = false;

        // If the task pinned/shown in L3 disappeared, gracefully step back to L2.
        if let Level::L3 { scope, task_key } = &self.level {
            if !view.tasks.iter().any(|t| &t.key == task_key) {
                let s = *scope;
                self.level = Level::L2 { scope: s };
                if self.pinned_floor == PinnedFloor::L3 {
                    self.pinned_floor = PinnedFloor::None;
                }
                self.countdown_start_ms = (!self.hovering && !self.dragging && !self.menu_open && self.should_auto_step_down())
                    .then_some(now_ms);
                changed = true;
            }
        }

        // If a scoped client is no longer configured, fall back to Scope::All.
        if let Level::L2 { scope: Scope::Client(s) } = self.level
            && !view.configured_clients.contains(&s)
        {
            self.level = Level::L2 { scope: Scope::All };
            changed = true;
        }

        let same_set = self.client_order.len() == view.configured_clients.len()
            && self.client_order.iter().all(|s| view.configured_clients.contains(s));
        let desired = rank_clients(view);
        if !same_set {
            // Immediately apply configured membership changes (e.g., startup or newly configured client).
            self.client_order = desired;
            self.last_order_change_ms = now_ms;
            changed = true;
        } else {
            // Freeze L1 row order while hovering, dragging, menu open, or expanded to prevent misclicks.
            let frozen = self.is_expanded() || self.hovering || self.dragging || self.menu_open;
            if !frozen && now_ms.saturating_sub(self.last_order_change_ms) >= ORDER_DEBOUNCE_MS && desired != self.client_order {
                self.client_order = desired;
                self.last_order_change_ms = now_ms;
                changed = true;
            }
        }

        changed
    }

    /// Advances step-by-step auto-collapse (`L3 -> L2 -> L1`).
    /// Focus loss never calls this prematurely; only mouse leave drives the timer.
    pub fn tick(&mut self, now_ms: i64, cfg: &Config) -> TickOutcome {
        if self.hovering || self.dragging || self.menu_open {
            self.countdown_start_ms = None;
            return TickOutcome { level_changed: false, countdown_fraction: None };
        }
        let Some(timeout_ms) = self.current_timeout_ms(cfg) else {
            self.countdown_start_ms = None;
            return TickOutcome { level_changed: false, countdown_fraction: None };
        };
        let start = *self.countdown_start_ms.get_or_insert(now_ms);
        let elapsed = now_ms.saturating_sub(start);
        if elapsed >= timeout_ms {
            match &self.level {
                Level::L3 { scope, .. } => {
                    let s = *scope;
                    self.level = Level::L2 { scope: s };
                    // Immediately arm L2 countdown if not pinned at L2.
                    self.countdown_start_ms = (self.pinned_floor == PinnedFloor::None && cfg.l2_auto_collapse_secs > 0)
                        .then_some(now_ms);
                    return TickOutcome { level_changed: true, countdown_fraction: None };
                }
                Level::L2 { .. } => {
                    self.level = Level::L1;
                    self.countdown_start_ms = None;
                    self.list_scroll = 0.0;
                    return TickOutcome { level_changed: true, countdown_fraction: None };
                }
                Level::L1 => {
                    self.countdown_start_ms = None;
                }
            }
        }
        let remaining = timeout_ms - elapsed;
        let hint_window = FADE_HINT_WINDOW_MS.min(timeout_ms);
        let fraction = (remaining <= hint_window && hint_window > 0)
            .then(|| (remaining as f32 / hint_window as f32).clamp(0.0, 1.0));
        TickOutcome { level_changed: false, countdown_fraction: fraction }
    }

    pub fn needs_timer(&self, cfg: &Config) -> bool {
        self.is_expanded() && (!self.hovering && self.current_timeout_ms(cfg).is_some())
    }
}

pub fn client_activity(view: &View, source: Source) -> ClientActivity {
    let mut best = ClientActivity::Idle;
    for t in view.tasks.iter().filter(|t| t.source == source) {
        let cur = match t.status {
            "waiting" => ClientActivity::Waiting,
            "active" | "listening" => ClientActivity::Running,
            "sleeping" => ClientActivity::Sleeping,
            _ => ClientActivity::Idle,
        };
        if cur.rank() > best.rank() {
            best = cur;
        }
    }
    best
}

pub fn rank_clients(view: &View) -> Vec<Source> {
    let mut items: Vec<Source> = view.configured_clients.clone();
    let default_idx = |s: Source| match s {
        Source::Codex => 0usize,
        Source::Antigravity => 1,
        Source::ClaudeCode => 2,
    };
    let last_active = |s: Source| -> i64 {
        view.tasks
            .iter()
            .filter(|t| t.source == s)
            .map(|t| t.last_activity_at.max(t.last_usage_at))
            .max()
            .unwrap_or(0)
    };
    items.sort_by(|a, b| {
        let ra = client_activity(view, *a).rank();
        let rb = client_activity(view, *b).rank();
        rb.cmp(&ra)
            .then_with(|| last_active(*b).cmp(&last_active(*a)))
            .then_with(|| default_idx(*a).cmp(&default_idx(*b)))
    });
    items
}

pub fn sorted_tasks<'a>(view: &'a View, scope: Scope, include_completed: bool) -> (Vec<&'a TaskView>, usize) {
    let mut active = Vec::new();
    let mut completed = Vec::new();
    for t in view.tasks.iter().filter(|t| scope.matches(t.source)) {
        if matches!(t.status, "completed" | "aborted" | "idle") {
            completed.push(t);
        } else {
            active.push(t);
        }
    }
    let rank = |s: &str| match s {
        "waiting" => 5u8,
        "active" => 4,
        "listening" => 3,
        "sleeping" => 2,
        "error" | "aborted" => 1,
        _ => 0,
    };
    let cmp = |a: &&TaskView, b: &&TaskView| {
        rank(b.status)
            .cmp(&rank(a.status))
            .then_with(|| b.last_activity_at.cmp(&a.last_activity_at))
            .then_with(|| a.number.cmp(&b.number))
    };
    active.sort_by(cmp);
    completed.sort_by(cmp);
    let completed_count = completed.len();
    if include_completed {
        active.extend(completed);
    }
    (active, completed_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_task(key: &str, source: Source, status: &'static str, at: i64) -> TaskView {
        TaskView {
            key: key.into(),
            number: 1,
            source,
            client: "cli",
            session_id: key.into(),
            title: key.into(),
            workspace: "demo".into(),
            started_at: at - 10_000,
            last_activity_at: at,
            last_usage_at: at,
            waiting_since: if status == "waiting" { at } else { crate::util::time::MIN },
            status,
            sleep_until: None,
            snapshot: None,
        }
    }

    #[test]
    fn step_by_step_auto_collapse_l3_to_l2_to_l1() {
        let mut cfg = Config::default();
        cfg.l3_auto_collapse_secs = 12;
        cfg.l2_auto_collapse_secs = 8;

        let mut st = HudState::default();
        st.toggle_l1_overview(GrowDir::Down);
        st.open_task("t1".into());
        assert_eq!(st.level, Level::L3 { scope: Scope::All, task_key: "t1".into() });

        // Hover keeps it alive forever.
        st.set_hover(true, 1_000);
        assert!(!st.tick(100_000, &cfg).level_changed);

        // Leave starts L3 -> L2 timer (12s).
        st.set_hover(false, 100_000);
        let mid = st.tick(109_000, &cfg);
        assert!(!mid.level_changed);
        assert!(mid.countdown_fraction.is_none());

        // Inside final 2.5s shows fade hint.
        let hint = st.tick(110_500, &cfg);
        assert!(!hint.level_changed);
        assert!(hint.countdown_fraction.is_some());

        // At 12s steps back from L3 -> L2 (NOT straight to L1).
        let step1 = st.tick(112_000, &cfg);
        assert!(step1.level_changed);
        assert_eq!(st.level, Level::L2 { scope: Scope::All });

        // Still outside: 7s later still in L2 (inside fade hint).
        let mid2 = st.tick(119_000, &cfg);
        assert!(!mid2.level_changed);
        assert!(mid2.countdown_fraction.is_some());

        // At +8s steps back from L2 -> L1.
        let step2 = st.tick(120_000, &cfg);
        assert!(step2.level_changed);
        assert_eq!(st.level, Level::L1);
    }

    #[test]
    fn layered_pin_holds_l2_when_stepping_back_from_l3() {
        let mut cfg = Config::default();
        cfg.l3_auto_collapse_secs = 10;
        cfg.l2_auto_collapse_secs = 5;

        let mut st = HudState::default();
        st.toggle_l1_overview(GrowDir::Down);
        st.toggle_pin();
        assert_eq!(st.pinned_floor, PinnedFloor::L2);

        // Drill into L3 without pinning L3.
        st.set_hover(true, 9_000);
        st.open_task("t1".into());
        st.set_hover(false, 10_000);
        assert!(st.tick(20_000, &cfg).level_changed);
        assert_eq!(st.level, Level::L2 { scope: Scope::All });

        // Stays in L2 indefinitely because pinned_floor == L2.
        assert!(!st.tick(999_000, &cfg).level_changed);
        assert_eq!(st.level, Level::L2 { scope: Scope::All });

        // Pinning at L3 holds L3 indefinitely.
        st.open_task("t1".into());
        st.toggle_pin();
        assert_eq!(st.pinned_floor, PinnedFloor::L3);
        st.set_hover(false, 1_000_000);
        assert!(!st.tick(2_000_000, &cfg).level_changed);
        assert!(matches!(st.level, Level::L3 { .. }));
    }

    #[test]
    fn activity_ordering_prioritizes_waiting_then_running_and_freezes_on_hover() {
        let mut st = HudState::default();
        st.client_order = vec![Source::Codex, Source::Antigravity, Source::ClaudeCode];
        let view = View {
            configured_clients: vec![Source::Codex, Source::Antigravity, Source::ClaudeCode],
            tasks: vec![
                sample_task("a", Source::ClaudeCode, "waiting", 100),
                sample_task("b", Source::Antigravity, "active", 200),
            ],
            ..Default::default()
        };
        st.set_hover(true, 10_000);
        // Frozen while hovering -> order unchanged.
        assert!(!st.sync_with_view(&view, 10_000));
        assert_eq!(st.client_order, vec![Source::Codex, Source::Antigravity, Source::ClaudeCode]);

        // Unhover -> reorders: Claude (waiting) > Antigravity (running) > Codex (idle).
        st.set_hover(false, 10_100);
        assert!(st.sync_with_view(&view, 10_100));
        assert_eq!(st.client_order, vec![Source::ClaudeCode, Source::Antigravity, Source::Codex]);

        // Unconfigured clients are omitted immediately.
        let subset = View {
            configured_clients: vec![Source::Codex, Source::Antigravity],
            tasks: vec![sample_task("b", Source::Antigravity, "active", 200)],
            ..Default::default()
        };
        assert!(st.sync_with_view(&subset, 10_200));
        assert_eq!(st.client_order, vec![Source::Antigravity, Source::Codex]);
    }
}
