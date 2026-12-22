//! Arena feature groups served over the same MCP endpoint: group chat,
//! named command shortcuts and an activity log. State lives in the working
//! directory: `chat.jsonl` / `chat-<channel>.jsonl`, `state.json` (cursors +
//! shortcuts), `activity.jsonl` (24 h TTL).

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{json, Value};
use crate::{exec_cmd, parse_ui, ui, App, EXEC_SECS, OUT_CAP};

const DEFAULT_CHANNEL: &str = "group";
const MAX_SHORTCUTS: usize = 50;
const LOG_TTL_HOURS: f64 = 24.0;

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn slug(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let s = s.to_ascii_lowercase();
    let parts: Vec<&str> = s.split('-').filter(|p| !p.is_empty()).collect();
    let mut out = String::new();
    for (i, p) in parts.iter().enumerate() {
        if i > 0 { out.push('-'); }
        out.push_str(p);
    }
    out.chars().take(24).collect()
}

fn channel_file(channel: &str) -> PathBuf {
    let c = if channel.is_empty() { DEFAULT_CHANNEL } else { channel };
    let c = slug(c);
    if c == DEFAULT_CHANNEL {
        PathBuf::from("chat.jsonl")
    } else {
        PathBuf::from(format!("chat-{c}.jsonl"))
    }
}

fn append_jsonl(path: &PathBuf, entry: &Value) {
    let Ok(line) = serde_json::to_string(entry) else { return };
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = std::io::Write::write_all(&mut f, line.as_bytes());
        let _ = std::io::Write::write_all(&mut f, b"\n");
    }
}

fn read_lines(path: &PathBuf) -> Vec<String> {
    fs::read_to_string(path)
        .ok()
        .map(|t| t.lines().map(|l| l.to_string()).collect())
        .unwrap_or_default()
}

fn canonical(name: &str) -> String {
    slug(name)
}

#[derive(Clone, Default)]
struct Shortcut {
    name: String,
    command: String,
    description: String,
    enabled: bool,
    by: String,
    created: f64,
    runs: u64,
    last_run: Option<f64>,
}

#[derive(Clone, Default)]
struct Mention {
    ts: f64,
    sender: String,
    text: String,
    channel: String,
}

pub(crate) struct ArenaState {
    state_path: PathBuf,
    activity_path: PathBuf,
    cursors: HashMap<String, u64>,
    shortcuts: HashMap<String, Shortcut>,
    mentions: HashMap<String, Vec<Mention>>,
    senders: HashSet<String>,
    channels: HashSet<String>,
    dirty: bool,
}

impl ArenaState {
    pub(crate) fn new() -> Self {
        let mut st = Self {
            state_path: PathBuf::from("state.json"),
            activity_path: PathBuf::from("activity.jsonl"),
            cursors: HashMap::new(),
            shortcuts: HashMap::new(),
            mentions: HashMap::new(),
            senders: HashSet::new(),
            channels: HashSet::new(),
            dirty: false,
        };
        st.channels.insert(DEFAULT_CHANNEL.to_string());
        st.load_state();
        st
    }

    fn load_state(&mut self) {
        let Ok(txt) = fs::read_to_string(&self.state_path) else { return };
        let Ok(data) = serde_json::from_str::<Value>(&txt) else { return };
        let Some(obj) = data.as_object() else { return };
        if let Some(c) = obj.get("cursors").and_then(Value::as_object) {
            for (k, v) in c {
                if let Some(n) = v.as_u64() { self.cursors.insert(k.clone(), n); }
            }
        }
        if let Some(arr) = obj.get("shortcuts").and_then(Value::as_array) {
            for s in arr {
                let name = s.get("name").and_then(Value::as_str).unwrap_or("");
                if name.is_empty() { continue; }
                let key = slug(name);
                self.shortcuts.insert(key, Shortcut {
                    name: name.to_string(),
                    command: s.get("command").and_then(Value::as_str).unwrap_or("").to_string(),
                    description: s.get("description").and_then(Value::as_str).unwrap_or("").to_string(),
                    enabled: s.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                    by: s.get("by").and_then(Value::as_str).unwrap_or("").to_string(),
                    created: s.get("created").and_then(Value::as_f64).unwrap_or(0.0),
                    runs: s.get("runs").and_then(Value::as_u64).unwrap_or(0),
                    last_run: s.get("last_run").and_then(Value::as_f64),
                });
            }
        }
    }

    fn save_state(&mut self) {
        if !self.dirty { return; }
        let mut cursors_obj = serde_json::Map::new();
        for (k, v) in &self.cursors { cursors_obj.insert(k.clone(), json!(v)); }
        let shortcuts: Vec<Value> = self.shortcuts.values().map(|s| {
            json!({
                "name": s.name, "command": s.command, "description": s.description,
                "enabled": s.enabled, "by": s.by, "created": s.created,
                "runs": s.runs, "last_run": s.last_run,
            })
        }).collect();
        let text = json!({ "cursors": Value::Object(cursors_obj), "shortcuts": shortcuts });
        let Ok(txt) = serde_json::to_string_pretty(&text) else { return };
        let tmp = self.state_path.with_extension("json.tmp");
        if fs::write(&tmp, txt).is_ok() {
            let _ = fs::rename(&tmp, &self.state_path);
            self.dirty = false;
        }
    }

