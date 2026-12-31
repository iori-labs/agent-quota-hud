//! System tray icon and clean Chinese context / tray popup menus.

use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR};

pub const WM_TRAY: u32 = WM_APP + 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuCommand {
    ToggleVisible = 101,
    TogglePin = 102,
    ToggleLockPosition = 103,
    ToggleTopmost = 104,
    ToggleL1Dots = 105,
    RefreshQuotas = 106,
    ClaimUnattributed = 107,
    ResetPosition = 108,
    ToggleAutostart = 109,
    OpenConfig = 110,
    TogglePause = 111,
    ToggleAutoHide = 112,
    PresetFast = 120,
    PresetStandard = 121,
    PresetSlow = 122,
    PresetNever = 123,
    PeriodQuotaCycle = 130,
    PeriodCalendarWeek = 131,
    PeriodCustomRange = 132,
    Exit = 199,
}

impl MenuCommand {
    pub fn from_id(id: u32) -> Option<Self> {
        use MenuCommand::*;
        [
            ToggleVisible,
            TogglePin,
            ToggleLockPosition,
            ToggleTopmost,
            ToggleL1Dots,
            RefreshQuotas,
            ClaimUnattributed,
            ResetPosition,
            ToggleAutostart,
            OpenConfig,
            TogglePause,
            ToggleAutoHide,
            PresetFast,
            PresetStandard,
            PresetSlow,
            PresetNever,
            PeriodQuotaCycle,
            PeriodCalendarWeek,
            PeriodCustomRange,
            Exit,
        ]
        .into_iter()
        .find(|c| *c as u32 == id)
    }
}

pub struct MenuState {
    pub status_line: String,
    pub visible: bool,
    pub expanded: bool,
    pub pinned: bool,
    pub lock_position: bool,
    pub auto_hide: bool,
    pub dock_edge: crate::config::DockEdge,
    pub always_on_top: bool,
    pub show_l1_dots: bool,
    pub autostart: bool,
    pub paused: bool,
    pub has_claimable: bool,
    pub period_mode: crate::config::PeriodMode,
    pub l2_secs: u64,
    pub l3_secs: u64,
}

pub struct Tray {
    hwnd: HWND,
    added: bool,
}

fn fill(buffer: &mut [u16], text: &str) {
    let wide: Vec<u16> = text.encode_utf16().take(buffer.len() - 1).collect();
    buffer[..wide.len()].copy_from_slice(&wide);
    buffer[wide.len()] = 0;
}

impl Tray {
    pub fn new(hwnd: HWND, tip: &str) -> Self {
        let mut tray = Self { hwnd, added: false };
        tray.update(tip, true);
        tray
    }

    fn data(&self, tip: &str) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            ..Default::default()
        };
        unsafe {
            let instance = GetModuleHandleW(None).ok();
            data.hIcon = LoadIconW(instance.map(|m| m.into()), PCWSTR(std::ptr::without_provenance(1))).unwrap_or_default();
        }
        fill(&mut data.szTip, tip);
        data
    }

    pub fn update(&mut self, tip: &str, add: bool) {
        let data = self.data(tip);
        unsafe {
            if add || !self.added {
                self.added = Shell_NotifyIconW(NIM_ADD, &data).as_bool();
            } else {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
            }
        }
    }

    pub fn readd(&mut self, tip: &str) {
        self.added = false;
        self.update(tip, true);
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        let data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            ..Default::default()
        };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
        }
    }
}

unsafe fn append(menu: HMENU, id: u32, text: &str, checked: bool, enabled: bool) {
    let mut flags = MF_STRING;
    if checked {
        flags |= MF_CHECKED;
    }
    if !enabled {
        flags |= MF_GRAYED;
    }
    unsafe {
        let _ = AppendMenuW(menu, flags, id as usize, &HSTRING::from(text));
    }
}

pub fn show_menu(owner: HWND, state: &MenuState, at: POINT) -> Option<MenuCommand> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        append(menu, 0, &state.status_line, false, false);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        append(
            menu,
            MenuCommand::ToggleVisible as u32,
            if state.visible { "隐藏桌面卡片" } else { "显示桌面卡片" },
            false,
            true,
        );
        append(
            menu,
            MenuCommand::TogglePin as u32,
            if state.pinned { "取消固定当前视图 (Pin)" } else { "固定当前视图 (Pin)" },
            state.pinned,
            state.expanded,
        );
        append(menu, MenuCommand::RefreshQuotas as u32, "立即刷新三家配额", false, true);
        if state.has_claimable {
            append(menu, MenuCommand::ClaimUnattributed as u32, "认领本周期未归属用量", false, true);
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        let period_sub = CreatePopupMenu().ok()?;
        append(
            period_sub,
            MenuCommand::PeriodQuotaCycle as u32,
            "周额度区间 (默认)",
            state.period_mode == crate::config::PeriodMode::QuotaCycle,
            true,
        );
        append(
            period_sub,
            MenuCommand::PeriodCalendarWeek as u32,
            "本周日期区间 (周一至今)",
            state.period_mode == crate::config::PeriodMode::CalendarWeek,
            true,
        );
        append(
            period_sub,
            MenuCommand::PeriodCustomRange as u32,
            "自定义日期区间",
            state.period_mode == crate::config::PeriodMode::CustomRange,
            true,
        );
        let _ = AppendMenuW(menu, MF_POPUP, period_sub.0 as usize, &HSTRING::from("统计区间"));

        let sub = CreatePopupMenu().ok()?;
        append(sub, MenuCommand::PresetFast as u32, "快速 (L3 8s → L2 5s)", state.l3_secs == 8 && state.l2_secs == 5, true);
        append(sub, MenuCommand::PresetStandard as u32, "标准 (L3 12s → L2 8s)", state.l3_secs == 12 && state.l2_secs == 8, true);
        append(sub, MenuCommand::PresetSlow as u32, "舒缓 (L3 25s → L2 15s)", state.l3_secs == 25 && state.l2_secs == 15, true);
        append(sub, MenuCommand::PresetNever as u32, "关闭自动折叠", state.l3_secs == 0 && state.l2_secs == 0, true);
        let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, &HSTRING::from("自动折叠节奏"));

        append(
            menu,
            MenuCommand::ToggleAutoHide as u32,
            &format!("贴边自动缩进 ({})", state.dock_edge.label()),
            state.auto_hide,
            true,
        );
        append(menu, MenuCommand::ToggleLockPosition as u32, "锁定卡片位置", state.lock_position, true);
        append(menu, MenuCommand::ToggleTopmost as u32, "始终置顶", state.always_on_top, true);
        append(menu, MenuCommand::ToggleL1Dots as u32, "L1 显示活跃色点", state.show_l1_dots, true);
        append(menu, MenuCommand::ResetPosition as u32, "重置卡片位置", false, true);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        append(menu, MenuCommand::ToggleAutostart as u32, "开机自动启动", state.autostart, true);
        append(menu, MenuCommand::TogglePause as u32, if state.paused { "恢复监控" } else { "暂停监控" }, state.paused, true);
        append(menu, MenuCommand::OpenConfig as u32, "打开配置文件 (config.json)", false, true);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        append(menu, MenuCommand::Exit as u32, "退出 Agent Quota HUD", false, true);

        let _ = SetForegroundWindow(owner);
        let id = TrackPopupMenuEx(menu, (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY).0, at.x, at.y, owner, None);
        let _ = PostMessageW(Some(owner), WM_NULL, Default::default(), Default::default());
        let _ = DestroyMenu(menu);
        MenuCommand::from_id(id.0 as u32)
    }
}
