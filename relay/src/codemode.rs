// Code Mode: one `execute` MCP tool runs LLM-written JavaScript in a QuickJS
// sandbox. JS calls existing tools as async `shizuku.*` functions; only
// console.log output and the return value come back. The sandbox has no
// network, filesystem, imports, or timers — host functions are its only
// capability. Phone approval per device command is unchanged.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::App;

pub(crate) const MAX_CODE_BYTES: usize = 16 * 1024;
pub(crate) const MAX_CALLS: usize = 10;
pub(crate) const EXECUTE_TIMEOUT_SECS: u64 = 240;
const MEM_LIMIT: usize = 16 * 1024 * 1024;
const UNDEFINED_SENTINEL: &str = "\u{0}__undefined__";
const UNSERIALIZABLE_PREFIX: &str = "\u{0}__unserializable__:";

type CallMsg = (String, Value);
type CallResult = Result<Value, String>;

pub(crate) async fn run_execute(st: &App, code: &str, caller: &str) -> Result<Vec<Value>, String> {
    run_execute_with_timeout(st, code, caller, Duration::from_secs(EXECUTE_TIMEOUT_SECS)).await
}

pub(crate) async fn run_execute_with_timeout(
    st: &App,
    code: &str,
    caller: &str,
    timeout: Duration,
) -> Result<Vec<Value>, String> {
    if code.trim().is_empty() {
        return Err("code is required".into());
    }
    if code.len() > MAX_CODE_BYTES {
        return Err(format!(
            "code too long (max {MAX_CODE_BYTES} bytes, got {})",
            code.len()
        ));
    }
    let names: Vec<String> = crate::tools()
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t["name"].as_str())
                .filter(|n| *n != "execute")
                .filter(|n| {
                    !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                })
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let (call_tx, mut call_rx) = mpsc::unbounded_channel::<CallMsg>();
    let (res_tx, res_rx) = mpsc::unbounded_channel::<CallResult>();
    let code_owned = code.to_string();
    let handle =
        tokio::task::spawn_blocking(move || pump(code_owned, names, timeout, call_tx, res_rx));

    let started = Instant::now();
    let mut calls = 0usize;
    loop {
        let remaining = timeout
            .checked_sub(started.elapsed())
            .unwrap_or(Duration::ZERO);
        if remaining.is_zero() {
            let _ = res_tx.send(Err("code mode timeout".into()));
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
            return Err(format!("code mode timeout after {}s", timeout.as_secs()));
        }
        match tokio::time::timeout(remaining, call_rx.recv()).await {
            Ok(Some((name, args))) => {
                calls += 1;
                if name == "execute" {
                    let _ = res_tx.send(Err("execute cannot be called from code mode".into()));
                    continue;
                }
                if calls > MAX_CALLS {
                    let _ = res_tx.send(Err(format!(
                        "code mode call limit exceeded (max {MAX_CALLS} shizuku calls per script)"
                    )));
                    continue;
                }
                let outcome = tokio::time::timeout(
                    timeout
                        .checked_sub(started.elapsed())
                        .unwrap_or(Duration::ZERO),
                    crate::run_any_tool(st, &name, &args, caller),
                )
                .await;
                let result = match outcome {
                    Ok(Ok(content)) => Ok(content_to_value(content)),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err("code mode timeout".into()),
                };
                if res_tx.send(result).is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => {
                let _ = res_tx.send(Err("code mode timeout".into()));
                let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
                return Err(format!("code mode timeout after {}s", timeout.as_secs()));
            }
        }
    }
    match handle.await {
        Ok(Ok(text)) => Ok(vec![json!({
            "type": "text",
            "text": crate::cap_text(text, crate::OUT_CAP),
        })]),
        Ok(Err(e)) => Err(e),
        Err(join_err) => Err(format!("code mode internal error: {join_err}")),
    }
}

fn content_to_value(content: Vec<Value>) -> Value {
    if content.len() == 1 {
        let block = &content[0];
        if block["type"] == "text" {
            return Value::String(block["text"].as_str().unwrap_or("").to_string());
        }
        return block.clone();
    }
    Value::Array(content)
}

