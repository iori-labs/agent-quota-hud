//! Claude subscription limits and the signed-in account.
//!
//! Claude Code never logs its 5-hour and weekly limits. It passes them to the
//! user's status line command, so `AgentQuotaHUD.exe claude-statusline`
//! keeps a small whitelisted copy for the HUD. The desktop app runs no status
//! line; for it the HUD asks the installed, signed-in CLI for its `/usage`
//! report, which uses no tokens. The CLI keeps its own credentials: the HUD
//! never opens them. The account comes from the `oauthAccount` section of
//! `.claude.json`; that section holds no credential and only a hash of the ID
//! and a masked address leave this module.

use super::account_stats::{AccountIdentity, ClientKind, QUOTA_STALE_MS};
use super::antigravity_quota::{OfficialReport, Reading, Window};
use crate::paths::HudPaths;
use crate::util::{fsx, json, time};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The documented payload is a few KB; stop reading long before trouble.
const MAX_PAYLOAD: u64 = 1024 * 1024;
const RESET_JITTER_MS: i64 = 15 * 60_000;

/// One query starts the whole CLI for some seconds, so ask rarely: usage moves
/// the limits only while Claude is in use.
pub const QUERY_ACTIVE_MS: i64 = 5 * 60_000;
pub const QUERY_IDLE_MS: i64 = 30 * 60_000;
pub const QUERY_RETRY_MS: i64 = 10 * 60_000;
/// Opening settings or a window reset may ask sooner, but not in a burst.
pub const QUERY_GAP_MS: i64 = 60_000;
/// Without newer usage a reading holds until the next idle query is overdue.
pub const IDLE_STALE_MS: i64 = QUERY_IDLE_MS + 5 * 60_000;
/// Usually 8 seconds; a busy PC was seen to need 46.
const QUERY_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, PartialEq)]
pub enum Account {
    SignedIn(AccountIdentity),
    /// No account section: signed out, or an API key / third-party provider.
    SignedOut,
    /// Being rewritten or locked; keep the previous answer and retry.
    Unreadable,
}

pub fn read_account(path: &Path) -> Account {
    // Everything else in this file is skipped by the parser.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Document { oauth_account: Option<Section> }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Section {
        account_uuid: Option<String>,
        email_address: Option<String>,
        organization_uuid: Option<String>,
        organization_type: Option<String>,
    }
    let Ok(text) = fsx::read_text(path) else {
        return if matches!(path.try_exists(), Ok(false)) { Account::SignedOut } else { Account::Unreadable };
    };
    let Ok(document) = serde_json::from_str::<Document>(&text) else { return Account::Unreadable };
    let Some(section) = document.oauth_account else { return Account::SignedOut };
    let email = section.email_address.as_deref();
    let fallback = section.organization_uuid.as_deref().zip(email).map(|(org, mail)| format!("{org}:{mail}"));
    let id = section.account_uuid.filter(|id| !id.trim().is_empty()).or(fallback).unwrap_or_default();
    let plan = section.organization_type.as_deref().filter(|kind| kind.starts_with("claude_"));
    AccountIdentity::from_stable_id(ClientKind::ClaudeCode, &id, email, plan).map_or(Account::SignedOut, Account::SignedIn)
}

/// The bridge file as the engine sees it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub reading: Option<Reading>,
    pub account_key: Option<String>,
    /// Exact context window of the session that wrote the file.
    pub window: Option<(String, i64)>,
}

fn stored_window(node: &Value) -> Option<Window> {
    let used = node.get("used_percentage")?.as_f64().filter(|v| v.is_finite())?;
    Some(Window { remaining: (100.0 - used).clamp(0.0, 100.0), reset_at: node.get("resets_at_ms").and_then(Value::as_i64) })
}

