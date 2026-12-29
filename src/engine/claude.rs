//! Claude Code session logs (`<claude_home>/projects/<project>/<session>.jsonl`)
//! and the logs of their subagents. Only typed metadata is deserialized:
//! message IDs, models, usage, tool names, timestamps, titles and folders.
//! Prompt, reply and tool text is skipped by the parser and never stored.

use super::account_stats::{AccountCycleTracker, AccountIdentity, ClientKind};
use super::jsonl::IncrementalReader;
use super::speed;
use crate::model::Snapshot;
use crate::pricing::{Catalog, Tier, Tokens};
use crate::util::fsx::{self, FileStamp};
use crate::util::time::{self, MIN};
use serde::Deserialize;
use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const CLIENT: &str = "claude-code";
pub const PROFILE: &str = "claude";
/// Tools that hand the turn to the user until a result is recorded.
const ASKING_TOOLS: [&str; 2] = ["AskUserQuestion", "ExitPlanMode"];

pub fn projects_dir(claude_home: &Path) -> PathBuf {
    claude_home.join("projects")
}

// -------------------------------------------------------------------- records

/// What a user text is, without keeping the text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Text {
    #[default]
    None,
    Prompt,
    Interrupted,
    /// `/command`, `!shell` and their output: handled locally by the client.
    Local,
}

impl Text {
    fn classify(text: &str) -> Text {
        let text = text.trim_start();
        if text.is_empty() {
            Text::None
        } else if text.starts_with("[Request interrupted by user") {
            Text::Interrupted
        } else if ["<command-", "<local-command-", "<bash-"].iter().any(|tag| text.starts_with(tag)) {
            Text::Local
        } else {
            Text::Prompt
        }
    }
}

impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Text;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("text") }
            fn visit_str<E>(self, v: &str) -> Result<Text, E> { Ok(Text::classify(v)) }
            fn visit_unit<E>(self) -> Result<Text, E> { Ok(Text::None) }
        }
        d.deserialize_any(V)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Block {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
    name: Option<String>,
    tool_use_id: Option<String>,
    text: Text,
}

/// `content` is either a plain string or a list of typed blocks.
#[derive(Debug, Default)]
struct Content {
    text: Text,
    blocks: Vec<Block>,
}

