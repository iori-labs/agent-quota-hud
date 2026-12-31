//! Frost (light frosted-white) element trees for L1 (Minimal Quota Card),
//! L2 (Overview + Task Summary), and L3 (Single Task Detail) in one anchored column.
//! Only locally configured clients are displayed; typography follows the 14pt readable scale.

use super::color::Color;
use super::finish::Finish;
use super::gfx::FontKey;
use super::layout::{Align, El, HoverStyle, IconFit, Len, Paint, Th};
use super::state::{ClientActivity, GrowDir, HudState, Level, Scope, client_activity, sorted_tasks};
use crate::config::{Config, DockEdge, PeriodMode};
use crate::engine::account_stats::{AccountSummaryView, ClientStatsView, CycleTotals, sum_daily_range};
use crate::engine::{Source, TaskView, View};
use crate::format;
use crate::util::time;
use std::collections::{BTreeMap, HashMap};

pub const UI_FAMILY: &str = "Segoe UI Variable Text, Microsoft YaHei UI";
pub const CARD_WIDTH: f32 = 424.0;
pub const SHADOW_INSET: f32 = 16.0;
pub const MAX_VISIBLE_TASKS: usize = 6;

const ICON_CODEX: &str = include_str!("../../resources/icons/codex.path");
const ICON_ANTIGRAVITY: &str = include_str!("../../resources/icons/antigravity.path");
const ICON_CLAUDE: &str = include_str!("../../resources/icons/claude.path");
const ICON_PIN: &str = "M4.5,1.8 L9.5,1.8 L8.7,5.4 L10.8,7.4 L10.8,8.5 L7.5,8.5 L7.5,12.2 L6.5,12.2 L6.5,8.5 L3.2,8.5 L3.2,7.4 L5.3,5.4 Z";
const ICON_REFRESH: &str = "M10.8,5.2 A4.3,4.3 0 1,0 10.6,8.6 M10.8,2.2 L10.8,5.3 L7.7,5.3";
const ICON_COLLAPSE: &str = "M3.0,8.5 L7.0,4.5 L11.0,8.5";
const ICON_EXPAND_UP: &str = "M3.0,5.5 L7.0,9.5 L11.0,5.5";
const ICON_BACK: &str = "M8.8,2.8 L4.6,7.0 L8.8,11.2";
const ICON_CHEVRON_R: &str = "M5.2,3.2 L8.8,7.0 L5.2,10.8";
const ICON_OPEN_EXT: &str = "M2.2,4.8 L2.2,11.4 L8.8,11.4 M6.0,2.2 L11.4,2.2 L11.4,7.6 M11.0,2.6 L5.4,8.2";
const ICON_HIDE: &str = "M3.2,3.2 L10.8,10.8 M10.8,3.2 L3.2,10.8";
const ICON_DOCK_TOP_HIDE: &str = "M2.2,2.4 L11.8,2.4 M7.0,11.6 L7.0,4.6 M4.2,7.2 L7.0,4.4 L9.8,7.2";
const ICON_DOCK_TOP_PIN: &str = "M2.2,2.4 L11.8,2.4 M7.0,4.4 L7.0,11.4 M4.2,8.8 L7.0,11.6 L9.8,8.8";
const ICON_DOCK_RIGHT_HIDE: &str = "M11.6,2.2 L11.6,11.8 M2.4,7.0 L9.4,7.0 M6.8,4.2 L9.6,7.0 L6.8,9.8";
const ICON_DOCK_RIGHT_PIN: &str = "M11.6,2.2 L11.6,11.8 M9.6,7.0 L2.6,7.0 M5.2,4.2 L2.4,7.0 L5.2,9.8";

// Hit-test element IDs
pub const ID_SHELL: u32 = 1;
pub const ID_L1_HANDLE: u32 = 2;
pub const ID_DRAG_GRIP: u32 = 3;
pub const ID_BTN_AUTO_HIDE: u32 = 4;
pub const ID_L1_CODEX: u32 = 10;
pub const ID_L1_ANTIGRAVITY: u32 = 11;
pub const ID_L1_CLAUDE: u32 = 12;

pub const ID_SCOPE_ALL: u32 = 20;
pub const ID_SCOPE_CODEX: u32 = 21;
pub const ID_SCOPE_ANTIGRAVITY: u32 = 22;
pub const ID_SCOPE_CLAUDE: u32 = 23;

pub const ID_BTN_PIN: u32 = 30;
pub const ID_BTN_REFRESH: u32 = 31;
pub const ID_BTN_COLLAPSE: u32 = 32;
pub const ID_BTN_BACK: u32 = 33;
pub const ID_BTN_TOGGLE_COMPLETED: u32 = 34;
pub const ID_BTN_L3_OPEN: u32 = 35;
pub const ID_BTN_L3_DISMISS: u32 = 36;
pub const ID_BTN_CLAIM_UNATTR: u32 = 37;

pub const ID_BTN_PERIOD_CYCLE: u32 = 40;
pub const ID_BTN_RANGE_START_PREV: u32 = 41;
pub const ID_BTN_RANGE_START_NEXT: u32 = 42;
pub const ID_BTN_RANGE_END_PREV: u32 = 43;
pub const ID_BTN_RANGE_END_NEXT: u32 = 44;
pub const ID_BTN_RANGE_7D: u32 = 45;
pub const ID_BTN_RANGE_30D: u32 = 46;

pub const ID_TASK_ROW_BASE: u32 = 1000;

// Frost light theme palette (after Agent Monitor HUD's Frost preset)
fn bg_card() -> Color { Color::argb(246, 247, 248, 250) }
fn bg_sub() -> Color { Color::argb(235, 255, 255, 255) }
fn bg_metric() -> Color { Color::argb(235, 243, 245, 249) }
fn bg_pill() -> Color { Color::argb(245, 255, 255, 255) }
fn bg_hover() -> Color { Color::argb(18, 17, 24, 39) }
fn bg_pressed() -> Color { Color::argb(32, 17, 24, 39) }
fn stroke_card() -> Color { Color::argb(46, 17, 24, 39) }
fn stroke_subtle() -> Color { Color::argb(24, 17, 24, 39) }
fn divider_color() -> Color { Color::argb(24, 17, 24, 39) }

fn text_primary() -> Color { Color::argb(255, 17, 24, 39) }
fn text_secondary() -> Color { Color::argb(255, 71, 84, 103) }
fn text_muted() -> Color { Color::argb(255, 102, 112, 133) }
fn track_bg() -> Color { Color::argb(26, 17, 24, 39) }

fn color_accent() -> Color { Color::argb(255, 10, 132, 255) }
fn color_healthy() -> Color { Color::argb(255, 18, 183, 106) }
fn color_warn() -> Color { Color::argb(255, 220, 104, 3) }
fn color_critical() -> Color { Color::argb(255, 217, 45, 32) }
fn color_sleep() -> Color { Color::argb(255, 79, 70, 229) }
fn color_pin_active() -> Color { Color::argb(255, 10, 132, 255) }

pub fn source_color(source: Source) -> Color {
    match source {
        Source::Codex => Color::argb(255, 17, 24, 39),
        Source::Antigravity => Color::argb(255, 37, 99, 235),
        Source::ClaudeCode => Color::argb(255, 217, 107, 67),
    }
}

fn source_icon_path(source: Source) -> &'static str {
    match source {
        Source::Codex => ICON_CODEX,
        Source::Antigravity => ICON_ANTIGRAVITY,
        Source::ClaudeCode => ICON_CLAUDE,
    }
}