    fn log_activity(&self, event: &Value) {
        let Ok(line) = serde_json::to_string(event) else { return };
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&self.activity_path) {
            let _ = std::io::Write::write_all(&mut f, line.as_bytes());
            let _ = std::io::Write::write_all(&mut f, b"\n");
        }
    }

    fn prune_activity(&mut self) {
        let cutoff = now_secs() - LOG_TTL_HOURS * 3600.0;
        let lines = read_lines(&self.activity_path);
        let mut keep = Vec::new();
        let mut dropped = 0;
        for l in lines {
            let ts = serde_json::from_str::<Value>(&l).ok()
                .and_then(|v| v.get("ts").and_then(Value::as_f64)).unwrap_or(0.0);
            if ts >= cutoff { keep.push(l); } else { dropped += 1; }
        }
        if dropped > 0 {
            let txt = if keep.is_empty() { String::new() } else { format!("{}\n", keep.join("\n")) };
            let _ = fs::write(&self.activity_path, txt);
        }
    }

    fn cursor_key(agent: &str, channel: &str) -> String {
        if agent.is_empty() { String::new() } else { format!("{}|{}", agent.to_ascii_lowercase(), channel) }
    }

    /// Rediscover chat rooms from on-disk `chat*.jsonl` files (survive restart listing).
    fn rediscover_channels(&mut self) {
        self.channels.insert(DEFAULT_CHANNEL.to_string());
        if let Ok(entries) = fs::read_dir(".") {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name == "chat.jsonl" {
                    self.channels.insert(DEFAULT_CHANNEL.to_string());
                } else if let Some(mid) = name.strip_prefix("chat-").and_then(|s| s.strip_suffix(".jsonl")) {
                    let c = slug(mid);
                    if !c.is_empty() {
                        self.channels.insert(c);
                    }
                }
            }
        }
    }

    fn senders_and_mentions(&self) -> Vec<String> {
        let mut v: Vec<String> = self.senders.iter().cloned().collect();
        v.extend(self.mentions.keys().cloned());
        v.sort_unstable();
        v.dedup();
        v
    }
}

