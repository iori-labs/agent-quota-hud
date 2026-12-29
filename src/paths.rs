//! Locations of Agent Quota HUD's own isolated state and read-only agent logs.

use std::env;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct HudPaths {
    /// `%LOCALAPPDATA%\AgentQuotaHUD` — config, ledgers, logs.
    pub state_root: PathBuf,
    pub config_path: PathBuf,
    pub home: PathBuf,
    /// `~/.codex`
    pub codex_home: PathBuf,
    /// `CLAUDE_CONFIG_DIR` or `~/.claude`
    pub claude_home: PathBuf,
}

impl HudPaths {
    pub fn resolve() -> Self {
        let home = env::var_os("AGENT_QUOTA_HUD_TEST_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("USERPROFILE").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("."));
        let state_root = if let Some(root) = env::var_os("AGENT_QUOTA_HUD_STATE_ROOT") {
            PathBuf::from(root)
        } else {
            let local = env::var_os("AGENT_QUOTA_HUD_TEST_LOCALAPPDATA")
                .or_else(|| env::var_os("LOCALAPPDATA"))
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join("AppData").join("Local"));
            local.join("AgentQuotaHUD")
        };
        let claude_home = env::var_os("AGENT_QUOTA_HUD_CLAUDE_HOME")
            .or_else(|| env::var_os("CLAUDE_CONFIG_DIR"))
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"));
        HudPaths {
            config_path: state_root.join("config.json"),
            codex_home: home.join(".codex"),
            state_root,
            home,
            claude_home,
        }
    }

    pub fn claude_settings_path(&self) -> PathBuf {
        self.claude_home.join("settings.json")
    }

    pub fn claude_status_path(&self) -> PathBuf {
        self.state_root.join("claude-status.json")
    }

    pub fn claude_account_path(&self) -> PathBuf {
        if self.claude_home == self.home.join(".claude") {
            self.home.join(".claude.json")
        } else {
            self.claude_home.join(".claude.json")
        }
    }

    pub fn log_path(&self) -> PathBuf {
        self.state_root.join("hud.log")
    }

    pub fn exe_path() -> PathBuf {
        env::current_exe().unwrap_or_else(|_| PathBuf::from("AgentQuotaHUD.exe"))
    }
}