fn source_l1_id(source: Source) -> u32 {
    match source {
        Source::Codex => ID_L1_CODEX,
        Source::Antigravity => ID_L1_ANTIGRAVITY,
        Source::ClaudeCode => ID_L1_CLAUDE,
    }
}

fn source_scope_id(source: Source) -> u32 {
    match source {
        Source::Codex => ID_SCOPE_CODEX,
        Source::Antigravity => ID_SCOPE_ANTIGRAVITY,
        Source::ClaudeCode => ID_SCOPE_CLAUDE,
    }
}

fn font(size: f64, weight: u16) -> FontKey {
    FontKey {
        family: UI_FAMILY.to_string(),
        size_x100: (size * 100.0).round() as u32,
        weight,
        wrap: false,
        trim: false,
        center: false,
    }
}

fn font_trim(size: f64, weight: u16) -> FontKey {
    FontKey { trim: true, ..font(size, weight) }
}

fn font_wrap(size: f64, weight: u16) -> FontKey {
    FontKey { wrap: true, ..font(size, weight) }
}

fn hover_row() -> HoverStyle {
    HoverStyle {
        bg: Paint::Solid(bg_hover()),
        stroke: Paint::Solid(Color::argb(40, 17, 24, 39)),
        pressed_bg: Paint::Solid(bg_pressed()),
        pressed_opacity: 0.96,
    }
}

fn hover_btn() -> HoverStyle {
    HoverStyle {
        bg: Paint::Solid(bg_hover()),
        stroke: Paint::None,
        pressed_bg: Paint::Solid(bg_pressed()),
        pressed_opacity: 0.94,
    }
}

fn quota_color(remaining: Option<f64>, stale: bool) -> Color {
    if stale {
        return text_muted();
    }
    match remaining {
        Some(v) if v < 15.0 => color_critical(),
        Some(v) if v < 35.0 => color_warn(),
        Some(_) => color_healthy(),
        None => text_muted(),
    }
}

fn status_color(status: &str) -> Color {
    match status {
        "waiting" => color_warn(),
        "active" | "listening" => color_healthy(),
        "sleeping" => color_sleep(),
        "aborted" | "error" => color_critical(),
        _ => text_muted(),
    }
}

fn status_label(status: &str) -> &'static str {
    match status {
        "waiting" => "等待确认",
        "active" => "运行中",
        "listening" => "监听中",
        "sleeping" => "休眠中",
        "completed" => "已完成",
        "aborted" => "已中断",
        "error" => "异常",
        "paused" => "已暂停",
        _ => "空闲",
    }
}

fn client_label(t: &TaskView) -> &'static str {
    match t.client {
        "desktop" => "Codex Desktop",
        "vscode" => "Codex VS Code",
        "cli" => "Codex CLI",
        "antigravity-desktop" => "Antigravity",
        "claude-code" => "Claude Code",
        _ => t.source.display_name(),
    }
}

#[derive(Clone, Copy)]
struct QuotaPair {
    five_h: Option<f64>,
    five_h_reset: Option<i64>,
    weekly: Option<f64>,
    weekly_reset: Option<i64>,
    stale: bool,
}

fn extract_quota(view: &View, source: Source, now: i64) -> QuotaPair {
    let stats = client_stats(view, source);
    let active = stats.active.as_ref();

    match source {
        Source::Codex => {
            if let Some(live) = view.account.codex {
                let five = live.windows.iter().flatten().find(|w| w.minutes == Some(crate::engine::quota::FIVE_HOURS));
                let week = live.windows.iter().flatten().find(|w| w.minutes == Some(crate::engine::quota::WEEK));
                return QuotaPair {
                    five_h: five.map(|w| w.remaining),
                    five_h_reset: five.and_then(|w| w.reset_at),
                    weekly: week.map(|w| w.remaining),
                    weekly_reset: week.and_then(|w| w.reset_at),
                    stale: false,
                };
            }
        }
        Source::Antigravity => {
            if let Some(live) = view.account.antigravity {
                return QuotaPair {
                    five_h: live.five_hour.map(|w| w.remaining),
                    five_h_reset: live.five_hour.and_then(|w| w.reset_at),
                    weekly: live.weekly.map(|w| w.remaining),
                    weekly_reset: live.weekly.and_then(|w| w.reset_at),
                    stale: false,
                };
            }
        }
        Source::ClaudeCode => {
            if let Some(live) = view.account.claude {
                return QuotaPair {
                    five_h: live.five_hour.map(|w| w.remaining),
                    five_h_reset: live.five_hour.and_then(|w| w.reset_at),
                    weekly: live.weekly.map(|w| w.remaining),
                    weekly_reset: live.weekly.and_then(|w| w.reset_at),
                    stale: false,
                };
            }
        }
    }

    if let Some(a) = active {
        let five_ok = !a.five_hour_expired && a.five_hour_reset_at.is_none_or(|at| at > now);
        let week_ok = !a.weekly_expired && a.weekly_reset_at.is_none_or(|at| at > now);
        QuotaPair {
            five_h: five_ok.then_some(a.five_hour_remaining).flatten(),
            five_h_reset: five_ok.then_some(a.five_hour_reset_at).flatten(),
            weekly: week_ok.then_some(a.weekly_remaining).flatten(),
            weekly_reset: week_ok.then_some(a.weekly_reset_at).flatten(),
            stale: a.quota_stale,
        }
    } else {
        QuotaPair { five_h: None, five_h_reset: None, weekly: None, weekly_reset: None, stale: true }
    }
}

fn client_stats(view: &View, source: Source) -> &ClientStatsView {
    match source {
        Source::Codex => &view.account_stats.codex,
        Source::Antigravity => &view.account_stats.antigravity,
        Source::ClaudeCode => &view.account_stats.claude,
    }
}

pub struct BuiltHud {
    pub root: El,
    pub task_row_keys: HashMap<u32, String>,
    pub l2_max_scroll: usize,
}

pub fn build(
    view: &View,
    state: &HudState,
    cfg: &Config,
    now: i64,
    countdown_fraction: Option<f32>,
    dock_button: Option<(DockEdge, bool)>,
) -> BuiltHud {
    let mut task_row_keys = HashMap::new();
    let mut l2_max_scroll = 0usize;

    let l1_section = build_l1_section(view, state, cfg, now, dock_button);
    let expanded_section = match &state.level {
        Level::L1 => None,
        Level::L2 { scope } => {
            let (el, max_scroll) = build_l2_section(view, state, cfg, *scope, now, &mut task_row_keys);
            l2_max_scroll = max_scroll;
            Some(el)
        }
        Level::L3 { task_key, .. } => build_l3_section(view, state, task_key, now),
    };

    let mut stack = El::vstack();
    match (state.grow_dir, expanded_section) {
        (GrowDir::Down, None) => {
            stack.push(l1_section);
        }
        (GrowDir::Down, Some(exp)) => {
            stack.push(l1_section);
            stack.push(divider());
            stack.push(exp);
            if let Some(frac) = countdown_fraction {
                stack.push(build_countdown_line(frac, matches!(state.level, Level::L3 { .. })));
            }
        }
        (GrowDir::Up, None) => {
            stack.push(l1_section);
        }
        (GrowDir::Up, Some(exp)) => {
            if let Some(frac) = countdown_fraction {
                stack.push(build_countdown_line(frac, matches!(state.level, Level::L3 { .. })));
            }
            stack.push(exp);
            stack.push(divider());
            stack.push(l1_section);
        }
    }

    let card = El::border(Paint::Solid(bg_card()), Paint::Solid(stroke_card()), 1.0, 18.0)
        .w(CARD_WIDTH)
        .p(Th::new(12.0, 10.0, 12.0, 8.0))
        .id(ID_SHELL)
        .finish(Finish::Shell { dark: false, intensity: 145, shadow: 1 })
        .child(stack);

    let root = El::panel().child(El::panel().m(Th::all(SHADOW_INSET)).child(card));
    BuiltHud { root, task_row_keys, l2_max_scroll }
}

