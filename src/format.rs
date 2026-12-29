//! Compact formatting helpers for quotas, countdowns, tokens, costs and task timing.

use crate::model::Snapshot;

pub fn number(value: i64, compact: bool) -> String {
    if !compact {
        return group_thousands(value);
    }
    let abs = (value as f64).abs();
    let one_decimal = |v: f64| {
        let text = format!("{v:.1}");
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    };
    if abs >= 1e9 {
        one_decimal(value as f64 / 1e9) + "B"
    } else if abs >= 1e6 {
        one_decimal(value as f64 / 1e6) + "M"
    } else if abs >= 1e3 {
        one_decimal(value as f64 / 1e3) + "K"
    } else {
        value.to_string()
    }
}

fn group_thousands(value: i64) -> String {
    let digits = value.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if value < 0 {
        out.push('-');
    }
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn cost(value: Option<f64>) -> String {
    match value {
        None => "--".into(),
        Some(v) if !v.is_finite() => "--".into(),
        Some(v) if v < 0.005 => format!("~${v:.4}"),
        Some(v) if v < 1.0 => format!("~${v:.3}"),
        Some(v) => format!("~${v:.2}"),
    }
}

pub fn cache_hit_rate(input: i64, cached: i64) -> String {
    if input <= 0 {
        return "--".into();
    }
    percent(cached.clamp(0, input) as f64 * 100.0 / input as f64)
}

pub fn percent(value: f64) -> String {
    if !value.is_finite() {
        return "--".into();
    }
    let bounded = value.clamp(0.0, 100.0);
    let rounded = round_away(bounded, 1);
    if bounded > 0.0 && bounded < 100.0 && rounded >= 100.0 {
        let below = (bounded * 100.0).floor() / 100.0;
        return trim_decimals(format!("{below:.2}")) + "%";
    }
    if bounded > 0.0 && rounded == 0.0 {
        return "<0.1%".into();
    }
    trim_decimals(format!("{rounded:.1}")) + "%"
}

pub fn percent_int(value: f64) -> String {
    if !value.is_finite() {
        return "--".into();
    }
    let bounded = value.clamp(0.0, 100.0);
    if bounded > 0.0 && bounded < 1.0 {
        "<1%".into()
    } else if bounded > 99.0 && bounded < 100.0 {
        "99%".into()
    } else {
        format!("{}%", bounded.round() as i64)
    }
}

fn round_away(value: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    (value * factor + 0.5 * value.signum() * 1e-12).round() / factor
}

fn trim_decimals(text: String) -> String {
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        text
    }
}

pub fn context_value(s: &Snapshot) -> String {
    if s.context_window > 0 {
        percent_int(s.context_percent)
    } else {
        "--".into()
    }
}

/// Compact remaining time until a client-reported quota reset (`42m`, `2h15m`, `5d18h`).
pub fn reset_countdown(reset_at: i64, now: i64) -> Option<String> {
    if reset_at <= now {
        return None;
    }
    let rem_ms = reset_at - now;
    let total_mins = (rem_ms + 59_999) / 60_000;
    if total_mins < 60 {
        return Some(format!("{total_mins}m"));
    }
    let total_hours = total_mins / 60;
    let mins = total_mins % 60;
    if total_hours < 24 {
        return Some(if mins == 0 {
            format!("{total_hours}h")
        } else {
            format!("{total_hours}h{mins}m")
        });
    }
    let days = total_hours / 24;
    let hours = total_hours % 24;
    Some(if hours == 0 {
        format!("{days}d")
    } else {
        format!("{days}d{hours}h")
    })
}

/// Relative freshness text for quota/activity timestamps (`刚刚`, `3m前`, `2h前`).
pub fn age_short(at: i64, now: i64) -> String {
    if at <= 0 {
        return "未知".into();
    }
    let diff = now.saturating_sub(at);
    if diff < 60_000 {
        "刚刚".into()
    } else if diff < 3_600_000 {
        format!("{}m前", diff / 60_000)
    } else if diff < 86_400_000 {
        format!("{}h前", diff / 3_600_000)
    } else {
        format!("{}d前", diff / 86_400_000)
    }
}

pub fn duration_short(ms: i64) -> String {
    if ms <= 0 {
        return "0s".into();
    }
    let secs = ms / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    }
}

pub fn sleep_countdown(until: i64, now: i64) -> String {
    let rem = (until - now).max(0);
    let secs = (rem + 999) / 1000;
    if secs < 3600 {
        format!("{:02}:{:02}", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

pub fn tps(value: Option<f64>) -> String {
    match value {
        Some(v) if v.is_finite() && v >= 0.05 => {
            if v >= 100.0 {
                format!("{:.0} t/s", v)
            } else {
                format!("{:.1} t/s", v)
            }
        }
        _ => "--".into(),
    }
}

pub fn task_deep_link(session_id: &str) -> Option<String> {
    if session_id.trim().is_empty()
        || !session_id.chars().all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return None;
    }
    Some(format!("codex://threads/{session_id}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_basics() {
        assert_eq!(number(1_234_567, false), "1,234,567");
        assert_eq!(number(1_234_567, true), "1.2M");
        assert_eq!(number(1500, true), "1.5K");
        assert_eq!(percent(75.0), "75%");
        assert_eq!(percent_int(0.4), "<1%");
        assert_eq!(percent_int(99.6), "99%");
        assert_eq!(percent_int(100.0), "100%");
        assert_eq!(cost(Some(1.234)), "~$1.23");
        let now = 1_000_000_000i64;
        assert_eq!(reset_countdown(now + 42 * 60_000, now).as_deref(), Some("42m"));
        assert_eq!(reset_countdown(now + 135 * 60_000, now).as_deref(), Some("2h15m"));
        assert_eq!(reset_countdown(now + (5 * 24 + 18) * 3_600_000, now).as_deref(), Some("5d18h"));
    }
}