/// Blocking QuickJS pump. Runs entirely on the spawn_blocking thread; each
/// `shizuku.*` call synchronously bridges to the async dispatcher.
fn pump(
    code: String,
    names: Vec<String>,
    timeout: Duration,
    call_tx: mpsc::UnboundedSender<CallMsg>,
    res_rx: mpsc::UnboundedReceiver<CallResult>,
) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    let rt = rquickjs::Runtime::new().map_err(|e| format!("runtime error: {e}"))?;
    rt.set_memory_limit(MEM_LIMIT);
    rt.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
    let ctx = rquickjs::Context::full(&rt).map_err(|e| format!("context error: {e}"))?;

    // Shared receiver: host calls are serial by construction.
    let res_shared = Arc::new(Mutex::new(res_rx));

    ctx.with(|ctx| {
        let host = rquickjs::Function::new(ctx.clone(), move |name: String, args_json: String| {
            let args: Value = serde_json::from_str(&args_json).unwrap_or(Value::Null);
            if call_tx.send((name, args)).is_err() {
                return json!({"ok": false, "error": "code mode aborted"}).to_string();
            }
            let result = {
                let mut rx = res_shared
                    .lock()
                    .expect("code mode result channel lock poisoned");
                rx.blocking_recv()
            };
            match result {
                Some(Ok(v)) => json!({"ok": true, "value": v}).to_string(),
                Some(Err(e)) => json!({"ok": false, "error": e}).to_string(),
                None => json!({"ok": false, "error": "code mode aborted"}).to_string(),
            }
        })
        .map_err(|e| format!("host function error: {e}"))?;
        ctx.globals()
            .set("__call", host)
            .map_err(|e| format!("host install error: {e}"))?;
        let names_json = serde_json::to_string(&names).unwrap_or_else(|_| "[]".to_string());
        let setup = format!(
            "(function(){{ \
                const call = globalThis.__call; delete globalThis.__call; \
                globalThis.__logs = []; \
                const fmt = (v) => {{ if (typeof v === 'string') return v; \
                    try {{ const s = JSON.stringify(v); return s === undefined ? String(v) : s; }} \
                    catch {{ return String(v); }} }}; \
                const logfn = (...a) => globalThis.__logs.push(a.map(fmt).join(' ')); \
                globalThis.console = {{log: logfn, info: logfn, warn: logfn, error: logfn}}; \
                globalThis.shizuku = {{}}; \
                for (const n of {names_json}) {{ \
                    globalThis.shizuku[n] = (args) => {{ \
                        const r = JSON.parse(call(n, JSON.stringify(args ?? {{}}))); \
                        if (!r.ok) throw new Error(r.error); \
                        return r.value; \
                    }}; \
                }} \
            }})()"
        );
        ctx.eval::<(), _>(setup)
            .map_err(|e| format!("setup error: {}", catch_message(&ctx, &e)))?;

        let wrapped = format!("globalThis.__main = (async () => {{\n{code}\n}})();");
        if let Err(e) = ctx.eval::<(), _>(wrapped) {
            if Instant::now() >= deadline {
                return Err(format!(
                    "code mode timeout after {}s{}",
                    timeout.as_secs(),
                    logs_suffix(&ctx)
                ));
            }
            return Err(format!("{}{}", catch_message(&ctx, &e), logs_suffix(&ctx)));
        }

        let main: rquickjs::Promise<'_> = match ctx.globals().get("__main") {
            Ok(p) => p,
            Err(e) => return Err(format!("main promise error: {e}")),
        };
        loop {
            if Instant::now() >= deadline {
                return Err(format!(
                    "code mode timeout after {}s{}",
                    timeout.as_secs(),
                    logs_suffix(&ctx)
                ));
            }
            match main.finish::<rquickjs::Value<'_>>() {
                Ok(v) => {
                    let ret = value_json(&ctx, v);
                    return Ok(assemble(&logs(&ctx), &ret));
                }
                Err(rquickjs::Error::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(e) => {
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "code mode timeout after {}s{}",
                            timeout.as_secs(),
                            logs_suffix(&ctx)
                        ));
                    }
                    return Err(format!("{}{}", catch_message(&ctx, &e), logs_suffix(&ctx)));
                }
            }
        }
    })
}

fn logs(ctx: &rquickjs::Ctx<'_>) -> String {
    ctx.eval::<String, _>("globalThis.__logs ? globalThis.__logs.join('\\n') : ''")
        .unwrap_or_default()
}

fn logs_suffix(ctx: &rquickjs::Ctx<'_>) -> String {
    let text = logs(ctx);
    if text.is_empty() {
        String::new()
    } else {
        format!("\n--- console.log ---\n{text}")
    }
}

fn catch_message(ctx: &rquickjs::Ctx<'_>, err: &rquickjs::Error) -> String {
    if !matches!(err, rquickjs::Error::Exception) {
        return err.to_string();
    }
    let thrown = ctx.catch();
    if ctx.globals().set("__tmp", thrown).is_err() {
        return "unknown script error".into();
    }
    ctx.eval::<String, _>(
        "(()=>{const e=globalThis.__tmp; return e && e.message ? String(e.message) : String(e)})()",
    )
    .unwrap_or_else(|_| "unknown script error".into())
}