pub fn parse_status(text: &str) -> Option<Status> {
    let doc: Value = serde_json::from_str(text).ok()?;
    let limits = &doc["limits"];
    let (five_hour, weekly) = (stored_window(&limits["five_hour"]), stored_window(&limits["seven_day"]));
    let at = limits["observed_at_ms"].as_i64();
    Some(Status {
        reading: at.filter(|_| five_hour.is_some() || weekly.is_some()).map(|at| Reading { five_hour, weekly, at }),
        account_key: doc["account_key"].as_str().map(str::to_string),
        window: doc["session_id"].as_str().map(str::to_string).zip(doc["context_window_size"].as_i64().filter(|n| *n > 0)),
    })
}

/// A reading is current for ten minutes once Claude was used after it, longer
/// while nothing changed, and each window until it resets.
pub fn live(mut reading: Reading, used_at: i64, now: i64) -> Option<Reading> {
    let limit = if used_at > reading.at { QUOTA_STALE_MS } else { IDLE_STALE_MS };
    if !(-5_000..limit).contains(&now.saturating_sub(reading.at)) { return None; }
    for window in [&mut reading.five_hour, &mut reading.weekly] {
        if window.is_some_and(|w| w.reset_at.is_some_and(|at| at <= now)) { *window = None; }
    }
    (reading.five_hour.is_some() || reading.weekly.is_some()).then_some(reading)
}

// ------------------------------------------------------------ official query

/// The native install first, then PATH. Relative PATH entries are ignored so a
/// project cannot supply the program.
fn claude_binary(paths: &HudPaths) -> Option<PathBuf> {
    let native = paths.home.join(".local").join("bin").join("claude.exe");
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::iter::once(native)
        .chain(std::env::split_paths(&path).filter(|dir| dir.is_absolute()).map(|dir| dir.join("claude.exe")))
        .find(|exe| exe.is_file())
}

/// The plan-wide windows of one output line; model-specific ones are skipped.
fn parse_usage(line: &str) -> Option<(Option<Window>, Option<Window>)> {
    if !line.contains("\"usage_report\"") { return None; }
    let root: Value = serde_json::from_str(line).ok()?;
    let limits = root.pointer("/usage_report/rate_limits/limits")?.as_array()?;
    let window = |kind: &str| {
        let limit = limits.iter().find(|l| l["kind"] == kind && l["scope"].is_null())?;
        let used = limit["percent"].as_f64().filter(|v| v.is_finite())?;
        Some(Window { remaining: (100.0 - used).clamp(0.0, 100.0), reset_at: reset_ms(&limit["resets_at"]) })
    };
    let (five_hour, weekly) = (window("session"), window("weekly_all"));
    (five_hour.is_some() || weekly.is_some()).then_some((five_hour, weekly))
}

fn finish(child: &mut Child, patience: Duration) {
    let deadline = Instant::now() + patience;
    while Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) { return; }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn query_usage(paths: &HudPaths) -> Option<(Option<Window>, Option<Window>)> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
    let mut command = Command::new(claude_binary(paths)?);
    // A HUD started from a Claude session inherits that session's variables,
    // which would change the account or the endpoint of the query.
    for (name, _) in std::env::vars_os() {
        let upper = name.to_string_lossy().to_ascii_uppercase();
        if (upper.starts_with("CLAUDE") || upper.starts_with("ANTHROPIC")) && upper != "CLAUDE_CONFIG_DIR" {
            command.env_remove(&name);
        }
    }
    // Nothing is loaded, saved or allowed to run besides the report itself.
    let mut child = command
        .args(["-p", "/usage", "--output-format", "stream-json", "--verbose"])
        .args(["--no-session-persistence", "--safe-mode", "--strict-mcp-config", "--tools", ""])
        .current_dir(&paths.state_root)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
        .spawn().ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        // Keep draining after the answer so the CLI can exit normally.
        for line in BufReader::new(stdout.take(4 * MAX_PAYLOAD)).lines().map_while(Result::ok) {
            if let Some(windows) = parse_usage(&line) { let _ = tx.send(windows); }
        }
    });
    let windows = rx.recv_timeout(QUERY_TIMEOUT).ok();
    finish(&mut child, Duration::from_secs(if windows.is_some() { 10 } else { 1 }));
    windows
}

