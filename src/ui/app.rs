//! Single-window Win32 UI loop for Agent Quota HUD.
//! Anchors L1 smoothly in place while growing L2/L3 down or up inside the active monitor work area.

use super::gfx::Gfx;
use super::paint::DrawState;
use super::state::{GrowDir, HudState, Level, Scope};
use super::surface::Surface;
use super::tray::{self, MenuCommand, MenuState, Tray, WM_TRAY};
use super::views;
use crate::config::{Config, PeriodMode};
use crate::control::{self, COPYDATA_COMMAND};
use crate::engine::{Source, View};
use crate::format;
use crate::paths::HudPaths;
use crate::runtime::{self, Command};
use crate::util::time;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const WM_ENGINE_UPDATE: u32 = WM_APP + 1;
const WM_SHOW_MENU: u32 = WM_APP + 3;

const TIMER_ANIM: usize = 1;
const TIMER_TICK: usize = 2;

const DRAG_THRESHOLD_PX: i32 = 4;

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static TASKBAR_CREATED: RefCell<u32> = const { RefCell::new(0) };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CursorKind {
    Arrow,
    Hand,
    Move,
}

struct DragState {
    start_cursor: (i32, i32),
    start_anchor: (i32, i32),
    moved: bool,
    pressed_id: u32,
}

struct App {
    paths: HudPaths,
    config: Config,
    gfx: Gfx,
    surface: Surface,
    tray: Tray,
    engine: runtime::Handle,
    view: Arc<View>,
    state: HudState,
    /// Anchor position of the L1 card top-left corner in physical pixels.
    anchor: (i32, i32),
    /// Measured height of the L1-only window in physical pixels (for Up-growth alignment).
    l1_height_px: i32,
    hovered_id: u32,
    pressed_id: u32,
    cursor: CursorKind,
    task_row_keys: HashMap<u32, String>,
    l2_max_scroll: usize,
    drag: Option<DragState>,
    tracking_leave: bool,
    countdown_fraction: Option<f32>,
    hidden: bool,
    anim_running: bool,
}

pub fn run(args: &[String]) -> i32 {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let _guard = match control::acquire_instance() {
        Some(g) => g,
        None => {
            let cmd = args.first().map(String::as_str).unwrap_or("show");
            control::send_command(cmd);
            return 0;
        }
    };

    let paths = HudPaths::resolve();
    let _ = std::fs::create_dir_all(&paths.state_root);
    crate::util::log::init(paths.log_path());

    let config = Config::load(&paths);
    let Ok(gfx) = Gfx::new() else {
        crate::util::log::write("Direct2D initialization failed");
        return 1;
    };

    let class = control::main_class();
    unsafe {
        let instance = GetModuleHandleW(None).ok();
        let icon = LoadIconW(instance.map(|m| m.into()), PCWSTR(std::ptr::without_provenance(1))).ok();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: instance.unwrap_or_default().into(),
            hIcon: icon.unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let msg = RegisterWindowMessageW(w!("TaskbarCreated"));
        TASKBAR_CREATED.with(|c| *c.borrow_mut() = msg);
    }

    let mut ex_style = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
    if config.always_on_top {
        ex_style |= WS_EX_TOPMOST;
    }
    let Some(mut surface) = Surface::create(&gfx, PCWSTR(class.as_ptr()), "Agent Quota HUD", ex_style, None) else {
        crate::util::log::write("Failed to create layered HUD window");
        return 1;
    };
    surface.alpha = (config.opacity * 255.0).round().clamp(150.0, 255.0) as u8;

    let hwnd_raw = surface.hwnd.0 as usize;
    let engine = runtime::spawn(paths.clone(), config.clone(), move || {
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd_raw as *mut _)), WM_ENGINE_UPDATE, WPARAM(0), LPARAM(0));
        }
    });
    let view = engine.shared.view();
    let tray = Tray::new(surface.hwnd, "Agent Quota HUD");

    let anchor = initial_anchor(&config, surface.hwnd, surface.scale);

    let mut state = HudState::default();
    state.sync_with_view(&view, time::now_ms());

    let app = App {
        paths,
        config,
        gfx,
        surface,
        tray,
        engine,
        view,
        state,
        anchor,
        l1_height_px: 150,
        hovered_id: 0,
        pressed_id: 0,
        cursor: CursorKind::Arrow,
        task_row_keys: HashMap::new(),
        l2_max_scroll: 0,
        drag: None,
        tracking_leave: false,
        countdown_fraction: None,
        hidden: false,
        anim_running: false,
    };

    let main_hwnd = app.surface.hwnd;
    APP.with(|cell| *cell.borrow_mut() = Some(app));
    with_app(|app| {
        app.rebuild_and_render(false);
        app.surface.show(false);
        unsafe {
            let _ = SetTimer(Some(main_hwnd), TIMER_TICK, 120, None);
        }
    });

    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    APP.with(|cell| *cell.borrow_mut() = None);
    0
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| cell.try_borrow_mut().ok()?.as_mut().map(f))
}

