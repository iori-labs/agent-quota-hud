//! Process control: single instance mutex, WM_COPYDATA command forwarding,
//! URL/path opener and Windows startup registry entry.

use crate::paths::HudPaths;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, LPARAM, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_COPYDATA};
use windows::core::{HSTRING, w};

fn instance_suffix() -> String {
    std::env::var("AGENT_QUOTA_HUD_INSTANCE")
        .ok()
        .map(|s| s.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')).collect::<String>())
        .filter(|s| !s.is_empty())
        .map(|s| format!("-{s}"))
        .unwrap_or_default()
}

pub fn mutex_name() -> HSTRING {
    HSTRING::from(format!("Local\\AgentQuotaHUD{}", instance_suffix()))
}

pub fn main_class() -> HSTRING {
    HSTRING::from(format!("AgentQuotaHUD.Main{}", instance_suffix()))
}

pub const COPYDATA_COMMAND: usize = 0x4151_4801;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct InstanceGuard(HANDLE);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub fn acquire_instance() -> Option<InstanceGuard> {
    unsafe {
        let handle = CreateMutexW(None, true, &mutex_name()).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            return None;
        }
        Some(InstanceGuard(handle))
    }
}

pub fn send_command(command: &str) -> bool {
    unsafe {
        let Ok(hwnd) = FindWindowW(&main_class(), None) else { return false };
        if hwnd.is_invalid() {
            return false;
        }
        let bytes = command.as_bytes();
        let data = COPYDATASTRUCT {
            dwData: COPYDATA_COMMAND,
            cbData: bytes.len() as u32,
            lpData: bytes.as_ptr() as *mut _,
        };
        let mut result = 0usize;
        SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM(&data as *const _ as isize),
            SMTO_ABORTIFHUNG,
            2000,
            Some(&mut result),
        )
        .0 != 0
            && result != 0
    }
}

pub fn open_url(url: &str) {
    let _ = Command::new("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", url])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

pub fn open_path(path: &Path) {
    let _ = Command::new("explorer.exe")
        .arg(path)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

pub fn set_autostart(enabled: bool) {
    let run_key = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let value_name = w!("AgentQuotaHUD");
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, run_key, Some(0), KEY_SET_VALUE, &mut key).is_err() {
            return;
        }
        if enabled {
            let cmd = format!("\"{}\"", HudPaths::exe_path().display());
            let mut wide: Vec<u16> = cmd.encode_utf16().collect();
            wide.push(0);
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            let _ = RegSetValueExW(key, value_name, Some(0), REG_SZ, Some(bytes));
        } else {
            let _ = RegDeleteValueW(key, value_name);
        }
        let _ = RegCloseKey(key);
    }
}