/// Blocks for some seconds; call it from a helper thread.
pub fn read_report(paths: &HudPaths) -> Option<OfficialReport> {
    let Account::SignedIn(account) = read_account(&paths.claude_account_path()) else { return None };
    let at = time::now_ms();
    let (five_hour, weekly) = query_usage(paths)?;
    // A sign-in during the query leaves the owner of the answer unknown.
    match read_account(&paths.claude_account_path()) {
        Account::SignedIn(now) if now.key != account.key => return None,
        Account::SignedOut => return None,
        _ => {}
    }
    Some(OfficialReport { reading: Reading { five_hour, weekly, at }, account: Some(account) })
}

// --------------------------------------------------------- status line bridge

/// Unix seconds as documented; tolerate milliseconds and ISO text.
fn reset_ms(value: &Value) -> Option<i64> {
    if let Some(text) = value.as_str() { return time::parse_iso(text); }
    let number = value.as_f64().filter(|v| v.is_finite() && *v > 0.0)?;
    Some(if number < 1e11 { (number * 1000.0) as i64 } else { number as i64 })
}

/// Idle sessions repeat the limits of their own last response. Within one
/// window usage only grows, so a lower recent value is older news.
fn merge_window(new: &Value, stored: &Value, stored_is_recent: bool) -> Value {
    let Some(used) = new.get("used_percentage").and_then(Value::as_f64).filter(|v| v.is_finite()) else {
        return if stored_is_recent { stored.clone() } else { Value::Null };
    };
    let reset = new.get("resets_at").and_then(reset_ms);
    let fresh = json!({"used_percentage": used.clamp(0.0, 100.0), "resets_at_ms": reset});
    if !stored_is_recent { return fresh; }
    let (Some(old_used), Some(old_reset), Some(reset)) = (stored["used_percentage"].as_f64(), stored["resets_at_ms"].as_i64(), reset) else {
        return fresh;
    };
    let older_window = reset < old_reset - RESET_JITTER_MS;
    let same_window = (reset - old_reset).abs() <= RESET_JITTER_MS;
    if older_window || (same_window && used < old_used) { stored.clone() } else { fresh }
}

/// Turns one status line payload into the bridge document. Only the fields
/// below are copied; paths, prompts, costs and unknown fields are dropped.
fn bridge(payload: &Value, previous: &Value, account_key: Option<&str>, now: i64) -> Value {
    let same_account = previous["account_key"].as_str() == account_key;
    let stored = if same_account { previous["limits"].clone() } else { Value::Null };
    let recent = stored["observed_at_ms"].as_i64().is_some_and(|at| (0..QUOTA_STALE_MS).contains(&now.saturating_sub(at)));
    let limits = &payload["rate_limits"];
    let reported = ["five_hour", "seven_day"].iter().any(|key| limits[*key]["used_percentage"].is_number());
    let limits = if reported {
        json!({
            "observed_at_ms": now,
            "five_hour": merge_window(&limits["five_hour"], &stored["five_hour"], recent),
            "seven_day": merge_window(&limits["seven_day"], &stored["seven_day"], recent),
        })
    } else {
        // Absent until the session's first response: keep the last reading.
        stored
    };
    let text = |value: &Value| value.as_str().map(|s| s.chars().take(80).collect::<String>());
    json!({
        "version": 1,
        "updated_at_ms": now,
        "account_key": account_key,
        "session_id": text(&payload["session_id"]),
        "model": text(&payload["model"]["id"]),
        "context_window_size": payload["context_window"]["context_window_size"].as_i64(),
        "limits": limits,
    })
}