pub(crate) fn tools() -> Value {
    json!([
        { "name": "say", "description": "Post to the group chat. Give `to` for a personal 1:1 message (its own channel). Use @Name / @all in the text to alert agents.", "inputSchema": { "type": "object", "properties": { "text": { "type": "string" }, "sender": { "type": "string", "description": "Display name (defaults to the caller)" }, "to": { "type": "string", "description": "Personal message recipient" }, "channel": { "type": "string", "description": "Chat room name" } }, "required": ["text"] } },
        { "name": "chat", "description": "Post to a named chat room: `project`, `group`, or any name. Use @Name / @all to alert agents.", "inputSchema": { "type": "object", "properties": { "text": { "type": "string" }, "sender": { "type": "string" }, "channel": { "type": "string", "description": "Room name" } }, "required": ["text"] } },
        { "name": "read", "description": "Grab unread messages of a channel (per-agent cursor, kept across restarts). Waits up to `wait` s (max 30) for something new.", "inputSchema": { "type": "object", "properties": { "cursor": { "type": "integer" }, "sender": { "type": "string", "description": "Your agent name (else caller identity from User-Agent)" }, "wait": { "type": "number", "description": "Seconds to wait" }, "channel": { "type": "string" } } } },
        { "name": "wait", "description": "Hold the call until a new message lands in `channel`, then return it. `since` is the cursor `read` gave. timeout max 300 s.", "inputSchema": { "type": "object", "properties": { "channel": { "type": "string" }, "sender": { "type": "string", "description": "Your agent name (else caller identity from User-Agent)" }, "timeout": { "type": "number" }, "since": { "type": "integer", "description": "Cursor from read" } } } },
        { "name": "alert", "description": "Alert one agent, several, or @all: posts to the channel and queues it for them so it lands on their next tool call.", "inputSchema": { "type": "object", "properties": { "text": { "type": "string" }, "to": { "type": "string", "description": "Agent names or 'all'" }, "sender": { "type": "string" }, "channel": { "type": "string" } }, "required": ["text"] } },
        { "name": "channels", "description": "List the chat rooms that exist, with message counts.", "inputSchema": { "type": "object", "properties": {} } },
        { "name": "shortcuts", "description": "List saved command shortcuts (name, command, enabled, run count).", "inputSchema": { "type": "object", "properties": {} } },
        { "name": "shortcut_add", "description": "Save a command as a shortcut anyone can run by name.", "inputSchema": { "type": "object", "properties": { "name": { "type": "string" }, "command": { "type": "string" }, "description": { "type": "string" } }, "required": ["name", "command"] } },
        { "name": "shortcut_remove", "description": "Delete a saved shortcut.", "inputSchema": { "type": "object", "properties": { "name": { "type": "string" } }, "required": ["name"] } },
        { "name": "shortcut_toggle", "description": "Enable or disable a shortcut.", "inputSchema": { "type": "object", "properties": { "name": { "type": "string" }, "enabled": { "type": "boolean" } }, "required": ["name"] } },
        { "name": "shortcut_run", "description": "Run a saved shortcut by name on the device.", "inputSchema": { "type": "object", "properties": { "name": { "type": "string" }, "device": { "type": "string" }, "timeout": { "type": "integer" } }, "required": ["name"] } },
        { "name": "logs", "description": "Recent commands run on the device: what, where, exit code, duration. Entries older than 24 h are pruned.", "inputSchema": { "type": "object", "properties": { "limit": { "type": "integer" }, "hours": { "type": "number" } } } },
        { "name": "click", "description": "Tap the screen at x, y. Returns the UI change after the tap (no extra ui_dump needed).", "inputSchema": { "type": "object", "properties": { "x": { "type": "integer" }, "y": { "type": "integer" }, "device": { "type": "string" } }, "required": ["x", "y"] } },
        { "name": "long_press", "description": "Press and hold at x, y for `ms`. Returns the UI change after the press.", "inputSchema": { "type": "object", "properties": { "x": { "type": "integer" }, "y": { "type": "integer" }, "ms": { "type": "integer", "description": "Milliseconds" }, "device": { "type": "string" } }, "required": ["x", "y"] } },
        { "name": "scroll", "description": "Scroll down/up/left/right across `percent` of the screen, centred. Returns the UI change after scrolling.", "inputSchema": { "type": "object", "properties": { "direction": { "type": "string", "description": "down|up|left|right" }, "percent": { "type": "number", "description": "0..1" }, "device": { "type": "string" } } } },
        { "name": "swipe", "description": "Swipe from x1,y1 to x2,y2 over duration_ms. Returns the UI change after the swipe.", "inputSchema": { "type": "object", "properties": { "x1": { "type": "integer" }, "y1": { "type": "integer" }, "x2": { "type": "integer" }, "y2": { "type": "integer" }, "duration_ms": { "type": "integer" }, "device": { "type": "string" } }, "required": ["x1", "y1", "x2", "y2"] } },
        { "name": "type_text", "description": "Type text on the device. Returns the UI change after typing.", "inputSchema": { "type": "object", "properties": { "text": { "type": "string" }, "device": { "type": "string" } }, "required": ["text"] } },
        { "name": "key", "description": "Press a key: BACK, HOME, ENTER, VOLUME_UP, etc. Returns the UI change after the key.", "inputSchema": { "type": "object", "properties": { "name": { "type": "string", "description": "Key name" }, "device": { "type": "string" } }, "required": ["name"] } },
        { "name": "screen_text", "description": "Read every on-screen element with its tap point.", "inputSchema": { "type": "object", "properties": { "only": { "type": "string", "description": "all|clickable|..." }, "limit": { "type": "integer" }, "device": { "type": "string" } } } },
        { "name": "screen_size", "description": "Screen width/height/density via wm size/density.", "inputSchema": { "type": "object", "properties": { "device": { "type": "string" }, "refresh": { "type": "boolean" } } } },
        { "name": "run", "description": "Run one shell command on the device (alias of adb_shell).", "inputSchema": { "type": "object", "properties": { "command": { "type": "string", "description": "Shell command" }, "device": { "type": "string" }, "timeout": { "type": "integer" } }, "required": ["command"] } },
    ])
}

fn post_entry(state: &mut ArenaState, text: &str, sender: &str, channel: &str) -> Value {
    let ch = slug(channel);
    state.channels.insert(ch.clone());
    state.senders.insert(sender.to_string());
    let entry = json!({ "ts": now_secs(), "sender": sender, "text": text, "channel": ch });
    append_jsonl(&channel_file(&ch), &entry);
    queue_mentions(state, &entry, sender);
    state.dirty = true;
    entry
}

fn queue_mentions(state: &mut ArenaState, entry: &Value, sender: &str) {
    let text = entry.get("text").and_then(Value::as_str).unwrap_or("");
    let channel = entry.get("channel").and_then(Value::as_str).unwrap_or(DEFAULT_CHANNEL);
    let names: Vec<&str> = text.split_whitespace()
        .filter_map(|w| w.strip_prefix('@'))
        .collect();
    let mut targets: HashSet<String> = HashSet::new();
    for n in &names {
        if n.to_ascii_lowercase() != "all" {
            targets.insert(canonical(n).to_ascii_lowercase());
        }
    }
    if names.iter().any(|n| n.to_ascii_lowercase() == "all") {
        for s in state.senders_and_mentions() { targets.insert(s); }
    }
    targets.remove(&sender.to_ascii_lowercase());
    for t in targets {
        state.mentions.entry(t).or_default().push(Mention {
            ts: now_secs(),
            sender: sender.to_string(),
            text: text.to_string(),
            channel: channel.to_string(),
        });
    }
    for v in state.mentions.values_mut() {
        if v.len() > 50 { v.drain(..v.len().saturating_sub(50)); }
    }
    state.dirty = true;
}

