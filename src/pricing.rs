//! Local API list-price catalog (codex-usage-tracker-pricing-v1 compatible,
//! extended with optional provider cache-write rates). Never touches the network.

use crate::model::Snapshot;
use crate::util::{fsx, json};
use serde_json::Value;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

const BUILT_IN: &str = include_str!("../resources/pricing.default.json");

#[derive(Clone, Copy, Debug)]
pub struct Rate {
    pub input: f64,
    pub cached: f64,
    pub output: f64,
    pub write_30m: f64,
    pub write_5m: f64,
    pub write_1h: f64,
}

impl Rate {
    fn scaled(self, input: f64, output: f64) -> Rate {
        Rate {
            input: self.input * input,
            cached: self.cached * input,
            output: self.output * output,
            write_30m: self.write_30m * input,
            write_5m: self.write_5m * input,
            write_1h: self.write_1h * input,
        }
    }
}

/// Request options that change the list price and are recorded by the client.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tier {
    pub fast: bool,
    pub us_only: bool,
}

#[derive(Clone, Debug)]
struct ModelPrice {
    base: Rate,
    /// `None`: the list has no price for this option on this model.
    fast: Option<f64>,
    us_only: Option<f64>,
    long: Option<(i64, f64, f64)>,
    schedule: String,
    peak_multiplier: f64,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Schedule {
    utc_peak_hours: Vec<[i64; 2]>,
    weekdays_only: bool,
    holiday_timezone_offset_hours: i64,
    holiday_years: Vec<i64>,
    holiday_ranges: Vec<[String; 2]>,
}

impl Schedule {
    fn peak(&self, at: i64) -> Option<bool> {
        if at <= 0 { return None; }
        let local = at + self.holiday_timezone_offset_hours * 3_600_000;
        let date = crate::util::time::utc_iso(local);
        let date = &date[..10];
        let weekday = (local.div_euclid(86_400_000) + 3).rem_euclid(7); // Monday = 0
        let hour = at.rem_euclid(86_400_000) / 3_600_000;
        if (self.weekdays_only && weekday >= 5) || !self.utc_peak_hours.iter().any(|h| hour >= h[0] && hour < h[1]) {
            return Some(false);
        }
        let year = date[..4].parse::<i64>().ok()?;
        if !self.holiday_years.contains(&year) { return None; }
        Some(!self.holiday_ranges.iter().any(|r| date >= r[0].as_str() && date <= r[1].as_str()))
    }
}

#[derive(Clone, Debug, Default)]
pub struct Catalog {
    models: HashMap<String, ModelPrice>,
    aliases: HashMap<String, String>,
    schedules: HashMap<String, Schedule>,
    pub path: String,
    pub built_in: bool,
    pub error: String,
}

impl Catalog {
    pub fn loaded(&self) -> bool {
        !self.models.is_empty()
    }

    /// Blank path = bundled snapshot. `%VAR%` and `~\` are expanded like before.
    pub fn load(configured: &str, home: &std::path::Path) -> Catalog {
        let configured = configured.trim();
        if configured.is_empty() {
            let mut catalog = Catalog { path: "pricing.default.json".into(), built_in: true, ..Default::default() };
            catalog.parse(BUILT_IN);
            return catalog;
        }
        let mut path = expand_env(configured);
        if let Some(rest) = path.strip_prefix("~\\").or_else(|| path.strip_prefix("~/")) {
            path = home.join(rest).to_string_lossy().to_string();
        }
        let mut catalog = Catalog { path: path.clone(), built_in: false, ..Default::default() };
        match fsx::read_text(&PathBuf::from(&path)) {
            Ok(text) => catalog.parse(&text),
            Err(_) => catalog.error = "not_found".into(),
        }
        catalog
    }