/// What the terminal shows. The command replaces an empty status line, so it
/// prints something useful instead of leaving a blank row.
fn status_line(payload: &Value, document: &Value, now: i64) -> String {
    let mut parts = Vec::new();
    if let Some(model) = payload["model"]["display_name"].as_str().or(payload["model"]["id"].as_str()) {
        parts.push(model.chars().filter(|c| !c.is_control()).take(40).collect());
    }
    if let Some(used) = payload["context_window"]["used_percentage"].as_f64() { parts.push(format!("ctx {used:.0}%")); }
    for (label, key) in [("5h", "five_hour"), ("7d", "seven_day")] {
        if let Some(window) = stored_window(&document["limits"][key]).filter(|w| w.reset_at.is_none_or(|at| at > now)) {
            parts.push(format!("{label} {:.0}% left", window.remaining));
        }
    }
    if parts.is_empty() { "Claude Code".into() } else { parts.join(" | ") }
}

/// `AgentQuotaHUD.exe claude-statusline`: reads the payload from stdin.
/// `--install` and `--remove` change Claude Code's settings (installer).
pub fn run_bridge(args: &[String]) -> i32 {
    let paths = HudPaths::resolve();
    match args.first().map(String::as_str) {
        None => {}
        Some(flag @ ("--install" | "--remove")) => {
            return match set_bridge(&paths, flag == "--install") {
                Ok(()) => 0,
                Err(BridgeError::Custom) => 3,
                Err(BridgeError::NoClaude) => 4,
                Err(BridgeError::Unreadable) => 5,
                Err(BridgeError::Failed) => 1,
            };
        }
        Some(_) => return 2,
    }
    let mut text = String::new();
    if std::io::stdin().lock().take(MAX_PAYLOAD).read_to_string(&mut text).is_err() { return 1; }
    let Ok(payload) = json::parse_lenient(&text) else { return 1 };
    if !payload.is_object() { return 1; }
    let now = time::now_ms();
    let target = paths.claude_status_path();
    let previous = fsx::read_text(&target).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    let account = read_account(&paths.claude_account_path());
    let key = match &account {
        Account::SignedIn(identity) => Some(identity.key.as_str()),
        Account::SignedOut => None,
        // Keep the file's owner when the account is momentarily unreadable.
        Account::Unreadable => previous["account_key"].as_str(),
    };
    let document = bridge(&payload, &previous, key, now);
    // A failed write must not blank the user's status line.
    let _ = fsx::write_atomic(&target, document.to_string().as_bytes());
    let mut out = std::io::stdout().lock();
    let shown = writeln!(out, "{}", status_line(&payload, &document, now)).and_then(|_| out.flush());
    if shown.is_ok() { 0 } else { 1 }
}

// ------------------------------------------------------ status line settings

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Bridge {
    /// No Claude Code settings folder, or its settings cannot be parsed.
    #[default]
    Unavailable,
    Off,
    On,
    /// The user has another status line; the HUD never replaces it.
    Custom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeError { NoClaude, Unreadable, Custom, Failed }

fn read_settings(path: &Path) -> Result<Map<String, Value>, BridgeError> {
    match std::fs::read_to_string(path) {
        // Strict on purpose: comments would be lost when writing it back.
        Ok(text) => serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|_| BridgeError::Unreadable),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(_) => Err(BridgeError::Unreadable),
    }
}

/// Only a command that is nothing but ours; a wrapper script is the user's.
fn is_own(command: &str) -> bool {
    command
        .trim()
        .strip_suffix(" claude-statusline")
        .is_some_and(|exe| exe.to_ascii_lowercase().ends_with("/agentquotahud.exe") && !exe.contains(char::is_whitespace))
}

fn bridge_in(settings: &Map<String, Value>) -> Bridge {
    match settings.get("statusLine") {
        None | Some(Value::Null) => Bridge::Off,
        Some(line) if line["command"].as_str().is_some_and(is_own) => Bridge::On,
        Some(_) => Bridge::Custom,
    }
}