fn monitor_work_area_for_point(pt: POINT) -> RECT {
    unsafe {
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(hmon, &mut info).as_bool() {
            info.rcWork
        } else {
            RECT { left: 0, top: 0, right: 1920, bottom: 1040 }
        }
    }
}

fn monitor_work_area_for_window(hwnd: HWND) -> RECT {
    unsafe {
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(hmon, &mut info).as_bool() {
            info.rcWork
        } else {
            RECT { left: 0, top: 0, right: 1920, bottom: 1040 }
        }
    }
}

fn initial_anchor(cfg: &Config, hwnd: HWND, scale: f32) -> (i32, i32) {
    let total_w = ((views::CARD_WIDTH + views::SHADOW_INSET * 2.0) * scale).round() as i32;
    let est_h = (156.0 * scale).round() as i32;
    if let (Some(x), Some(y)) = (cfg.pos_x, cfg.pos_y) {
        let work = monitor_work_area_for_point(POINT { x: x + total_w / 2, y: y + est_h / 2 });
        return (
            x.clamp(work.left - 8, (work.right - total_w + 8).max(work.left)),
            y.clamp(work.top - 8, (work.bottom - est_h + 8).max(work.top)),
        );
    }
    let work = monitor_work_area_for_window(hwnd);
    let margin = (18.0 * scale).round() as i32;
    (work.right - total_w - margin, work.top + margin)
}

impl App {
    fn preferred_grow_dir(&self) -> GrowDir {
        let work = monitor_work_area_for_point(POINT {
            x: self.anchor.0 + 210,
            y: self.anchor.1 + self.l1_height_px / 2,
        });
        let space_below = work.bottom - (self.anchor.1 + self.l1_height_px);
        let space_above = self.anchor.1 - work.top;
        // Prefer growing downward if there's reasonable vertical room (~420 DIPs), else upward.
        let need_px = (420.0 * self.surface.scale).round() as i32;
        if space_below >= need_px || space_below >= space_above {
            GrowDir::Down
        } else {
            GrowDir::Up
        }
    }

    fn compute_window_pos(&self, px_w: i32, px_h: i32) -> (i32, i32) {
        let work = monitor_work_area_for_point(POINT {
            x: self.anchor.0 + px_w / 2,
            y: self.anchor.1 + self.l1_height_px / 2,
        });
        let raw_y = if self.state.is_expanded() && self.state.grow_dir == GrowDir::Up {
            self.anchor.1 + self.l1_height_px - px_h
        } else {
            self.anchor.1
        };
        let pad = (views::SHADOW_INSET * self.surface.scale).round() as i32;
        let x = self.anchor.0.clamp(work.left - pad, (work.right - px_w + pad).max(work.left - pad));
        let y = raw_y.clamp(work.top - pad, (work.bottom - px_h + pad).max(work.top - pad));
        (x, y)
    }