/// Thin RDP-style edge sensor strip shown while auto-hidden at the top or right screen edge.
pub fn build_sensor_strip(view: &View, edge: DockEdge, length_dip: f32, thickness_dip: f32) -> El {
    let indicator = if view.paused {
        Color::argb(175, 102, 112, 133)
    } else if view.tasks.iter().any(|t| t.status == "waiting") {
        color_warn()
    } else if view.tasks.iter().any(|t| matches!(t.status, "active" | "listening")) {
        color_healthy()
    } else if view.tasks.iter().any(|t| t.status == "sleeping") {
        color_sleep()
    } else {
        Color::argb(205, 10, 132, 255)
    };

    let bg = Paint::Solid(Color::argb(232, 247, 248, 250));
    let stroke = Paint::Solid(Color::argb(78, 17, 24, 39));
    let bar_thickness = (thickness_dip - 1.5).max(2.0);

    match edge {
        DockEdge::Top => {
            let accent_w = (length_dip * 0.34).clamp(36.0, 68.0);
            El::border(bg, stroke, 0.75, 2.5)
                .w(length_dip)
                .h(thickness_dip)
                .id(ID_SHELL)
                .hand()
                .child(
                    El::border(Paint::Solid(indicator), Paint::None, 0.0, 1.5)
                        .w(accent_w)
                        .h(bar_thickness)
                        .ha(Align::Center)
                        .va(Align::Center),
                )
        }
        DockEdge::Right => {
            let accent_h = (length_dip * 0.36).clamp(32.0, 56.0);
            El::border(bg, stroke, 0.75, 2.5)
                .w(thickness_dip)
                .h(length_dip)
                .id(ID_SHELL)
                .hand()
                .child(
                    El::border(Paint::Solid(indicator), Paint::None, 0.0, 1.5)
                        .w(bar_thickness)
                        .h(accent_h)
                        .ha(Align::Center)
                        .va(Align::Center),
                )
        }
    }
}

fn divider() -> El {
    El::border(Paint::Solid(divider_color()), Paint::None, 0.0, 0.0)
        .h(1.0)
        .m(Th::new(2.0, 7.0, 2.0, 8.0))
}

fn bar_stretch(fraction: f32, track: Paint, fill: Paint, h: f32) -> El {
    let mut el = El::bar(fraction, track, fill, 0.0, h);
    el.width = None;
    el.ha = Align::Stretch;
    el
}

fn spark_stretch(values: Vec<f32>, stroke: Paint, area: Paint, h: f32) -> El {
    let mut el = El::spark(values, stroke, area, 0.0, h);
    el.width = None;
    el.ha = Align::Stretch;
    el
}

fn build_countdown_line(fraction: f32, is_l3: bool) -> El {
    let color = if is_l3 {
        Color::argb(185, 10, 132, 255)
    } else {
        Color::argb(145, 102, 112, 133)
    };
    bar_stretch(fraction, Paint::Solid(track_bg()), Paint::Solid(color), 2.5)
        .m(Th::new(2.0, 6.0, 2.0, 1.0))
}

// ========================================================================= L1

fn build_l1_section(
    view: &View,
    state: &HudState,
    cfg: &Config,
    now: i64,
    dock_button: Option<(DockEdge, bool)>,
) -> El {
    let mut col = El::vstack();

    // Top micro-bar: subtle 3-dot drag affordance + RDP-style dock toggle when near top/right edge.
    if let Some((edge, active)) = dock_button {
        let mut bar_grid = El::grid(vec![Len::Star(1.0), Len::Auto, Len::Star(1.0)], vec![Len::Auto]);
        if !cfg.lock_position {
            let dot_c = Color::argb(95, 102, 112, 133);
            let dots = El::hstack()
                .ha(Align::Center)
                .va(Align::Center)
                .child(El::ellipse(Paint::Solid(dot_c), 3.0))
                .child(El::ellipse(Paint::Solid(dot_c), 3.0).m(Th::new(4.0, 0.0, 0.0, 0.0)))
                .child(El::ellipse(Paint::Solid(dot_c), 3.0).m(Th::new(4.0, 0.0, 0.0, 0.0)));
            bar_grid.push(dots.at(0, 1));
        }
        bar_grid.push(build_dock_toggle_button(edge, active).ha(Align::End).va(Align::Center).at(0, 2));
        let top_bar = El::border(Paint::None, Paint::None, 0.0, 6.0)
            .m(Th::new(0.0, 0.0, 0.0, 5.0))
            .id(ID_DRAG_GRIP)
            .child(bar_grid);
        col.push(top_bar);
    } else if !cfg.lock_position {
        let dot_c = Color::argb(95, 102, 112, 133);
        let dots = El::hstack()
            .ha(Align::Center)
            .va(Align::Center)
            .child(El::ellipse(Paint::Solid(dot_c), 3.0))
            .child(El::ellipse(Paint::Solid(dot_c), 3.0).m(Th::new(4.0, 0.0, 0.0, 0.0)))
            .child(El::ellipse(Paint::Solid(dot_c), 3.0).m(Th::new(4.0, 0.0, 0.0, 0.0)));
        let drag_bar = El::border(Paint::None, Paint::None, 0.0, 5.0)
            .h(10.0)
            .m(Th::new(0.0, 0.0, 0.0, 4.0))
            .id(ID_DRAG_GRIP)
            .hover(hover_btn())
            .child(dots);
        col.push(drag_bar);
    }

    if state.client_order.is_empty() {
        col.push(
            El::text("未检测到已配置的客户端", font(13.5, 500), Paint::Solid(text_muted()))
                .ha(Align::Center)
                .m(Th::new(0.0, 6.0, 0.0, 6.0)),
        );
    } else {
        for (idx, source) in state.client_order.iter().copied().enumerate() {
            let row = build_l1_row(view, state, cfg, source, now);
            col.push(if idx > 0 { row.m(Th::new(0.0, 5.0, 0.0, 0.0)) } else { row });
        }
    }

    let grip_color = if state.is_expanded() {
        Color::argb(165, 10, 132, 255)
    } else {
        Color::argb(85, 102, 112, 133)
    };
    let handle = El::border(Paint::None, Paint::None, 0.0, 6.0)
        .h(12.0)
        .m(Th::new(0.0, 4.0, 0.0, 0.0))
        .id(ID_L1_HANDLE)
        .hand()
        .hover(hover_btn())
        .child(
            El::border(Paint::Solid(grip_color), Paint::None, 0.0, 2.0)
                .w(38.0)
                .h(3.0)
                .ha(Align::Center)
                .va(Align::Center),
        );
    col.push(handle);
    col
}