fn value_json<'a>(ctx: &rquickjs::Ctx<'a>, v: rquickjs::Value<'a>) -> String {
    if ctx.globals().set("__tmp", v).is_err() {
        return String::new();
    }
    ctx.eval::<String, _>(
        "(function(){try{const s=JSON.stringify(globalThis.__tmp); \
            return s===undefined?\"\\u0000__undefined__\":s;} \
            catch(e){return \"\\u0000__unserializable__:\"+String(e&&e.message||e)}})()",
    )
    .unwrap_or_default()
}

fn assemble(log_text: &str, ret_json: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !log_text.is_empty() {
        parts.push(log_text.to_string());
    }
    if ret_json == UNDEFINED_SENTINEL {
        // Script returned undefined: logs only.
    } else if let Some(msg) = ret_json.strip_prefix(UNSERIALIZABLE_PREFIX) {
        parts.push(format!("[return value not serializable: {msg}]"));
    } else if !ret_json.is_empty() {
        match serde_json::from_str::<Value>(ret_json) {
            Ok(Value::String(s)) => parts.push(s),
            _ => parts.push(ret_json.to_string()),
        }
    }
    let joined = parts.join("\n");
    if joined.is_empty() {
        "(no output)".to_string()
    } else {
        joined
    }
}

/// Compact TypeScript signatures for every tool in `tools` except `execute`.
pub(crate) fn api_signatures(tools: &Value) -> String {
    let Some(arr) = tools.as_array() else {
        return String::new();
    };
    let mut lines: Vec<String> = Vec::new();
    for tool in arr {
        let Some(name) = tool["name"].as_str() else {
            continue;
        };
        if name == "execute" {
            continue;
        }
        let schema = &tool["inputSchema"];
        let required: Vec<&str> = schema["required"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut parts: Vec<String> = Vec::new();
        if let Some(props) = schema["properties"].as_object() {
            for (key, def) in props {
                let opt = if required.contains(&key.as_str()) {
                    ""
                } else {
                    "?"
                };
                parts.push(format!("{key}{opt}: {}", ts_type(def)));
            }
        }
        let args_ty = if parts.is_empty() {
            "{}".to_string()
        } else {
            format!("{{ {} }}", parts.join("; "))
        };
        let ret = if name == "screenshot" {
            "Promise<{ type: \"image\"; mimeType: string; data: string }>"
        } else {
            "Promise<string>"
        };
        let desc = tool["description"].as_str().unwrap_or("");
        let first = desc.split(". ").next().unwrap_or(desc);
        let short: String = first.chars().take(100).collect();
        lines.push(format!(
            "shizuku.{name}(args: {args_ty}): {ret}; // {short}"
        ));
    }
    lines.join("\n")
}

fn ts_type(def: &Value) -> String {
    if let Some(values) = def["enum"].as_array().filter(|a| !a.is_empty()) {
        return values
            .iter()
            .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "unknown".into()))
            .collect::<Vec<_>>()
            .join(" | ");
    }
    match def["type"].as_str() {
        Some("string") => "string".into(),
        Some("integer") | Some("number") => "number".into(),
        Some("boolean") => "boolean".into(),
        Some("array") => format!("{}[]", ts_type(&def["items"])),
        Some("object") => "Record<string, unknown>".into(),
        _ => "unknown".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Link, Out, Reply};
    use serde_json::json;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    fn test_state() -> App {
        crate::state("mcp-token-0123456789", "relay-token-0123456789")
    }

    fn result_text(r: &Result<Vec<Value>, String>) -> String {
        match r {
            Ok(content) => content
                .iter()
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            Err(e) => e.clone(),
        }
    }

    async fn fake_device(st: &App) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Out>();
        st.links.lock().await.insert(
            "dev-a".to_string(),
            Link {
                link_id: 1,
                device_id: "dev-a".to_string(),
                name: String::new(),
                model: String::new(),
                android: String::new(),
                sdk: 0,
                locked: false,
                connected_at: 0,
                exec: Arc::new(Mutex::new(())),
                tx,
            },
        );
        let st2 = st.clone();
        tokio::spawn(async move {
            while let Some(frame) = rx.recv().await {
                let Out::Text(t) = frame else { break };
                let Ok(v) = serde_json::from_str::<Value>(&t) else {
                    continue;
                };
                let Some(id) = v["id"].as_u64() else { continue };
                let mut pending = st2.pending.lock().await;
                if let Some(p) = pending.remove(&id) {
                    let _ = p.tx.send(Reply {
                        ok: true,
                        out: "hi\n".to_string(),
                        code: 0,
                    });
                }
            }
        });
    }

    #[tokio::test]
    async fn logs_only_no_device() {
        let st = test_state();
        let r = run_execute(&st, "console.log('hi'); console.log(1 + 1);", "").await;
        let t = result_text(&r);
        assert!(r.is_ok(), "expected ok, got: {t}");
        assert!(t.contains("hi"), "missing log: {t}");
        assert!(t.contains("2"), "missing computed log: {t}");
    }

    #[tokio::test]
    async fn adb_shell_chain_over_fake_device() {
        let st = test_state();
        fake_device(&st).await;
        let code = "const out = await shizuku.adb_shell({command: 'echo hi'}); \
                    console.log('len=' + out.length); return out.trim();";
        let r = run_execute(&st, code, "").await;
        let t = result_text(&r);
        assert!(r.is_ok(), "expected ok, got: {t}");
        assert!(t.contains("len=3"), "intermediate processed in JS: {t}");
        assert!(t.contains("hi"), "return value present: {t}");
    }

    #[tokio::test]
    async fn tool_error_rejects_and_is_catchable() {
        let st = test_state();
        let code = "try { await shizuku.adb_shell({command: 'echo hi'}); \
                    console.log('unreachable'); } \
                    catch (e) { console.log('caught:' + e.message); }";
        let r = run_execute(&st, code, "").await;
        let t = result_text(&r);
        assert!(r.is_ok(), "caught error should not fail script: {t}");
        assert!(t.contains("caught:"), "catch ran: {t}");
        assert!(t.to_lowercase().contains("offline"), "tool error text: {t}");
        assert!(
            !t.contains("unreachable"),
            "did not continue past await: {t}"
        );
    }

    #[tokio::test]
    async fn uncaught_tool_error_preserves_logs() {
        let st = test_state();
        let code = "console.log('before'); await shizuku.adb_shell({command: 'echo hi'});";
        let r = run_execute(&st, code, "").await;
        let t = result_text(&r);
        assert!(r.is_err(), "expected err, got: {t}");
        assert!(t.contains("before"), "partial log preserved: {t}");
        assert!(t.to_lowercase().contains("offline"), "tool error text: {t}");
    }

    #[tokio::test]
    async fn unknown_tool_is_script_error() {
        let st = test_state();
        let r = run_execute(&st, "await shizuku.nope({});", "").await;
        let t = result_text(&r);
        assert!(r.is_err(), "expected err, got: {t}");
        assert!(
            t.contains("nope") || t.contains("not a function"),
            "error names the missing function: {t}"
        );
    }

    #[tokio::test]
    async fn infinite_loop_times_out() {
        let st = test_state();
        let fut = run_execute_with_timeout(&st, "while (true) {}", "", Duration::from_millis(300));
        let r = tokio::time::timeout(Duration::from_secs(5), fut).await;
        match r {
            Ok(Err(e)) => {
                let low = e.to_lowercase();
                assert!(
                    low.contains("timeout") || low.contains("interrupt"),
                    "timeout error: {e}"
                );
            }
            Ok(Ok(v)) => panic!("expected timeout err, got ok: {v:?}"),
            Err(_) => panic!("script did not stop within 5s"),
        }
    }

    #[tokio::test]
    async fn no_fetch_global_in_sandbox() {
        let st = test_state();
        let r = run_execute(&st, "console.log(typeof fetch);", "").await;
        let t = result_text(&r);
        assert!(r.is_ok(), "expected ok, got: {t}");
        assert!(t.contains("undefined"), "fetch must not exist: {t}");
    }

    #[tokio::test]
    async fn call_limit_rejects_beyond_max() {
        let st = test_state();
        let code = "for (let i = 0; i < 12; i++) { \
                      try { await shizuku.connected_devices_online({}); console.log('ok'); } \
                      catch (e) { console.log('rej'); } }";
        let r = run_execute(&st, code, "").await;
        let t = result_text(&r);
        assert!(r.is_ok(), "per-call catches should complete: {t}");
        let oks = t.lines().filter(|l| *l == "ok").count();
        let rejs = t.lines().filter(|l| *l == "rej").count();
        assert_eq!(oks, MAX_CALLS, "allowed calls: {t}");
        assert_eq!(rejs, 12 - MAX_CALLS, "rejected calls: {t}");
    }

    #[test]
    fn signatures_cover_all_tools_except_execute() {
        let tools = crate::tools();
        let sig = api_signatures(&tools);
        for tool in tools.as_array().expect("tools array") {
            let name = tool["name"].as_str().expect("tool name");
            if name == "execute" {
                continue;
            }
            assert!(
                sig.contains(&format!("shizuku.{name}(")),
                "missing {name}: {sig}"
            );
        }
        assert!(
            !sig.contains("shizuku.execute("),
            "execute not exposed: {sig}"
        );
        assert!(
            sig.contains("command: string"),
            "adb_shell arg typed: {sig}"
        );
        assert!(
            sig.contains("screenshot(args") || sig.contains("screenshot()"),
            "screenshot signature: {sig}"
        );
        let _ = json!({});
    }
}