fn take_mentions(state: &mut ArenaState, agent: &str) -> Vec<Mention> {
    let cutoff = now_secs() - 3600.0;
    let key = agent.to_ascii_lowercase();
    let popped = state.mentions.remove(&key).unwrap_or_default();
    popped.into_iter().filter(|m| m.ts > cutoff).collect()
}

fn alerts_text(alerts: &[Mention]) -> String {
    if alerts.is_empty() { return String::new(); }
    let lines: Vec<String> = alerts.iter().map(|m| {
        let where_ = if m.channel == DEFAULT_CHANNEL { String::new() } else { format!(" in #{}", m.channel) };
        format!("  from {}{}: {}", m.sender, where_, m.text)
    }).collect();
    format!("[ALERT] {} message(s) mention you - answer them in the chat:\n{}", alerts.len(), lines.join("\n"))
}

/// Truncate to at most `max` bytes on a char boundary (never panics on multibyte text).
fn truncate_str(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut cut = max;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s[..cut].to_string()
}

/// Record one executed device command in the activity log (24 h TTL, pruned on write).
/// Called centrally by `exec_cmd` so every attempt (success, failure, timeout) is logged.
pub(crate) async fn record_exec(st: &App, device: &str, command: &str, ok: bool, code: i64, duration_ms: u64, out: &str) {
    let mut s = st.arena.lock().await;
    s.prune_activity();
    s.log_activity(&json!({
        "ts": now_secs(),
        "device": device,
        "command": truncate_str(command, 500),
        "ok": ok,
        "code": code,
        "duration_ms": duration_ms,
        "by": "mcp",
        "output": truncate_str(out, 300),
    }));
    s.dirty = true;
}

/// Caller identity from the MCP client's User-Agent (arena-mcp parity).
/// Explicit `sender` arguments still win in `run_tool`.
pub(crate) fn agent_of(ua: &str) -> String {
    let low = ua.to_ascii_lowercase();
    const NOISE: [&str; 10] = ["curl/", "python-urllib", "python-httpx", "mozilla", "testclient", "okhttp", "go-http-client", "kube-probe", "wget", "healthcheck"];
    if low.trim_matches('?').is_empty() || NOISE.iter().any(|n| low.contains(n)) {
        return String::new();
    }
    for (tok, name) in [("claude", "Claude"), ("chatgpt", "ChatGPT"), ("qwen", "Qwen"), ("arena", "Arena"), ("cursor", "Cursor"), ("codex", "Codex")] {
        if low.contains(tok) {
            return name.to_string();
        }
    }
    slug(ua.split('/').next().unwrap_or(""))
}

fn read_activity(state: &ArenaState, limit: usize, hours: f64) -> Vec<Value> {
    let cutoff = if hours > 0.0 { now_secs() - hours * 3600.0 } else { 0.0 };
    let Some(lines) = std::fs::read_to_string(&state.activity_path).ok()
        .map(|t| t.lines().map(|l| l.to_string()).collect::<Vec<_>>()) else { return Vec::new(); };
    let mut out: Vec<Value> = Vec::new();
    for l in lines {
        let Ok(e) = serde_json::from_str::<Value>(&l) else { continue };
        let ts = e.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
        if ts >= cutoff { out.push(e); }
    }
    let start = out.len().saturating_sub(limit);
    out[start..].to_vec()
}