fn build_dock_toggle_button(edge: DockEdge, active: bool) -> El {
    let (icon_path, label) = match (edge, active) {
        (DockEdge::Top, false) => (ICON_DOCK_TOP_HIDE, "缩进"),
        (DockEdge::Top, true) => (ICON_DOCK_TOP_PIN, "不缩进"),
        (DockEdge::Right, false) => (ICON_DOCK_RIGHT_HIDE, "缩进"),
        (DockEdge::Right, true) => (ICON_DOCK_RIGHT_PIN, "不缩进"),
    };
    let (bg, stroke, fg) = if active {
        (
            Paint::Solid(Color::argb(26, 10, 132, 255)),
            Paint::Solid(Color::argb(105, 10, 132, 255)),
            color_accent(),
        )
    } else {
        (Paint::Solid(bg_sub()), Paint::Solid(stroke_subtle()), text_secondary())
    };
    El::border(bg, stroke, 1.0, 7.0)
        .p(Th::new(7.0, 2.0, 7.0, 2.0))
        .id(ID_BTN_AUTO_HIDE)
        .hand()
        .hover(hover_btn())
        .child(
            El::hstack()
                .va(Align::Center)
                .child(El::icon(icon_path, Paint::Solid(fg), Paint::None, 1.4, IconFit::Uniform, 11.0, 11.0))
                .child(El::text(label, font(11.2, 600), Paint::Solid(fg)).m(Th::new(4.0, 0.0, 0.0, 0.0))),
        )
}

fn build_l1_row(view: &View, state: &HudState, cfg: &Config, source: Source, now: i64) -> El {
    let quota = extract_quota(view, source, now);
    let activity = client_activity(view, source);
    let focused = matches!(
        state.level,
        Level::L2 { scope: Scope::Client(s) } | Level::L3 { scope: Scope::Client(s), .. } if s == source
    );

    let bg = if focused {
        Paint::Solid(Color::argb(26, 10, 132, 255))
    } else {
        Paint::Solid(bg_sub())
    };
    let border_stroke = if focused {
        Paint::Solid(Color::argb(95, 10, 132, 255))
    } else {
        Paint::Solid(stroke_subtle())
    };

    // Brand icon + optional 7px activity status dot
    let mut icon_box = El::panel().w(24.0).h(24.0).va(Align::Center).child(
        El::icon(
            source_icon_path(source),
            Paint::None,
            Paint::Solid(source_color(source)),
            0.0,
            IconFit::Uniform,
            18.0,
            18.0,
        )
        .ha(Align::Center)
        .va(Align::Center),
    );
    if cfg.show_l1_status_dot && activity != ClientActivity::Idle {
        let dot_color = match activity {
            ClientActivity::Waiting => color_warn(),
            ClientActivity::Running => color_healthy(),
            ClientActivity::Sleeping => color_sleep(),
            ClientActivity::Idle => Color::argb(0, 0, 0, 0),
        };
        let dot = El::border(Paint::Solid(dot_color), Paint::Solid(bg_sub()), 1.5, 4.0)
            .w(7.5)
            .h(7.5)
            .ha(Align::End)
            .va(Align::End);
        icon_box.push(dot);
    }

    let name = El::text(source.display_name(), font(14.0, 600), Paint::Solid(text_primary()))
        .w(82.0)
        .va(Align::Center)
        .m(Th::new(6.0, 0.0, 6.0, 0.0));

    let five_cell = build_quota_cell("5h", quota.five_h, quota.five_h_reset, quota.stale, now);
    let week_cell = build_quota_cell("周", quota.weekly, quota.weekly_reset, quota.stale, now);

    let grid = El::grid(
        vec![Len::Auto, Len::Auto, Len::Star(1.0), Len::Px(10.0), Len::Star(1.0)],
        vec![Len::Auto],
    )
    .child(icon_box.at(0, 0))
    .child(name.at(0, 1))
    .child(five_cell.at(0, 2))
    .child(week_cell.at(0, 4));

    El::border(bg, border_stroke, 1.0, 11.0)
        .p(Th::new(8.0, 7.0, 8.0, 7.0))
        .id(source_l1_id(source))
        .hand()
        .hover(hover_row())
        .child(grid)
}

fn build_quota_cell(label: &str, remaining: Option<f64>, reset_at: Option<i64>, stale: bool, now: i64) -> El {
    let pct_str = remaining.map(format::percent_int).unwrap_or_else(|| "--".into());
    let reset_str = reset_at
        .and_then(|at| format::reset_countdown(at, now))
        .unwrap_or_else(|| "--".into());
    let bar_color = quota_color(remaining, stale);
    let pct_color = if remaining.is_some() && !stale { text_primary() } else { text_muted() };

    let top = El::grid(vec![Len::Auto, Len::Auto, Len::Star(1.0)], vec![Len::Auto])
        .child(El::text(label, font(11.5, 600), Paint::Solid(text_muted())).va(Align::Center).at(0, 0))
        .child(
            El::text(pct_str, font(14.5, 700), Paint::Solid(pct_color))
                .va(Align::Center)
                .m(Th::new(4.0, 0.0, 0.0, 0.0))
                .at(0, 1),
        )
        .child(
            El::text(reset_str, font(11.5, 500), Paint::Solid(text_secondary()))
                .ha(Align::End)
                .va(Align::Center)
                .at(0, 2),
        );

    let frac = remaining.map(|v| (v / 100.0) as f32).unwrap_or(0.0);
    let bar = bar_stretch(frac, Paint::Solid(track_bg()), Paint::Solid(bar_color), 4.0)
        .m(Th::new(0.0, 4.0, 0.0, 0.0));

    El::vstack().child(top).child(bar)
}

// ========================================================================= L2

fn build_l2_section(
    view: &View,
    state: &HudState,
    cfg: &Config,
    scope: Scope,
    now: i64,
    task_row_keys: &mut HashMap<u32, String>,
) -> (El, usize) {
    let mut root = El::vstack();

    // Top bar: configured Scope tabs + Pin / Refresh / Collapse
    let mut tabs = El::hstack().va(Align::Center);
    tabs.push(scope_tab("全部", ID_SCOPE_ALL, scope == Scope::All, color_accent()));
    for &s in &state.client_order {
        let short = match s {
            Source::Codex => "Codex",
            Source::Antigravity => "AGY",
            Source::ClaudeCode => "Claude",
        };
        tabs.push(
            scope_tab(short, source_scope_id(s), scope == Scope::Client(s), color_accent())
                .m(Th::new(4.0, 0.0, 0.0, 0.0)),
        );
    }

    let pinned = state.is_pinned_at_current();
    let controls = El::hstack()
        .ha(Align::End)
        .va(Align::Center)
        .child(icon_button(
            ID_BTN_PIN,
            ICON_PIN,
            if pinned { color_pin_active() } else { text_secondary() },
            pinned,
        ))
        .child(icon_button(ID_BTN_REFRESH, ICON_REFRESH, text_secondary(), false).m(Th::new(4.0, 0.0, 0.0, 0.0)))
        .child(
            icon_button(
                ID_BTN_COLLAPSE,
                if state.grow_dir == GrowDir::Down { ICON_COLLAPSE } else { ICON_EXPAND_UP },
                text_secondary(),
                false,
            )
            .m(Th::new(4.0, 0.0, 0.0, 0.0)),
        );

    let header = El::grid(vec![Len::Star(1.0), Len::Auto], vec![Len::Auto])
        .m(Th::new(0.0, 0.0, 0.0, 8.0))
        .child(tabs.at(0, 0))
        .child(controls.at(0, 1));
    root.push(header);

    // Macro overview card
    root.push(build_l2_overview_card(view, state, cfg, scope, now));

    // Task summary list
    let (tasks, completed_count) = sorted_tasks(view, scope, state.show_completed);
    let active_count = if state.show_completed {
        tasks.len().saturating_sub(completed_count)
    } else {
        tasks.len()
    };

    let list_title = format!("任务概览 ({active_count})");
    let mut list_hdr = El::grid(vec![Len::Star(1.0), Len::Auto], vec![Len::Auto])
        .m(Th::new(2.0, 10.0, 2.0, 6.0))
        .child(El::text(list_title, font(12.5, 600), Paint::Solid(text_secondary())).va(Align::Center).at(0, 0));

    if completed_count > 0 {
        let toggle_txt = if state.show_completed {
            format!("隐藏已完成 ({completed_count})")
        } else {
            format!("已完成 ({completed_count})")
        };
        let btn = El::border(Paint::None, Paint::None, 0.0, 6.0)
            .p(Th::new(6.0, 2.0, 6.0, 2.0))
            .id(ID_BTN_TOGGLE_COMPLETED)
            .hand()
            .hover(hover_btn())
            .child(El::text(toggle_txt, font(11.5, 500), Paint::Solid(text_muted())));
        list_hdr.push(btn.ha(Align::End).at(0, 1));
    }
    root.push(list_hdr);

    let max_scroll = tasks.len().saturating_sub(MAX_VISIBLE_TASKS);
    let offset = (state.list_scroll.round().max(0.0) as usize).min(max_scroll);

    if tasks.is_empty() {
        let empty = El::border(Paint::Solid(bg_sub()), Paint::Solid(stroke_subtle()), 1.0, 10.0)
            .p(Th::new(12.0, 12.0, 12.0, 12.0))
            .child(
                El::text("当前无活跃任务", font(13.0, 400), Paint::Solid(text_muted()))
                    .ha(Align::Center),
            );
        root.push(empty);
    } else {
        let mut list = El::vstack();
        for (vis_idx, task) in tasks.iter().skip(offset).take(MAX_VISIBLE_TASKS).enumerate() {
            let id = ID_TASK_ROW_BASE + vis_idx as u32;
            task_row_keys.insert(id, task.key.clone());
            let row = build_l2_task_row(task, id, now);
            list.push(if vis_idx > 0 { row.m(Th::new(0.0, 4.0, 0.0, 0.0)) } else { row });
        }
        if max_scroll > 0 {
            let page_hint = format!(
                "滚轮查看更多 ({}-{}/{})",
                offset + 1,
                (offset + MAX_VISIBLE_TASKS).min(tasks.len()),
                tasks.len()
            );
            list.push(
                El::text(page_hint, font(11.0, 400), Paint::Solid(text_muted()))
                    .ha(Align::Center)
                    .m(Th::new(0.0, 5.0, 0.0, 0.0)),
            );
        }
        root.push(list);
    }

    (root, max_scroll)
}

