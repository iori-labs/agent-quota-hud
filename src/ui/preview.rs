//! Renders the README screenshots offscreen with made-up tasks and accounts.
//! `cargo test render_screenshots -- --ignored` writes them to `docs/`.
//! Nothing here reads real logs, accounts or settings.

use super::gfx::Gfx;
use super::layout::{Ctx, El, layout_root};
use super::paint::{DrawState, Painter};
use super::state::{HudState, Level, Scope};
use super::views;
use crate::config::Config;
use crate::engine::account_stats::{AccountSummaryView, ClientStatsView, CycleTotals};
use crate::engine::antigravity_quota::{Reading, Window};
use crate::engine::{Source, TaskView, View};
use crate::model::Snapshot;
use crate::util::time;
use std::path::Path;
use windows::Win32::Foundation::GENERIC_WRITE;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::core::{HSTRING, Interface};

const SCALE: f32 = 2.0;
const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;

fn totals(uncached: i64, cached: i64, output: i64, cost: f64) -> CycleTotals {
    CycleTotals {
        total_tokens: uncached + cached + output,
        uncached_input: uncached,
        cached_input: cached,
        output_tokens: output,
        cost_usd: cost,
        cost_known: true,
    }
}

fn client(base: ClientStatsView, plan: &str, five: (f64, i64), week: (f64, i64), today: CycleTotals, cycle: CycleTotals, now: i64) -> ClientStatsView {
    let active = AccountSummaryView {
        account_key: "demo".into(),
        label: "a***@example.com".into(),
        plan: plan.into(),
        is_active: true,
        unattributed: false,
        five_hour_remaining: Some(five.0),
        five_hour_reset_at: Some(now + five.1),
        five_hour_expired: false,
        weekly_remaining: Some(week.0),
        weekly_reset_at: Some(now + week.1),
        weekly_expired: false,
        quota_updated_at: Some(now - 2 * MINUTE),
        quota_stale: false,
        cycle_start_ms: Some(now + week.1 - 7 * 24 * HOUR),
        cycle_end_ms: Some(now + week.1),
        totals: cycle,
        today_totals: today,
        daily_totals: Default::default(),
        weekly_absolute_limit: None,
        five_hour_absolute_limit: None,
    };
    ClientStatsView {
        accounts: vec![active.clone()],
        active: Some(active),
        combined_totals: cycle,
        combined_today_totals: today,
        ..base
    }
}

#[allow(clippy::too_many_arguments)]
fn task(number: u32, source: Source, client: &'static str, status: &'static str, title: &str, workspace: &str, model: &str, context: f64, now: i64) -> TaskView {
    let (uncached, cached, output) = (182_000 * number as i64, 2_640_000 * number as i64, 41_000 * number as i64);
    TaskView {
        key: format!("demo-{number}"),
        number,
        source,
        client,
        session_id: format!("demo-{number}"),
        title: title.into(),
        workspace: workspace.into(),
        started_at: now - (18 + 9 * number as i64) * MINUTE,
        last_activity_at: now - number as i64 * 4_000,
        last_usage_at: now - number as i64 * 4_000,
        waiting_since: if status == "waiting" { now - 95_000 } else { time::MIN },
        status,
        sleep_until: None,
        snapshot: Some(Snapshot {
            timestamp: now,
            task_input: uncached + cached,
            task_cached: cached,
            task_uncached: uncached,
            task_output: output,
            task_total: uncached + cached + output,
            call_total: 96_400,
            context_percent: context,
            context_window: 200_000,
            model: model.into(),
            workspace: workspace.into(),
            cost_usd: Some(1.37 * number as f64),
            average_tps: Some(38.0 + 7.0 * number as f64),
            ..Default::default()
        }),
    }
}