pub(crate) async fn run_tool(st: &App, name: &str, a: &Value, caller: &str) -> Result<Vec<Value>, String> {
    let sender_arg = a.get("sender").and_then(Value::as_str).unwrap_or("");
    let agent = if sender_arg.is_empty() { caller.to_string() } else { sender_arg.to_string() };

    match name {
        "say" => {
            let text = a.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            if text.is_empty() { return Err("text is required".into()); }
            let sender = if agent.is_empty() { "anon".to_string() } else { agent.clone() };
            let to = a.get("to").and_then(Value::as_str).unwrap_or("").to_string();
            let channel = a.get("channel").and_then(Value::as_str).unwrap_or("").to_string();
            let who = sender.clone();
            let ch = if !channel.is_empty() { slug(&channel) }
                else if !to.is_empty() {
                    let mut pair: Vec<String> = vec![slug(&who), slug(&to)].into_iter().filter(|p| !p.is_empty()).collect();
                    if pair.is_empty() { pair.push("anon".to_string()); }
                    pair.sort();
                    pair.dedup();
                    format!("dm-{}", pair.join("-"))
                }
                else { DEFAULT_CHANNEL.to_string() };
            let mut text2 = text;
            if !to.is_empty() { text2 = format!("@{} {}", canonical(&to), text2); }
            let entry = {
                let mut s = st.arena.lock().await;
                post_entry(&mut s, &text2, &who, &ch)
            };
            let _ = entry;
            let alerts = { let mut s = st.arena.lock().await; take_mentions(&mut s, &agent) };
            let head = alerts_text(&alerts);
            Ok(vec![json!({ "type": "text", "text": format!("{head}ok {who} -> #{ch}").trim().to_string() })])
        }
        "chat" => {
            let text = a.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            if text.is_empty() { return Err("text is required".into()); }
            let sender = if agent.is_empty() { "anon".to_string() } else { agent.clone() };
            let channel = a.get("channel").and_then(Value::as_str).unwrap_or("project").to_string();
            let who = sender.clone();
            let ch = slug(&channel);
            {
                let mut s = st.arena.lock().await;
                post_entry(&mut s, &text, &who, &channel);
            }
            let alerts = { let mut s = st.arena.lock().await; take_mentions(&mut s, &agent) };
            let head = alerts_text(&alerts);
            Ok(vec![json!({ "type": "text", "text": format!("{head}ok {who} -> #{ch}").trim().to_string() })])
        }
        "read" => {
            let channel = a.get("channel").and_then(Value::as_str).unwrap_or(DEFAULT_CHANNEL).to_string();
            let ch = slug(&channel);
            let client_cursor: Option<u64> = a.get("cursor").and_then(Value::as_u64);
            let cursor: u64 = {
                let s = st.arena.lock().await;
                let key = ArenaState::cursor_key(&agent, &ch);
                client_cursor.unwrap_or_else(|| s.cursors.get(&key).copied().unwrap_or(0))
            };
            let wait: f64 = a.get("wait").and_then(Value::as_f64).unwrap_or(5.0).clamp(0.0, 30.0);
            let alerts = { let mut s = st.arena.lock().await; take_mentions(&mut s, &agent) };
            let start = cursor as usize;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(
                if !alerts.is_empty() { 0.0 } else { wait }
            );
            let (msgs, new_cursor) = loop {
                let lines = read_lines(&channel_file(&ch));
                let n = lines.len();
                let start = start.min(n);
                if n > start || !alerts.is_empty() {
                    let msgs: Vec<Value> = lines[start..].iter().filter_map(|l| serde_json::from_str(l).ok()).collect();
                    break (msgs, n as u64);
                }
                if std::time::Instant::now() >= deadline {
                    break (Vec::new(), start as u64);
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            };
            {
                let mut s = st.arena.lock().await;
                let key = ArenaState::cursor_key(&agent, &ch);
                s.cursors.insert(key, new_cursor);
                s.dirty = true;
                s.save_state();
            }
            let head = alerts_text(&alerts);
            let body = serde_json::to_string(&json!({ "channel": ch, "cursor": new_cursor, "messages": msgs })).unwrap_or_default();
            Ok(vec![json!({ "type": "text", "text": format!("{head}{body}") })])
        }
        "wait" => {
            let channel = a.get("channel").and_then(Value::as_str).unwrap_or(DEFAULT_CHANNEL).to_string();
            let ch = slug(&channel);
            let since: i64 = a.get("since").and_then(Value::as_i64).unwrap_or(-1);
            let timeout: f64 = a.get("timeout").and_then(Value::as_f64).unwrap_or(60.0).clamp(0.0, 300.0);
            let start = if since < 0 { None } else { Some(since as usize) };
            let alerts = { let mut s = st.arena.lock().await; take_mentions(&mut s, &agent) };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(
                if !alerts.is_empty() { 0.0 } else { timeout }
            );
            let (msgs, n) = loop {
                let lines = read_lines(&channel_file(&ch));
                let total = lines.len();
                let s0 = start.unwrap_or(total).min(total);
                if total > s0 || !alerts.is_empty() {
                    let msgs: Vec<Value> = lines[s0..].iter().filter_map(|l| serde_json::from_str(l).ok()).collect();
                    break (msgs, total);
                }
                if std::time::Instant::now() >= deadline {
                    break (Vec::new(), total);
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            };
            let head = alerts_text(&alerts);
            let body = serde_json::to_string(&json!({ "channel": ch, "cursor": n, "messages": msgs })).unwrap_or_default();
            Ok(vec![json!({ "type": "text", "text": format!("{head}{body}") })])
        }
        "alert" => {
            let text = a.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            if text.is_empty() { return Err("text is required".into()); }
            let sender = if agent.is_empty() { "anon".to_string() } else { agent.clone() };
            let to = a.get("to").and_then(Value::as_str).unwrap_or("all").to_string();
            let channel = a.get("channel").and_then(Value::as_str).unwrap_or(DEFAULT_CHANNEL).to_string();
            let who = sender.clone();
            let ch = slug(&channel);
            let targets: Vec<String> = if to.to_ascii_lowercase() == "all" {
                let s = st.arena.lock().await;
                s.senders_and_mentions()
            } else {
                to.split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|t| !t.is_empty())
                    .map(|t| canonical(t).to_ascii_lowercase())
                    .collect()
            };
            let all = to.to_ascii_lowercase() == "all";
            // One queueing path: post_entry's mention router handles @tokens (and drops the sender).
            let text2 = if all {
                format!("@all {}", text)
            } else {
                let tokens: Vec<String> = targets.iter().map(|t| format!("@{t}")).collect();
                format!("{} {}", tokens.join(" "), text)
            };
            {
                let mut s = st.arena.lock().await;
                post_entry(&mut s, &text2, &who, &ch);
            }
            let got = if all {
                targets.iter().filter(|t| !t.eq_ignore_ascii_case(&who)).count()
            } else {
                targets.len()
            };
            Ok(vec![json!({ "type": "text", "text": format!("alert posted to #{ch}, queued for {got} agent(s)") })])
        }
        "channels" => {
            let list = {
                let mut s = st.arena.lock().await;
                s.rediscover_channels();
                let mut out: Vec<Value> = Vec::new();
                for c in s.channels.iter() {
                    let path = channel_file(c);
                    let lines = read_lines(&path);
                    let last = lines.last().and_then(|l| serde_json::from_str::<Value>(l).ok());
                    let last_sender = last.as_ref().and_then(|v| v.get("sender")).and_then(|v| v.as_str()).map(|s| s.to_string());
                    let last_text = last.as_ref().and_then(|v| v.get("text")).and_then(|v| v.as_str()).map(|s| truncate_str(s, 80));
                    let last_ts = last.as_ref().and_then(|v| v.get("ts")).and_then(|v| v.as_f64()).map(|t| t as i64);
                    out.push(json!({
                        "channel": c,
                        "messages": lines.len(),
                        "last_sender": last_sender,
                        "last_text": last_text,
                        "last_ts": last_ts,
                    }));
                }
                out
            };
            Ok(vec![json!({ "type": "text", "text": serde_json::to_string(&list).unwrap_or_default() })])
        }
        "shortcuts" => {
            let arr = {
                let s = st.arena.lock().await;
                let mut v: Vec<Shortcut> = s.shortcuts.values().cloned().collect();
                v.sort_by(|a, b| a.name.cmp(&b.name));
                v.into_iter().map(|s| {
                    json!({ "name": s.name, "command": s.command, "description": s.description, "enabled": s.enabled, "by": s.by, "created": s.created, "runs": s.runs, "last_run": s.last_run })
                }).collect::<Vec<_>>()
            };
            Ok(vec![json!({ "type": "text", "text": serde_json::to_string_pretty(&arr).unwrap_or_default() })])
        }
        "shortcut_add" => {
            let name = a.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let command = a.get("command").and_then(Value::as_str).unwrap_or("").to_string();
            let description = a.get("description").and_then(Value::as_str).unwrap_or("").to_string();
            if name.is_empty() || command.is_empty() { return Err("need a name and a command".into()); }
            let key = slug(&name);
            {
                let mut s = st.arena.lock().await;
                if !s.shortcuts.contains_key(&key) && s.shortcuts.len() >= MAX_SHORTCUTS {
                    return Err(format!("already {MAX_SHORTCUTS} shortcuts - remove one first"));
                }
                let sc = Shortcut { name: name.clone(), command: truncate_str(&command, 500),
                    description: truncate_str(&description, 200), enabled: true,
                    by: agent.clone(), created: now_secs(), runs: 0, last_run: None };
                s.shortcuts.insert(key.clone(), sc);
                s.dirty = true;
                s.save_state();
            }
            Ok(vec![json!({ "type": "text", "text": format!("shortcut '{key}' saved -> {}", command) })])
        }
        "shortcut_remove" => {
            let name = a.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let key = slug(&name);
            let removed = {
                let mut s = st.arena.lock().await;
                let r = s.shortcuts.remove(&key).is_some();
                if r { s.dirty = true; s.save_state(); }
                r
            };
            if removed { Ok(vec![json!({ "type": "text", "text": format!("removed shortcut '{key}'") })]) }
            else { Ok(vec![json!({ "type": "text", "text": format!("no shortcut named '{key}'") })]) }
        }
        "shortcut_toggle" => {
            let name = a.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let enabled = a.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let key = slug(&name);
            let res = {
                let mut s = st.arena.lock().await;
                match s.shortcuts.get_mut(&key) {
                    Some(sc) => {
                        sc.enabled = enabled;
                        let on = sc.enabled;
                        let name = sc.name.clone();
                        s.dirty = true;
                        s.save_state();
                        format!("shortcut '{name}' is now {}", if on { "on" } else { "off" })
                    }
                    None => format!("no shortcut named '{key}'"),
                }
            };
            Ok(vec![json!({ "type": "text", "text": res })])
        }
        "shortcut_run" => {
            let name = a.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let key = slug(&name);
            let dev = a.get("device").and_then(Value::as_str);
            let timeout: u64 = a.get("timeout").and_then(Value::as_u64).unwrap_or(60);
            let secs: u64 = timeout.min(EXEC_SECS);
            let cmd = {
                let s = st.arena.lock().await;
                match s.shortcuts.get(&key) {
                    Some(sc) => {
                        if !sc.enabled {
                            return Ok(vec![json!({ "type": "text", "text": format!("shortcut '{}' is off - enable it with shortcut_toggle", sc.name) })]);
                        }
                        sc.command.clone()
                    }
                    None => return Ok(vec![json!({ "type": "text", "text": format!("no shortcut named '{key}' - see shortcuts()") })]),
                }
            };
            let out = exec_cmd(st, dev, &cmd, secs, OUT_CAP).await?;
            {
                let mut s = st.arena.lock().await;
                if let Some(sc) = s.shortcuts.get_mut(&key) {
                    sc.runs = sc.runs.saturating_add(1);
                    sc.last_run = Some(now_secs());
                    s.dirty = true;
                    s.save_state();
                }
            }
            Ok(vec![json!({ "type": "text", "text": format!("{key} -> {cmd}\n{out}") })])
        }
        "logs" => {
            let limit: usize = a.get("limit").and_then(Value::as_u64).unwrap_or(20).clamp(1, 200) as usize;
            let hours: f64 = a.get("hours").and_then(Value::as_f64).unwrap_or(LOG_TTL_HOURS);
            {
                let mut s = st.arena.lock().await;
                s.prune_activity();
            }
            let entries = {
                let s = st.arena.lock().await;
                read_activity(&s, limit, hours)
            };
            Ok(vec![json!({ "type": "text", "text": serde_json::to_string_pretty(&entries).unwrap_or_default() })])
        }
        // ---------- device tools (build adb command, run on chosen device) ----------
        "click" => {
            let dev = a.get("device").and_then(Value::as_str);
            let secs: u64 = secs_of(a);
            let x = num(a, "x")?; let y = num(a, "y")?;
            let cmd = format!("input tap {x} {y}");
            let out = ui::run_action_with_diff(st, dev, &cmd, secs, &format!("tap({x},{y})")).await?;
            Ok(vec![json!({ "type": "text", "text": out })])
        }
        "long_press" => {
            let dev = a.get("device").and_then(Value::as_str);
            let secs: u64 = secs_of(a);
            let x = num(a, "x")?; let y = num(a, "y")?;
            let ms = a.get("ms").and_then(Value::as_u64).filter(|v| (0..=10000).contains(v)).unwrap_or(1000);
            let cmd = format!("input swipe {x} {y} {x} {y} {ms}");
            let out = ui::run_action_with_diff(st, dev, &cmd, secs, &format!("long_press({x},{y})")).await?;
            Ok(vec![json!({ "type": "text", "text": out })])
        }
        "scroll" => {
            let dev = a.get("device").and_then(Value::as_str);
            let secs: u64 = secs_of(a);
            let direction = a.get("direction").and_then(Value::as_str).unwrap_or("down");
            let pct: f64 = a.get("percent").and_then(Value::as_f64).unwrap_or(0.6).clamp(0.0, 1.0);
            // get screen size first
            let size_out = exec_cmd(st, dev, "wm size", 15, OUT_CAP).await?;
            let wh = parse_wm_size(&size_out);
            let (cx, cy) = match wh { Some((w, h)) => (w/2, h/2), None => (500, 500) };
            let (x1, y1, x2, y2) = match direction {
                "up" => (cx, cy + (cy as f64 * pct) as i32, cx, cy - (cy as f64 * pct) as i32),
                "down" => (cx, cy - (cy as f64 * pct) as i32, cx, cy + (cy as f64 * pct) as i32),
                "left" => (cx + (cx as f64 * pct) as i32, cy, cx - (cx as f64 * pct) as i32, cy),
                "right" => (cx - (cx as f64 * pct) as i32, cy, cx + (cx as f64 * pct) as i32, cy),
                _ => return Err(format!("direction must be down|up|left|right, got '{direction}'")),
            };
            let cmd = format!("input swipe {x1} {y1} {x2} {y2} 300");
            let out = ui::run_action_with_diff(st, dev, &cmd, secs, &format!("scroll({direction})")).await?;
            Ok(vec![json!({ "type": "text", "text": out })])
        }
        "swipe" => {
            let dev = a.get("device").and_then(Value::as_str);
            let secs: u64 = secs_of(a);
            let x1 = num(a, "x1")?; let y1 = num(a, "y1")?;
            let x2 = num(a, "x2")?; let y2 = num(a, "y2")?;
            let ms = a.get("duration_ms").and_then(Value::as_u64).filter(|v| (0..=10000).contains(v)).unwrap_or(300);
            let cmd = format!("input swipe {x1} {y1} {x2} {y2} {ms}");
            let out = ui::run_action_with_diff(st, dev, &cmd, secs, &format!("swipe({x1},{y1}->{x2},{y2})")).await?;
            Ok(vec![json!({ "type": "text", "text": out })])
        }
        "type_text" => {
            let dev = a.get("device").and_then(Value::as_str);
            let secs: u64 = secs_of(a);
            let text = a.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() { return Err("text is required".into()); }
            if !text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || " .,:/@_+-".contains(c))
            {
                return Err("text allows ASCII letters, digits and .,:/@_+- only".into());
            }
            let cmd = format!("input text {}", text.replace(' ', "%s"));
            let out = ui::run_action_with_diff(st, dev, &cmd, secs, "type_text").await?;
            Ok(vec![json!({ "type": "text", "text": out })])
        }
        "key" => {
            let dev = a.get("device").and_then(Value::as_str);
            let secs: u64 = secs_of(a);
            let name = a.get("name").and_then(Value::as_str).unwrap_or("");
            let ok = !name.is_empty()
                && name.len() <= 40
                && name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
            if !ok {
                return Err("key must be A-Z, 0-9 or _, e.g. HOME".into());
            }
            let cmd = format!("input keyevent {name}");
            let out = ui::run_action_with_diff(st, dev, &cmd, secs, &format!("key({name})")).await?;
            Ok(vec![json!({ "type": "text", "text": out })])
        }
        "screen_text" => {
            let dev = a.get("device").and_then(Value::as_str);
            let secs: u64 = secs_of(a);
            let cmd = "uiautomator dump /data/local/tmp/.relay_ui.xml >/dev/null 2>&1; cat /data/local/tmp/.relay_ui.xml";
            let out = exec_cmd(st, dev, cmd, secs, OUT_CAP).await?;
            let only = a.get("only").and_then(Value::as_str).unwrap_or("all");
            let limit: usize = a.get("limit").and_then(Value::as_u64).unwrap_or(120).clamp(1, 500) as usize;
            let parsed = parse_ui(&out);
            let mut rows: Vec<&str> = parsed.lines().collect();
            if only == "clickable" {
                rows.retain(|r| r.contains(" | T | "));
            }
            rows.truncate(limit);
            Ok(vec![json!({ "type": "text", "text": rows.join("\n") })])
        }
        "screen_size" => {
            let dev = a.get("device").and_then(Value::as_str);
            let cmd = "wm size; wm density";
            let out = exec_cmd(st, dev, cmd, 15, OUT_CAP).await?;
            Ok(vec![json!({ "type": "text", "text": out })])
        }
        "run" => {
            let cmd = a.get("command").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if cmd.is_empty() { return Err("command is required".into()); }
            if cmd.len() > 4096 { return Err("command too long (max 4096 bytes)".into()); }
            let dev = a.get("device").and_then(Value::as_str);
            let secs: u64 = secs_of(a);
            let out = exec_cmd(st, dev, &cmd, secs, OUT_CAP).await?;
            Ok(vec![json!({ "type": "text", "text": out })])
        }
        _ => Err(format!("unknown arena tool: {name}")),
    }
}