fn scope_tab(label: &str, id: u32, selected: bool, accent: Color) -> El {
    let bg = if selected { Paint::Solid(bg_pill()) } else { Paint::None };
    let stroke = if selected {
        Paint::Solid(Color::argb(115, accent.r, accent.g, accent.b))
    } else {
        Paint::None
    };
    let fg = if selected { accent } else { text_secondary() };
    El::border(bg, stroke, 1.0, 8.0)
        .p(Th::new(9.0, 4.0, 9.0, 4.0))
        .id(id)
        .hand()
        .hover(hover_btn())
        .child(El::text(label, font(12.5, if selected { 600 } else { 500 }), Paint::Solid(fg)))
}

fn icon_button(id: u32, path: &str, color: Color, active: bool) -> El {
    let bg = if active {
        Paint::Solid(Color::argb(28, color.r, color.g, color.b))
    } else {
        Paint::None
    };
    let stroke = if active {
        Paint::Solid(Color::argb(115, color.r, color.g, color.b))
    } else {
        Paint::None
    };
    let is_fill = path == ICON_PIN;
    let icon = if is_fill {
        El::icon(path, Paint::None, Paint::Solid(color), 0.0, IconFit::Uniform, 14.0, 14.0)
    } else {
        El::icon(path, Paint::Solid(color), Paint::None, 1.5, IconFit::Uniform, 14.0, 14.0)
    };
    El::border(bg, stroke, 1.0, 8.0)
        .w(28.0)
        .h(28.0)
        .id(id)
        .hand()
        .hover(hover_btn())
        .child(icon.ha(Align::Center).va(Align::Center))
}

fn aggregate_totals<'a>(
    view: &'a View,
    configured: &[Source],
    scope: Scope,
    cfg: &Config,
    now: i64,
) -> (CycleTotals, CycleTotals, Option<&'a AccountSummaryView>, bool) {
    let today_key = time::local_day_key(now);
    let (range_start, range_end) = match cfg.period_mode {
        PeriodMode::QuotaCycle => (String::new(), String::new()),
        PeriodMode::CalendarWeek => (time::local_week_monday_key(now), today_key),
        PeriodMode::CustomRange => cfg.resolved_custom_range(now),
    };

    match scope {
        Scope::Client(source) => {
            let cs = client_stats(view, source);
            let today = cs.active.as_ref().map(|a| a.today_totals).unwrap_or(cs.combined_today_totals);
            let period = match cfg.period_mode {
                PeriodMode::QuotaCycle => cs.active.as_ref().map(|a| a.totals).unwrap_or(cs.combined_totals),
                PeriodMode::CalendarWeek | PeriodMode::CustomRange => {
                    let daily = cs.active.as_ref().map(|a| &a.daily_totals).unwrap_or(&cs.combined_daily_totals);
                    sum_daily_range(daily, &range_start, &range_end)
                }
            };
            (today, period, cs.active.as_ref(), cs.claimable_unattributed.is_some())
        }
        Scope::All => {
            let mut today = CycleTotals::default();
            let mut period = CycleTotals::default();
            let mut merged_daily: BTreeMap<String, CycleTotals> = BTreeMap::new();
            let mut claimable = false;
            for &s in configured {
                let cs = client_stats(view, s);
                today.add(cs.combined_today_totals);
                if cfg.period_mode == PeriodMode::QuotaCycle {
                    period.add(cs.combined_totals);
                } else {
                    for (day, t) in &cs.combined_daily_totals {
                        merged_daily.entry(day.clone()).or_default().add(*t);
                    }
                }
                claimable |= cs.claimable_unattributed.is_some();
            }
            if cfg.period_mode != PeriodMode::QuotaCycle {
                period = sum_daily_range(&merged_daily, &range_start, &range_end);
            }
            if today.is_zero() && view.ledger.today_tokens > 0 {
                today.total_tokens = view.ledger.today_tokens;
                if let Some(c) = view.ledger.today_cost {
                    today.cost_usd = c;
                    today.cost_known = true;
                }
            }
            (today, period, None, claimable)
        }
    }
}