    fn rebuild_and_render(&mut self, animate_height: bool) {
        let now = time::now_ms();
        let built = views::build(&self.view, &self.state, &self.config, now, self.countdown_fraction);
        self.task_row_keys = built.task_row_keys;
        self.l2_max_scroll = built.l2_max_scroll;
        if self.state.list_scroll > self.l2_max_scroll as f32 {
            self.state.list_scroll = self.l2_max_scroll as f32;
        }

        let work = monitor_work_area_for_window(self.surface.hwnd);
        let max_h = ((work.bottom - work.top) as f32 / self.surface.scale).max(400.0);
        let max_w = views::CARD_WIDTH + views::SHADOW_INSET * 2.0 + 4.0;
        let anchor_bottom = self.state.grow_dir == GrowDir::Up;
        let animated = animate_height && self.config.animations_enabled && !self.state.dragging;

        self.surface.set_root(&self.gfx, built.root, (max_w, max_h), animated, anchor_bottom);
        let (px_w, px_h) = self.surface.px_size();
        if !self.state.is_expanded() {
            self.l1_height_px = px_h;
        }
        self.surface.pos = self.compute_window_pos(px_w, px_h);
        self.paint_only();
        self.sync_anim_timer();
        self.update_tray_tooltip();
    }

    fn paint_only(&mut self) {
        let state = DrawState {
            hovered: self.hovered_id,
            pressed: self.pressed_id,
            fx: &|_| None,
            custom: &|_, _, _| {},
        };
        self.surface.render(&self.gfx, &state);
    }

    fn sync_anim_timer(&mut self) {
        let need = self.surface.transitioning();
        if need && !self.anim_running {
            unsafe {
                let _ = SetTimer(Some(self.surface.hwnd), TIMER_ANIM, 16, None);
            }
            self.anim_running = true;
        } else if !need && self.anim_running {
            unsafe {
                let _ = KillTimer(Some(self.surface.hwnd), TIMER_ANIM);
            }
            self.anim_running = false;
        }
    }

    fn update_tray_tooltip(&mut self) {
        let active = self.view.tasks.iter().filter(|t| matches!(t.status, "active" | "waiting" | "listening")).count();
        let tip = if self.view.paused {
            "Agent Quota HUD · 已暂停".to_string()
        } else if active > 0 {
            format!("Agent Quota HUD · {active} 个活跃任务")
        } else {
            "Agent Quota HUD · 就绪".to_string()
        };
        self.tray.update(&tip, false);
    }

    fn on_engine_update(&mut self) {
        self.view = self.engine.shared.view();
        let now = time::now_ms();
        self.state.sync_with_view(&self.view, now);
        self.rebuild_and_render(false);
    }

    fn sync_cursor_presence(&mut self, now: i64) {
        if self.hidden || !self.surface.visible || self.drag.is_some() {
            return;
        }
        let mut pt = POINT::default();
        let mut rc = RECT::default();
        unsafe {
            if GetCursorPos(&mut pt).is_err() || GetWindowRect(self.surface.hwnd, &mut rc).is_err() {
                return;
            }
        }
        let pad = (views::SHADOW_INSET * self.surface.scale).round() as i32;
        let inside = pt.x >= rc.left + pad
            && pt.x <= rc.right - pad
            && pt.y >= rc.top + pad
            && pt.y <= rc.bottom - pad;
        if !inside && self.state.hovering {
            self.tracking_leave = false;
            self.state.set_hover(false, now);
            if self.hovered_id != 0 {
                self.hovered_id = 0;
                self.paint_only();
            }
        }
    }