    fn parse(&mut self, text: &str) {
        let Ok(root) = json::parse_lenient(text) else {
            self.error = "invalid_json".into();
            return;
        };
        let models = root.get("models").unwrap_or(&root);
        let Some(map) = models.as_object() else { return };
        let mut parsed = HashMap::new();
        for (name, rates) in map {
            if name.starts_with('_') || rates.is_null() {
                continue;
            }
            let num = |key: &str| rates.get(key).and_then(Value::as_f64);
            let (Some(input), Some(output)) = (num("input_per_million"), num("output_per_million")) else {
                self.error = format!("missing rate for {name}");
                return;
            };
            let cached = num("cached_input_per_million").unwrap_or(input);
            let write = num("cache_write_30m_per_million").unwrap_or(input);
            let write_5m = num("cache_write_5m_per_million").unwrap_or(input);
            let write_1h = num("cache_write_1h_per_million").unwrap_or(input);
            if [input, output, cached, write, write_5m, write_1h].iter().any(|rate| *rate < 0.0)
                || ["peak_multiplier", "fast_multiplier", "us_inference_multiplier"].iter().any(|key| num(key).is_some_and(|m| m < 0.0)) {
                self.error = format!("negative rate for {name}");
                return;
            }
            parsed.insert(
                name.to_ascii_lowercase(),
                ModelPrice { base: Rate {
                    input,
                    cached,
                    output,
                    write_30m: write,
                    write_5m,
                    write_1h,
                },
                fast: num("fast_multiplier"),
                us_only: num("us_inference_multiplier"),
                long: rates.get("long_context").and_then(|l| Some((l.get("above_input_tokens")?.as_i64()?, l.get("input_multiplier")?.as_f64()?, l.get("output_multiplier")?.as_f64()?))),
                schedule: rates.get("peak_schedule").and_then(Value::as_str).unwrap_or("").into(),
                peak_multiplier: num("peak_multiplier").unwrap_or(1.0),
                },
            );
        }
        if let Some(Value::Object(aliases)) = root.get("aliases") {
            for (name, target) in aliases {
                if let Some(target) = target.as_str().filter(|t| !t.trim().is_empty()) {
                    self.aliases.insert(name.to_ascii_lowercase(), target.trim().to_ascii_lowercase());
                }
            }
        }
        self.schedules = root.get("schedules").cloned().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
        self.models = parsed;
    }

    fn resolve(&self, model: &str) -> Option<&ModelPrice> {
        let model = strip_window_suffix(strip_effort_suffix(model.trim())).to_ascii_lowercase();
        let mut candidates = vec![model.clone()];
        if let Some(base) = strip_date_suffix(&model) {
            candidates.push(base);
        }
        if model.contains(' ') {
            let hyphenated = model.split_whitespace().collect::<Vec<_>>().join("-");
            candidates.push(hyphenated);
        }
        for candidate in candidates {
            let mut current = candidate;
            for _ in 0..5 {
                if let Some(rate) = self.models.get(&current) {
                    return Some(rate);
                }
                match self.aliases.get(&current) {
                    Some(next) if *next != current => current = next.clone(),
                    _ => break,
                }
            }
        }
        None
    }

    /// Historic cumulative OpenAI metadata lacks per-request context sizes.
    /// Keep its standard short-context equivalent; never assign a single time
    /// tariff to an entire DeepSeek conversation.
    pub fn estimate(&self, snapshot: &Snapshot) -> Option<f64> {
        let price = self.resolve(&snapshot.model)?;
        if !price.schedule.is_empty() { return None; }
        Some(Tokens::from(snapshot).priced(price.base))
    }

    pub fn call(&self, model: &str, tokens: Tokens, prompt: i64, at: i64) -> Option<f64> {
        self.call_tier(model, tokens, prompt, at, Tier::default())
    }

    /// Like `call`, for clients that also log the speed and inference region.
    pub fn call_tier(&self, model: &str, tokens: Tokens, prompt: i64, at: i64, tier: Tier) -> Option<f64> {
        let price = self.resolve(model)?;
        let mut rate = price.base;
        if let Some((_, input, output)) = price.long.filter(|(above, _, _)| prompt > *above) {
            rate = rate.scaled(input, output);
        }
        if !price.schedule.is_empty() && self.schedules.get(&price.schedule)?.peak(at)? {
            rate = rate.scaled(price.peak_multiplier, price.peak_multiplier);
        }
        // An option without a listed multiplier leaves the cost unknown.
        if tier.fast { rate = rate.scaled(price.fast?, price.fast?); }
        if tier.us_only { rate = rate.scaled(price.us_only?, price.us_only?); }
        Some(tokens.priced(rate))
    }