fn build_l2_overview_card(view: &View, state: &HudState, cfg: &Config, scope: Scope, now: i64) -> El {
    let mut running = 0usize;
    let mut waiting = 0usize;
    let mut sleeping = 0usize;
    for t in view.tasks.iter().filter(|t| scope.matches(t.source)) {
        match t.status {
            "waiting" => waiting += 1,
            "active" | "listening" => running += 1,
            "sleeping" => sleeping += 1,
            _ => {}
        }
    }

    let (today, period, active_acc, has_claimable) = aggregate_totals(view, &state.client_order, scope, cfg, now);

    // Row 1: status counts + account/updated meta
    let mut counts = El::hstack().va(Align::Center);
    counts.push(status_pill(color_healthy(), &format!("运行 {running}"), running > 0));
    counts.push(status_pill(color_warn(), &format!("等待 {waiting}"), waiting > 0).m(Th::new(10.0, 0.0, 0.0, 0.0)));
    if sleeping > 0 {
        counts.push(status_pill(color_sleep(), &format!("休眠 {sleeping}"), true).m(Th::new(10.0, 0.0, 0.0, 0.0)));
    }

    let meta_text = if let Some(acc) = active_acc {
        let upd = acc.quota_updated_at.map(|t| format::age_short(t, now)).unwrap_or_else(|| "未同步".into());
        if !acc.plan.is_empty() {
            format!("{} · {upd}", acc.plan)
        } else {
            upd
        }
    } else {
        let latest = state
            .client_order
            .iter()
            .filter_map(|&s| client_stats(view, s).active.as_ref().and_then(|a| a.quota_updated_at))
            .max();
        latest.map(|t| format!("同步 {}", format::age_short(t, now))).unwrap_or_else(|| "同步中".into())
    };

    let row1 = El::grid(vec![Len::Star(1.0), Len::Auto], vec![Len::Auto])
        .child(counts.at(0, 0))
        .child(
            El::text(meta_text, font_trim(12.0, 500), Paint::Solid(text_muted()))
                .ha(Align::End)
                .va(Align::Center)
                .at(0, 1),
        );

    // Row 2: Today vs selectable Period card (周额度区间 / 本周日期区间 / 自定义日期区间)
    let today_box = metric_box(
        "今日用量",
        &format::number(today.total_tokens, true),
        &format::cost(today.cost()),
    );
    let period_hit = format::cache_hit_rate(period.uncached_input + period.cached_input, period.cached_input);
    let period_sub = if period.total_tokens > 0 {
        format!("{} · 命中 {period_hit}", format::cost(period.cost()))
    } else {
        format::cost(period.cost())
    };
    let period_title = format!("{} ▾", cfg.period_mode.label());
    let period_box = metric_box_interactive(
        &period_title,
        &format::number(period.total_tokens, true),
        &period_sub,
        ID_BTN_PERIOD_CYCLE,
    );

    let row2 = El::grid(vec![Len::Star(1.0), Len::Px(8.0), Len::Star(1.0)], vec![Len::Auto])
        .m(Th::new(0.0, 8.0, 0.0, 0.0))
        .child(today_box.at(0, 0))
        .child(period_box.at(0, 2));

    let mut content = El::vstack().child(row1).child(row2);

    // Compact inline date-range picker shown only in CustomRange mode
    if cfg.period_mode == PeriodMode::CustomRange {
        let (start_day, end_day) = cfg.resolved_custom_range(now);
        content.push(build_custom_range_bar(&start_day, &end_day));
    }

    // Row 3: 60-minute rhythm sparkline (when data present)
    if scope == Scope::All && view.ledger.minutes.iter().any(|&v| v > 0) {
        let max_v = view.ledger.minutes.iter().copied().max().unwrap_or(1).max(1) as f32;
        let values: Vec<f32> = view.ledger.minutes.iter().map(|&v| (v as f32 / max_v).clamp(0.0, 1.0)).collect();
        let spark_row = El::grid(vec![Len::Auto, Len::Star(1.0)], vec![Len::Auto])
            .m(Th::new(0.0, 8.0, 0.0, 0.0))
            .child(
                El::text("60m 节奏", font(11.5, 500), Paint::Solid(text_muted()))
                    .va(Align::Center)
                    .m(Th::new(0.0, 0.0, 10.0, 0.0))
                    .at(0, 0),
            )
            .child(
                spark_stretch(
                    values,
                    Paint::Solid(color_accent()),
                    Paint::Solid(Color::argb(48, 10, 132, 255)),
                    24.0,
                )
                .at(0, 1),
            );
        content.push(spark_row);
    }

    if let Some(acc) = active_acc
        && !acc.label.is_empty()
    {
        content.push(
            El::text(format!("账号: {}", acc.label), font_trim(12.0, 400), Paint::Solid(text_muted()))
                .m(Th::new(0.0, 7.0, 0.0, 0.0)),
        );
    }
    if has_claimable {
        let claim = El::border(
            Paint::Solid(Color::argb(24, 220, 104, 3)),
            Paint::Solid(Color::argb(90, 220, 104, 3)),
            1.0,
            8.0,
        )
        .p(Th::new(8.0, 5.0, 8.0, 5.0))
        .m(Th::new(0.0, 7.0, 0.0, 0.0))
        .id(ID_BTN_CLAIM_UNATTR)
        .hand()
        .hover(hover_btn())
        .child(
            El::text("存在本周期未归属用量 · 点击认领到当前账号", font(11.8, 600), Paint::Solid(color_warn()))
                .ha(Align::Center),
        );
        content.push(claim);
    }

    El::border(Paint::Solid(bg_sub()), Paint::Solid(stroke_subtle()), 1.0, 12.0)
        .p(Th::new(11.0, 10.0, 11.0, 10.0))
        .child(content)
}

fn status_pill(color: Color, label: &str, active: bool) -> El {
    let dot_c = if active { color } else { text_muted() };
    let txt_c = if active { text_primary() } else { text_muted() };
    El::hstack()
        .va(Align::Center)
        .child(El::ellipse(Paint::Solid(dot_c), 7.0).va(Align::Center))
        .child(
            El::text(label, font(12.5, if active { 600 } else { 400 }), Paint::Solid(txt_c))
                .m(Th::new(5.0, 0.0, 0.0, 0.0)),
        )
}

fn metric_box(title: &str, big: &str, sub: &str) -> El {
    El::border(Paint::Solid(bg_metric()), Paint::Solid(stroke_subtle()), 1.0, 9.0)
        .p(Th::new(10.0, 7.0, 10.0, 7.0))
        .child(
            El::vstack()
                .child(El::text(title, font(11.5, 500), Paint::Solid(text_muted())))
                .child(El::text(big, font(17.0, 700), Paint::Solid(text_primary())).m(Th::new(0.0, 2.0, 0.0, 0.0)))
                .child(El::text(sub, font_trim(11.5, 500), Paint::Solid(text_secondary())).m(Th::new(0.0, 2.0, 0.0, 0.0))),
        )
}

fn metric_box_interactive(title: &str, big: &str, sub: &str, id: u32) -> El {
    El::border(Paint::Solid(bg_metric()), Paint::Solid(Color::argb(46, 10, 132, 255)), 1.0, 9.0)
        .p(Th::new(10.0, 7.0, 10.0, 7.0))
        .id(id)
        .hand()
        .hover(hover_row())
        .child(
            El::vstack()
                .child(El::text(title, font(11.5, 600), Paint::Solid(color_accent())))
                .child(El::text(big, font(17.0, 700), Paint::Solid(text_primary())).m(Th::new(0.0, 2.0, 0.0, 0.0)))
                .child(El::text(sub, font_trim(11.5, 500), Paint::Solid(text_secondary())).m(Th::new(0.0, 2.0, 0.0, 0.0))),
        )
}

fn small_chip_btn(id: u32, text: &str) -> El {
    El::border(Paint::Solid(bg_pill()), Paint::Solid(stroke_subtle()), 1.0, 6.0)
        .p(Th::new(6.0, 2.0, 6.0, 2.0))
        .id(id)
        .hand()
        .hover(hover_row())
        .child(El::text(text, font(11.0, 600), Paint::Solid(text_secondary())))
}

