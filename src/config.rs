//! Minimal JSON configuration for Agent Quota HUD.

use crate::paths::HudPaths;
use crate::util::{fsx, time};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DockEdge {
    /// Docked to the top edge of the monitor work area.
    #[default]
    Top,
    /// Docked to the right edge of the monitor work area.
    Right,
}

impl DockEdge {
    pub fn label(self) -> &'static str {
        match self {
            DockEdge::Top => "顶部",
            DockEdge::Right => "右侧",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeriodMode {
    /// Client-reported weekly quota reset window (default).
    #[default]
    QuotaCycle,
    /// Local calendar week (Monday 00:00 through today).
    CalendarWeek,
    /// User-selected inclusive date interval (`custom_start..=custom_end`).
    CustomRange,
}

impl PeriodMode {
    pub fn next(self) -> Self {
        match self {
            PeriodMode::QuotaCycle => PeriodMode::CalendarWeek,
            PeriodMode::CalendarWeek => PeriodMode::CustomRange,
            PeriodMode::CustomRange => PeriodMode::QuotaCycle,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            PeriodMode::QuotaCycle => "周额度区间",
            PeriodMode::CalendarWeek => "本周日期区间",
            PeriodMode::CustomRange => "自定义日期区间",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Physical-pixel X coordinate of the L1 anchor card (None = bottom-right / top-right default).
    pub pos_x: Option<i32>,
    /// Physical-pixel Y coordinate of the L1 anchor card.
    pub pos_y: Option<i32>,
    /// Prevent accidental dragging of the L1 card.
    pub lock_position: bool,
    /// Auto-hide into a thin edge sensor strip when docked to top or right edge (RDP-style).
    pub auto_hide: bool,
    /// Which screen edge auto-hide is docked to (`top` or `right`).
    pub auto_hide_edge: DockEdge,
    /// Hover delay (ms) on the edge sensor strip before sliding out.
    pub auto_hide_expand_delay_ms: u64,
    /// Delay (ms) after leaving L1 card before sliding back into the screen edge.
    pub auto_hide_collapse_delay_ms: u64,
    /// Keep the HUD above ordinary windows.
    pub always_on_top: bool,
    /// Show the subtle 4px status dot beside each client icon in L1.
    pub show_l1_status_dot: bool,
    /// Which period to display in the L2 period summary card.
    pub period_mode: PeriodMode,
    /// Inclusive start date (`YYYY-MM-DD`) when `period_mode == CustomRange`.
    pub custom_start: String,
    /// Inclusive end date (`YYYY-MM-DD`) when `period_mode == CustomRange`.
    pub custom_end: String,
    /// Seconds after mouse leave before L3 steps back to L2 (0 = disabled).
    pub l3_auto_collapse_secs: u64,
    /// Seconds after mouse leave before L2 folds back to L1 (0 = disabled).
    pub l2_auto_collapse_secs: u64,
    /// Smooth height & hover transitions.
    pub animations_enabled: bool,
    /// Launch automatically when Windows starts.
    pub start_with_windows: bool,
    /// Window opacity (0.60..=1.00).
    pub opacity: f32,
    /// Active task retention window in minutes.
    pub active_window_minutes: i64,
    /// Keep recently completed tasks visible in L2 for this many seconds.
    pub terminal_hold_seconds: f64,
    /// Seconds a task stays "active" after its last usage update.
    pub active_seconds: f64,
    /// Seconds a task stays "listening" before turning idle.
    pub idle_seconds: f64,
    /// Seconds an error state stays highlighted.
    pub error_hold_seconds: f64,
    /// Completion debounce before marking a turn finished.
    pub completion_grace_seconds: i64,
    /// Optional custom pricing JSON file path (empty = built-in catalog).
    pub pricing_path: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            pos_x: None,
            pos_y: None,
            lock_position: false,
            auto_hide: false,
            auto_hide_edge: DockEdge::Top,
            auto_hide_expand_delay_ms: 150,
            auto_hide_collapse_delay_ms: 600,
            always_on_top: true,
            show_l1_status_dot: true,
            period_mode: PeriodMode::QuotaCycle,
            custom_start: String::new(),
            custom_end: String::new(),
            l3_auto_collapse_secs: 12,
            l2_auto_collapse_secs: 8,
            animations_enabled: true,
            start_with_windows: false,
            opacity: 0.97,
            active_window_minutes: 15,
            terminal_hold_seconds: 300.0,
            active_seconds: 25.0,
            idle_seconds: 90.0,
            error_hold_seconds: 30.0,
            completion_grace_seconds: 2,
            pricing_path: String::new(),
        }
    }
}

impl Config {
    pub fn load(paths: &HudPaths) -> Self {
        let mut cfg = fsx::read_text(&paths.config_path)
            .ok()
            .and_then(|text| serde_json::from_str::<Config>(&text).ok())
            .unwrap_or_default();
        cfg.sanitize();
        if !paths.config_path.exists() {
            cfg.save(paths);
        }
        cfg
    }

    pub fn sanitize(&mut self) {
        self.auto_hide_expand_delay_ms = self.auto_hide_expand_delay_ms.clamp(40, 2000);
        self.auto_hide_collapse_delay_ms = self.auto_hide_collapse_delay_ms.clamp(150, 5000);
        self.l3_auto_collapse_secs = self.l3_auto_collapse_secs.min(300);
        self.l2_auto_collapse_secs = self.l2_auto_collapse_secs.min(300);
        self.opacity = if self.opacity.is_finite() { self.opacity.clamp(0.60, 1.0) } else { 0.96 };
        self.active_window_minutes = self.active_window_minutes.clamp(1, 240);
        self.terminal_hold_seconds = if self.terminal_hold_seconds.is_finite() {
            self.terminal_hold_seconds.clamp(5.0, 3600.0)
        } else {
            300.0
        };
        self.active_seconds = self.active_seconds.clamp(5.0, 300.0);
        self.idle_seconds = self.idle_seconds.clamp(self.active_seconds, 600.0);
        self.error_hold_seconds = self.error_hold_seconds.clamp(5.0, 120.0);
        self.completion_grace_seconds = self.completion_grace_seconds.clamp(0, 30);
        if time::parse_day_key(&self.custom_start).is_none() {
            self.custom_start.clear();
        }
        if time::parse_day_key(&self.custom_end).is_none() {
            self.custom_end.clear();
        }
        if !self.custom_start.is_empty() && !self.custom_end.is_empty() && self.custom_start > self.custom_end {
            std::mem::swap(&mut self.custom_start, &mut self.custom_end);
        }
    }

    pub fn resolved_custom_range(&self, now: i64) -> (String, String) {
        let today = time::local_day_key(now);
        let end = if time::parse_day_key(&self.custom_end).is_some() {
            self.custom_end.clone()
        } else {
            today.clone()
        };
        let start = if time::parse_day_key(&self.custom_start).is_some() {
            self.custom_start.clone()
        } else {
            time::shift_day_key(&end, -6).unwrap_or_else(|| end.clone())
        };
        if start <= end { (start, end) } else { (end, start) }
    }

    pub fn save(&self, paths: &HudPaths) {
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = fsx::write_atomic(&paths.config_path, text.as_bytes());
        }
    }
}
