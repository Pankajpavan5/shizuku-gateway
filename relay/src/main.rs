// Shizuku relay: MCP gateway (HTTP) + device links (WebSocket).
// Many devices. Each device connects out and runs commands serially per device.
// The agent picks the target device per call; relay picks it only when unambiguous.
// Arena feature groups (chat, shortcuts, activity log, screen tools) are served
// over the same MCP endpoint.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use tokio::{
    sync::{mpsc, oneshot, Mutex},
    time::timeout,
};

mod arena;
mod codemode;
mod oauth;
mod ui;
use arena::{record_exec, run_tool as arena_run_tool, tools as arena_tools};

const OUT_CAP: usize = 256 * 1024;
const SHOT_CAP: usize = 8 * 1024 * 1024;
const IDLE_SECS: u64 = 300;
pub(crate) const EXEC_SECS: u64 = 75;

#[derive(Clone)]
struct App {
    mcp_token: Arc<str>,
    relay_token: Arc<str>,
    // Connected devices, keyed by device_id. Multi-device.
    links: Arc<Mutex<HashMap<String, Link>>>,
    pending: Arc<Mutex<HashMap<u64, Pending>>>,
    seq: Arc<AtomicU64>,
    arena: Arc<Mutex<arena::ArenaState>>,
    oauth: Arc<Mutex<oauth::OAuthState>>,
}

enum Out {
    Text(String),
    Close,
}

struct Link {
    link_id: u64,
    device_id: String,
    name: String,
    model: String,
    android: String,
    sdk: i64,
    locked: bool,
    connected_at: u64,
    // One command at a time on this device; different devices run in parallel.
    exec: Arc<Mutex<()>>,
    tx: mpsc::UnboundedSender<Out>,
}

struct Reply {
    ok: bool,
    out: String,
    code: i64,
}

struct Pending {
    link: u64,
    tx: oneshot::Sender<Reply>,
}

fn state(mcp: &str, relay: &str) -> App {
    App {
        mcp_token: mcp.into(),
        relay_token: relay.into(),
        links: Arc::new(Mutex::new(HashMap::new())),
        pending: Arc::new(Mutex::new(HashMap::new())),
        seq: Arc::new(AtomicU64::new(1)),
        arena: Arc::new(Mutex::new(arena::ArenaState::new())),
        oauth: Arc::new(Mutex::new(oauth::OAuthState::new(mcp))),
    }
}

// Public so the arena module can run adb commands on a chosen device.
// Every attempt (success, exit failure, timeout, closed link) is activity-logged.
pub(crate) async fn exec_cmd(
    st: &App,
    dev: Option<&str>,
    cmd: &str,
    secs: u64,
    cap: usize,
) -> Result<String, String> {
    let started = Instant::now();
    // Pick target device + its per-device exec lock under the links lock.
    let picked = {
        let links = st.links.lock().await;
        pick_device(&links, dev).map(|key| {
            let l = links.get(&key).unwrap();
            (l.tx.clone(), l.exec.clone(), l.link_id, key)
        })
    };
    let (tx, exec, link_id, key) = match picked {
        Ok(v) => v,
        Err(e) => {
            record_exec(st, dev.unwrap_or("*"), cmd, false, -1, started.elapsed().as_millis() as u64, &e).await;
            return Err(e);
        }
    };

    let id = st.seq.fetch_add(1, Ordering::SeqCst);
    let (otx, orx) = oneshot::channel();

    {
        let mut pending = st.pending.lock().await;
        pending.insert(id, Pending { link: link_id, tx: otx });
    }

    // Per-device serial lock.
    let _serial = exec.lock().await;

    // Re-verify link still current (could have closed while we awaited the lock).
    let current = {
        let links = st.links.lock().await;
        links.get(&key).is_some_and(|l| l.link_id == link_id)
    };
    if !current {
        st.pending.lock().await.remove(&id);
        let e = "Device link closed.";
        record_exec(st, &key, cmd, false, -1, started.elapsed().as_millis() as u64, e).await;
        return Err(e.into());
    }

    if tx.send(Out::Text(json!({"id": id, "cmd": cmd}).to_string())).is_err() {
        st.pending.lock().await.remove(&id);
        let e = "Device link closed.";
        record_exec(st, &key, cmd, false, -1, started.elapsed().as_millis() as u64, e).await;
        return Err(e.into());
    }

    match timeout(Duration::from_secs(secs), orx).await {
        Ok(Ok(r)) if r.ok => {
            record_exec(st, &key, cmd, true, r.code, started.elapsed().as_millis() as u64, &r.out).await;
            Ok(cap_text(r.out, cap))
        }
        Ok(Ok(r)) => {
            let msg = format!("exit {}\n{}", r.code, r.out.trim_end());
            record_exec(st, &key, cmd, false, r.code, started.elapsed().as_millis() as u64, &r.out).await;
            Err(cap_text(msg, cap.min(8192)))
        }
        Ok(Err(_)) => {
            let e = "Device link closed.";
            record_exec(st, &key, cmd, false, -1, started.elapsed().as_millis() as u64, e).await;
            Err(e.into())
        }
        Err(_) => {
            st.pending.lock().await.remove(&id);
            let e = format!("Device timeout after {secs}s.");
            record_exec(st, &key, cmd, false, -1, started.elapsed().as_millis() as u64, &e).await;
            Err(e)
        }
    }
}

fn router(st: App) -> Router {
    // The gate runs before the WebSocket extractor, so a bad token gives 401, not 400.
    let relay = get(relay_ws).layer(axum::middleware::from_fn_with_state(
        st.clone(),
        relay_gate,
    ));
    // Auth runs before the handler, so the body is never read for a bad token.
    let mcp = post(mcp_post)
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024))
        .layer(axum::middleware::from_fn_with_state(st.clone(), mcp_gate));
    // Device list needs MCP token; anonymous callers get no device data.
    let devices = get(devices_json).layer(axum::middleware::from_fn_with_state(st.clone(), mcp_gate));
    Router::new()
        .route("/", get(root))
        .route("/healthz", get(health))
        .route("/mcp", mcp)
        .route("/relay", relay)
        .route("/devices", devices)
        // Static page carries no data; it stays open so a browser can render the token field.
        // The /devices JSON it calls remains token-gated.
        .route("/devices.html", get(devices_page))
        .route(
            "/.well-known/oauth-protected-resource",
            get(oauth::protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(oauth::protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth::authorization_server_metadata),
        )
        .route(
            "/.well-known/openid-configuration",
            get(oauth::authorization_server_metadata),
        )
        .route("/register", post(oauth::register))
        .route(
            "/authorize",
            get(oauth::authorize_page).post(oauth::authorize_submit),
        )
        .route("/token", post(oauth::token))
        .route("/revoke", post(oauth::revoke))
        .with_state(st)
}

async fn mcp_gate(
    State(st): State<App>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if oauth::is_mcp_authorized(&st, req.headers()).await {
        next.run(req).await
    } else {
        let base = oauth::public_base(req.headers());
        let challenge = format!(
            "Bearer realm=\"shizuku-relay\", resource_metadata=\"{base}/.well-known/oauth-protected-resource\""
        );
        let mut res = (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
        if let Ok(value) = axum::http::HeaderValue::from_str(&challenge) {
            res.headers_mut()
                .insert(axum::http::header::WWW_AUTHENTICATE, value);
        }
        res
    }
}

async fn relay_gate(
    State(st): State<App>,
    headers: HeaderMap,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // Bearer only: a token in the URL would land in proxy logs.
    if bearer(&headers).is_some_and(|t| ct_eq(t, &st.relay_token)) {
        next.run(req).await
    } else {
        (StatusCode::UNAUTHORIZED, "unauthorized").into_response()
    }
}

pub(crate) fn bearer(h: &HeaderMap) -> Option<&str> {
    h.get(AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ").map(str::trim)
}

// Compare without an early exit, so timing does not leak the token prefix.
// Constant-time independent of length: iterate max(len), pad zeros, fold length mismatch in.
pub(crate) fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let n = a.len().max(b.len());
    let mut acc = (a.len() != b.len()) as u8;
    for i in 0..n {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        acc |= x ^ y;
    }
    acc == 0
}

async fn root() -> impl IntoResponse {
    concat!(
        "shizuku-relay 0.5.0\n",
        "mcp: POST /mcp (Bearer or OAuth access token)\n",
        "oauth: /.well-known/oauth-authorization-server, /register, /authorize, /token, /revoke\n",
        "relay: GET /relay (Bearer)\n",
        "devices: GET /devices (Bearer)\n",
        "devices page: GET /devices.html\n",
        "arena: chat / shortcuts / logs over /mcp\n"
    )
}

async fn health() -> Response {
    // No device data for anonymous callers.
    Json(json!({"ok": true})).into_response()
}

// JSON list of connected devices. Bearer token required.
async fn devices_json(State(st): State<App>) -> Response {
    Json(devices_snapshot(&*st.links.lock().await)).into_response()
}

async fn devices_page() -> impl IntoResponse {
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        include_str!("devices.html"),
    )
}

pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn device_json(key: &str, l: &Link) -> Value {
    json!({
        "id": l.device_id,
        "key": key,
        "name": l.name,
        "model": l.model,
        "android": l.android,
        "sdk": l.sdk,
        "locked": l.locked,
        "online": true,
        "connected_since": l.connected_at,
    })
}

fn devices_snapshot(links: &HashMap<String, Link>) -> Value {
    let mut devices: Vec<Value> = links.iter().map(|(k, l)| device_json(k, l)).collect();
    devices.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    json!({
        "online": devices.len(),
        "connected": devices.len(),
        "devices": devices,
    })
}

fn device_list(links: &HashMap<String, Link>) -> String {
    links.keys().cloned().collect::<Vec<_>>().join(", ")
}

// Pick the target device. Explicit `device` matches id (then name, then model).
// No choice + exactly one connected device -> that device.
// No choice + several -> error; the agent decides.
fn pick_device(links: &HashMap<String, Link>, want: Option<&str>) -> Result<String, String> {
    if links.is_empty() {
        return Err("Device offline. Open the app, grant Shizuku, press Start.".into());
    }
    if let Some(w) = want.map(str::trim).filter(|s| !s.is_empty()) {
        if links.contains_key(w) {
            return Ok(w.to_string());
        }
        if let Some((k, _)) = links.iter().find(|(k, _)| k.eq_ignore_ascii_case(w)) {
            return Ok(k.clone());
        }
        if let Some((k, _)) = links
            .iter()
            .find(|(_, l)| l.name.eq_ignore_ascii_case(w) || l.model.eq_ignore_ascii_case(w))
        {
            return Ok(k.clone());
        }
        return Err(format!("Unknown device '{w}'. Connected devices: {}", device_list(links)));
    }
    if links.len() == 1 {
        return Ok(links.keys().next().unwrap().clone());
    }
    Err(format!(
        "{} devices connected; specify `device`. Connected devices: {}",
        links.len(),
        device_list(links)
    ))
}

async fn mcp_post(State(st): State<App>, headers: HeaderMap, body: String) -> Response {
    let req: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(_) => return (StatusCode::BAD_REQUEST, "invalid json").into_response(),
    };
    // JSON-RPC 2.0 minimal correctness.
    if !req.is_object() {
        return rpc_err(Value::Null, -32600, "invalid request".into());
    }
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    if req.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return rpc_err(id, -32600, "jsonrpc must be \"2.0\"".into());
    }
    let Some(method) = req.get("method").and_then(Value::as_str) else {
        return rpc_err(id, -32600, "method must be a string".into());
    };
    let params = &req["params"];

    // notifications/* and no-id notifications: 202, no exec, no reply (validated above).
    if method.starts_with("notifications/") || req.get("id").is_none() {
        return StatusCode::ACCEPTED.into_response();
    }

    let out = match method {
        "initialize" => json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "shizuku-relay", "version": "0.5.0"},
            "instructions": "Android device control via Shizuku. Run doctor first to check the device link. Tools execute shell commands and UI actions on the connected phone; commands may need approval in the phone app."
        }),
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools()}),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            let args = &params["arguments"];
            let caller = arena::agent_of(headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or(""));
            return match if name == "execute" {
                match args["code"].as_str() {
                    Some(code) => codemode::run_execute(&st, code, &caller).await,
                    None => Err("code is required".into()),
                }
            } else {
                run_any_tool(&st, name, args, &caller).await
            } {
                Ok(content) => Json(json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {"content": content, "isError": false}
                }))
                .into_response(),
                Err(e) => Json(json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {"content": [{"type": "text", "text": e}], "isError": true}
                }))
                .into_response(),
            };
        }
        _ => return rpc_err(id, -32601, format!("unknown method: {method}")),
    };
    Json(json!({"jsonrpc": "2.0", "id": id, "result": out})).into_response()
}

pub(crate) async fn run_any_tool(st: &App, name: &str, a: &Value, caller: &str) -> Result<Vec<Value>, String> {
    if arena_tools().as_array().is_some_and(|ts| ts.iter().any(|t| t["name"] == name)) {
        arena_run_tool(st, name, a, caller).await
    } else {
        run_relay_tool(st, name, a).await
    }
}

fn rpc_err(id: Value, code: i64, message: String) -> Response {
    Json(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})).into_response()
}

// ---------- device link ----------

async fn relay_ws(State(st): State<App>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| relay_loop(st, socket))
}