    fn unchanged_time_rate(&self, model: &str, from: i64, to: i64) -> bool {
        let Some(price) = self.resolve(model) else { return false };
        if price.schedule.is_empty() { return true; }
        let Some(schedule) = self.schedules.get(&price.schedule) else { return false };
        // Check each tariff boundary, including a gap whose endpoints are both
        // off-peak. Used only when a checkpoint has skipped multiple calls.
        let mut at = from;
        let Some(first) = schedule.peak(at) else { return false };
        if to < from || to - from > 7 * 86_400_000 { return false; }
        while at < to {
            at = ((at.div_euclid(3_600_000) + 1) * 3_600_000).min(to);
            if schedule.peak(at) != Some(first) { return false; }
        }
        true
    }

    fn write_30m_changes_price(&self, model: &str) -> bool {
        self.resolve(model).is_some_and(|price| price.base.write_30m != price.base.input)
    }
}

/// Inclusive input, cache reads and cache writes (writes are a subset of input).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    pub input: i64, pub cached: i64, pub output: i64,
    #[serde(default)]
    pub write_30m: i64,
    #[serde(default)]
    pub write_5m: i64,
    #[serde(default)]
    pub write_1h: i64,
}

impl From<&Snapshot> for Tokens {
    fn from(s: &Snapshot) -> Self {
        Self {
            input: s.task_input, cached: s.task_cached, output: s.task_output,
            write_30m: s.task_cache_write_30m, write_5m: s.task_cache_write_5m, write_1h: s.task_cache_write_1h,
        }
    }
}
impl Tokens {
    fn writes(self) -> i64 {
        self.write_30m.saturating_add(self.write_5m).saturating_add(self.write_1h)
    }
    fn priced(self, r: Rate) -> f64 {
        // Delta accounting can reclassify input already charged at the
        // fresh rate. In that case the fresh component is a credit.
        ((self.input - self.cached - self.writes()) as f64 * r.input
            + self.cached as f64 * r.cached + self.output as f64 * r.output
            + self.write_30m as f64 * r.write_30m
            + self.write_5m as f64 * r.write_5m
            + self.write_1h as f64 * r.write_1h) / 1_000_000.0
    }
    fn delta(self, old: Self) -> Option<Self> {
        let d = Self {
            input: self.input - old.input,
            cached: self.cached - old.cached,
            output: self.output - old.output,
            write_30m: self.write_30m - old.write_30m,
            write_5m: self.write_5m - old.write_5m,
            write_1h: self.write_1h - old.write_1h,
        };
        (d.input >= 0 && d.cached >= 0 && d.output >= 0 && d.write_30m >= 0 && d.write_5m >= 0 && d.write_1h >= 0).then_some(d)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Point {
    tokens: Tokens,
    cost: Option<f64>,
    at: i64,
    #[serde(default)]
    version: u8,
    /// Only an unpriced first observation can be recovered at a single rate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    retry_initial: bool,
}

/// Tiny persisted checkpoints, not conversation history. New increments keep
/// their own model/time/context rate; restarts and tariff changes cannot reprice
/// previously observed tokens. Old time-dependent history stays unknown.
#[derive(Debug)]
pub struct CostBook { points: HashMap<String, Point>, path: PathBuf, dirty: bool, saved_at: i64 }
impl CostBook {
    pub fn load(root: &std::path::Path) -> Self {
        let path = root.join("price-checkpoints.json");
        let points = fsx::read_text(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        Self { points, path, dirty: false, saved_at: 0 }
    }
    /// Older builds keyed price points by full log path. Move each point
    /// lazily when its session is seen, including after a client upgrade.
    pub fn adopt_key(&mut self, path: &str, key: &str) {
        if path == key { return; }
        if let Some(legacy) = self.points.remove(path) {
            if self.points.get(key).is_none_or(|current| legacy.at > current.at) {
                self.points.insert(key.to_owned(), legacy);
            }
            self.dirty = true;
        }
    }

    pub fn observe(&mut self, key: &str, s: &Snapshot, catalog: &Catalog) -> Option<f64> {
        let tokens = Tokens::from(s);
        if [tokens.input, tokens.cached, tokens.write_30m, tokens.write_5m, tokens.write_1h, tokens.output].iter().any(|n| *n < 0)
            || tokens.cached.saturating_add(tokens.writes()) > tokens.input { return None; }
        let prior = self.points.get(key);
        // A re-send can leave two files for one conversation. Never move
        // a newer price checkpoint back to an older copy's counters.
        if prior.is_some_and(|p| p.at > s.timestamp && p.tokens != tokens) { return None; }
        let initial_cost = || {
            if tokens.input == s.input && tokens.output == s.output {
                catalog.call(&s.model, tokens, s.input, s.timestamp)
            } else {
                catalog.estimate(s)
            }
        };
        // A corrected model label can price the same first observation.
        // It cannot price an intervening unknown model or a gap that spanned
        // two tariffs. Those histories must stay unknown even after restart.
        let mut retry_initial = prior.is_none();
        if let Some(p) = prior.filter(|p| p.tokens == tokens) {
            if p.cost.is_some() || (p.version >= 2 && !p.retry_initial) { return p.cost; }
            retry_initial = true;
        }
        // Old checkpoints priced Codex cache writes as ordinary input. Rebase
        // those once using the same documented short-context estimate as a
        // newly observed history, rather than charging those writes twice.
        let legacy_writes = prior.is_some_and(|p| p.version == 0) && tokens.write_30m > 0;
        let cost = if retry_initial || (legacy_writes && catalog.write_30m_changes_price(&s.model)) {
            initial_cost()
        } else { match prior.and_then(|p| {
            let mut old = p.tokens;
            // When writes cost the same as fresh input, legacy checkpoints are
            // already correct; adopt the write count without repricing them.
            if legacy_writes { old.write_30m = tokens.write_30m; }
            tokens.delta(old).map(|delta| (p, delta))
        }) {
            Some((p, delta)) => {
                let one_call = delta.input == s.input && delta.output == s.output;
                if !one_call && !catalog.unchanged_time_rate(&s.model, p.at, s.timestamp) { None }
                else { p.cost.zip(catalog.call(&s.model, delta, s.input, s.timestamp)).map(|(a,b)| a+b) }
            },
            None => initial_cost(),
        }};
        self.points.insert(key.to_owned(), Point {
            tokens, cost, at: s.timestamp, version: 2, retry_initial: cost.is_none() && retry_initial,
        });
        self.dirty = true;
        cost
    }
    pub fn save(&mut self, now: i64, force: bool) {
        if !self.dirty || (!force && now - self.saved_at < 60_000) { return; }
        self.points.retain(|_, p| now - p.at < 30 * 86_400_000);
        if let Ok(text) = serde_json::to_string(&self.points)
            && fsx::write_atomic(&self.path, text.as_bytes()).is_ok() { self.dirty = false; self.saved_at = now; }
    }
}

/// `Gemini 4 Neon (High)` → `Gemini 4 Neon`, keeping non-effort labels like `Orchestrator (Neon)`.
fn strip_effort_suffix(name: &str) -> &str {
    if let Some((base, effort)) = name.strip_suffix(')').and_then(|s| s.rsplit_once(" ("))
        && [
            "Minimal",
            "Low",
            "Medium",
            "High",
            "Extra",
            "Extra High",
            "Max",
            "Ultra",
            "XHigh",
        ]
        .iter()
        .any(|tier| tier.eq_ignore_ascii_case(effort))
    {
        return base.trim();
    }
    name
}

/// `claude-opus-4-6[1m]` → `claude-opus-4-6`. The suffix selects a context
/// window; it is not part of the model the provider bills.
fn strip_window_suffix(name: &str) -> &str {
    match name.strip_suffix(']').and_then(|s| s.rsplit_once('[')) {
        Some((base, window)) if !base.is_empty() && window.eq_ignore_ascii_case("1m") => base.trim_end(),
        _ => name,
    }
}

/// `gpt-5.4-2026-03-05` → `gpt-5.4`.
fn strip_date_suffix(model: &str) -> Option<String> {
    let bytes = model.as_bytes();
    if model.len() > 11 && bytes[model.len() - 11] == b'-' {
        let tail = &model[model.len() - 10..];
        let b = tail.as_bytes();
        if b[4] == b'-' && b[7] == b'-' && tail.chars().filter(|c| c.is_ascii_digit()).count() == 8 {
            return Some(model[..model.len() - 11].to_string());
        }
    }
    if model.len() > 9 && bytes[model.len() - 9] == b'-' && model[model.len() - 8..].chars().all(|c| c.is_ascii_digit()) {
        return Some(model[..model.len() - 9].to_string());
    }
    None
}

fn expand_env(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) => {
                let name = &after[..end];
                match std::env::var(name) {
                    Ok(value) if !name.is_empty() => out.push_str(&value),
                    _ => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prices_known_models_only() {
        let c = Catalog::load("", std::path::Path::new("."));
        assert!(c.loaded());
        let mut s = Snapshot { model: "gpt-5.6".into(), task_input: 1_000_000, task_cached: 500_000, task_output: 100_000, ..Default::default() };
        let cost = c.estimate(&s).unwrap();
        assert!((cost - (0.5 * 5.0 + 0.5 * 0.5 + 0.1 * 30.0)).abs() < 1e-9);
        s.model = "brand-new-model".into();
        assert!(c.estimate(&s).is_none());

    }

    #[test]
    fn prices_cache_reads_writes_and_fresh_input_separately() {
        let c = Catalog::load("", std::path::Path::new("."));
        let tokens = Tokens { input: 100_000, cached: 40_000, write_30m: 30_000, output: 10_000, ..Default::default() };
        let at = crate::util::time::parse_iso("2026-10-27T02:00:00Z").unwrap();
        let codex = c.call("gpt-6.1-sol", tokens, 100_000, at).unwrap();
        assert!((codex - (30_000.0*2.0 + 40_000.0*0.1 + 30_000.0*2.5 + 10_000.0*10.0)/1_000_000.0).abs() < 1e-12);
        // DeepSeek charges both ordinary and write input at its miss rate.
        let deepseek = c.call("deepseek-flash", tokens, 100_000, at).unwrap();
        assert!((deepseek - (60_000.0*0.30 + 40_000.0*0.006 + 10_000.0*1.2)/1_000_000.0).abs() < 1e-12);
    }

    #[test]
    fn gpt_cache_prices_and_long_context_threshold() {
        let catalog = Catalog::load("", std::path::Path::new("."));
        let tokens = Tokens {
            input: 100_000,
            cached: 40_000,
            write_30m: 30_000,
            output: 10_000,
            ..Default::default()
        };
        for (model, short, long) in [
            ("gpt-6.3-astra", 0.956, 1.712),
            ("gpt-6.2-astra", 0.956, 1.712),
            ("gpt-6.2-sol", 0.239, 0.428),
        ] {
            assert!((catalog.call(model, tokens, 272_000, 1).unwrap() - short).abs() < 1e-9, "{model}");
            assert!((catalog.call(model, tokens, 272_001, 1).unwrap() - long).abs() < 1e-9, "{model}");
        }
    }

    #[test]
    fn newly_priced_model_recovers_an_unpriced_checkpoint() {
        let catalog = Catalog::load("", std::path::Path::new("."));
        let mut book = CostBook { points: HashMap::new(), path: PathBuf::new(), dirty: false, saved_at: 0 };
        let mut snapshot = Snapshot {
            model: "not-yet-priced".into(),
            input: 100_000,
            output: 10_000,
            task_input: 100_000,
            task_cached: 40_000,
            task_cache_write_30m: 30_000,
            task_output: 10_000,
            ..Default::default()
        };
        assert_eq!(book.observe("session", &snapshot, &catalog), None);
        snapshot.model = "gpt-6.2-sol".into();
        assert!((book.observe("session", &snapshot, &catalog).unwrap() - 0.239).abs() < 1e-9);
        assert!((book.observe("session", &snapshot, &catalog).unwrap() - 0.239).abs() < 1e-9);
    }

    #[test]
    fn revised_cache_buckets_replace_the_fresh_rate() {
        let c = Catalog::load("", std::path::Path::new("."));
        let mut book = CostBook { points: HashMap::new(), path: PathBuf::new(), dirty: false, saved_at: 0 };
        let mut s = Snapshot { model: "gpt-6.2-sol".into(), input: 100_000, task_input:100_000, ..Default::default() };
        assert_eq!(book.observe("revised",&s,&c), Some(0.2));
        s.task_cached=40_000;
        s.task_cache_write_30m=30_000;
        let revised=book.observe("revised",&s,&c).unwrap();
        assert!((revised - 0.139).abs()<1e-10);
        assert_eq!(book.observe("revised",&s,&c),Some(revised));
    }

    #[test]
    fn switching_back_to_a_priced_model_does_not_reprice_unknown_history() {
        let c = Catalog::load("", std::path::Path::new("."));
        let mut book = CostBook { points: HashMap::new(), path: PathBuf::new(), dirty: false, saved_at: 0 };
        let mut s = Snapshot { model: "gpt-6.3-astra".into(), input: 1000, task_input:1000, ..Default::default() };
        assert!(book.observe("mixed",&s,&c).is_some());
        s.task_input += 1000;
        s.model = "not-yet-priced".into();
        assert_eq!(book.observe("mixed",&s,&c),None);
        s.task_input += 1000;
        s.model = "gpt-6-luna".into();
        assert_eq!(book.observe("mixed",&s,&c),None);
        assert_eq!(book.observe("mixed",&s,&c),None);
    }

    #[test]
    fn old_checkpoint_rebases_writes_without_double_charging() {
        let c = Catalog::load("", std::path::Path::new("."));
        let old: Point = serde_json::from_str(r#"{"tokens":{"input":100000,"cached":40000,"output":10000},"cost":0.224,"at":1}"#).unwrap();
        let mut book = CostBook { points: HashMap::from([("s".into(), old)]), path: PathBuf::new(), dirty: false, saved_at: 0 };
        let mut s = Snapshot { model: "gpt-6.1-sol".into(), input: 100_000, output: 10_000, task_input: 100_000,
            task_cached: 40_000, task_output: 10_000, task_cache_write_30m: 30_000, timestamp: 2, ..Default::default() };
        assert!((book.observe("s", &s, &c).unwrap() - 0.239).abs() < 1e-12);
        assert!((book.observe("s", &s, &c).unwrap() - 0.239).abs() < 1e-12);
        s.input = 100_000; s.task_input += 100_000; s.task_cached += 40_000;
        s.task_output += 10_000; s.task_cache_write_30m += 30_000;
        assert!((book.observe("s", &s, &c).unwrap() - 0.478).abs() < 1e-12);
    }

    #[test]
    fn request_tiers_and_deepseek_clock_boundaries() {
        let c = Catalog::load("", std::path::Path::new("."));
        let tokens = Tokens { input: 1_000_000, cached: 500_000, output: 100_000, ..Default::default() };
        let at = |s: &str| crate::util::time::parse_iso(s).unwrap();
        let rate = |model: &str, prompt, date: &str| c.call(model, tokens, prompt, at(date)).unwrap();
        assert!((rate("gpt-6.1-sol", 272_000, "2026-10-27T01:00:00Z") - 2.05).abs() < 1e-9);
        assert!((rate("gpt-6.1-sol", 272_001, "2026-10-27T01:00:00Z") - 3.6).abs() < 1e-9);
        assert!((rate("gpt-6.1-terra", 272_000, "2026-10-27T01:00:00Z") - 1.025).abs() < 1e-9);
        assert!((rate("gpt-6.1-terra", 272_001, "2026-10-27T01:00:00Z") - 1.8).abs() < 1e-9);
        let low = rate("deepseek-v4.1-flash-1017", 200_000, "2026-10-27T00:59:59Z");
        for date in ["2026-10-27T01:00:00Z", "2026-10-27T03:59:59Z", "2026-10-27T06:00:00Z", "2026-10-27T09:59:59Z"] {
            assert!((rate("deepseek-flash", 200_000, date) - low * 2.0).abs() < 1e-9);
        }
        for date in ["2026-10-27T04:00:00Z", "2026-10-27T10:00:00Z", "2026-10-24T02:00:00Z", "2026-10-01T02:00:00Z", "2026-02-23T06:00:00Z"] {
            assert!((rate("deepseek-v4-flash", 200_000, date) - low).abs() < 1e-9);
        }
        assert_eq!(rate("deepseek-v4.1-flash-1214", 200_000, "2027-01-04T02:00:00Z"), low * 2.0);
        for date in ["2027-01-01", "2027-02-05", "2027-04-05", "2027-05-05", "2027-06-09", "2027-09-15", "2027-10-07"] {
            assert_eq!(rate("deepseek-flash", 200_000, &format!("{date}T02:00:00Z")), low);
        }
        assert!(c.call("deepseek-flash", tokens, 200_000, at("2028-01-04T02:00:00Z")).is_none());
        for model in ["gpt-6.1-terra", "gpt-6.1-sol", "gpt-6-astra", "gpt-6-sol", "gpt-6-luna", "gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna",
            "deepseek-v4-pro-0813"] {
            assert!(c.call(model, tokens, 200_000, at("2026-10-27T12:00:00Z")).is_some(), "{model}");
        }
    }

    #[test]
    fn checkpoints_keep_earlier_tariffs_and_survive_restart() {
        let c = Catalog::load("", std::path::Path::new("."));
        let root = std::env::temp_dir().join(format!("hud-price-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut book = CostBook::load(&root);
        let mut s = Snapshot { model: "deepseek-flash".into(), input: 1000, output: 100, task_input: 1000, task_output: 100,
            timestamp: crate::util::time::parse_iso("2026-10-27T00:59:00Z").unwrap(), ..Default::default() };
        let first = book.observe("s1", &s, &c).unwrap();
        s.task_input = 2000; s.task_output = 200;
        s.timestamp = crate::util::time::parse_iso("2026-10-27T01:01:00Z").unwrap();
        let both = book.observe("s1", &s, &c).unwrap();
        assert!((both - first * 3.0).abs() < 1e-12);
        assert_eq!(book.observe("s1", &s, &c), Some(both));
        book.save(s.timestamp, true);
        let mut loaded = CostBook::load(&root);
        assert_eq!(loaded.observe("s1", &s, &c), Some(both));
        loaded.adopt_key("s1", "session");
        assert_eq!(loaded.observe("session", &s, &c), Some(both));
        assert!(!loaded.points.contains_key("s1"));
        assert!(loaded.observe("unknown-history", &s, &c).is_none());
        s.task_input += 2000; s.task_output += 200;
        s.timestamp = crate::util::time::parse_iso("2026-10-27T06:01:00Z").unwrap();
        assert!(loaded.observe("session", &s, &c).is_none()); // skipped calls span an off-peak interval
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prices_gemini_and_antigravity_models() {
        let c = Catalog::load("", std::path::Path::new("."));
        let tokens = Tokens { input: 1_000_000, cached: 500_000, output: 100_000, ..Default::default() };
        // Gemini Neon / Gemini 4 Neon / Gemini 4 Neon (High): 0.5*3.0 + 0.5*0.15 + 0.1*15.0 = 3.075
        for name in ["Gemini Neon", "Gemini 4 Neon", "Gemini 4 Neon (High)", "gemini-4-neon", "Orchestrator (Neon)"] {
            let cost = c.call(name, tokens, 100_000, 1).unwrap();
            assert!((cost - 3.075).abs() < 1e-9, "{name}: {cost}");
        }
        // Gemini 4 Carbon: 0.5*4.0 + 0.5*0.2 + 0.1*20.0 = 4.10
        assert!((c.call("Gemini 4 Carbon (XHigh)", tokens, 100_000, 1).unwrap() - 4.10).abs() < 1e-9);
        // Gemini 4 Hydrogen & Helium: 0.5*1.5 + 0.5*0.075 + 0.1*7.5 = 1.5375
        assert!((c.call("Gemini 4 Hydrogen", tokens, 100_000, 1).unwrap() - 1.5375).abs() < 1e-9);
        assert!((c.call("Gemini Helium", tokens, 100_000, 1).unwrap() - 1.5375).abs() < 1e-9);
        // Gemini 3.1 Pro long-context threshold (>200k)
        let short = c.call("Gemini 3.1 Pro", tokens, 200_000, 1).unwrap();
        let long = c.call("Gemini 3.1 Pro", tokens, 200_001, 1).unwrap();
        assert!((short - 2.30).abs() < 1e-9, "{short}");
        assert!((long - 4.00).abs() < 1e-9, "{long}");
        // Claude models used inside Antigravity
        assert!((c.call("Claude Opus 5.5 (High)", tokens, 100_000, 1).unwrap() - 4.10).abs() < 1e-9);
        assert!((c.call("Claude Sonnet 5.5", tokens, 100_000, 1).unwrap() - 2.05).abs() < 1e-9);
    }

    #[test]
    fn prices_claude_models_with_cache_write_and_long_context() {
        let c = Catalog::load("", std::path::Path::new("."));
        let tokens = Tokens { input: 1_000_000, cached: 400_000, write_5m: 200_000, write_1h: 100_000, output: 100_000, ..Default::default() };
        let cost = |model: &str, prompt| c.call(model, tokens, prompt, 1).unwrap_or_else(|| panic!("{model} has no price"));
        // 0.3 fresh + 0.4 read + 0.2 5m writes + 0.1 1h writes + 0.1 output
        for (model, expected) in [
            ("claude-fable-5-2", 0.3*8.0 + 0.4*0.2 + 0.2*10.0 + 0.1*16.0 + 0.1*40.0),
            ("claude-fable-5-1", 0.3*10.0 + 0.4*0.25 + 0.2*12.5 + 0.1*20.0 + 0.1*50.0),
            ("claude-opus-5-6", 0.3*4.0 + 0.4*0.2 + 0.2*5.0 + 0.1*8.0 + 0.1*20.0),
            ("claude-opus-5-5", 0.3*4.0 + 0.4*0.2 + 0.2*5.0 + 0.1*8.0 + 0.1*20.0),
            ("claude-opus-4-6", 0.3*5.0 + 0.4*0.5 + 0.2*6.25 + 0.1*10.0 + 0.1*25.0),
            ("claude-opus-4-5-20251101", 0.3*5.0 + 0.4*0.5 + 0.2*6.25 + 0.1*10.0 + 0.1*25.0),
            ("claude-opus-4-1-20250805", 0.3*15.0 + 0.4*1.5 + 0.2*18.75 + 0.1*30.0 + 0.1*75.0),
            ("claude-sonnet-5-6", 0.3*2.0 + 0.4*0.1 + 0.2*2.5 + 0.1*4.0 + 0.1*10.0),
            ("claude-sonnet-4-6[1m]", 0.3*3.0 + 0.4*0.3 + 0.2*3.75 + 0.1*6.0 + 0.1*15.0),
            ("claude-sonnet-4-20250514", 0.3*3.0 + 0.4*0.3 + 0.2*3.75 + 0.1*6.0 + 0.1*15.0),
            ("claude-haiku-4-5-20251001", 0.3*1.0 + 0.4*0.1 + 0.2*1.25 + 0.1*2.0 + 0.1*5.0),
        ] {
            assert!((cost(model, 100_000) - expected).abs() < 1e-9, "{model}");
            // Every one of these charges the standard rate across its window.
            assert!((cost(model, 900_000) - expected).abs() < 1e-9, "{model} long");
        }
        let short = 0.3*0.1 + 0.4*0.01 + 0.2*0.125 + 0.1*0.2 + 0.1*0.5;
        assert!((cost("claude-haiku-5-5", 100_000) - short).abs() < 1e-9);
        assert!((cost("claude-haiku-5-5", 100_001) - short * 5.0).abs() < 1e-9);

        let tier = |model: &str, fast, us_only| c.call_tier(model, tokens, 100_000, 1, Tier { fast, us_only });
        let opus = cost("claude-opus-5-6", 100_000);
        assert!((tier("claude-opus-5-6", true, false).unwrap() - opus * 2.0).abs() < 1e-9);
        assert!((tier("claude-opus-5-6", false, true).unwrap() - opus * 1.1).abs() < 1e-9);
        // An option the price list does not cover must not fall back to standard.
        assert!(tier("claude-sonnet-5-6", true, false).is_none());
        assert!(tier("claude-haiku-4-5", false, true).is_none());
        for unknown in ["claude-opus-9", "vendor/claude-opus-5-6", "claude-opus-5-6[2m]"] {
            assert!(c.call(unknown, tokens, 100_000, 1).is_none(), "{unknown}");
        }
    }
}