impl<'de> Deserialize<'de> for Content {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Content;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("message content") }
            fn visit_str<E>(self, v: &str) -> Result<Content, E> {
                Ok(Content { text: Text::classify(v), blocks: Vec::new() })
            }
            fn visit_unit<E>(self) -> Result<Content, E> { Ok(Content::default()) }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Content, A::Error> {
                let mut content = Content::default();
                while let Some(block) = seq.next_element::<Block>()? {
                    if content.text != Text::Interrupted && block.kind == "text" && block.text != Text::None {
                        content.text = block.text;
                    }
                    content.blocks.push(block);
                }
                Ok(content)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Content, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Content::default())
            }
        }
        d.deserialize_any(V)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawCreation {
    ephemeral_5m_input_tokens: Option<i64>,
    ephemeral_1h_input_tokens: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawOutput {
    thinking_tokens: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawUsage {
    input_tokens: Option<i64>,
    cache_creation_input_tokens: Option<i64>,
    cache_read_input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_creation: Option<RawCreation>,
    output_tokens_details: Option<RawOutput>,
    speed: Option<String>,
    inference_geo: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawMessage {
    id: Option<String>,
    model: Option<String>,
    stop_reason: Option<String>,
    usage: Option<RawUsage>,
    content: Content,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawRow {
    #[serde(rename = "type")]
    kind: String,
    subtype: Option<String>,
    timestamp: Option<String>,
    session_id: Option<String>,
    cwd: Option<String>,
    request_id: Option<String>,
    is_sidechain: Option<bool>,
    is_meta: Option<bool>,
    is_compact_summary: Option<bool>,
    is_api_error_message: Option<bool>,
    custom_title: Option<String>,
    ai_title: Option<String>,
    agent_name: Option<String>,
    relocated_cwd: Option<String>,
    owner_account_uuid: Option<String>,
    message: Option<RawMessage>,
}

/// Token usage of one response. `fresh` was neither read from nor written to
/// the prompt cache; thinking tokens are already part of `output`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub fresh: i64,
    pub cached: i64,
    pub write_5m: i64,
    pub write_1h: i64,
    pub output: i64,
    pub reasoning: i64,
}

impl Usage {
    fn from_raw(raw: &RawUsage) -> Usage {
        let n = |v: Option<i64>| v.unwrap_or(0).max(0);
        let (five, hour) = raw.cache_creation.as_ref()
            .map_or((0, 0), |c| (n(c.ephemeral_5m_input_tokens), n(c.ephemeral_1h_input_tokens)));
        // Older clients only log the sum; the default cache TTL is 5 minutes.
        let written = n(raw.cache_creation_input_tokens).max(five.saturating_add(hour));
        Usage {
            fresh: n(raw.input_tokens),
            cached: n(raw.cache_read_input_tokens),
            write_5m: written - hour,
            write_1h: hour,
            output: n(raw.output_tokens),
            reasoning: n(raw.output_tokens_details.as_ref().and_then(|d| d.thinking_tokens)),
        }
    }

    pub fn uncached(self) -> i64 { self.fresh + self.write_5m + self.write_1h }
    pub fn input(self) -> i64 { self.uncached() + self.cached }
    pub fn total(self) -> i64 { self.input() + self.output }

    fn zip(self, other: Usage, f: impl Fn(i64, i64) -> i64) -> Usage {
        Usage {
            fresh: f(self.fresh, other.fresh),
            cached: f(self.cached, other.cached),
            write_5m: f(self.write_5m, other.write_5m),
            write_1h: f(self.write_1h, other.write_1h),
            output: f(self.output, other.output),
            reasoning: f(self.reasoning, other.reasoning),
        }
    }
    /// A response is logged once per content block. Its counters only grow.
    fn merged(self, other: Usage) -> Usage { self.zip(other, i64::max) }
    fn beyond(self, counted: Usage) -> Usage { self.zip(counted, |new, old| (new - old).max(0)) }
    fn plus(self, other: Usage) -> Usage { self.zip(other, i64::saturating_add) }

    fn tokens(self) -> Tokens {
        Tokens {
            input: self.input(), cached: self.cached, output: self.output,
            write_5m: self.write_5m, write_1h: self.write_1h, write_30m: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    pub id: String,
    pub model: String,
    pub at: i64,
    pub usage: Usage,
    pub tier: Tier,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    /// A tool call, or an older client that logged the block before the end.
    Open,
    Done,
    Error,
}

#[derive(Debug)]
enum Event {
    Assistant { response: Option<Response>, stop: Stop, tools: Vec<(String, bool)> },
    User { results: Vec<String>, text: Text, injected: bool },
    TurnEnded,
    CustomTitle(String),
    AiTitle(String),
    AgentName(String),
    Moved(String),
    Owner(String),
}

#[derive(Debug)]
pub struct Row {
    at: i64,
    session_id: String,
    cwd: String,
    sidechain: bool,
    event: Event,
}

fn text(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

pub fn parse(line: &[u8]) -> Option<Row> {
    let raw: RawRow = serde_json::from_slice(line).ok()?;
    let at = raw.timestamp.as_deref().and_then(time::parse_iso).unwrap_or(MIN);
    let event = match raw.kind.as_str() {
        "assistant" => {
            let message = raw.message?;
            let model = text(message.model).unwrap_or_default();
            let failed = raw.is_api_error_message == Some(true);
            // `<synthetic>` rows are written by the client, not by a model.
            if model.starts_with('<') && !failed { return None; }
            let id = text(message.id).or_else(|| text(raw.request_id));
            let response = match (id, &message.usage) {
                (Some(id), Some(usage)) if !failed && !model.is_empty() && at != MIN => Some(Response {
                    id,
                    model,
                    at,
                    usage: Usage::from_raw(usage),
                    tier: Tier {
                        fast: usage.speed.as_deref() == Some("fast"),
                        us_only: usage.inference_geo.as_deref() == Some("us"),
                    },
                }),
                _ => None,
            };
            Event::Assistant {
                response,
                stop: if failed { Stop::Error } else {
                    match message.stop_reason.as_deref() {
                        None | Some("" | "tool_use" | "pause_turn") => Stop::Open,
                        Some(_) => Stop::Done,
                    }
                },
                tools: message.content.blocks.into_iter().filter(|b| b.kind == "tool_use")
                    .filter_map(|b| Some((text(b.id)?, b.name.is_some_and(|n| ASKING_TOOLS.contains(&n.as_str())))))
                    .collect(),
            }
        }
        "user" => {
            let content = raw.message?.content;
            Event::User {
                results: content.blocks.into_iter().filter(|b| b.kind == "tool_result").filter_map(|b| text(b.tool_use_id)).collect(),
                text: content.text,
                injected: raw.is_meta == Some(true) || raw.is_compact_summary == Some(true),
            }
        }
        "system" if raw.subtype.as_deref() == Some("turn_duration") => Event::TurnEnded,
        "custom-title" => Event::CustomTitle(text(raw.custom_title).unwrap_or_default()),
        "ai-title" => Event::AiTitle(text(raw.ai_title)?),
        "agent-name" => Event::AgentName(text(raw.agent_name)?),
        "relocated" => Event::Moved(text(raw.relocated_cwd)?),
        "bridge-session" => Event::Owner(text(raw.owner_account_uuid)?),
        _ => return None,
    };
    Some(Row {
        at,
        session_id: raw.session_id.unwrap_or_default(),
        cwd: raw.cwd.unwrap_or_default(),
        sidechain: raw.is_sidechain == Some(true),
        event,
    })
}

/// The documented window of a Claude model, `0` when it is not known. The
/// status line reports the exact value, and then takes precedence.
fn model_window(model: &str) -> i64 {
    let model = model.trim().to_ascii_lowercase();
    if model.ends_with("[1m]") { return 1_000_000; }
    let Some(rest) = model.strip_prefix("claude-") else { return 0 };
    let mut parts = rest.split('-');
    let family = parts.next().unwrap_or("");
    // A long number is a release date, not a version.
    let mut version = || parts.next().filter(|p| p.len() <= 2).and_then(|p| p.parse::<u32>().ok()).unwrap_or(0);
    let version = (version(), version());
    let native = match family {
        "fable" | "mythos" => true,
        "opus" => version >= (4, 7),
        "sonnet" | "haiku" => version >= (5, 0),
        _ if family.starts_with(|c: char| c.is_ascii_digit()) => false, // claude-3-5-sonnet
        _ => return 0,
    };
    if native { 1_000_000 } else { 200_000 }
}

// -------------------------------------------------------------------- session

#[derive(Debug)]
struct Message {
    usage: Usage,
    model: usize,
    tier: Tier,
    at: i64,
    cost: Option<f64>,
}

/// One conversation as shown in the task list, rebuilt from its own log.
#[derive(Debug, Default)]
pub struct Session {
    custom_title: String,
    ai_title: String,
    agent_name: String,
    cwd: String,
    moved_to: String,
    pub model: String,
    pub created_at: i64,
    /// Time of the latest message. File timestamps are never used.
    pub at: i64,
    /// The main conversation has at least one message.
    pub found: bool,
    pub open: bool,
    pub finished: Option<(&'static str, i64)>,
    asking: HashSet<String>,
    tools: HashSet<String>,
    models: Vec<String>,
    messages: HashMap<String, Message>,
    totals: Usage,
    cost: f64,
    unpriced: usize,
    last: Option<(Usage, i64, usize)>,
    /// When the latest prompt or tool result was recorded.
    requested_at: Option<i64>,
    current: Option<(String, Option<i64>)>,
    ended_by: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Change {
    pub any: bool,
    pub usage: bool,
    /// A prompt or a new response opened a turn.
    pub started: bool,
    pub finished: Option<&'static str>,
}

impl Session {
    pub fn title(&self) -> &str {
        [&self.custom_title, &self.ai_title, &self.agent_name].into_iter().find(|t| !t.is_empty()).map_or("", |t| t.as_str())
    }

    pub fn workspace(&self) -> String {
        fsx::leaf_name(if self.moved_to.is_empty() { &self.cwd } else { &self.moved_to })
    }

    pub fn waiting(&self) -> bool {
        self.open && !self.asking.is_empty()
    }

    pub fn apply(&mut self, row: Row, catalog: &Catalog, speed: &mut speed::Tracker) -> Change {
        let mut change = Change { any: true, ..Default::default() };
        match row.event {
            Event::CustomTitle(title) => self.custom_title = title,
            Event::AiTitle(title) => self.ai_title = title,
            Event::AgentName(name) => self.agent_name = name,
            Event::Moved(cwd) => self.moved_to = cwd,
            Event::Owner(_) => change.any = false,
            // Early versions wrote subagent messages into the parent's log.
            _ if row.sidechain || row.at == MIN => return Change::default(),
            event => {
                if self.created_at == 0 { self.created_at = row.at; }
                if self.cwd.is_empty() { self.cwd.clone_from(&row.cwd); }
                self.message(event, row.at, catalog, speed, &mut change);
            }
        }
        change
    }

    fn message(&mut self, event: Event, at: i64, catalog: &Catalog, speed: &mut speed::Tracker, change: &mut Change) {
        match event {
            Event::Assistant { response, stop, tools } => {
                self.found = true;
                self.at = self.at.max(at);
                let id = response.as_ref().map(|r| r.id.clone()).unwrap_or_default();
                if let Some(response) = response {
                    if self.current.as_ref().is_none_or(|(current, _)| *current != id) {
                        self.current = Some((id.clone(), self.requested_at));
                    }
                    speed.model(&response.model);
                    if let Some((_, Some(start))) = &self.current {
                        speed.claude_sample(&id, response.usage.output, at - start, at);
                    }
                    change.usage = self.record(response, catalog);
                }
                // The remaining blocks of the final response arrive after the
                // one that ended the turn.
                if !id.is_empty() && id == self.ended_by {
                    if let Some((_, end)) = &mut self.finished { *end = at.max(*end); }
                    return;
                }
                if !self.open {
                    self.open = true;
                    self.finished = None;
                    change.started = true;
                }
                for (tool, asks) in tools {
                    speed.tool(&tool, true);
                    if asks { self.asking.insert(tool.clone()); }
                    self.tools.insert(tool);
                }
                match stop {
                    Stop::Open => {}
                    Stop::Done => {
                        self.finish("completed", at, speed, change);
                        self.ended_by = id;
                    }
                    Stop::Error => self.finish("error", at, speed, change),
                }
            }
            Event::User { results, text, injected } => {
                self.requested_at = Some(at);
                for tool in &results {
                    speed.tool(tool, false);
                    self.tools.remove(tool);
                    self.asking.remove(tool);
                }
                if injected { return; }
                match text {
                    Text::Interrupted => {
                        if self.open { self.finish("aborted", at, speed, change); }
                    }
                    Text::Prompt if results.is_empty() => {
                        self.found = true;
                        self.clear_tools(speed);
                        self.open = true;
                        self.finished = None;
                        self.ended_by.clear();
                        change.started = true;
                    }
                    _ if results.is_empty() => return,
                    _ => {}
                }
                self.at = self.at.max(at);
            }
            Event::TurnEnded => {
                if self.open && self.asking.is_empty() { self.finish("completed", at, speed, change); }
            }
            _ => {}
        }
    }

    fn clear_tools(&mut self, speed: &mut speed::Tracker) {
        for tool in self.tools.drain() { speed.tool(&tool, false); }
        self.asking.clear();
    }

    fn finish(&mut self, status: &'static str, at: i64, speed: &mut speed::Tracker, change: &mut Change) {
        self.clear_tools(speed);
        self.open = false;
        self.finished = Some((status, at));
        change.finished = Some(status);
    }

    fn record(&mut self, response: Response, catalog: &Catalog) -> bool {
        let model = self.models.iter().position(|m| *m == response.model).unwrap_or_else(|| {
            self.models.push(response.model.clone());
            self.models.len() - 1
        });
        self.model = response.model;
        let previous = self.messages.get(&response.id);
        let counted = previous.map(|m| m.usage).unwrap_or_default();
        let usage = counted.merged(response.usage);
        self.last = Some((usage, response.at, model));
        if previous.is_some() && usage == counted { return false; }
        match previous.map(|m| m.cost) {
            Some(Some(cost)) => self.cost -= cost,
            Some(None) => self.unpriced -= 1,
            None => {}
        }
        self.totals = self.totals.plus(usage.beyond(counted));
        let mut message = Message { usage, model, tier: response.tier, at: response.at, cost: None };
        self.price(&mut message, catalog);
        self.messages.insert(response.id, message);
        true
    }

    fn price(&mut self, message: &mut Message, catalog: &Catalog) {
        message.cost = catalog.call_tier(&self.models[message.model], message.usage.tokens(), message.usage.input(), message.at, message.tier);
        match message.cost {
            Some(cost) => self.cost += cost,
            None => self.unpriced += 1,
        }
    }

    /// The price list changed: every response keeps its own model and usage.
    pub fn reprice(&mut self, catalog: &Catalog) {
        self.cost = 0.0;
        self.unpriced = 0;
        let mut messages = std::mem::take(&mut self.messages);
        for message in messages.values_mut() { self.price(message, catalog); }
        self.messages = messages;
    }

    pub fn snapshot(&self, reported_window: Option<i64>) -> Option<Snapshot> {
        let (call, at, model) = self.last?;
        let model = &self.models[model];
        let input = call.input();
        let mut window = reported_window.unwrap_or_else(|| model_window(model));
        if window > 0 && input > window { window = 1_000_000.max(input); }
        Some(Snapshot {
            timestamp: at,
            input,
            cached: call.cached,
            uncached: call.uncached(),
            output: call.output,
            reasoning: call.reasoning,
            task_input: self.totals.input(),
            task_cached: self.totals.cached,
            task_uncached: self.totals.uncached(),
            task_output: self.totals.output,
            task_cache_write_5m: self.totals.write_5m,
            task_cache_write_1h: self.totals.write_1h,
            call_total: call.total(),
            task_total: self.totals.total(),
            context_percent: if window > 0 { input as f64 * 100.0 / window as f64 } else { 0.0 },
            context_window: window,
            model: model.clone(),
            workspace: self.workspace(),
            cost_usd: (self.unpriced == 0).then_some(self.cost.max(0.0)),
            ..Default::default()
        })
    }
}

/// Response timing of one log, for the `speed-check` diagnostic.
pub fn speed(path: &Path, now: i64) -> Option<speed::Tracker> {
    let (mut session, mut tracker, catalog) = (Session::default(), speed::Tracker::default(), Catalog::default());
    IncrementalReader::default().read_appended(path, u64::MAX, |line| {
        if let Some(row) = parse(line) { session.apply(row, &catalog, &mut tracker); }
    }).ok()?;
    tracker.refresh(now);
    session.found.then_some(tracker)
}

// ------------------------------------------------------------------ discovery

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogKind { Session, Agent }

/// Sessions sit directly in a project folder; their subagents are in
/// `<session>/subagents` (or beside the session as `agent-*.jsonl`).
pub fn classify(projects: &Path, path: &Path) -> Option<LogKind> {
    if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("jsonl")) { return None; }
    let parts: Vec<_> = path.strip_prefix(projects).ok()?.iter().map(|p| p.to_string_lossy()).collect();
    match parts.as_slice() {
        [_, file] if file.starts_with("agent-") => Some(LogKind::Agent),
        [_, _] => Some(LogKind::Session),
        [_, _, folder, .., _] if folder.eq_ignore_ascii_case("subagents") => Some(LogKind::Agent),
        _ => None,
    }
}

/// The conversation that started a subagent, when its folder tells.
fn parent_of(projects: &Path, path: &Path) -> Option<PathBuf> {
    let mut parts = path.strip_prefix(projects).ok()?.iter();
    let (project, session) = (parts.next()?, parts.next()?);
    parts.next()?;
    let mut file = session.to_os_string();
    file.push(".jsonl");
    Some(projects.join(project).join(file))
}

/// All logs written since `cutoff`, sessions and subagents.
pub fn list(projects: &Path, cutoff: i64) -> Vec<(PathBuf, FileStamp, LogKind)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(projects) else { return out };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) { list_project(projects, &entry.path(), cutoff, &mut out); }
    }
    out
}

pub fn list_project(projects: &Path, project: &Path, cutoff: i64, out: &mut Vec<(PathBuf, FileStamp, LogKind)>) {
    let Ok(entries) = std::fs::read_dir(project) else { return };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            super::walk_jsonl(&entry.path().join("subagents"), &mut files, 0);
        } else {
            files.push(entry.path());
        }
    }
    for path in files {
        // Directory metadata can lag behind an open writer; ask the file.
        if let Some(kind) = classify(projects, &path)
            && let Some(stamp) = fsx::stamp(&path).filter(|s| s.write_ms >= cutoff)
        {
            out.push((path, stamp, kind));
        }
    }
}

// ------------------------------------------------------------- account totals

struct Log {
    reader: IncrementalReader,
    stamp: FileStamp,
    session_key: String,
    parent: Option<PathBuf>,
    /// Account named by the log itself, for the messages that follow.
    owner: Option<AccountIdentity>,
    /// The log names more than one account.
    shared: bool,
    open: bool,
    started_at: i64,
    at: i64,
}

/// A response read from a log but not yet offered to the account totals.
pub struct Reading {
    session_key: String,
    owner: Option<AccountIdentity>,
    parent: Option<PathBuf>,
    response: Response,
    /// Counted by an earlier run, according to the saved watermark.
    counted: bool,
}

/// Follows every session and subagent log for the per-account weekly totals.
/// `seen` spans all files because resuming or forking copies old messages.
#[derive(Default)]
pub struct UsageLogs {
    logs: HashMap<String, Log>,
    seen: HashMap<String, (Usage, i64)>,
}

impl UsageLogs {
    /// Reads complete lines appended to `path` since the last call.
    pub fn read(&mut self, projects: &Path, path: &Path, stamp: FileStamp, stats: &AccountCycleTracker, out: &mut Vec<Reading>) {
        let key = super::path_key(path);
        let agent = classify(projects, path) == Some(LogKind::Agent);
        let log = self.logs.entry(key).or_insert_with(|| {
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
            let parent = agent.then(|| parent_of(projects, path)).flatten();
            // Moving a session to another project folder keeps its ID.
            let session_key = match parent.as_ref().and_then(|p| p.file_stem()?.to_str()) {
                Some(session) => format!("claude:{}/{stem}", session.to_ascii_lowercase()),
                None => format!("claude:{stem}"),
            };
            Log {
                reader: IncrementalReader::default(), stamp: FileStamp::default(), session_key, parent,
                owner: None, shared: false, open: false, started_at: MIN, at: MIN,
            }
        });
        if log.stamp == stamp && !log.reader.has_unread { return; }
        let replaced = log.stamp != FileStamp::default() && log.stamp.create_ms != stamp.create_ms;
        if replaced || stamp.size < log.reader.offset { log.reader.reset(); }
        let first = log.reader.offset == 0;
        let counted_until = if first { stats.watermark(&log.session_key).map(|w| w.last_event_at) } else { None };
        let Log { reader, session_key, parent, owner, shared, open, started_at, at, .. } = log;
        let read = reader.read_appended(path, u64::MAX, |line| {
            let Some(row) = parse(line) else { return };
            if agent && parent.is_none() && !row.session_id.is_empty() {
                *parent = path.parent().map(|dir| dir.join(format!("{}.jsonl", row.session_id)));
            }
            if row.at != MIN {
                *at = row.at.max(*at);
                if *started_at == MIN { *started_at = row.at; }
            }
            match row.event {
                Event::Owner(id) => {
                    let named = AccountIdentity::from_stable_id(ClientKind::ClaudeCode, &id, None, None);
                    *shared |= owner.is_some() && *owner != named;
                    *owner = named;
                }
                Event::User { text, .. } => *open = text != Text::Interrupted,
                Event::Assistant { response, stop, .. } => {
                    *open = stop == Stop::Open;
                    if let Some(response) = response {
                        out.push(Reading {
                            session_key: session_key.clone(),
                            owner: owner.clone(),
                            parent: parent.clone(),
                            counted: counted_until.is_some_and(|until| response.at <= until),
                            response,
                        });
                    }
                }
                _ => {}
            }
        });
        // Leave the stamp alone after a sharing violation, so it is retried.
        if read.is_ok() { log.stamp = stamp; }
    }

    /// Credits what has not been counted yet. `readings` may span many files:
    /// saved totals are restored first, then new usage is added in time order.
    pub fn settle(&mut self, mut readings: Vec<Reading>, cutoff: i64, stats: &mut AccountCycleTracker, catalog: &Catalog, now: i64) -> bool {
        let mut changed = false;
        readings.sort_by_key(|r| (!r.counted, r.response.at));
        for Reading { session_key, owner, parent, response, counted } in readings {
            // Subagent logs name no account; they run under their conversation's.
            let owner = owner.or_else(|| {
                let log = self.logs.get(&super::path_key(&parent?))?;
                log.owner.clone().filter(|_| !log.shared)
            });
            let entry = self.seen.entry(response.id).or_insert((Usage::default(), response.at));
            let added = response.usage.beyond(entry.0);
            entry.0 = entry.0.merged(response.usage);
            entry.1 = entry.1.max(response.at);
            if counted { continue; }
            // Older messages belong to a week that is no longer shown.
            let added = if response.at < cutoff { Usage::default() } else { added };
            let cost = (added != Usage::default()).then(|| {
                catalog.call_tier(&response.model, added.tokens(), response.usage.input(), response.at, response.tier)
            }).flatten();
            changed |= stats.observe_response(
                ClientKind::ClaudeCode, &session_key, owner.as_ref(),
                added.uncached(), added.cached, added.output, cost, response.at, now,
            );
        }
        changed
    }

    /// Unfinished subagents per parent log: `(started_at, latest activity)`.
    pub fn workers(&self, since: i64) -> Vec<(PathBuf, i64, i64)> {
        self.logs.values().filter(|l| l.open && l.at >= since)
            .filter_map(|l| Some((l.parent.clone()?, l.started_at, l.at))).collect()
    }

    pub fn prune(&mut self, cutoff: i64) {
        self.logs.retain(|_, l| l.stamp.write_ms >= cutoff);
        self.seen.retain(|_, (_, at)| *at >= cutoff);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::{Value, json};

    pub const OPUS: &str = "claude-opus-5-6";

    pub fn usage(input: i64, cached: i64, write_5m: i64, write_1h: i64, output: i64) -> Value {
        json!({"input_tokens": input, "cache_read_input_tokens": cached, "cache_creation_input_tokens": write_5m + write_1h,
            "cache_creation": {"ephemeral_5m_input_tokens": write_5m, "ephemeral_1h_input_tokens": write_1h},
            "output_tokens": output, "output_tokens_details": {"thinking_tokens": output / 2}, "speed": "standard"})
    }
    pub fn assistant(at: i64, id: &str, stop: Option<&str>, usage: Value, block: Value) -> String {
        format!("{}\n", json!({"type": "assistant", "timestamp": time::utc_iso(at), "sessionId": "s", "cwd": "D:/work/Review",
            "requestId": format!("req-{id}"),
            "message": {"id": id, "model": OPUS, "role": "assistant", "stop_reason": stop, "usage": usage, "content": [block]}}))
    }
    pub fn said() -> Value { json!({"type": "text", "text": "private reply"}) }
    pub fn tool(id: &str, name: &str) -> Value { json!({"type": "tool_use", "id": id, "name": name, "input": {"question": "private"}}) }
    pub fn user(at: i64, content: Value) -> String {
        format!("{}\n", json!({"type": "user", "timestamp": time::utc_iso(at), "sessionId": "s", "cwd": "D:/work/Review",
            "message": {"role": "user", "content": content}}))
    }
    pub fn result(at: i64, id: &str) -> String {
        user(at, json!([{"type": "tool_result", "tool_use_id": id, "content": "private output"}]))
    }

    fn replay(log: &str) -> (Session, speed::Tracker) {
        let (mut session, mut tracker) = (Session::default(), speed::Tracker::default());
        let catalog = Catalog::default();
        for line in log.lines() {
            if let Some(row) = parse(line.as_bytes()) { session.apply(row, &catalog, &mut tracker); }
        }
        (session, tracker)
    }

    const T: i64 = 1_798_000_000_000;

    #[test]
    fn deduplicates_streaming_chunks_by_message_id() {
        let log = user(T, json!("private prompt"))
            // Older clients wrote a growing output count per block.
            + &assistant(T + 2000, "m1", None, usage(10, 0, 0, 1000, 5), json!({"type": "thinking", "thinking": "private"}))
            + &assistant(T + 4000, "m1", Some("tool_use"), usage(10, 0, 0, 1000, 200), tool("t1", "Bash"))
            + &result(T + 9000, "t1")
            + &assistant(T + 9500, "m1", Some("tool_use"), usage(10, 0, 0, 1000, 200), said())
            + &assistant(T + 12_000, "m2", Some("end_turn"), usage(20, 1010, 100, 0, 50), said());
        let (session, mut tracker) = replay(&log);
        let s = session.snapshot(None).unwrap();
        assert_eq!((s.task_input, s.task_cached, s.task_uncached, s.task_output), (1010 + 1130, 1010, 1130, 250));
        assert_eq!((s.call_total, s.input, s.output, s.reasoning), (1180, 1130, 50, 25));
        assert!(s.accounting_ok());
        assert!(!format!("{session:?}").contains("private"));
        // A turn ended by its last response, 7 s + 2.5 s of model time.
        assert_eq!(session.finished, Some(("completed", T + 12_000)));
        tracker.refresh(T + 12_500);
        let speed = tracker.raw();
        assert_eq!((speed.samples, speed.basis), (2, "claude-response-window"));
    }

    #[test]
    fn separates_cache_read_and_5m_1h_cache_write() {
        let (session, _) = replay(&assistant(T, "m", Some("end_turn"), usage(7, 1000, 30, 400, 9), said()));
        let s = session.snapshot(None).unwrap();
        assert_eq!((s.cached, s.uncached, s.input), (1000, 437, 1437));
        assert_eq!((s.task_cache_write_5m, s.task_cache_write_1h), (30, 400));
        // Without the split, everything was written with the default TTL.
        let mut old = usage(7, 1000, 30, 400, 9);
        old.as_object_mut().unwrap().remove("cache_creation");
        let (session, _) = replay(&assistant(T, "m", Some("end_turn"), old, said()));
        let s = session.snapshot(None).unwrap();
        assert_eq!((s.uncached, s.task_cache_write_5m, s.task_cache_write_1h), (437, 430, 0));
    }

    #[test]
    fn ignores_stale_file_mtime_without_new_messages() {
        let log = user(T, json!("hi")) + &assistant(T + 1000, "m", Some("end_turn"), usage(1, 0, 0, 0, 1), said());
        // Rows the client appends when a conversation is opened or renamed.
        let extra = json!({"type": "custom-title", "customTitle": "Renamed", "sessionId": "s"}).to_string() + "\n"
            + &json!({"type": "last-prompt", "lastPrompt": "private", "sessionId": "s"}).to_string() + "\n"
            + &json!({"type": "bridge-session", "ownerAccountUuid": "u", "timestamp": time::utc_iso(T + 90_000)}).to_string();
        let (session, _) = replay(&(log + &extra));
        assert_eq!((session.at, session.open, session.title()), (T + 1000, false, "Renamed"));
    }

    #[test]
    fn follows_turns_from_the_recorded_messages() {
        let open = |log: &str| { let (s, _) = replay(log); (s.open, s.waiting(), s.finished.map(|f| f.0)) };
        let prompt = user(T, json!([{"type": "text", "text": "go"}]));
        assert_eq!(open(&prompt), (true, false, None));
        let ask = prompt.clone() + &assistant(T + 1, "a", Some("tool_use"), usage(1, 0, 0, 0, 1), tool("q", "AskUserQuestion"));
        assert_eq!(open(&ask), (true, true, None));
        assert_eq!(open(&(ask.clone() + &result(T + 2, "q"))), (true, false, None));
        let stop = json!([{"type": "text", "text": "[Request interrupted by user for tool use]"}]);
        assert_eq!(open(&(ask + &user(T + 2, stop))), (false, false, Some("aborted")));
        // Local commands, reminders and summaries do not start a turn.
        for quiet in [
            user(T, json!("<command-name>/model</command-name>")),
            user(T, json!("<local-command-stdout>ok</local-command-stdout>")),
            user(T, json!("note")).replacen("{\"", "{\"isMeta\":true,\"", 1),
            user(T, json!("sum")).replacen("{\"", "{\"isCompactSummary\":true,\"", 1),
            user(T, json!("sub")).replacen("{\"", "{\"isSidechain\":true,\"", 1),
        ] {
            assert_eq!(open(&quiet), (false, false, None), "{quiet}");
        }
        let failed = assistant(T + 1, "e", Some("stop_sequence"), usage(0, 0, 0, 0, 0), said())
            .replace(OPUS, "<synthetic>").replacen("{\"", "{\"isApiErrorMessage\":true,\"", 1);
        let (session, _) = replay(&(prompt.clone() + &failed));
        assert_eq!((session.finished, session.snapshot(None).is_none()), (Some(("error", T + 1)), true));
        let ended = json!({"type": "system", "subtype": "turn_duration", "timestamp": time::utc_iso(T + 5)}).to_string();
        assert_eq!(open(&(prompt + &ended)), (false, false, Some("completed")));
    }

    #[test]
    fn unknown_or_broken_rows_are_skipped() {
        for line in ["", "{", "[]", "null", r#"{"type":"assistant"}"#, r#"{"type":"assistant","message":{"content":{"a":[1]}}}"#,
            r#"{"type":"user","message":{"content":7}}"#, r#"{"type":"future-row","x":1}"#] {
            let (session, _) = replay(line);
            assert!(!session.found && session.snapshot(None).is_none(), "{line}");
        }
    }

    #[test]
    fn recognises_context_windows() {
        for (model, window) in [
            ("claude-opus-5-6", 1_000_000), ("claude-opus-4-7", 1_000_000), ("claude-opus-4-6", 200_000), ("claude-opus-4-6[1m]", 1_000_000),
            ("claude-sonnet-5-6", 1_000_000), ("claude-sonnet-4-20250514", 200_000), ("claude-haiku-5-5", 1_000_000),
            ("claude-haiku-4-5-20251001", 200_000), ("claude-fable-5-2", 1_000_000), ("claude-3-5-sonnet-20241022", 200_000), ("other", 0),
        ] {
            assert_eq!(model_window(model), window, "{model}");
        }
        let (session, _) = replay(&assistant(T, "m", None, usage(100_000, 150_000, 0, 0, 1), said()));
        assert_eq!(session.snapshot(None).unwrap().context_percent, 25.0);
        // The status line value wins unless the prompt no longer fits in it.
        assert_eq!(session.snapshot(Some(500_000)).unwrap().context_percent, 50.0);
        assert_eq!(session.snapshot(Some(200_000)).unwrap().context_window, 1_000_000);
    }

    #[test]
    fn classifies_logs_and_finds_their_parent() {
        let root = Path::new("C:/x/projects");
        let kind = |p: &str| classify(root, &root.join(p));
        assert_eq!(kind("a/0001.jsonl"), Some(LogKind::Session));
        assert_eq!(kind("a/agent-1.jsonl"), Some(LogKind::Agent));
        assert_eq!(kind("a/0001/subagents/agent-1.jsonl"), Some(LogKind::Agent));
        assert_eq!(kind("a/0001/subagents/workflows/w/agent-1.jsonl"), Some(LogKind::Agent));
        assert_eq!(kind("a/0001/tool-results/x.jsonl"), None);
        assert_eq!(kind("a/notes.txt"), None);
        assert_eq!(parent_of(root, &root.join("a/0001/subagents/agent-1.jsonl")), Some(root.join("a/0001.jsonl")));
        assert_eq!(parent_of(root, &root.join("a/agent-1.jsonl")), None);
    }
}