async fn relay_loop(st: App, mut socket: WebSocket) {
    let link_id = st.seq.fetch_add(1, Ordering::SeqCst);
    let (tx, mut rx) = mpsc::unbounded_channel::<Out>();
    // Register immediately with a provisional key; `hello` fills in device info and re-keys.
    let provisional = format!("device-{link_id}");
    st.links.lock().await.insert(
        provisional.clone(),
        Link {
            link_id,
            device_id: provisional.clone(),
            name: String::new(),
            model: String::new(),
            android: String::new(),
            sdk: 0,
            locked: false,
            connected_at: now_secs(),
            exec: Arc::new(Mutex::new(())),
            tx: tx.clone(),
        },
    );
    let mut key = provisional;

    let mut last = Instant::now();
    loop {
        tokio::select! {
            frame = timeout(Duration::from_secs(30), socket.recv()) => {
                match frame {
                    Err(_) => {
                        // 30 s of silence: probe, and drop a link that has been idle too long.
                        if last.elapsed() > Duration::from_secs(IDLE_SECS) { break; }
                        if socket.send(Message::Ping(Vec::new().into())).await.is_err() { break; }
                    }
                    Ok(None) => break,
                    Ok(Some(Err(_))) => break,
                    Ok(Some(Ok(msg))) => {
                        last = Instant::now();
                        match msg {
                            Message::Text(t) => {
                                if let Ok(v) = serde_json::from_str::<Value>(t.as_str()) {
                                    if v.get("hello").is_some() {
                                        handle_hello(&st, &mut key, link_id, &v["hello"], &tx).await;
                                    } else if let Some(locked) = v.get("locked").and_then(Value::as_bool) {
                                        if let Some(l) = st.links.lock().await.get_mut(&key) { l.locked = locked; }
                                    }
                                    if let (Some(rid), Some(ok)) = (
                                        v["id"].as_u64(),
                                        v.get("ok").and_then(Value::as_bool),
                                    ) {
                                        let r = Reply {
                                            ok,
                                            out: v["out"].as_str().unwrap_or("").to_string(),
                                            code: v["code"].as_i64().unwrap_or(-1),
                                        };
                                        // Only satisfy if sender link id == pending.link AND still current link.
                                        let is_current = st.links.lock().await.values().any(|l| l.link_id == link_id);
                                        if is_current {
                                            let mut pending = st.pending.lock().await;
                                            if pending.get(&rid).is_some_and(|p| p.link == link_id) {
                                                if let Some(p) = pending.remove(&rid) {
                                                    let _ = p.tx.send(r);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            Message::Ping(p) => { let _ = socket.send(Message::Pong(p)).await; }
                            Message::Close(_) => break,
                            _ => {}
                        }
                    }
                }
            }
            Some(out) = rx.recv() => {
                let sent = match out {
                    Out::Text(text) => socket.send(Message::Text(text.into())).await.is_ok(),
                    Out::Close => {
                        let _ = socket.send(Message::Close(None)).await;
                        false
                    }
                };
                if !sent { break; }
            }
        }
    }

    // Remove only this link; clear only pending bound to it.
    let mut links = st.links.lock().await;
    if links.get(&key).is_some_and(|l| l.link_id == link_id) {
        links.remove(&key);
        let mut pending = st.pending.lock().await;
        pending.retain(|_, p| p.link != link_id);
    }
}

// `hello`: fill device info; re-key by stable device_id; replace an older link of the same device.
async fn handle_hello(
    st: &App,
    key: &mut String,
    link_id: u64,
    hello: &Value,
    tx: &mpsc::UnboundedSender<Out>,
) {
    let s = |k: &str| hello[k].as_str().unwrap_or("").trim().to_string();
    let new_key = {
        let d = s("device_id");
        if d.is_empty() { key.clone() } else { d }
    };
    let mut removed: Vec<Link> = Vec::new();
    let mut links = st.links.lock().await;
    // Re-key this link.
    let mut l = links.remove(key.as_str()).unwrap_or_else(|| Link {
        link_id,
        device_id: new_key.clone(),
        name: String::new(),
        model: String::new(),
        android: String::new(),
        sdk: 0,
        locked: false,
        connected_at: now_secs(),
        exec: Arc::new(Mutex::new(())),
        tx: tx.clone(),
    });
    l.device_id = new_key.clone();
    if !s("name").is_empty() { l.name = s("name"); }
    if !s("model").is_empty() { l.model = s("model"); }
    if !s("android").is_empty() { l.android = s("android"); }
    if let Some(sdk) = hello["sdk"].as_i64() { l.sdk = sdk; }
    if let Some(locked) = hello["locked"].as_bool() { l.locked = locked; }
    if l.name.is_empty() { l.name = l.model.clone(); }
    // Replace an older link of the same device.
    if let Some(old) = links.remove(&new_key) {
        removed.push(old);
    }
    links.insert(new_key.clone(), l);
    *key = new_key;
    // Clear pending bound to removed links (lock order links -> pending).
    let removed_ids: Vec<u64> = removed.iter().map(|l| l.link_id).collect();
    {
        let mut pending = st.pending.lock().await;
        pending.retain(|_, p| !removed_ids.contains(&p.link));
    }
    drop(links);
    for old in removed {
        let _ = old.tx.send(Out::Close);
    }
}

// ---------- relay-owned tools ----------

async fn run_relay_tool(st: &App, name: &str, a: &Value) -> Result<Vec<Value>, String> {
    // Agent picks the target device; `device` optional.
    let dev = a["device"].as_str();
    match name {
            "connected_devices_online" => {
                let links = st.links.lock().await;
                Ok(vec![json!({"type": "text", "text": devices_snapshot(&links).to_string()})])
            }
            "doctor" => {
                let out = exec_cmd(
                    st,
                    dev,
                    "echo uid=$(id -u); echo sdk=$(getprop ro.build.version.sdk); echo sh=$(command -v sh)",
                    EXEC_SECS,
                    OUT_CAP,
                )
                .await?;
                Ok(vec![json!({"type": "text", "text": out})])
            }
            "adb_shell" => {
                let cmd = a["command"].as_str().unwrap_or("").trim();
                if cmd.is_empty() {
                    return Err("command is required".into());
                }
                if cmd.len() > 4096 {
                    return Err("command too long (max 4096 bytes)".into());
                }
                Ok(vec![json!({"type": "text", "text": exec_cmd(st, dev, cmd, EXEC_SECS, OUT_CAP).await?})])
            }
            "device_info" => {
                let cmd = "echo model=$(getprop ro.product.model); \
                           echo android=$(getprop ro.build.version.release); \
                           echo sdk=$(getprop ro.build.version.sdk); \
                           echo abi=$(getprop ro.product.cpu.abi); \
                           dumpsys battery | grep -E 'level|status|temperature'";
                Ok(vec![json!({"type": "text", "text": exec_cmd(st, dev, cmd, EXEC_SECS, OUT_CAP).await?})])
            }
            "ui_dump" => {
                let out = exec_cmd(
                    st,
                    dev,
                    "uiautomator dump /data/local/tmp/.relay_ui.xml >/dev/null 2>&1; \
                     cat /data/local/tmp/.relay_ui.xml; rm -f /data/local/tmp/.relay_ui.xml",
                    EXEC_SECS,
                    OUT_CAP,
                )
                .await?;
                let rows = ui::render_xml(&out);
                if rows.is_empty() {
                    return Err("No UI elements. Screen may be locked or moving. Try screenshot.".into());
                }
                Ok(vec![json!({"type": "text", "text": rows})])
            }
            "screenshot" => {
                let out = exec_cmd(
                    st,
                    dev,
                    "screencap -p /data/local/tmp/.relay_shot.png && \
                     base64 /data/local/tmp/.relay_shot.png | tr -d '\\n'; \
                     rm -f /data/local/tmp/.relay_shot.png",
                    EXEC_SECS,
                    SHOT_CAP,
                )
                .await?;
                let data: String = out.split_whitespace().collect();
                // No silent truncated base64: reject truncation, short output, bad padding, bad alphabet.
                if out.contains("[truncated at ") || data.len() < 64 || !valid_b64(&data) {
                    return Err("screenshot too large or invalid".into());
                }
                Ok(vec![json!({"type": "image", "data": data, "mimeType": "image/png"})])
            }
            "input" => {
                let cmd = build_input(a)?;
                let label = format!("input {}", a["action"].as_str().unwrap_or(""));
                let out = ui::run_action_with_diff(st, dev, &cmd, EXEC_SECS, &label).await?;
                Ok(vec![json!({"type": "text", "text": out})])
            }
            "current_app" => Ok(vec![json!({"type": "text", "text": exec_cmd(
                st,
                dev,
                "dumpsys activity activities | grep -E 'mResumedActivity|topResumedActivity' | head -3; \
                 dumpsys window | grep -E 'mCurrentFocus|mFocusedApp' | head -3",
                EXEC_SECS,
                OUT_CAP,
            ).await?})]),
            "screen_state" => Ok(vec![json!({"type": "text", "text": exec_cmd(
                st,
                dev,
                "dumpsys power | grep -E 'mWakefulness=|Display Power' | head -4; \
                 dumpsys window | grep -E 'mShowingLockscreen|isKeyguardShowing|mDreamingLockscreen' | head -4",
                EXEC_SECS,
                OUT_CAP,
            ).await?})]),
            "observe" => {
                // One command, so the phone asks for approval once.
                let out = exec_cmd(
                    st,
                    dev,
                    "echo '== screen'; (dumpsys power | grep -E 'mWakefulness=|Display Power' | head -4) 2>&1; \
                     echo '== app'; (dumpsys activity activities | grep -E 'mResumedActivity|topResumedActivity' | head -2) 2>&1; \
                     echo '== ui'; uiautomator dump /data/local/tmp/.relay_ui.xml >/dev/null 2>&1; \
                     cat /data/local/tmp/.relay_ui.xml 2>/dev/null; rm -f /data/local/tmp/.relay_ui.xml",
                    EXEC_SECS,
                    OUT_CAP,
                )
                .await?;
                let (head, xml) = out.split_once("== ui\n").unwrap_or((out.as_str(), ""));
                let rows = parse_ui(xml);
                let ui = if rows.is_empty() { "(no elements)".to_string() } else { rows };
                Ok(vec![json!({"type": "text", "text": format!("{}\n== ui\n{}", head.trim_end(), ui.trim_end())})])
            }
            "notifications" => {
                let out = exec_cmd(
                    st,
                    dev,
                    "dumpsys notification --noredact 2>/dev/null | grep -E 'android.title=|android.text=' | tail -60",
                    EXEC_SECS,
                    4096,
                )
                .await?;
                Ok(vec![json!({"type": "text", "text": if out.trim().is_empty() {
                    "No notification text. Some apps hide it.".to_string()
                } else {
                    out
                }})])
            }
            _ => Err(format!("unknown relay tool: {name}")),
        }
}

// Optional `device` on every device tool: agent picks the target device.
const DEVICE_PROP: &str = r#""device": {"type": "string", "description": "Target device id (or name/model). Omit when one device is connected; required when several are. See connected_devices_online."}"#;

fn tools() -> Value {
    let dev = serde_json::from_str::<Value>(&format!("{{{DEVICE_PROP}}}")).unwrap();
    let devmap = dev.as_object().unwrap().clone();

    // Arena (chat/shortcut/log/device) tool definitions.
    let mut out: Vec<Value> = match serde_json::from_value::<Vec<Value>>(arena::tools()) {
        Ok(v) => v,
        Err(_) => vec![],
    };

    // Relay-owned tools.
    let relay = json!([
        { "name": "connected_devices_online", "description": "Multi-device: how many connected devices are online right now. Returns counts (`online`, `connected`) and a list of connected devices (id, name, model, android, sdk, locked, connected_since). No device needed.", "inputSchema": { "type": "object", "properties": {} } },
        { "name": "doctor", "description": "Preflight check. Run this first to test the device link.", "inputSchema": { "type": "object", "properties": {} } },
        { "name": "adb_shell", "description": "Run one shell command with shell (adb) rights via Shizuku. Output cap 256 KB. Commands run one at a time per device.", "inputSchema": { "type": "object", "properties": { "command": { "type": "string", "description": "Shell command, e.g. 'dumpsys battery'" } }, "required": ["command"] } },
        { "name": "device_info", "description": "Model, Android version, SDK, ABI and battery level.", "inputSchema": { "type": "object", "properties": {} } },
        { "name": "ui_dump", "description": "On-screen UI as screen text plus clickable/non-clickable elements: label, tap point, bounds, class, resource-id. Call once; later tap/scroll tools report the UI change automatically. Fails on a locked or animated screen.", "inputSchema": { "type": "object", "properties": {} } },
        { "name": "screenshot", "description": "Capture the screen and return a PNG image. Fails if the screen is locked or off.", "inputSchema": { "type": "object", "properties": {} } },
        { "name": "input", "description": "Tap, swipe, press a key or type text. Returns the UI change after the action (no extra ui_dump needed). Text: ASCII letters, digits and .,:/@_+- only. Spaces become %s.", "inputSchema": { "type": "object", "properties": { "action": { "type": "string", "enum": ["tap", "swipe", "key", "text"] }, "x": { "type": "integer", "minimum": 0, "maximum": 10000 }, "y": { "type": "integer", "minimum": 0, "maximum": 10000 }, "x2": { "type": "integer", "minimum": 0, "maximum": 10000 }, "y2": { "type": "integer", "minimum": 0, "maximum": 10000 }, "duration_ms": { "type": "integer", "minimum": 0, "maximum": 10000 }, "key": { "type": "string", "description": "Key name, e.g. HOME, BACK, ENTER" }, "text": { "type": "string", "description": "ASCII text to type" } }, "required": ["action"] } },
        { "name": "current_app", "description": "Foreground activity and window focus. Shows which app is in front.", "inputSchema": { "type": "object", "properties": {} } },
        { "name": "screen_state", "description": "Screen on/off, wakefulness and keyguard state.", "inputSchema": { "type": "object", "properties": {} } },
        { "name": "observe", "description": "One snapshot: screen state, foreground app and up to 150 UI elements. A failed part does not hide the others.", "inputSchema": { "type": "object", "properties": {} } },
        { "name": "notifications", "description": "Recent notification titles and text. Cap 60 lines / 4 KB. Some apps hide the text.", "inputSchema": { "type": "object", "properties": {} } },
    ]);
    let mut relay: Vec<Value> = serde_json::from_value(relay).unwrap();

    // Merge optional `device` into every device-targeting tool (not connected_devices_online
    // and not the pure chat/shortcut/log tools).
    let nodev = [
        "connected_devices_online", "say", "chat", "read", "wait", "alert", "channels",
        "shortcuts", "shortcut_add", "shortcut_remove", "shortcut_toggle", "logs",
    ];
    for t in out.iter_mut().chain(relay.iter_mut()) {
        let name = t["name"].as_str().unwrap_or("");
        if nodev.contains(&name) { continue; }
        let props = t["inputSchema"]["properties"].as_object_mut().unwrap();
        props.extend(devmap.clone());
    }

    out.append(&mut relay);
    let sigs = codemode::api_signatures(&json!(out));
    out.push(json!({
        "name": "execute",
        "description": format!("Code Mode: run JavaScript in a sandbox; call tools as await shizuku.<name>(args). Only console.log output and the returned value come back. Limits: code 16 KB, max 10 shizuku calls, 240 s total. No network, imports, or timers. Each device command still needs phone approval.\n\nTypeScript API:\ndeclare const shizuku: {{\n{sigs}\n}};"),
        "inputSchema": {"type": "object", "properties": {"code": {"type": "string", "description": "JavaScript to run (top-level await allowed; use return value / console.log for output)"}}, "required": ["code"]}
    }));
    json!(out)
}

fn valid_b64(s: &str) -> bool {
    // Base64 structure: len % 4 == 0; body is alnum/+/; `=` padding only in
    // last block, trailing, count <= 2.
    if s.len() % 4 != 0 {
        return false;
    }
    let pad = s.len() - s.trim_end_matches('=').len();
    if pad > 2 {
        return false;
    }
    let body = &s[..s.len() - pad];
    body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

fn cap_text(s: String, max: usize) -> String {
    if s.len() <= max {
        return s;
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n[truncated at {} bytes]", &s[..cut], max)
}

fn build_input(a: &Value) -> Result<String, String> {
    match a["action"].as_str().unwrap_or("") {
        "tap" => Ok(format!(
            "input tap {} {}",
            num(a, "x")?,
            num(a, "y")?
        )),
        "swipe" => {
            let ms = a["duration_ms"].as_i64().filter(|v| (0..=10000).contains(v)).unwrap_or(300);
            Ok(format!(
                "input swipe {} {} {} {} {}",
                num(a, "x")?,
                num(a, "y")?,
                num(a, "x2")?,
                num(a, "y2")?,
                ms
            ))
        }
        "key" => {
            let k = a["key"].as_str().unwrap_or("");
            let ok = !k.is_empty()
                && k.len() <= 40
                && k.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
            if !ok {
                return Err("key must be A-Z, 0-9 or _, e.g. HOME".into());
            }
            Ok(format!("input keyevent {k}"))
        }
        "text" => {
            let t = a["text"].as_str().unwrap_or("");
            if t.is_empty() {
                return Err("text is required".into());
            }
            if !t
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || " .,:/@_+-".contains(c))
            {
                return Err("text allows ASCII letters, digits and .,:/@_+- only".into());
            }
            Ok(format!("input text {}", t.replace(' ', "%s")))
        }
        _ => Err("action must be tap, swipe, key or text".into()),
    }
}

fn num(a: &Value, k: &str) -> Result<i64, String> {
    a.get(k)
        .and_then(Value::as_i64)
        .filter(|v| (0..=10000).contains(v))
        .ok_or(format!("{k} is required (0..10000)"))
}

fn attr<'a>(tag: &'a str, key: &str) -> String {
    let pat = format!("{key}=\"");
    let rest = if let Some(r) = tag.strip_prefix(&pat) {
        r
    } else {
        let pat_sp = format!(" {key}=\"");
        let Some(i) = tag.find(&pat_sp) else {
            return String::new();
        };
        &tag[i + pat_sp.len()..]
    };
    let end = rest.find('"').unwrap_or(rest.len());
    unescape(&rest[..end])
}

fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '&' {
            if chars.peek() == Some(&'#') {
                // &#NN;
                let mut num = String::new();
                chars.next(); // consume #
                while let Some(d) = chars.peek() {
                    if d.is_ascii_digit() { num.push(*d); chars.next(); } else { break; }
                }
                if chars.next() == Some(';') {
                    if let Ok(n) = num.parse::<u32>() {
                        if let Some(ch) = char::from_u32(n) { out.push(ch); }
                    }
                } else {
                    out.push('&'); out.push('#'); out.push_str(&num);
                }
                } else {
                // named entity: amp, lt, gt, quot, apos
                let mut ent = String::new();
                while let Some(d) = chars.peek() {
                    if d.is_ascii_alphanumeric() { ent.push(*d); chars.next(); } else { break; }
                }
                if chars.next() == Some(';') {
                    out.push(match ent.as_str() {
                        "amp" => '&', "lt" => '<', "gt" => '>', "quot" => '"', "apos" => '\'',
                        _ => { out.push('&'); for c in ent.chars() { out.push(c); } out.push(';'); continue; }
                    });
                } else {
                    out.push('&'); for c in ent.chars() { out.push(c); }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn center(bounds: &str) -> Option<(i64, i64)> {
    let b = bounds.trim_start_matches('[').trim_end_matches(']');
    let mut pts = b.split("][");
    let xy = |s: &str| -> Option<(i64, i64)> {
        let mut c = s.split(',');
        let x = c.next()?.trim().parse().ok()?;
        let y = c.next()?.trim().parse().ok()?;
        Some((x, y))
    };
    let (x0, y0) = xy(pts.next()?)?;
    let (x1, y1) = xy(pts.next()?)?;
    Some(((x0 + x1) / 2, (y0 + y1) / 2))
}

pub(crate) fn parse_ui(xml: &str) -> String {
    let mut out = String::new();
    for tag in xml.split("><") {
        // each fragment may be "<node ...>" or the last "</hierarchy>"; handle <node ... />
        let tag = if tag.starts_with('/') { continue; } else { tag };
        let inner = tag.trim_start_matches('<').trim_end_matches('>').trim_end_matches('/');
        if !inner.starts_with("node") { continue; }
        let text = attr(inner, "text");
        let desc = attr(inner, "content-desc");
        let label = if text.is_empty() { desc } else { text };
        let id = attr(inner, "resource-id");
        let class = attr(inner, "class");
        let short = class.rsplit('.').next().unwrap_or("").to_string();
        let clickable = if attr(inner, "clickable") == "true" { "T" } else { "-" };
        let pos = center(&attr(inner, "bounds"))
            .map(|(x, y)| format!("{x},{y}"))
            .unwrap_or_else(|| "-".into());
        out.push_str(&format!(
            "{} | {} | {} | {} | {}\n",
            if label.is_empty() { "-" } else { label.trim() },
            if id.is_empty() { "-" } else { &id },
            if short.is_empty() { "-" } else { &short },
            clickable,
            pos
        ));
    }
    out
}

#[tokio::main]
async fn main() {
    let mcp = std::env::var("MCP_HTTP_TOKEN").unwrap_or_default();
    let relay = std::env::var("RELAY_TOKEN").unwrap_or_default();
    if mcp.len() < 32 || relay.len() < 32 {
        eprintln!("Set MCP_HTTP_TOKEN and RELAY_TOKEN (32+ chars each).");
        std::process::exit(1);
    }
    if mcp == relay {
        eprintln!("MCP_HTTP_TOKEN and RELAY_TOKEN must differ.");
        std::process::exit(1);
    }
    let port: u16 = std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(10_000);
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .expect("bind");
    eprintln!("shizuku-relay on :{port}");
    axum::serve(listener, router(state(&mcp, &relay)))
        .await
        .expect("serve");
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn test_state() -> App {
        state("mcp-token-0123456789", "relay-token-0123456789")
    }

    fn test_state_with_oauth_client(id: &str, secret: &str) -> App {
        let mut st = test_state();
        st.oauth = Arc::new(Mutex::new(oauth::OAuthState::new_with_client(
            "mcp-token-0123456789",
            Some(id),
            Some(secret),
        )));
        st
    }

    async fn call(body: Value, token: &str) -> (StatusCode, Value) {
        let res = router(test_state())
            .oneshot(
                Request::post("/mcp")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[test]
    fn token_compare() {
        assert!(ct_eq("abc", "abc"));
        assert!(!ct_eq("abc", "abd"));
        assert!(!ct_eq("abc", "ab"));
        assert!(!ct_eq("abc", "abcd"));
        assert!(!ct_eq("abcd", "abc"));
        assert!(!ct_eq("abc", "abd\0"));
        assert!(!ct_eq("a", "a\0"));
        assert!(!ct_eq("", "x"));
        assert!(ct_eq("", ""));
    }

    #[test]
    fn screenshot_b64_validation() {
        assert!(valid_b64("QUJDREVGR0g="));
        assert!(!valid_b64("QUJDREVGR0g"));
        assert!(valid_b64("QUJD"));
        assert!(valid_b64("QUJDRA=="));
        assert!(valid_b64(""));
        assert!(!valid_b64("QUJ"));
        assert!(!valid_b64("QUJDR"));
        assert!(!valid_b64("QUJD RA=="));
        assert!(!valid_b64("QUJDRA=\n"));
        assert!(!valid_b64("QUJDRA=!"));
        assert!(!valid_b64("[truncated"));
        assert!(!valid_b64("QUJD\u{00e9}=="));
    }

    #[test]
    fn b64_padding_is_strict() {
        for bad in ["====", "QUJD====", "QUJDR===", "=QUJ", "A==A", "QUJD=RA=", "QUJDRA==QUJD"] {
            assert!(!valid_b64(bad), "must reject {bad}");
        }
        assert!(valid_b64("QUJD"));
        assert!(valid_b64("QUJDRQ=="));
        assert!(valid_b64("QUJDRFE="));
    }

    #[test]
    fn center_parses_signed_bounds() {
        assert_eq!(center("[-5,0][-3,30]"), Some((-4, 15)));
        assert_eq!(center("[0,10][100,30]"), Some((50, 20)));
        assert_eq!(center("[-10,-10][-4,-4]"), Some((-7, -7)));
        assert_eq!(center("[0,0][1]"), None);
        assert_eq!(center(""), None);
    }

    #[test]
    fn center_no_i32_overflow() {
        assert_eq!(center("[2147483647,0][2147483647,1]"), Some((2147483647, 0)));
        assert_eq!(center("[-5,0][-3,30]"), Some((-4, 15)));
    }

    #[test]
    fn input_is_guarded() {
        assert_eq!(
            build_input(&json!({"action": "tap", "x": 10, "y": 20})).unwrap(),
            "input tap 10 20"
        );
        assert!(build_input(&json!({"action": "tap", "x": 10, "y": 99999})).is_err());
        assert!(build_input(&json!({"action": "text", "text": "hi; rm -rf /"})).is_err());
        assert_eq!(
            build_input(&json!({"action": "text", "text": "hello world"})).unwrap(),
            "input text hello%sworld"
        );
        assert!(build_input(&json!({"action": "key", "key": "HOME;reboot"})).is_err());
    }

    #[test]
    fn ui_xml_is_parsed() {
        let xml = r#"<hierarchy><node text="OK" resource-id="a.b:id/ok" class="android.widget.Button" clickable="true" bounds="[0,10][100,30]"><node text="&amp;more" class="android.widget.TextView" clickable="false" bounds="[4,4][8,8]"/></hierarchy>"#;
        let rows = parse_ui(xml);
        assert!(rows.contains("OK | a.b:id/ok | Button | T | 50,20"), "{rows}");
        assert!(rows.contains("&more | - | TextView | - | 6,6"), "{rows}");
        assert_eq!(parse_ui("<x/>"), "");
    }

    #[tokio::test]
    async fn tools_list_arena_merged() {
        let (status, body) = call(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            "mcp-token-0123456789",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let names: Vec<&str> = body["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        // relay 11 + arena 21 = 32
        assert_eq!(names.len(), 33, "names={names:?}");
        assert!(names.contains(&"connected_devices_online"));
        assert!(names.contains(&"screenshot"));
        assert!(names.contains(&"say"));
        assert!(names.contains(&"chat"));
        assert!(names.contains(&"read"));
        assert!(names.contains(&"shortcut_run"));
        assert!(names.contains(&"click"));
        assert!(names.contains(&"logs"));
    }

    #[tokio::test]
    async fn mcp_needs_token() {
        let (status, _) = call(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}), "bad").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn mcp_lists_tools_and_reports_offline() {
        let (status, body) = call(
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
            "mcp-token-0123456789",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["result"]["serverInfo"]["name"], "shizuku-relay");

        let (_, body) = call(
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "doctor", "arguments": {}}}),
            "mcp-token-0123456789",
        )
        .await;
        assert_eq!(body["result"]["isError"], true);
        assert!(body["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("offline"));
    }

    #[tokio::test]
    async fn mcp_unknown_method() {
        let (_, body) = call(
            json!({"jsonrpc": "2.0", "id": 9, "method": "nope"}),
            "mcp-token-0123456789",
        )
        .await;
        assert_eq!(body["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn mcp_invalid_request_32600() {
        let tok = "mcp-token-0123456789";
        let (_, body) = call(json!("hello"), tok).await;
        assert_eq!(body["error"]["code"], -32600);
        let (_, body) = call(json!([1, 2]), tok).await;
        assert_eq!(body["error"]["code"], -32600);
        let (_, body) = call(json!(123), tok).await;
        assert_eq!(body["error"]["code"], -32600);
        let (_, body) = call(json!({"id": 1, "method": "ping"}), tok).await;
        assert_eq!(body["error"]["code"], -32600);
        let (_, body) = call(json!({"jsonrpc": "1.0", "id": 1, "method": "ping"}), tok).await;
        assert_eq!(body["error"]["code"], -32600);
        let (_, body) = call(json!({"jsonrpc": "2.0", "id": 1}), tok).await;
        assert_eq!(body["error"]["code"], -32600);
        let (_, body) = call(json!({"jsonrpc": "2.0", "id": 1, "method": 5}), tok).await;
        assert_eq!(body["error"]["code"], -32600);
        let (_, body) = call(json!({"jsonrpc": "2.0", "id": "x", "method": 5}), tok).await;
        assert_eq!(body["id"], "x");
    }

    #[tokio::test]
    async fn mcp_notifications_202_no_reply() {
        let tok = "mcp-token-0123456789";
        let (status, _) = call(
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            tok,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (status, _) = call(json!({"jsonrpc": "2.0", "method": "tools/call", "params": {"name": "doctor"}}), tok).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (_, body) = call(json!({"jsonrpc": "1.0", "method": "notifications/initialized"}), tok).await;
        assert_eq!(body["error"]["code"], -32600);
    }

    #[tokio::test]
    async fn exec_round_trip_over_websocket() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as WsMsg;

        let st = test_state();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = st.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router(served)).await;
        });

        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut req = format!("ws://{addr}/relay").into_client_request().unwrap();
        req.headers_mut()
            .insert("authorization", "Bearer relay-token-0123456789".parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        ws.send(WsMsg::text(r#"{"hello":{"model":"SM-A346E","device_id":"dev-a"}}"#))
            .await
            .unwrap();
        for _ in 0..100 {
            if !st.links.lock().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!st.links.lock().await.is_empty());

        let caller = st.clone();
        let task = tokio::spawn(async move { exec_cmd(&caller, None, "echo hi", 5, OUT_CAP).await });
        let frame = timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let cmd: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(cmd["cmd"], "echo hi");

        ws.send(WsMsg::text(
            json!({"id": cmd["id"], "ok": true, "out": "hi\n", "code": 0}).to_string(),
        ))
        .await
        .unwrap();

        assert_eq!(task.await.unwrap().unwrap(), "hi\n");
        assert!(st.pending.lock().await.is_empty());
    }

    async fn fake_link(st: &App, key: &str, link_id: u64) -> mpsc::UnboundedReceiver<Out> {
        let (tx, rx) = mpsc::unbounded_channel::<Out>();
        st.links.lock().await.insert(
            key.to_string(),
            Link {
                link_id,
                device_id: key.to_string(),
                name: String::new(),
                model: String::new(),
                android: String::new(),
                sdk: 0,
                locked: false,
                connected_at: now_secs(),
                exec: Arc::new(Mutex::new(())),
                tx,
            },
        );
        rx
    }

    fn tool_text(v: &[Value]) -> String {
        v.iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Spawn an arena tool call, answer its single device command, return the tool result.
    async fn drive_arena(
        st: &App,
        name: &'static str,
        args: Value,
        rx: &mut mpsc::UnboundedReceiver<Out>,
        ok: bool,
        out: &str,
        code: i64,
    ) -> Result<Vec<Value>, String> {
        let s = st.clone();
        let task = tokio::spawn(async move { arena_run_tool(&s, name, &args, "").await });
        let frame = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("device command")
            .expect("channel open");
        let id = match frame {
            Out::Text(t) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                v["id"].as_u64().unwrap()
            }
            _ => panic!("expected text command"),
        };
        {
            let mut pending = st.pending.lock().await;
            if let Some(p) = pending.remove(&id) {
                let _ = p.tx.send(Reply {
                    ok,
                    out: out.to_string(),
                    code,
                });
            }
        }
        task.await.unwrap()
    }

    #[tokio::test]
    async fn arena_shortcut_and_logs_roundtrip() {
        let st = test_state();
        let mut rx = fake_link(&st, "dev-a", 1).await;

        let added = arena_run_tool(
            &st,
            "shortcut_add",
            &json!({"name": "Probe9F3a", "command": "echo probe-ok-9f3a", "sender": "Tester9"}),
            "",
        )
        .await
        .unwrap();
        assert!(tool_text(&added).contains("saved"), "shortcut_add: {added:?}");

        let ran = drive_arena(
            &st,
            "shortcut_run",
            json!({"name": "Probe9F3a", "device": "dev-a"}),
            &mut rx,
            true,
            "probe-ok-9f3a\n",
            0,
        )
        .await
        .unwrap();
        assert!(tool_text(&ran).contains("probe-ok-9f3a"), "shortcut_run: {ran:?}");

        // Failure path must be logged too (exit code 3, not success-only).
        let failed = drive_arena(
            &st,
            "run",
            json!({"command": "echo fail-9f3a; exit 3", "device": "dev-a"}),
            &mut rx,
            false,
            "bad3",
            3,
        )
        .await;
        assert!(failed.is_err(), "exit-3 run must error");

        let logs = arena_run_tool(&st, "logs", &json!({"limit": 50, "hours": 24}), "")
            .await
            .unwrap();
        let lt = tool_text(&logs);
        assert!(lt.contains("echo probe-ok-9f3a"), "logs missing success entry:\n{lt}");
        assert!(lt.contains("echo fail-9f3a"), "logs missing failure entry:\n{lt}");
        assert!(lt.contains("\"code\": 3"), "logs missing exit code 3:\n{lt}");
        assert!(lt.contains("duration_ms"), "logs missing duration:\n{lt}");
    }

    #[tokio::test]
    async fn read_cursor_past_end_clamps() {
        let st = test_state();
        arena_run_tool(
            &st,
            "say",
            &json!({"text": "cursor probe 9f3a", "sender": "Tester9", "channel": "test-cur-9f3a"}),
            "",
        )
        .await
        .unwrap();
        let out = arena_run_tool(
            &st,
            "read",
            &json!({"channel": "test-cur-9f3a", "sender": "Tester9", "cursor": 999999, "wait": 0}),
            "",
        )
        .await
        .unwrap();
        let t = tool_text(&out);
        assert!(t.contains("\"messages\":[]"), "past-end cursor must clamp to empty, got: {t}");
    }

    #[tokio::test]
    async fn two_devices_run_in_parallel() {
        // Deterministic parallel test: two fake device links, both execs in flight at once.
        let st = test_state();

        let (tx_a, mut rx_a) = mpsc::unbounded_channel::<Out>();
        let (tx_b, mut rx_b) = mpsc::unbounded_channel::<Out>();
        let mk_link = |link_id: u64, device_id: &str, tx: mpsc::UnboundedSender<Out>| Link {
            link_id,
            device_id: device_id.to_string(),
            name: String::new(),
            model: String::new(),
            android: String::new(),
            sdk: 0,
            locked: false,
            connected_at: now_secs(),
            exec: Arc::new(Mutex::new(())),
            tx,
        };
        st.links.lock().await.insert("dev-a".into(), mk_link(1, "dev-a", tx_a));
        st.links.lock().await.insert("dev-b".into(), mk_link(2, "dev-b", tx_b));

        // Launch both execs concurrently: both must be in flight at once.
        let st_a = st.clone();
        let st_b = st.clone();
        let fa = tokio::spawn(async move { exec_cmd(&st_a, Some("dev-a"), "echo A", 5, OUT_CAP).await });
        let fb = tokio::spawn(async move { exec_cmd(&st_b, Some("dev-b"), "echo B", 5, OUT_CAP).await });

        // Both devices receive a command while both execs are pending (parallel dispatch).
        let ca = rx_a.recv().await.expect("dev-a command");
        let cb = rx_b.recv().await.expect("dev-b command");
        let payload = |t: Out| -> (u64, String) {
            match t {
                Out::Text(text) => {
                    let v: Value = serde_json::from_str(&text).unwrap();
                    (
                        v["id"].as_u64().unwrap(),
                        v["cmd"].as_str().unwrap().to_string(),
                    )
                }
                _ => panic!("expected text command"),
            }
        };
        let (id_a, cmd_a) = payload(ca);
        let (id_b, cmd_b) = payload(cb);
        assert_eq!(cmd_a, "echo A");
        assert_eq!(cmd_b, "echo B");

        // Reply to both via the pending oneshot channels.
        {
            let mut pending = st.pending.lock().await;
            let tx_a = pending.remove(&id_a).unwrap().tx;
            let tx_b = pending.remove(&id_b).unwrap().tx;
            tx_a.send(Reply {
                ok: true,
                out: "A\n".into(),
                code: 0,
            })
            .ok();
            tx_b.send(Reply {
                ok: true,
                out: "B\n".into(),
                code: 0,
            })
            .ok();
        }

        let ra = fa.await.expect("dev-a task").unwrap();
        let rb = fb.await.expect("dev-b task").unwrap();
        assert_eq!(ra, "A\n");
        assert_eq!(rb, "B\n");
        assert!(st.pending.lock().await.is_empty());
    }

    #[tokio::test]
    async fn relay_rejects_bad_token() {
        let res = router(test_state())
            .oneshot(
                Request::get("/relay?token=wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    async fn send_req(
        st: &App,
        req: Request<Body>,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let res = router(st.clone()).oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, headers, String::from_utf8_lossy(&bytes).to_string())
    }

    async fn get_req(st: &App, path: &str) -> (StatusCode, axum::http::HeaderMap, String) {
        send_req(
            st,
            Request::get(path)
                .header("host", "gateway.test")
                .header("x-forwarded-proto", "https")
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    fn form_body(fields: &[(&str, &str)]) -> String {
        let mut s = form_urlencoded::Serializer::new(String::new());
        for (k, v) in fields {
            s.append_pair(k, v);
        }
        s.finish()
    }

    async fn post_form(
        st: &App,
        path: &str,
        fields: &[(&str, &str)],
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        send_req(
            st,
            Request::post(path)
                .header("host", "gateway.test")
                .header("x-forwarded-proto", "https")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form_body(fields)))
                .unwrap(),
        )
        .await
    }

    async fn post_json_req(
        st: &App,
        path: &str,
        body: Value,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        send_req(
            st,
            Request::post(path)
                .header("host", "gateway.test")
                .header("x-forwarded-proto", "https")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    async fn mcp_req(
        st: &App,
        body: Value,
        token: &str,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        send_req(
            st,
            Request::post("/mcp")
                .header("host", "gateway.test")
                .header("x-forwarded-proto", "https")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    async fn register_client(
        st: &App,
        name: &str,
        redirect_uri: &str,
        auth_method: &str,
    ) -> (StatusCode, Value, String) {
        let (status, _, text) = post_json_req(
            st,
            "/register",
            json!({
                "client_name": name,
                "redirect_uris": [redirect_uri],
                "token_endpoint_auth_method": auth_method,
            }),
        )
        .await;
        let v = serde_json::from_str(&text).unwrap_or(Value::Null);
        (status, v, text)
    }

    fn code_from_location(headers: &axum::http::HeaderMap) -> (String, String) {
        let loc = headers
            .get("location")
            .expect("location header")
            .to_str()
            .unwrap();
        let query = loc.split_once('?').expect("query in redirect").1;
        let mut code = None;
        let mut state = None;
        for (k, v) in form_urlencoded::parse(query.as_bytes()) {
            match k.as_ref() {
                "code" => code = Some(v.into_owned()),
                "state" => state = Some(v.into_owned()),
                _ => {}
            }
        }
        (code.expect("code"), state.unwrap_or_default())
    }

    fn location_params(
        headers: &axum::http::HeaderMap,
    ) -> (String, HashMap<String, String>) {
        let loc = headers
            .get("location")
            .expect("location header")
            .to_str()
            .unwrap();
        let (base, query) = loc.split_once('?').expect("query in redirect");
        let params = form_urlencoded::parse(query.as_bytes())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        (base.to_string(), params)
    }

    const TEST_REDIRECT: &str = "https://oauth-redirect.googleusercontent.com/r/test";
    const PKCE_VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const PKCE_CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

    async fn authorize_code(
        st: &App,
        client_id: &str,
        password: &str,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        post_form(
            st,
            "/authorize",
            &[
                ("response_type", "code"),
                ("client_id", client_id),
                ("redirect_uri", TEST_REDIRECT),
                ("code_challenge", PKCE_CHALLENGE),
                ("code_challenge_method", "S256"),
                ("scope", "mcp"),
                ("state", "state-123"),
                ("password", password),
            ],
        )
        .await
    }

    async fn oauth_token(
        st: &App,
        client_id: &str,
    ) -> (String, Value) {
        let (status, headers, _) = authorize_code(st, client_id, "mcp-token-0123456789").await;
        assert_eq!(status, StatusCode::FOUND);
        let (code, _) = code_from_location(&headers);
        let (status, headers, text) = post_form(
            st,
            "/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", TEST_REDIRECT),
                ("client_id", client_id),
                ("code_verifier", PKCE_VERIFIER),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(
            headers
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let v: Value = serde_json::from_str(&text).unwrap();
        (
            v["access_token"].as_str().unwrap().to_string(),
            v,
        )
    }

    #[tokio::test]
    async fn oauth_discovery_and_mcp_challenge() {
        let st = test_state();
        let (status, _, body) = get_req(&st, "/.well-known/oauth-protected-resource").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["resource"], "https://gateway.test/mcp");
        assert_eq!(v["authorization_servers"][0], "https://gateway.test");
        assert_eq!(v["bearer_methods_supported"][0], "header");

        let (status, _, body) = get_req(&st, "/.well-known/oauth-protected-resource/mcp").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["resource"], "https://gateway.test/mcp");

        let (status, _, body) =
            get_req(&st, "/.well-known/oauth-authorization-server").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["issuer"], "https://gateway.test");
        assert_eq!(v["authorization_endpoint"], "https://gateway.test/authorize");
        assert_eq!(v["token_endpoint"], "https://gateway.test/token");
        assert_eq!(v["registration_endpoint"], "https://gateway.test/register");
        assert!(v["response_types_supported"]
            .as_array()
            .unwrap()
            .contains(&json!("code")));
        assert!(v["grant_types_supported"]
            .as_array()
            .unwrap()
            .contains(&json!("refresh_token")));
        assert!(v["code_challenge_methods_supported"]
            .as_array()
            .unwrap()
            .contains(&json!("S256")));
        assert_eq!(
            v["authorization_response_iss_parameter_supported"],
            json!(true)
        );

        let (status, headers, _) = send_req(
            &st,
            Request::post("/mcp")
                .header("host", "gateway.test")
                .header("x-forwarded-proto", "https")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let www = headers
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            www.contains(
                "resource_metadata=\"https://gateway.test/.well-known/oauth-protected-resource\""
            ),
            "{www}"
        );
    }

    #[tokio::test]
    async fn oauth_register_restricts_redirect_uris() {
        let st = test_state();
        let (status, v, text) =
            register_client(&st, "Gemini", "https://evil.example/cb", "none").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        assert_eq!(v["error"], "invalid_redirect_uri");

        let (status, _, text) =
            register_client(&st, "Local", "http://localhost:6274/oauth/callback", "none").await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let (status, _, text) =
            register_client(&st, "Google", TEST_REDIRECT, "none").await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
    }

    #[tokio::test]
    async fn oauth_register_accepts_only_safe_chatgpt_redirect_uris() {
        let st = test_state();
        for uri in [
            "https://chatgpt.com/connector_platform_oauth_redirect",
            "https://chatgpt.com/connector/oauth/abc123",
        ] {
            let (status, _, text) = register_client(&st, "ChatGPT", uri, "none").await;
            assert_eq!(status, StatusCode::CREATED, "{uri}: {text}");
        }
        for uri in [
            "http://chatgpt.com/connector_platform_oauth_redirect",
            "https://evilchatgpt.com/connector_platform_oauth_redirect",
            "https://chatgpt.com.evil.example/connector_platform_oauth_redirect",
            "https://chatgpt.com/connector_platform_oauth_redirect/extra",
            "https://chatgpt.com/connector_platform_oauth_redirect?x=1",
            "https://chatgpt.com/connector/oauth/",
            "https://chatgpt.com/connector/oauth/abc/extra",
            "https://chatgpt.com/connector/oauth/abc?x=1",
            "https://chatgpt.com/connector/oauth/a%2Fb",
            "https://chatgpt.com/other",
        ] {
            let (status, v, text) = register_client(&st, "ChatGPT", uri, "none").await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {text}");
            assert_eq!(v["error"], "invalid_redirect_uri", "{uri}");
        }
    }

    #[tokio::test]
    async fn oauth_consent_page_escapes_client_name() {
        let st = test_state();
        let (status, v, _) =
            register_client(&st, "<script>alert(1)</script>", TEST_REDIRECT, "none").await;
        assert_eq!(status, StatusCode::CREATED);
        let id = v["client_id"].as_str().unwrap();
        let path = format!(
            "/authorize?response_type=code&client_id={id}&redirect_uri={}&code_challenge={PKCE_CHALLENGE}&code_challenge_method=S256&scope=mcp&state=abc",
            form_urlencoded::byte_serialize(TEST_REDIRECT.as_bytes()).collect::<String>()
        );
        let (status, headers, html) = get_req(&st, &path).await;
        assert_eq!(status, StatusCode::OK, "{html}");
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"), "{html}");
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("method=\"post\""));
        let csp = headers
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            !csp.contains("form-action"),
            "form-action can block the cross-origin OAuth redirect after submit: {csp}"
        );
    }

    #[tokio::test]
    async fn oauth_authorize_requires_password_and_pkce() {
        let st = test_state();
        let (_, v, _) = register_client(&st, "Gemini", TEST_REDIRECT, "none").await;
        let id = v["client_id"].as_str().unwrap();

        let (status, headers, _) = authorize_code(&st, id, "wrong").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(headers.get("location").is_none());

        let (status, headers, _) = post_form(
            &st,
            "/authorize",
            &[
                ("response_type", "code"),
                ("client_id", id),
                ("redirect_uri", TEST_REDIRECT),
                ("code_challenge", PKCE_CHALLENGE),
                ("code_challenge_method", "plain"),
                ("password", "mcp-token-0123456789"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        let (base, params) = location_params(&headers);
        assert_eq!(base, TEST_REDIRECT);
        assert_eq!(
            params.get("error").map(String::as_str),
            Some("invalid_request")
        );
        assert_eq!(
            params.get("iss").map(String::as_str),
            Some("https://gateway.test")
        );

        let (status, headers, _) = post_form(
            &st,
            "/authorize",
            &[
                ("response_type", "code"),
                ("client_id", id),
                ("redirect_uri", "https://evil.example/cb"),
                ("code_challenge", PKCE_CHALLENGE),
                ("code_challenge_method", "S256"),
                ("password", "mcp-token-0123456789"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(headers.get("location").is_none());

        // Wrong state is echoed untouched; valid request redirects with code + state.
        let (status, headers, _) = authorize_code(&st, id, "mcp-token-0123456789").await;
        assert_eq!(status, StatusCode::FOUND);
        let (_, state) = code_from_location(&headers);
        assert_eq!(state, "state-123");
        let (_, params) = location_params(&headers);
        assert_eq!(
            params.get("iss").map(String::as_str),
            Some("https://gateway.test")
        );
    }

    #[tokio::test]
    async fn oauth_authorization_error_redirects_include_issuer() {
        let st = test_state();
        let cb = "https://chatgpt.com/connector_platform_oauth_redirect";
        let (status, v, text) = register_client(&st, "ChatGPT", cb, "none").await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let id = v["client_id"].as_str().unwrap();

        let (status, headers, _) = post_form(
            &st,
            "/authorize",
            &[
                ("response_type", "code"),
                ("client_id", id),
                ("redirect_uri", cb),
                ("code_challenge", PKCE_CHALLENGE),
                ("code_challenge_method", "S256"),
                ("scope", "mcp"),
                ("state", "err-state"),
                ("resource", "https://evil.example/mcp"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        let (base, params) = location_params(&headers);
        assert_eq!(base, cb);
        assert_eq!(
            params.get("error").map(String::as_str),
            Some("invalid_target")
        );
        assert_eq!(
            params.get("state").map(String::as_str),
            Some("err-state")
        );
        assert_eq!(
            params.get("iss").map(String::as_str),
            Some("https://gateway.test")
        );
        assert!(!params.contains_key("code"));

        let (status, headers, _) = post_form(
            &st,
            "/authorize",
            &[
                ("response_type", "code"),
                ("client_id", id),
                ("redirect_uri", "https://evil.example/cb"),
                ("code_challenge", PKCE_CHALLENGE),
                ("code_challenge_method", "S256"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(headers.get("location").is_none());
    }

    #[tokio::test]
    async fn oauth_chatgpt_connector_flow_and_resource_binding() {
        let st = test_state();
        let cb = "https://chatgpt.com/connector/oauth/callback123";
        let (status, v, text) = register_client(&st, "ChatGPT", cb, "none").await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let id = v["client_id"].as_str().unwrap();
        let resource = "https://gateway.test/mcp";

        let path = format!(
            "/authorize?response_type=code&client_id={}&redirect_uri={}&code_challenge={PKCE_CHALLENGE}&code_challenge_method=S256&scope=mcp&state=s2&resource={}",
            form_urlencoded::byte_serialize(id.as_bytes()).collect::<String>(),
            form_urlencoded::byte_serialize(cb.as_bytes()).collect::<String>(),
            form_urlencoded::byte_serialize(resource.as_bytes()).collect::<String>(),
        );
        let (status, _, html) = get_req(&st, &path).await;
        assert_eq!(status, StatusCode::OK, "{html}");
        assert!(html.contains(&format!("value=\"{resource}\"")), "{html}");

        let (status, headers, text) = post_form(
            &st,
            "/authorize",
            &[
                ("response_type", "code"),
                ("client_id", id),
                ("redirect_uri", cb),
                ("code_challenge", PKCE_CHALLENGE),
                ("code_challenge_method", "S256"),
                ("scope", "mcp"),
                ("state", "s2"),
                ("resource", resource),
                ("password", "mcp-token-0123456789"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::FOUND, "{text}");
        let (base, params) = location_params(&headers);
        assert_eq!(base, cb);
        assert_eq!(params.get("state").map(String::as_str), Some("s2"));
        assert_eq!(
            params.get("iss").map(String::as_str),
            Some("https://gateway.test")
        );
        let code = params.get("code").unwrap();

        let (status, _, text) = post_form(
            &st,
            "/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", cb),
                ("client_id", id),
                ("code_verifier", PKCE_VERIFIER),
                ("resource", resource),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let token: Value = serde_json::from_str(&text).unwrap();
        let access = token["access_token"].as_str().unwrap();
        let refresh = token["refresh_token"].as_str().unwrap();

        let (status, _, text) = mcp_req(
            &st,
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
            access,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");

        let (status, _, text) = send_req(
            &st,
            Request::post("/mcp")
                .header("host", "other.test")
                .header("x-forwarded-proto", "https")
                .header("authorization", format!("Bearer {access}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}).to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");

        let (status, _, text) = post_form(
            &st,
            "/token",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh),
                ("client_id", id),
                ("resource", "https://evil.example/mcp"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["error"], "invalid_target");

        let (status, _, text) = post_form(
            &st,
            "/token",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh),
                ("client_id", id),
                ("resource", resource),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let token2: Value = serde_json::from_str(&text).unwrap();
        let access2 = token2["access_token"].as_str().unwrap();
        let (status, _, text) = mcp_req(
            &st,
            json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
            access2,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");

        // Authorization code exchange also rejects a mismatched resource.
        let (status, headers, _) = post_form(
            &st,
            "/authorize",
            &[
                ("response_type", "code"),
                ("client_id", id),
                ("redirect_uri", cb),
                ("code_challenge", PKCE_CHALLENGE),
                ("code_challenge_method", "S256"),
                ("scope", "mcp"),
                ("state", "s3"),
                ("resource", resource),
                ("password", "mcp-token-0123456789"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        let (_, params) = location_params(&headers);
        let code = params.get("code").unwrap();
        let (status, _, text) = post_form(
            &st,
            "/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", cb),
                ("client_id", id),
                ("code_verifier", PKCE_VERIFIER),
                ("resource", "https://evil.example/mcp"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["error"], "invalid_target");
    }

    #[tokio::test]
    async fn oauth_pkce_token_unlocks_mcp_and_code_is_one_time() {
        let st = test_state();
        let (_, v, _) = register_client(&st, "Gemini", TEST_REDIRECT, "none").await;
        let id = v["client_id"].as_str().unwrap();
        let (access, token_json) = oauth_token(&st, id).await;
        assert_eq!(token_json["token_type"], "Bearer");
        assert_eq!(token_json["expires_in"], 3600);
        assert_eq!(token_json["scope"], "mcp");
        assert!(!token_json["refresh_token"].as_str().unwrap().is_empty());

        let (status, _, text) = mcp_req(
            &st,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            &access,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert!(v["result"]["tools"].as_array().unwrap().len() >= 32);

        let (status, headers, _) = authorize_code(&st, id, "mcp-token-0123456789").await;
        assert_eq!(status, StatusCode::FOUND);
        let (code, _) = code_from_location(&headers);
        let (status, _, text) = post_form(
            &st,
            "/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", TEST_REDIRECT),
                ("client_id", id),
                ("code_verifier", PKCE_VERIFIER),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let (status, _, text) = post_form(
            &st,
            "/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", TEST_REDIRECT),
                ("client_id", id),
                ("code_verifier", PKCE_VERIFIER),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["error"], "invalid_grant");
    }

    #[tokio::test]
    async fn oauth_rejects_wrong_pkce_verifier() {
        let st = test_state();
        let (_, v, _) = register_client(&st, "Gemini", TEST_REDIRECT, "none").await;
        let id = v["client_id"].as_str().unwrap();
        let (status, headers, _) = authorize_code(&st, id, "mcp-token-0123456789").await;
        assert_eq!(status, StatusCode::FOUND);
        let (code, _) = code_from_location(&headers);
        let (status, _, text) = post_form(
            &st,
            "/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", TEST_REDIRECT),
                ("client_id", id),
                ("code_verifier", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["error"], "invalid_grant");
    }

    #[tokio::test]
    async fn oauth_confidential_client_secret_checked() {
        let st = test_state();
        let (status, v, text) =
            register_client(&st, "Confidential", TEST_REDIRECT, "client_secret_post").await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let id = v["client_id"].as_str().unwrap();
        let secret = v["client_secret"].as_str().unwrap();

        let (status, headers, _) = authorize_code(&st, id, "mcp-token-0123456789").await;
        assert_eq!(status, StatusCode::FOUND);
        let (code, _) = code_from_location(&headers);

        let (status, _, text) = post_form(
            &st,
            "/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", TEST_REDIRECT),
                ("client_id", id),
                ("client_secret", "wrong"),
                ("code_verifier", PKCE_VERIFIER),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["error"], "invalid_client");

        // Code was not consumed by failed client auth; retry with correct secret.
        let (status, _, text) = post_form(
            &st,
            "/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", TEST_REDIRECT),
                ("client_id", id),
                ("client_secret", secret),
                ("code_verifier", PKCE_VERIFIER),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert!(v["access_token"].as_str().is_some());
    }

    #[tokio::test]
    async fn oauth_registration_and_tokens_survive_restart() {
        let st1 = test_state();
        let (status, v, text) = register_client(&st1, "Gemini", TEST_REDIRECT, "none").await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let id = v["client_id"].as_str().unwrap().to_string();
        let (access1, token1) = oauth_token(&st1, &id).await;
        let refresh = token1["refresh_token"].as_str().unwrap().to_string();

        // A fresh App has the same MCP_HTTP_TOKEN but no OAuth memory.
        let st2 = test_state();

        let (status, _, text) = mcp_req(
            &st2,
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
            &access1,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");

        let (status, headers, text) = authorize_code(&st2, &id, "mcp-token-0123456789").await;
        assert_eq!(status, StatusCode::FOUND, "{text}");
        let (code, _) = code_from_location(&headers);
        let (status, _, text) = post_form(
            &st2,
            "/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", TEST_REDIRECT),
                ("client_id", &id),
                ("code_verifier", PKCE_VERIFIER),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");

        let (status, _, text) = post_form(
            &st2,
            "/token",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh.as_str()),
                ("client_id", &id),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let token2: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(token2["refresh_token"], refresh);
        let access2 = token2["access_token"].as_str().unwrap();
        let (status, _, text) = mcp_req(
            &st2,
            json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
            access2,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
    }

    #[tokio::test]
    async fn oauth_static_client_id_and_secret_work() {
        let st = test_state_with_oauth_client("render-client", "render-secret");
        let (status, headers, text) =
            authorize_code(&st, "render-client", "mcp-token-0123456789").await;
        assert_eq!(status, StatusCode::FOUND, "{text}");
        let (code, _) = code_from_location(&headers);

        let (status, _, text) = post_form(
            &st,
            "/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", TEST_REDIRECT),
                ("client_id", "render-client"),
                ("client_secret", "wrong"),
                ("code_verifier", PKCE_VERIFIER),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");

        let (status, _, text) = post_form(
            &st,
            "/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", TEST_REDIRECT),
                ("client_id", "render-client"),
                ("client_secret", "render-secret"),
                ("code_verifier", PKCE_VERIFIER),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        let access = v["access_token"].as_str().unwrap();
        let (status, _, text) = mcp_req(
            &st,
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
            access,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
    }

    #[tokio::test]
    async fn oauth_refresh_keeps_same_refresh_token_and_revoke_works() {
        let st = test_state();
        let (_, v, _) = register_client(&st, "Gemini", TEST_REDIRECT, "none").await;
        let id = v["client_id"].as_str().unwrap();
        let (access1, token1) = oauth_token(&st, id).await;
        let refresh = token1["refresh_token"].as_str().unwrap();

        let (status, _, text) = post_form(
            &st,
            "/token",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh),
                ("client_id", id),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let token2: Value = serde_json::from_str(&text).unwrap();
        let access2 = token2["access_token"].as_str().unwrap();
        assert_ne!(access1, access2);
        assert_eq!(token2["refresh_token"], refresh);

        let (status, _, _) = mcp_req(
            &st,
            json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
            access2,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Revoking an access token kills the whole grant (refresh + sibling access).
        let (status, _, _) = post_form(&st, "/revoke", &[("token", access2)]).await;
        assert_eq!(status, StatusCode::OK);
        for tok in [access1.as_str(), access2] {
            let (status, _, _) = mcp_req(
                &st,
                json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
                tok,
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        let (status, _, _) = post_form(
            &st,
            "/token",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh),
                ("client_id", id),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Revoking a refresh token also kills access tokens issued from it.
        let (access3, token3) = oauth_token(&st, id).await;
        let refresh3 = token3["refresh_token"].as_str().unwrap();
        let (status, _, _) = post_form(&st, "/revoke", &[("token", refresh3)]).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = mcp_req(
            &st,
            json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}),
            &access3,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _, _) = post_form(
            &st,
            "/token",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh3),
                ("client_id", id),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}