fn demo(now: i64) -> View {
    let mut view = View {
        configured_clients: vec![Source::Codex, Source::Antigravity, Source::ClaudeCode],
        initial_scan_complete: true,
        overall_status: "active",
        tasks: vec![
            task(1, Source::ClaudeCode, "cli", "waiting", "Add keyboard shortcuts to the editor", "sample-editor", "model-a", 46.0, now),
            task(2, Source::Codex, "cli", "active", "Speed up the image import pipeline", "photo-tools", "model-b", 71.0, now),
            task(3, Source::Antigravity, "antigravity", "active", "Write tests for the date parser", "date-utils", "model-c", 23.0, now),
        ],
        ..Default::default()
    };
    view.ledger.minutes = (0..60i64).map(|i| ((i * 37) % 23 + (i % 11) * 3 + if (20..34).contains(&i) { 26 } else { 4 }) * 1_000).collect();
    let stats = &mut view.account_stats;
    stats.codex = client(stats.codex.clone(), "Plus", (64.0, 2 * HOUR + 12 * MINUTE), (81.0, 98 * HOUR), totals(610_000, 8_900_000, 132_000, 6.42), totals(2_900_000, 41_000_000, 640_000, 30.18), now);
    stats.antigravity = client(stats.antigravity.clone(), "Pro", (92.0, 4 * HOUR + 5 * MINUTE), (57.0, 51 * HOUR), totals(240_000, 3_100_000, 58_000, 1.95), totals(1_700_000, 19_400_000, 350_000, 12.40), now);
    stats.claude = client(stats.claude.clone(), "Pro", (18.0, HOUR + 26 * MINUTE), (43.0, 74 * HOUR), totals(820_000, 14_200_000, 210_000, 11.73), totals(3_600_000, 66_000_000, 940_000, 52.90), now);
    let live = |c: &ClientStatsView| c.active.as_ref().map(|a| Reading {
        five_hour: a.five_hour_remaining.map(|remaining| Window { remaining, reset_at: a.five_hour_reset_at }),
        weekly: a.weekly_remaining.map(|remaining| Window { remaining, reset_at: a.weekly_reset_at }),
        at: now,
    });
    view.account.antigravity = live(&view.account_stats.antigravity);
    view.account.claude = live(&view.account_stats.claude);
    view
}

fn write_png(gfx: &Gfx, mut root: El, path: &Path) -> windows::core::Result<()> {
    let size = layout_root(&mut root, (1600.0, f32::INFINITY), &Ctx { gfx, scale: SCALE });
    let (w, h) = ((size.0 * SCALE).ceil() as u32, (size.1 * SCALE).ceil() as u32);
    unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let bitmap = wic.CreateBitmap(w, h, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?;
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0 * SCALE,
            dpiY: 96.0 * SCALE,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let target = gfx.d2d.CreateWicBitmapRenderTarget(&bitmap, &props)?;
        target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        target.SetTextRenderingParams(&gfx.rendering_params);
        let mut painter = Painter::new(target.clone());
        let state = DrawState { hovered: 0, pressed: 0, fx: &|_| None, custom: &|_, _, _| {} };
        target.BeginDraw();
        target.Clear(Some(&D2D1_COLOR_F::default()));
        painter.draw(&root, gfx, &state);
        target.EndDraw(None, None)?;
        let stream = wic.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(path), GENERIC_WRITE.0)?;
        let encoder = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.unwrap();
        frame.Initialize(None)?;
        frame.SetSize(w, h)?;
        let mut format = GUID_WICPixelFormat32bppBGRA;
        frame.SetPixelFormat(&mut format)?;
        frame.WriteSource(&bitmap.cast::<IWICBitmapSource>()?, std::ptr::null())?;
        frame.Commit()?;
        encoder.Commit()?;
    }
    Ok(())
}

#[test]
#[ignore = "writes the README screenshots to docs/"]
fn render_screenshots() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let gfx = Gfx::new().unwrap();
    let now = time::parse_iso("2026-01-15T08:00:00Z").unwrap();
    let (view, cfg) = (demo(now), Config::default());
    let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    for (name, level) in [
        ("card.png", Level::L1),
        ("overview.png", Level::L2 { scope: Scope::All }),
        ("task.png", Level::L3 { scope: Scope::All, task_key: "demo-2".into() }),
    ] {
        let mut state = HudState::default();
        state.level = level;
        state.client_order = view.configured_clients.clone();
        write_png(&gfx, views::build(&view, &state, &cfg, now, None, None).root, &docs.join(name)).unwrap();
    }
}