    fn on_tick(&mut self) {
        let now = time::now_ms();
        self.sync_cursor_presence(now);
        let order_changed = self.state.sync_with_view(&self.view, now);
        let outcome = self.state.tick(now, &self.config);
        let frac_changed = match (self.countdown_fraction, outcome.countdown_fraction) {
            (None, None) => false,
            (Some(a), Some(b)) => (a - b).abs() > 0.025,
            _ => true,
        };
        self.countdown_fraction = outcome.countdown_fraction;

        // Refresh countdown labels periodically when expanded or sleeping tasks exist.
        let has_live_clock = self.state.is_expanded()
            || self.view.tasks.iter().any(|t| t.status == "sleeping");
        let second_boundary = has_live_clock && (now / 1000) != ((now - 120) / 1000);

        if outcome.level_changed {
            self.hovered_id = 0;
            self.pressed_id = 0;
            self.rebuild_and_render(true);
        } else if order_changed || frac_changed || second_boundary {
            self.rebuild_and_render(false);
        }
    }

    fn on_anim_frame(&mut self) {
        self.paint_only();
        self.sync_anim_timer();
    }

    fn apply_cursor(&self) {
        let resource = match self.cursor {
            CursorKind::Arrow => IDC_ARROW,
            CursorKind::Hand => IDC_HAND,
            CursorKind::Move => IDC_SIZEALL,
        };
        unsafe {
            let _ = SetCursor(LoadCursorW(None, resource).ok());
        }
    }

    fn on_mouse_move(&mut self, x: i32, y: i32) {
        let now = time::now_ms();
        if !self.tracking_leave {
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.surface.hwnd,
                dwHoverTime: 0,
            };
            unsafe {
                let _ = TrackMouseEvent(&mut tme);
            }
            self.tracking_leave = true;
        }
        self.state.set_hover(true, now);
        if self.countdown_fraction.take().is_some() {
            self.rebuild_and_render(false);
        }