fn build_custom_range_bar(start_day: &str, end_day: &str) -> El {
    let start_lbl = time::short_day_label(start_day);
    let end_lbl = time::short_day_label(end_day);

    let dates = El::hstack()
        .va(Align::Center)
        .child(small_chip_btn(ID_BTN_RANGE_START_PREV, "‹"))
        .child(
            El::text(start_lbl, font(11.8, 600), Paint::Solid(text_primary()))
                .va(Align::Center)
                .m(Th::new(5.0, 0.0, 5.0, 0.0)),
        )
        .child(small_chip_btn(ID_BTN_RANGE_START_NEXT, "›"))
        .child(
            El::text("至", font(11.0, 500), Paint::Solid(text_muted()))
                .va(Align::Center)
                .m(Th::new(6.0, 0.0, 6.0, 0.0)),
        )
        .child(small_chip_btn(ID_BTN_RANGE_END_PREV, "‹"))
        .child(
            El::text(end_lbl, font(11.8, 600), Paint::Solid(text_primary()))
                .va(Align::Center)
                .m(Th::new(5.0, 0.0, 5.0, 0.0)),
        )
        .child(small_chip_btn(ID_BTN_RANGE_END_NEXT, "›"));

    let presets = El::hstack()
        .ha(Align::End)
        .va(Align::Center)
        .child(small_chip_btn(ID_BTN_RANGE_7D, "7天"))
        .child(small_chip_btn(ID_BTN_RANGE_30D, "30天").m(Th::new(4.0, 0.0, 0.0, 0.0)));

    El::border(Paint::Solid(bg_metric()), Paint::Solid(stroke_subtle()), 1.0, 8.0)
        .p(Th::new(7.0, 5.0, 7.0, 5.0))
        .m(Th::new(0.0, 7.0, 0.0, 0.0))
        .child(
            El::grid(vec![Len::Star(1.0), Len::Auto], vec![Len::Auto])
                .child(dates.at(0, 0))
                .child(presets.at(0, 1)),
        )
}

fn build_l2_task_row(task: &TaskView, id: u32, now: i64) -> El {
    let icon = El::icon(
        source_icon_path(task.source),
        Paint::None,
        Paint::Solid(source_color(task.source)),
        0.0,
        IconFit::Uniform,
        15.0,
        15.0,
    )
    .va(Align::Center);

    let dot = El::ellipse(Paint::Solid(status_color(task.status)), 6.5)
        .va(Align::Center)
        .m(Th::new(5.0, 0.0, 6.0, 0.0));

    let title_text = if !task.title.trim().is_empty() {
        task.title.trim().to_string()
    } else if !task.workspace.trim().is_empty() {
        task.workspace.trim().to_string()
    } else {
        format!("{} #{}", task.source.display_name(), task.number)
    };
    let title = El::text(title_text, font_trim(13.5, 500), Paint::Solid(text_primary())).va(Align::Center);

    let ctx_str = task
        .snapshot
        .as_ref()
        .filter(|s| s.context_window > 0)
        .map(format::context_value)
        .unwrap_or_default();
    let ctx_color = task
        .snapshot
        .as_ref()
        .map(|s| {
            if s.context_percent >= 85.0 {
                color_critical()
            } else if s.context_percent >= 70.0 {
                color_warn()
            } else {
                text_muted()
            }
        })
        .unwrap_or_else(text_muted);

    let right_badge = match task.status {
        "waiting" => ("等待".into(), color_warn()),
        "sleeping" => (
            task.sleep_until.map(|u| format::sleep_countdown(u, now)).unwrap_or_else(|| "休眠".into()),
            color_sleep(),
        ),
        "active" => {
            let tps = task.snapshot.as_ref().and_then(|s| s.average_tps).filter(|v| *v >= 0.5);
            (
                tps.map(|v| format!("{v:.0}t/s")).unwrap_or_else(|| "运行".into()),
                color_healthy(),
            )
        }
        "completed" => ("完成".into(), text_muted()),
        "aborted" | "error" => ("异常".into(), color_critical()),
        _ => (format::age_short(task.last_activity_at, now), text_muted()),
    };

    let chevron = El::icon(ICON_CHEVRON_R, Paint::Solid(text_muted()), Paint::None, 1.5, IconFit::Uniform, 10.0, 10.0)
        .va(Align::Center)
        .m(Th::new(5.0, 0.0, 0.0, 0.0));

    let mut row = El::grid(
        vec![Len::Auto, Len::Auto, Len::Star(1.0), Len::Auto, Len::Auto, Len::Auto],
        vec![Len::Auto],
    )
    .child(icon.at(0, 0))
    .child(dot.at(0, 1))
    .child(title.at(0, 2));

    if !ctx_str.is_empty() {
        row.push(
            El::text(ctx_str, font(12.0, 500), Paint::Solid(ctx_color))
                .va(Align::Center)
                .m(Th::new(6.0, 0.0, 0.0, 0.0))
                .at(0, 3),
        );
    }
    row.push(
        El::text(right_badge.0, font(12.0, 600), Paint::Solid(right_badge.1))
            .clock(task.status == "sleeping")
            .va(Align::Center)
            .m(Th::new(6.0, 0.0, 0.0, 0.0))
            .at(0, 4),
    );
    row.push(chevron.at(0, 5));

    let row_bg = if task.status == "waiting" {
        Paint::Solid(Color::argb(26, 220, 104, 3))
    } else {
        Paint::Solid(bg_sub())
    };
    let row_stroke = if task.status == "waiting" {
        Paint::Solid(Color::argb(90, 220, 104, 3))
    } else {
        Paint::Solid(stroke_subtle())
    };

    El::border(row_bg, row_stroke, 1.0, 9.0)
        .p(Th::new(9.0, 7.5, 8.0, 7.5))
        .id(id)
        .hand()
        .hover(hover_row())
        .child(row)
}

// ========================================================================= L3