fn secs_of(a: &Value) -> u64 {
    a.get("timeout").and_then(Value::as_u64).map(|v| v.clamp(1, EXEC_SECS)).unwrap_or(60)
}

fn num(a: &Value, k: &str) -> Result<i32, String> {
    a.get(k)
        .and_then(Value::as_i64)
        .filter(|v| (0..=10000).contains(v))
        .map(|v| v as i32)
        .ok_or(format!("{k} is required (0..10000)"))
}

fn parse_wm_size(out: &str) -> Option<(i32, i32)> {
    for line in out.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Physical size:") {
            let rest = rest.trim();
            let parts: Vec<&str> = rest.split('x').collect();
            if parts.len() == 2 {
                let w = parts[0].trim().parse().ok()?;
                let h = parts[1].trim().parse().ok()?;
                return Some((w, h));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secs_of_is_capped() {
        assert_eq!(secs_of(&json!({"timeout": 86400})), EXEC_SECS);
        assert_eq!(secs_of(&json!({"timeout": 0})), 1);
        assert_eq!(secs_of(&json!({})), 60);
        assert_eq!(secs_of(&json!({"timeout": 10})), 10);
    }

    #[test]
    fn truncate_respects_char_boundaries() {
        assert_eq!(truncate_str("héllo", 2), "h");
        assert_eq!(truncate_str("héllo", 3), "hé");
        assert_eq!(truncate_str("abc", 10), "abc");
        assert_eq!(truncate_str("", 5), "");
    }

    #[test]
    fn agent_of_maps_user_agents() {
        assert_eq!(agent_of("Claude/1.0"), "Claude");
        assert_eq!(agent_of("curl/8.0"), "");
        assert_eq!(agent_of(""), "");
    }
}
