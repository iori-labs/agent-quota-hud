#![windows_subsystem = "windows"]
#![deny(unreachable_patterns)]
//! Agent Quota HUD — minimal native Windows desktop quota card with progressive
//! L1 -> L2 -> L3 drill-down for Codex, Google Antigravity, and Claude Code.

mod config;
mod control;
mod engine;
mod format;
mod model;
mod paths;
mod pricing;
mod runtime;
mod ui;
mod util;
mod watch;

use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).unwrap_or("");
    let code = match mode {
        "claude-statusline" => engine::claude_quota::run_bridge(&args[1..]),
        "account-check" if args.len() > 1 => account_check(&args[1]),
        "dump" => dump(),
        "" | "show" | "refresh" | "quit" => ui::app::run(&args),
        _ => 2,
    };
    std::process::exit(code);
}

fn account_check(source: &str) -> i32 {
    attach_console();
    let paths = paths::HudPaths::resolve();
    let result = match source {
        "codex" => match engine::allowance::read_report(paths.codex_home) {
            Some(r) => serde_json::json!({
                "ok": true,
                "five_hour": r.allowance.five_hour(),
                "weekly": r.allowance.weekly(),
                "account_label": r.account.as_ref().map(|a| &a.label),
            }),
            None => serde_json::json!({"ok": false, "error": "quota_unavailable"}),
        },
        "antigravity" => match engine::antigravity_quota::read_report(&paths.home) {
            Some(r) => serde_json::json!({
                "ok": true,
                "five_hour": r.reading.five_hour.map(|w| w.remaining),
                "weekly": r.reading.weekly.map(|w| w.remaining),
                "account_label": r.account.as_ref().map(|a| &a.label),
            }),
            None => serde_json::json!({"ok": false, "error": "quota_unavailable"}),
        },
        "claude" => {
            use engine::claude_quota::{Account, live, parse_status, read_account, read_report};
            let account = match read_account(&paths.claude_account_path()) {
                Account::SignedIn(a) => Some(a),
                _ => None,
            };
            let status = util::fsx::read_text(&paths.claude_status_path())
                .ok()
                .and_then(|t| parse_status(&t));
            let bridged = status
                .filter(|s| s.account_key == account.as_ref().map(|a| a.key.clone()))
                .and_then(|s| s.reading)
                .and_then(|r| live(r, r.at + 1, util::time::now_ms()));
            let reading = read_report(&paths).map(|r| r.reading).or(bridged);
            match reading {
                Some(r) => serde_json::json!({
                    "ok": true,
                    "five_hour": r.five_hour.map(|w| w.remaining),
                    "weekly": r.weekly.map(|w| w.remaining),
                    "account_label": account.as_ref().map(|a| &a.label),
                }),
                None => serde_json::json!({"ok": false, "error": "quota_unavailable", "signed_in": account.is_some()}),
            }
        }
        _ => return 2,
    };
    let _ = writeln!(std::io::stdout().lock(), "{result}");
    if result.get("ok").and_then(serde_json::Value::as_bool) == Some(true) { 0 } else { 1 }
}

fn dump() -> i32 {
    attach_console();
    let paths = paths::HudPaths::resolve();
    let cfg = config::Config::load(&paths);
    let mut engine = engine::Engine::new(paths.clone(), cfg);
    let now = util::time::now_ms();
    engine.full_scan(now);
    for _ in 0..200 {
        if !engine.has_backlog() {
            break;
        }
        engine.poll_backlog(now);
    }
    engine.advance(now);
    if let Some(report) = engine::allowance::read_report(paths.codex_home.clone()) {
        engine.observe_official_codex(report, now);
    }
    if let Some(report) = engine::antigravity_quota::read_report(&paths.home) {
        engine.observe_official_antigravity(report, now);
    }
    let view = engine.view(now);
    let mut out = std::io::stdout();
    let _ = writeln!(
        out,
        "overall={} tasks={} today_tokens={} today_cost={}",
        view.overall_status,
        view.tasks.len(),
        format::number(view.ledger.today_tokens, true),
        format::cost(view.ledger.today_cost),
    );
    for t in &view.tasks {
        let s = t.snapshot.as_ref();
        let _ = writeln!(
            out,
            "  #{:<2} {:<12} {:<10} ws={:<18} title={:?} model={} ctx={} total={} cost={}",
            t.number,
            t.source.display_name(),
            t.status,
            t.workspace,
            t.title,
            s.map(|s| s.model.as_str()).unwrap_or("-"),
            s.map(format::context_value).unwrap_or_else(|| "--".into()),
            s.map(|s| format::number(s.task_total, true)).unwrap_or_else(|| "0".into()),
            format::cost(s.and_then(|s| s.cost_usd)),
        );
    }
    for (name, client) in [
        ("codex", &view.account_stats.codex),
        ("antigravity", &view.account_stats.antigravity),
        ("claude", &view.account_stats.claude),
    ] {
        let active = client.active.as_ref();
        let _ = writeln!(
            out,
            "client={:<11} 5h={:?}({:?}) week={:?}({:?}) today={} week_total={} label={:?}",
            name,
            active.and_then(|a| a.five_hour_remaining).map(format::percent_int),
            active.and_then(|a| a.five_hour_reset_at).and_then(|at| format::reset_countdown(at, now)),
            active.and_then(|a| a.weekly_remaining).map(format::percent_int),
            active.and_then(|a| a.weekly_reset_at).and_then(|at| format::reset_countdown(at, now)),
            format::number(client.combined_today_totals.total_tokens, true),
            format::number(client.combined_totals.total_tokens, true),
            active.map(|a| a.label.as_str()),
        );
    }
    0
}

fn attach_console() {
    unsafe {
        let _ = windows::Win32::System::Console::AttachConsole(windows::Win32::System::Console::ATTACH_PARENT_PROCESS);
    }
}