fn build_l3_section(view: &View, state: &HudState, task_key: &str, now: i64) -> Option<El> {
    let task = view.tasks.iter().find(|t| t.key == task_key)?;
    let pinned = state.is_pinned_at_current();

    // Top bar: Back + Client badge + Pin / Collapse
    let back_btn = El::border(Paint::None, Paint::None, 0.0, 8.0)
        .p(Th::new(5.0, 4.0, 8.0, 4.0))
        .id(ID_BTN_BACK)
        .hand()
        .hover(hover_btn())
        .child(
            El::hstack()
                .va(Align::Center)
                .child(El::icon(ICON_BACK, Paint::Solid(text_secondary()), Paint::None, 1.6, IconFit::Uniform, 12.0, 12.0))
                .child(El::text("返回整体", font(12.5, 600), Paint::Solid(text_secondary())).m(Th::new(4.0, 0.0, 0.0, 0.0))),
        );

    let client_pill = El::hstack()
        .va(Align::Center)
        .m(Th::new(6.0, 0.0, 0.0, 0.0))
        .child(El::icon(
            source_icon_path(task.source),
            Paint::None,
            Paint::Solid(source_color(task.source)),
            0.0,
            IconFit::Uniform,
            13.5,
            13.5,
        ))
        .child(
            El::text(client_label(task), font_trim(12.0, 500), Paint::Solid(text_muted()))
                .m(Th::new(5.0, 0.0, 0.0, 0.0)),
        );

    let controls = El::hstack()
        .ha(Align::End)
        .va(Align::Center)
        .child(icon_button(
            ID_BTN_PIN,
            ICON_PIN,
            if pinned { color_pin_active() } else { text_secondary() },
            pinned,
        ))
        .child(
            icon_button(
                ID_BTN_COLLAPSE,
                if state.grow_dir == GrowDir::Down { ICON_COLLAPSE } else { ICON_EXPAND_UP },
                text_secondary(),
                false,
            )
            .m(Th::new(4.0, 0.0, 0.0, 0.0)),
        );

    let header = El::grid(vec![Len::Auto, Len::Star(1.0), Len::Auto], vec![Len::Auto])
        .m(Th::new(0.0, 0.0, 0.0, 8.0))
        .child(back_btn.at(0, 0))
        .child(client_pill.at(0, 1))
        .child(controls.at(0, 2));

    let title_str = if !task.title.trim().is_empty() {
        task.title.trim().to_string()
    } else if !task.workspace.trim().is_empty() {
        task.workspace.trim().to_string()
    } else {
        format!("{} 会话 #{}", task.source.display_name(), task.number)
    };
    let model_str = task
        .snapshot
        .as_ref()
        .map(|s| s.model.trim())
        .filter(|m| !m.is_empty())
        .unwrap_or("-");
    let ws_str = if task.workspace.trim().is_empty() { "-" } else { task.workspace.trim() };

    let mut status_detail = String::new();
    match task.status {
        "waiting" if task.waiting_since > 0 => {
            status_detail = format!("已等待 {}", format::duration_short(now.saturating_sub(task.waiting_since)));
        }
        "sleeping" => {
            if let Some(u) = task.sleep_until {
                status_detail = format!("唤醒倒计时 {}", format::sleep_countdown(u, now));
            }
        }
        "active" => {
            let tps = format::tps(task.snapshot.as_ref().and_then(|s| s.average_tps));
            if tps != "--" {
                status_detail = tps;
            }
        }
        _ => {
            status_detail = format!("更新 {}", format::age_short(task.last_activity_at, now));
        }
    }
    let elapsed = if task.started_at > 0 {
        format!("耗时 {}", format::duration_short(now.saturating_sub(task.started_at)))
    } else {
        String::new()
    };

    let status_row = El::grid(vec![Len::Auto, Len::Star(1.0), Len::Auto], vec![Len::Auto])
        .m(Th::new(0.0, 8.0, 0.0, 0.0))
        .child(
            El::hstack()
                .va(Align::Center)
                .child(El::ellipse(Paint::Solid(status_color(task.status)), 7.5).va(Align::Center))
                .child(
                    El::text(status_label(task.status), font(13.0, 600), Paint::Solid(status_color(task.status)))
                        .m(Th::new(6.0, 0.0, 0.0, 0.0)),
                )
                .at(0, 0),
        )
        .child(
            El::text(status_detail, font_trim(12.5, 500), Paint::Solid(text_secondary()))
                .clock(task.status == "sleeping")
                .ha(Align::Center)
                .va(Align::Center)
                .at(0, 1),
        )
        .child(
            El::text(elapsed, font(11.8, 400), Paint::Solid(text_muted()))
                .ha(Align::End)
                .va(Align::Center)
                .at(0, 2),
        );

    let identity_card = El::border(Paint::Solid(bg_sub()), Paint::Solid(stroke_subtle()), 1.0, 12.0)
        .p(Th::new(11.0, 10.0, 11.0, 10.0))
        .child(
            El::vstack()
                .child(El::text(title_str, font_wrap(15.0, 600), Paint::Solid(text_primary())).max_h(46.0))
                .child(
                    El::text(format!("目录: {ws_str}  ·  模型: {model_str}"), font_trim(12.0, 400), Paint::Solid(text_muted()))
                        .m(Th::new(0.0, 5.0, 0.0, 0.0)),
                )
                .child(status_row),
        );

    let mut body = El::vstack().child(header).child(identity_card);

    if let Some(s) = &task.snapshot {
        let ctx_pct = if s.context_window > 0 { s.context_percent.clamp(0.0, 100.0) } else { 0.0 };
        let ctx_bar_color = if ctx_pct >= 85.0 {
            color_critical()
        } else if ctx_pct >= 70.0 {
            color_warn()
        } else {
            color_accent()
        };
        let ctx_right = if s.context_window > 0 {
            let used_est = ((s.context_window as f64) * (ctx_pct / 100.0)).round() as i64;
            format!(
                "{} / {} ({})",
                format::number(used_est, true),
                format::number(s.context_window, true),
                format::percent(ctx_pct)
            )
        } else {
            "--".into()
        };
        let ctx_card = El::border(Paint::Solid(bg_sub()), Paint::Solid(stroke_subtle()), 1.0, 11.0)
            .p(Th::new(11.0, 9.0, 11.0, 9.0))
            .m(Th::new(0.0, 8.0, 0.0, 0.0))
            .child(
                El::vstack()
                    .child(
                        El::grid(vec![Len::Auto, Len::Star(1.0)], vec![Len::Auto])
                            .child(El::text("上下文窗口", font(12.0, 500), Paint::Solid(text_secondary())).at(0, 0))
                            .child(El::text(ctx_right, font(12.5, 600), Paint::Solid(text_primary())).ha(Align::End).at(0, 1)),
                    )
                    .child(
                        bar_stretch((ctx_pct / 100.0) as f32, Paint::Solid(track_bg()), Paint::Solid(ctx_bar_color), 6.0)
                            .m(Th::new(0.0, 6.0, 0.0, 0.0)),
                    ),
            );
        body.push(ctx_card);

        let hit_rate = format::cache_hit_rate(s.task_input, s.task_cached);
        let io_sub = format!(
            "新 {} · 出 {}",
            format::number(s.task_uncached, true),
            format::number(s.task_output, true),
        );
        let metrics_grid = El::grid(
            vec![Len::Star(1.0), Len::Px(8.0), Len::Star(1.0)],
            vec![Len::Auto, Len::Px(8.0), Len::Auto],
        )
        .m(Th::new(0.0, 8.0, 0.0, 0.0))
        .child(
            metric_box(
                "累计 Token",
                &format::number(s.task_total, true),
                &format!("本轮 {}", format::number(s.call_total, true)),
            )
            .at(0, 0),
        )
        .child(metric_box("估算 API 成本", &format::cost(s.cost_usd), "仅供参考").at(0, 2))
        .child(metric_box("缓存命中", &hit_rate, &format!("缓存 {}", format::number(s.task_cached, true))).at(2, 0))
        .child(metric_box("输入 / 输出", &format::number(s.task_input, true), &io_sub).at(2, 2));
        body.push(metrics_grid);
    }

    let has_link = task.source == Source::Codex && format::task_deep_link(&task.session_id).is_some();
    let mut actions = El::grid(
        if has_link {
            vec![Len::Star(1.0), Len::Px(8.0), Len::Star(1.0)]
        } else {
            vec![Len::Star(1.0)]
        },
        vec![Len::Auto],
    )
    .m(Th::new(0.0, 9.0, 0.0, 0.0));

    if has_link {
        actions.push(action_button(ID_BTN_L3_OPEN, ICON_OPEN_EXT, "跳转会话", color_accent()).at(0, 0));
        actions.push(action_button(ID_BTN_L3_DISMISS, ICON_HIDE, "隐藏此任务", text_secondary()).at(0, 2));
    } else {
        actions.push(action_button(ID_BTN_L3_DISMISS, ICON_HIDE, "隐藏此任务", text_secondary()).at(0, 0));
    }
    body.push(actions);

    Some(body)
}

fn action_button(id: u32, icon_path: &str, label: &str, color: Color) -> El {
    El::border(Paint::Solid(bg_sub()), Paint::Solid(stroke_subtle()), 1.0, 9.0)
        .p(Th::new(10.0, 7.0, 10.0, 7.0))
        .id(id)
        .hand()
        .hover(hover_row())
        .child(
            El::hstack()
                .ha(Align::Center)
                .va(Align::Center)
                .child(El::icon(icon_path, Paint::Solid(color), Paint::None, 1.5, IconFit::Uniform, 13.0, 13.0))
                .child(El::text(label, font(12.5, 600), Paint::Solid(color)).m(Th::new(6.0, 0.0, 0.0, 0.0))),
        )
}