        if let Some(drag) = &mut self.drag {
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
            }
            let dx = pt.x - drag.start_cursor.0;
            let dy = pt.y - drag.start_cursor.1;
            if !self.config.lock_position && (drag.moved || dx.abs() > DRAG_THRESHOLD_PX || dy.abs() > DRAG_THRESHOLD_PX) {
                if !drag.moved {
                    drag.moved = true;
                    self.state.set_dragging(true, now);
                    self.surface.cancel_transition();
                    self.pressed_id = 0;
                }
                let next_anchor = (drag.start_anchor.0 + dx, drag.start_anchor.1 + dy);
                self.cursor = CursorKind::Move;
                self.anchor = next_anchor;
                self.apply_cursor();
                let (px_w, px_h) = self.surface.px_size();
                self.surface.pos = self.compute_window_pos(px_w, px_h);
                self.surface.present();
            }
            return;
        }

        let (dx, dy) = self.surface.to_dip(x, y);
        let hit = self.surface.hit(dx, dy);
        let next_hover = hit.as_ref().map(|h| h.0).unwrap_or(0);
        let hand = hit.as_ref().is_some_and(|h| h.2);
        self.cursor = if hand {
            CursorKind::Hand
        } else if next_hover != 0 && !self.config.lock_position {
            CursorKind::Move
        } else {
            CursorKind::Arrow
        };
        self.apply_cursor();
        if next_hover != self.hovered_id {
            self.hovered_id = next_hover;
            self.paint_only();
            self.sync_anim_timer();
        }
    }

    fn on_mouse_leave(&mut self) {
        self.tracking_leave = false;
        let now = time::now_ms();
        self.state.set_hover(false, now);
        if self.hovered_id != 0 {
            self.hovered_id = 0;
            self.paint_only();
            self.sync_anim_timer();
        }
    }

    fn on_lbutton_down(&mut self, x: i32, y: i32) {
        let (dx, dy) = self.surface.to_dip(x, y);
        let hit_id = self.surface.hit(dx, dy).map(|h| h.0).unwrap_or(0);
        self.pressed_id = hit_id;
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
            SetCapture(self.surface.hwnd);
        }
        self.drag = Some(DragState {
            start_cursor: (pt.x, pt.y),
            start_anchor: self.anchor,
            moved: false,
            pressed_id: hit_id,
        });
        self.paint_only();
    }

    fn on_lbutton_up(&mut self, x: i32, y: i32) {
        unsafe {
            let _ = ReleaseCapture();
        }
        let now = time::now_ms();
        let Some(drag) = self.drag.take() else { return };
        self.pressed_id = 0;
        if drag.moved {
            self.state.set_dragging(false, now);
            // Snap anchor inside work area and persist to config.json.
            let (px_w, px_h) = self.surface.px_size();
            let pos = self.compute_window_pos(px_w, px_h);
            if self.state.is_expanded() && self.state.grow_dir == GrowDir::Up {
                self.anchor = (pos.0, pos.1 + px_h - self.l1_height_px);
            } else {
                self.anchor = pos;
            }
            self.config.pos_x = Some(self.anchor.0);
            self.config.pos_y = Some(self.anchor.1);
            self.config.save(&self.paths);
            self.paint_only();
            return;
        }

        let (dx, dy) = self.surface.to_dip(x, y);
        let released_id = self.surface.hit(dx, dy).map(|h| h.0).unwrap_or(0);
        if released_id != 0 && released_id == drag.pressed_id {
            self.handle_click(released_id);
        } else {
            self.paint_only();
        }
    }

    fn handle_click(&mut self, id: u32) {
        let grow = self.preferred_grow_dir();
        let mut animate = false;
        match id {
            views::ID_L1_CODEX => {
                self.state.click_l1_client(Source::Codex, grow);
                animate = true;
            }
            views::ID_L1_ANTIGRAVITY => {
                self.state.click_l1_client(Source::Antigravity, grow);
                animate = true;
            }
            views::ID_L1_CLAUDE => {
                self.state.click_l1_client(Source::ClaudeCode, grow);
                animate = true;
            }
            views::ID_L1_HANDLE | views::ID_SHELL => {
                self.state.toggle_l1_overview(grow);
                animate = true;
            }
            views::ID_SCOPE_ALL => self.state.select_scope(Scope::All),
            views::ID_SCOPE_CODEX => self.state.select_scope(Scope::Client(Source::Codex)),
            views::ID_SCOPE_ANTIGRAVITY => self.state.select_scope(Scope::Client(Source::Antigravity)),
            views::ID_SCOPE_CLAUDE => self.state.select_scope(Scope::Client(Source::ClaudeCode)),
            views::ID_BTN_PIN => self.state.toggle_pin(),
            views::ID_BTN_REFRESH => {
                self.engine.send(Command::RefreshAccounts);
                self.engine.send(Command::Rescan);
            }
            views::ID_BTN_COLLAPSE => {
                self.state.collapse_to_l1();
                animate = true;
            }
            views::ID_BTN_BACK => {
                self.state.step_back();
                animate = true;
            }
            views::ID_BTN_TOGGLE_COMPLETED => {
                self.state.show_completed = !self.state.show_completed;
                self.state.list_scroll = 0.0;
                animate = true;
            }
            views::ID_BTN_PERIOD_CYCLE => {
                self.config.period_mode = self.config.period_mode.next();
                if self.config.period_mode == PeriodMode::CustomRange {
                    let (s, e) = self.config.resolved_custom_range(time::now_ms());
                    self.config.custom_start = s;
                    self.config.custom_end = e;
                }
                self.config.save(&self.paths);
                animate = true;
            }
            views::ID_BTN_RANGE_START_PREV => self.adjust_custom_range(-1, 0),
            views::ID_BTN_RANGE_START_NEXT => self.adjust_custom_range(1, 0),
            views::ID_BTN_RANGE_END_PREV => self.adjust_custom_range(0, -1),
            views::ID_BTN_RANGE_END_NEXT => self.adjust_custom_range(0, 1),
            views::ID_BTN_RANGE_7D => self.set_custom_range_days(7),
            views::ID_BTN_RANGE_30D => self.set_custom_range_days(30),
            views::ID_BTN_CLAIM_UNATTR => {
                let target = match self.state.current_scope() {
                    Scope::All => None,
                    Scope::Client(s) => Some(s.client_kind()),
                };
                self.engine.send(Command::ClaimUnattributed(target));
            }
            views::ID_BTN_L3_OPEN => {
                if let Level::L3 { task_key, .. } = &self.state.level
                    && let Some(t) = self.view.tasks.iter().find(|t| &t.key == task_key)
                    && let Some(url) = format::task_deep_link(&t.session_id)
                {
                    control::open_url(&url);
                }
            }
            views::ID_BTN_L3_DISMISS => {
                if let Level::L3 { task_key, .. } = &self.state.level {
                    let key = task_key.clone();
                    self.engine.send(Command::Dismiss(key));
                    self.state.step_back();
                    animate = true;
                }
            }
            _ if id >= views::ID_TASK_ROW_BASE => {
                if let Some(key) = self.task_row_keys.get(&id).cloned() {
                    self.state.open_task(key);
                    animate = true;
                }
            }
            _ => {}
        }
        self.countdown_fraction = None;
        self.rebuild_and_render(animate);
    }

    fn adjust_custom_range(&mut self, delta_start: i64, delta_end: i64) {
        let now = time::now_ms();
        let today = time::local_day_key(now);
        let (mut start, mut end) = self.config.resolved_custom_range(now);
        if delta_start != 0
            && let Some(next) = time::shift_day_key(&start, delta_start)
            && next <= end
        {
            start = next;
        }
        if delta_end != 0
            && let Some(next) = time::shift_day_key(&end, delta_end)
            && next >= start
            && next <= today
        {
            end = next;
        }
        self.config.custom_start = start;
        self.config.custom_end = end;
        self.config.save(&self.paths);
    }

    fn set_custom_range_days(&mut self, days: i64) {
        let now = time::now_ms();
        let today = time::local_day_key(now);
        let start = time::shift_day_key(&today, -(days - 1).max(0)).unwrap_or_else(|| today.clone());
        self.config.period_mode = PeriodMode::CustomRange;
        self.config.custom_start = start;
        self.config.custom_end = today;
        self.config.save(&self.paths);
    }

    fn on_wheel(&mut self, delta: i16) {
        if !matches!(self.state.level, Level::L2 { .. }) || self.l2_max_scroll == 0 {
            return;
        }
        let step = if delta > 0 { -1.0 } else { 1.0 };
        let next = (self.state.list_scroll + step).clamp(0.0, self.l2_max_scroll as f32);
        if (next - self.state.list_scroll).abs() > 0.01 {
            self.state.list_scroll = next;
            self.rebuild_and_render(false);
        }
    }

    fn prepare_menu_state(&self) -> MenuState {
        let active = self.view.tasks.iter().filter(|t| matches!(t.status, "active" | "waiting" | "listening")).count();
        let status_line = if self.view.paused {
            "状态: 已暂停".into()
        } else if active > 0 {
            format!("状态: 运行中 ({active} 个活跃任务)")
        } else {
            "状态: 空闲待命".into()
        };
        let has_claimable = self.view.account_stats.codex.claimable_unattributed.is_some()
            || self.view.account_stats.antigravity.claimable_unattributed.is_some()
            || self.view.account_stats.claude.claimable_unattributed.is_some();
        MenuState {
            status_line,
            visible: !self.hidden,
            expanded: self.state.is_expanded(),
            pinned: self.state.is_pinned_at_current(),
            lock_position: self.config.lock_position,
            always_on_top: self.config.always_on_top,
            show_l1_dots: self.config.show_l1_status_dot,
            autostart: self.config.start_with_windows,
            paused: self.view.paused,
            has_claimable,
            period_mode: self.config.period_mode,
            l2_secs: self.config.l2_auto_collapse_secs,
            l3_secs: self.config.l3_auto_collapse_secs,
        }
    }

    fn apply_menu_command(&mut self, cmd: MenuCommand) {
        match cmd {
            MenuCommand::ToggleVisible => {
                self.hidden = !self.hidden;
                if self.hidden {
                    self.surface.hide();
                } else {
                    self.rebuild_and_render(false);
                    self.surface.show(false);
                }
            }
            MenuCommand::TogglePin => {
                self.state.toggle_pin();
                self.rebuild_and_render(false);
            }
            MenuCommand::ToggleLockPosition => {
                self.config.lock_position = !self.config.lock_position;
                self.config.save(&self.paths);
                self.rebuild_and_render(false);
            }
            MenuCommand::ToggleTopmost => {
                self.config.always_on_top = !self.config.always_on_top;
                self.surface.set_topmost(self.config.always_on_top);
                self.config.save(&self.paths);
            }
            MenuCommand::ToggleL1Dots => {
                self.config.show_l1_status_dot = !self.config.show_l1_status_dot;
                self.config.save(&self.paths);
                self.rebuild_and_render(false);
            }
            MenuCommand::RefreshQuotas => {
                self.engine.send(Command::RefreshAccounts);
                self.engine.send(Command::Rescan);
            }
            MenuCommand::ClaimUnattributed => {
                self.engine.send(Command::ClaimUnattributed(None));
            }
            MenuCommand::ResetPosition => {
                self.config.pos_x = None;
                self.config.pos_y = None;
                self.anchor = initial_anchor(&self.config, self.surface.hwnd, self.surface.scale);
                self.config.save(&self.paths);
                self.rebuild_and_render(false);
            }
            MenuCommand::ToggleAutostart => {
                self.config.start_with_windows = !self.config.start_with_windows;
                control::set_autostart(self.config.start_with_windows);
                self.config.save(&self.paths);
            }
            MenuCommand::OpenConfig => {
                self.config.save(&self.paths);
                control::open_path(&self.paths.config_path);
            }
            MenuCommand::TogglePause => {
                self.engine.send(Command::Pause(!self.view.paused));
            }
            MenuCommand::PresetFast => {
                self.config.l3_auto_collapse_secs = 8;
                self.config.l2_auto_collapse_secs = 5;
                self.config.save(&self.paths);
            }
            MenuCommand::PresetStandard => {
                self.config.l3_auto_collapse_secs = 12;
                self.config.l2_auto_collapse_secs = 8;
                self.config.save(&self.paths);
            }
            MenuCommand::PresetSlow => {
                self.config.l3_auto_collapse_secs = 25;
                self.config.l2_auto_collapse_secs = 15;
                self.config.save(&self.paths);
            }
            MenuCommand::PresetNever => {
                self.config.l3_auto_collapse_secs = 0;
                self.config.l2_auto_collapse_secs = 0;
                self.config.save(&self.paths);
            }
            MenuCommand::PeriodQuotaCycle => {
                self.config.period_mode = PeriodMode::QuotaCycle;
                self.config.save(&self.paths);
                self.rebuild_and_render(true);
            }
            MenuCommand::PeriodCalendarWeek => {
                self.config.period_mode = PeriodMode::CalendarWeek;
                self.config.save(&self.paths);
                self.rebuild_and_render(true);
            }
            MenuCommand::PeriodCustomRange => {
                let (s, e) = self.config.resolved_custom_range(time::now_ms());
                self.config.period_mode = PeriodMode::CustomRange;
                self.config.custom_start = s;
                self.config.custom_end = e;
                self.config.save(&self.paths);
                self.rebuild_and_render(true);
            }
            MenuCommand::Exit => unsafe {
                PostQuitMessage(0);
            },
        }
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    super::window_layer::on_message(hwnd, msg, lp);

    let taskbar_msg = TASKBAR_CREATED.with(|c| *c.borrow());
    if taskbar_msg != 0 && msg == taskbar_msg {
        with_app(|app| app.tray.readd("Agent Quota HUD"));
        return LRESULT(0);
    }

    match msg {
        WM_ENGINE_UPDATE => {
            with_app(|app| app.on_engine_update());
            LRESULT(0)
        }
        WM_TIMER => {
            match wp.0 {
                TIMER_ANIM => {
                    with_app(|app| app.on_anim_frame());
                }
                TIMER_TICK => {
                    with_app(|app| app.on_tick());
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            if (lp.0 & 0xFFFF) as u32 == HTCLIENT {
                with_app(|app| app.apply_cursor());
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_MOUSEMOVE => {
            let x = (lp.0 & 0xFFFF) as i16 as i32;
            let y = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
            with_app(|app| app.on_mouse_move(x, y));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with_app(|app| app.on_mouse_leave());
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lp.0 & 0xFFFF) as i16 as i32;
            let y = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
            with_app(|app| app.on_lbutton_down(x, y));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lp.0 & 0xFFFF) as i16 as i32;
            let y = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
            with_app(|app| app.on_lbutton_up(x, y));
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_SHOW_MENU, WPARAM(0), LPARAM(0));
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp.0 >> 16) & 0xFFFF) as i16;
            with_app(|app| app.on_wheel(delta));
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wp.0 == VK_ESCAPE.0 as usize {
                with_app(|app| {
                    if app.state.is_expanded() {
                        app.state.step_back();
                        app.rebuild_and_render(true);
                    }
                });
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            with_app(|app| {
                if app.surface.refresh_dpi() {
                    app.rebuild_and_render(false);
                }
            });
            LRESULT(0)
        }
        WM_TRAY => {
            let event = (lp.0 & 0xFFFF) as u32;
            match event {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                    with_app(|app| {
                        app.hidden = false;
                        app.rebuild_and_render(false);
                        app.surface.show(false);
                    });
                }
                WM_RBUTTONUP => unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_SHOW_MENU, WPARAM(1), LPARAM(0));
                },
                _ => {}
            }
            LRESULT(0)
        }
        WM_SHOW_MENU => {
            let prepared = with_app(|app| {
                app.state.set_menu_open(true, time::now_ms());
                (app.surface.hwnd, app.prepare_menu_state())
            });
            if let Some((owner, menu_state)) = prepared {
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                let chosen = tray::show_menu(owner, &menu_state, pt);
                with_app(|app| {
                    app.state.set_menu_open(false, time::now_ms());
                    if let Some(cmd) = chosen {
                        app.apply_menu_command(cmd);
                    }
                });
            }
            LRESULT(0)
        }
        WM_COPYDATA => {
            if lp.0 != 0 {
                let data = unsafe { &*(lp.0 as *const COPYDATASTRUCT) };
                if data.dwData == COPYDATA_COMMAND && !data.lpData.is_null() && data.cbData < 256 {
                    let bytes = unsafe { std::slice::from_raw_parts(data.lpData as *const u8, data.cbData as usize) };
                    if let Ok(cmd) = std::str::from_utf8(bytes) {
                        with_app(|app| match cmd.trim() {
                            "show" | "" => {
                                app.hidden = false;
                                app.rebuild_and_render(false);
                                app.surface.show(false);
                            }
                            "refresh" => {
                                app.engine.send(Command::RefreshAccounts);
                                app.engine.send(Command::Rescan);
                            }
                            "quit" => unsafe {
                                PostQuitMessage(0);
                            },
                            _ => {}
                        });
                        return LRESULT(1);
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_ANIM);
                let _ = KillTimer(Some(hwnd), TIMER_TICK);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}