pub fn bridge_state(paths: &HudPaths) -> Bridge {
    if !paths.claude_home.is_dir() { return Bridge::Unavailable; }
    read_settings(&paths.claude_settings_path()).map_or(Bridge::Unavailable, |settings| bridge_in(&settings))
}

/// Claude Code runs the command through Git Bash or PowerShell. Forward
/// slashes without quotes are the one spelling both understand.
fn shell_command(exe: &Path) -> Option<String> {
    let plain = |path: &Path| {
        let text = path.to_str()?.trim_start_matches(r"\\?\").replace('\\', "/");
        text.chars().all(|c| c.is_alphanumeric() || matches!(c, ':' | '/' | '.' | '-' | '_')).then_some(text)
    };
    let exe = plain(exe).or_else(|| plain(&fsx::short_path(exe)?))?;
    Some(format!("{exe} claude-statusline"))
}

/// The installed copy when there is one: cache copies move with each version.
fn bridge_exe(_paths: &HudPaths) -> Option<PathBuf> {
    std::env::current_exe().ok()
}

/// Adds or removes the HUD's `statusLine` entry. Other settings keep their
/// values and order, and the previous file is kept as a backup beside it.
pub fn set_bridge(paths: &HudPaths, on: bool) -> Result<(), BridgeError> {
    if !paths.claude_home.is_dir() { return Err(BridgeError::NoClaude); }
    // Follow a linked settings file instead of replacing the link.
    let path = paths.claude_settings_path();
    let path = std::fs::canonicalize(&path).unwrap_or(path);
    let mut settings = read_settings(&path)?;
    match (bridge_in(&settings), on) {
        (Bridge::Off, false) => return Ok(()),
        (Bridge::Custom, _) => return Err(BridgeError::Custom),
        _ => {}
    }
    if on {
        let command = bridge_exe(paths).as_deref().and_then(shell_command).ok_or(BridgeError::Failed)?;
        let entry = json!({"type": "command", "command": command});
        if settings.get("statusLine") == Some(&entry) { return Ok(()); }
        settings.insert("statusLine".into(), entry);
    } else {
        settings.shift_remove("statusLine");
    }
    if path.exists() {
        let stamp: String = time::local_iso(time::now_ms()).chars().take(19).filter(char::is_ascii_digit).collect();
        std::fs::copy(&path, path.with_file_name(format!("settings.hud-backup-{stamp}.json"))).map_err(|_| BridgeError::Failed)?;
    }
    let text = serde_json::to_string_pretty(&Value::Object(settings)).map_err(|_| BridgeError::Failed)?;
    fsx::write_atomic(&path, (text + "\n").as_bytes()).map_err(|_| BridgeError::Failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_798_000_000_000;

    fn payload(session: &str, five: f64, week: f64) -> Value {
        json!({
            "session_id": session, "cwd": "C:\\private\\project", "transcript_path": "C:\\private\\log.jsonl",
            "workspace": {"current_dir": "C:\\private\\project"},
            "model": {"id": "claude-opus-5-6", "display_name": "Opus 5.6"},
            "context_window": {"context_window_size": 1_000_000, "used_percentage": 23.4},
            "rate_limits": {
                "five_hour": {"used_percentage": five, "resets_at": (NOW + 3_600_000) / 1000},
                "seven_day": {"used_percentage": week, "resets_at": (NOW + 3 * 86_400_000) / 1000}
            }
        })
    }

    #[test]
    fn parses_statusline_payload_and_marks_stale() {
        let document = bridge(&payload("s1", 39.0, 21.5), &Value::Null, Some("claude:abc"), NOW);
        let text = document.to_string();
        assert!(!text.contains("private"), "{text}");
        let status = parse_status(&text).unwrap();
        assert_eq!(status.account_key.as_deref(), Some("claude:abc"));
        assert_eq!(status.window, Some(("s1".into(), 1_000_000)));
        let reading = status.reading.unwrap();
        assert_eq!(reading.five_hour, Some(Window { remaining: 61.0, reset_at: Some(NOW + 3_600_000) }));
        assert_eq!(reading.weekly, Some(Window { remaining: 78.5, reset_at: Some(NOW + 3 * 86_400_000) }));
        assert_eq!(status_line(&payload("s1", 39.0, 21.5), &document, NOW), "Opus 5.6 | ctx 23% | 5h 61% left | 7d 78% left");

        let used = NOW + 1;
        assert_eq!(live(reading, used, NOW + QUOTA_STALE_MS - 1), Some(reading));
        assert_eq!(live(reading, used, NOW + QUOTA_STALE_MS), None);
        // Nothing was used since: the limits cannot have moved on this PC.
        assert_eq!(live(reading, NOW, NOW + IDLE_STALE_MS - 1), Some(reading));
        assert_eq!(live(reading, NOW, NOW + IDLE_STALE_MS), None);
        let late = Reading { at: NOW + 3_600_000, ..reading };
        assert_eq!(live(late, NOW, NOW + 3_600_000).unwrap().five_hour, None); // the window has reset
        assert!(live(late, NOW, NOW + 3_600_000).unwrap().weekly.is_some());
    }

    #[test]
    fn usage_report_yields_the_plan_wide_windows() {
        let line = |limits: Value| json!({"type": "assistant", "local_command_run": {"command": "usage"},
            "usage_report": {"session": {}, "rate_limits": {"limits": limits}}}).to_string();
        let limit = |kind: &str, percent: Value, scope: Value| json!({"kind": kind, "group": "x", "percent": percent,
            "resets_at": "2026-12-22T19:20:00+00:00", "scope": scope, "severity": "normal", "is_active": true});
        let (five_hour, weekly) = parse_usage(&line(json!([
            limit("weekly_all", json!(99), json!({"model": "opus"})), limit("session", json!(11), Value::Null),
            limit("weekly_all", json!(56.5), Value::Null),
        ]))).unwrap();
        assert_eq!(five_hour, Some(Window { remaining: 89.0, reset_at: time::parse_iso("2026-12-22T19:20:00Z") }));
        assert!(five_hour.unwrap().reset_at.is_some());
        assert_eq!(weekly.unwrap().remaining, 43.5);
        let (five_hour, weekly) = parse_usage(&line(json!([limit("session", json!(120), Value::Null)]))).unwrap();
        assert_eq!((five_hour.unwrap().remaining, weekly), (0.0, None));
        for text in [line(json!([])), line(json!([limit("session", Value::Null, Value::Null)])), line(Value::Null),
            r#"{"type":"result","result":"Current session: 10% used"}"#.into(), r#"{"usage_report":"#.into()] {
            assert_eq!(parse_usage(&text), None, "{text}");
        }
    }

    #[test]
    fn idle_sessions_and_account_changes_do_not_overwrite_newer_limits() {
        let used = |doc: &Value| (doc["limits"]["five_hour"]["used_percentage"].as_f64(), doc["limits"]["seven_day"]["used_percentage"].as_f64());
        let first = bridge(&payload("busy", 60.0, 30.0), &Value::Null, Some("claude:a"), NOW);
        let idle = bridge(&payload("idle", 20.0, 12.0), &first, Some("claude:a"), NOW + 1000);
        assert_eq!(used(&idle), (Some(60.0), Some(30.0)));
        // A session without a response yet has no limits to report.
        let mut starting = payload("new", 0.0, 0.0);
        starting.as_object_mut().unwrap().remove("rate_limits");
        let kept = bridge(&starting, &idle, Some("claude:a"), NOW + 2000);
        assert_eq!(used(&kept), (Some(60.0), Some(30.0)));
        assert_eq!(kept["limits"]["observed_at_ms"], NOW + 1000);
        // Limits belong to one account.
        assert!(bridge(&starting, &kept, Some("claude:b"), NOW + 3000)["limits"].is_null());
        assert_eq!(used(&bridge(&payload("b", 5.0, 6.0), &kept, Some("claude:b"), NOW + 3000)), (Some(5.0), Some(6.0)));
        // A lower value is accepted once the stored one is old, or after a reset.
        assert_eq!(used(&bridge(&payload("later", 20.0, 12.0), &first, Some("claude:a"), NOW + QUOTA_STALE_MS)), (Some(20.0), Some(12.0)));
        let mut reset = payload("busy", 1.0, 31.0);
        reset["rate_limits"]["five_hour"]["resets_at"] = json!((NOW + 6 * 3_600_000) / 1000);
        assert_eq!(used(&bridge(&reset, &first, Some("claude:a"), NOW + 4000)), (Some(1.0), Some(31.0)));
    }

    #[test]
    fn status_line_setting_is_merged_backed_up_and_never_overwritten() {
        let root = std::env::temp_dir().join(format!("hud-claude-bridge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut paths = HudPaths::resolve();
        paths.home = root.clone();
        paths.claude_home = root.join(".claude");
        let file = paths.claude_settings_path();
        let backups = || std::fs::read_dir(&paths.claude_home).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains("hud-backup")).count();
        assert_eq!((bridge_state(&paths), set_bridge(&paths, true)), (Bridge::Unavailable, Err(BridgeError::NoClaude)));

        std::fs::create_dir_all(&paths.claude_home).unwrap();
        let original = "{\n  \"zeta\": \"\u{4e2d}\u{6587}\",\n  \"alpha\": {\n    \"b\": 1.5,\n    \"a\": [\n      1\n    ]\n  }\n}\n";
        std::fs::write(&file, original).unwrap();
        assert_eq!(bridge_state(&paths), Bridge::Off);
        for (text, state, error) in [
            (r#"{"statusLine":{"type":"command","command":"~/mine.sh"}}"#, Bridge::Custom, BridgeError::Custom),
            (r#"{"statusLine":{"type":"command","command":"tee >(C:/x/AgentQuotaHUD.exe claude-statusline) | mine"}}"#, Bridge::Custom, BridgeError::Custom),
            ("{ // comment\n}", Bridge::Unavailable, BridgeError::Unreadable),
            ("[]", Bridge::Unavailable, BridgeError::Unreadable),
        ] {
            std::fs::write(&file, text).unwrap();
            assert_eq!((bridge_state(&paths), set_bridge(&paths, true), set_bridge(&paths, false)), (state, Err(error), Err(error)));
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        }
        assert_eq!(shell_command(Path::new(r"C:\no such dir\AgentQuotaHUD.exe")), None);
        assert_eq!(backups(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn account_section_yields_a_masked_identity_only() {
        let dir = std::env::temp_dir().join(format!("hud-claude-account-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".claude.json");
        assert_eq!(read_account(&path), Account::SignedOut);
        std::fs::write(&path, json!({"projects": {"x": {}}, "oauthAccount": {
            "accountUuid": "00000000-1111-2222-3333-444444444444", "emailAddress": "alice@example.com",
            "organizationUuid": "org", "organizationType": "claude_pro"}}).to_string()).unwrap();
        let Account::SignedIn(identity) = read_account(&path) else { panic!("signed in") };
        assert_eq!(identity.label, "a***@example.com (Pro)");
        assert!(identity.key.starts_with("claude:") && !identity.key.contains("1111"));
        std::fs::write(&path, r#"{"primaryApiKey":"unused"}"#).unwrap();
        assert_eq!(read_account(&path), Account::SignedOut);
        std::fs::write(&path, r#"{"oauthAccount":{"accou"#).unwrap();
        assert_eq!(read_account(&path), Account::Unreadable);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
