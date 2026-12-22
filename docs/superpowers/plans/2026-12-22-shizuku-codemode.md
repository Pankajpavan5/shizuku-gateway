# Shizuku Code Mode Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans. Steps use checkbox syntax.

**Goal:** Add Code Mode to shizuku-gateway relay: one additive MCP `execute` tool runs LLM-written JavaScript in an embedded QuickJS sandbox; JS calls all existing tools as async `shizuku.*` functions; only `console.log` output and return value come back.

**Architecture:** New `relay/src/codemode.rs`. QuickJS (rquickjs) context has only `console` capture and `shizuku` host functions — no network, filesystem, imports, or timers. Host calls become pending JS promises; a tokio pump loop runs QuickJS jobs, dispatches each pending call to the existing `arena_run_tool`/`run_relay_tool` paths, resolves/rejects the promise, repeats. Existing 32 tools unchanged.

**Tech Stack:** Rust, axum, serde_json, tokio, rquickjs (QuickJS, serde feature).

**Spec:** User decisions 2026-12-22: branch `test`; API scope delegated to implementer (chosen: all tools); QuickJS embedded; phone approval per device command unchanged.

## Global Constraints

- Additive only: `tools/list` keeps all 32 existing tools; `execute` is tool 33. ChatGPT/Gemini OAuth clients unaffected.
- Phone approval unchanged: every device command inside JS still prompts on phone; no batch approval, no Android changes.
- Limits: code ≤ 16 KB reported as error above 64 KB body cap handled by existing route; max 10 `shizuku.*` calls per script; total wall deadline 240 s; console output capped at 256 KB via existing `cap_text`.
- No new secrets, no new endpoints, no tokens in JS. Sandbox reaches tools only through host functions; MCP/OAuth auth unchanged (execute gated by same `mcp_gate`).
- `shizuku.execute` is not exposed inside JS (no recursion).

## Review Focus

- JS calls `fetch`/`import`/infinite loop: must fail/timeout, never hang relay or reach network. Test pins deadline interrupt + no fetch global.
- Tool error inside JS: promise rejects with tool error text; uncaught → MCP `isError` with partial `console.log` output preserved.
- Screenshot inside JS: returns `{type:"image",mimeType,data}` object, not inline image block; huge return value capped at 256 KB.
- Arena `wait` (300 s) inside JS: total 240 s deadline aborts script, returns timeout error.
- Generated TS signatures drift from `tools()`: generate from schemas at runtime; unit test asserts every tool name appears.

---

### Task 1: QuickJS probe + codemode skeleton

**Files:**
- Modify: `relay/Cargo.toml` (`rquickjs = { version = "0.9", features = ["serde"] }` or resolved latest 0.x)
- Create: `relay/src/codemode.rs`
- Modify: `relay/src/main.rs` (`mod codemode;`, dispatch `execute` in `run_relay_tool` path, share dispatch helper)

**Interfaces:**
- Produces: `pub(crate) async fn run_execute(st: &App, code: &str, caller: &str) -> Result<Vec<Value>, String>`
- Produces: `pub(crate) fn api_signatures(tools: &Value) -> String` (compact TS, one line per tool, excludes `execute`)
- Consumes: `arena_run_tool(&st, name, args, caller)`, `run_relay_tool(&st, name, args)` — factor shared `run_any_tool` in main.rs used by both `tools/call` and codemode.

- [ ] **Step 1:** Add rquickjs dependency; confirm pinned version compiles on this toolchain; inspect crate API for promise/job pumping, interrupt handler, memory limit, `serde` Value conversion from registry source.
- [ ] **Step 2:** Write failing tests in `codemode.rs`: (a) `console.log("hi")` returns `hi` with no device; (b) `await shizuku.adb_shell({command:"echo hi"})` over fake websocket link returns device output, intermediate value not in final output; (c) unknown tool error rejects; (d) `while(true){}` times out quickly under test deadline; (e) signatures contain all 32 names, no `execute`.
- [ ] **Step 3:** Implement pump loop: bare QuickJS context, `console` capture into `__logs`, `shizuku.<name>` host functions returning pending promises pushed to `__pending`, pump jobs, dispatch pending calls serially (device serial lock already in `exec_cmd`), resolve/reject, collect `__done`. Interrupt handler on deadline atomic. Memory limit if API exists.
- [ ] **Step 4:** Wire `execute` tool: schema `{code: string}` required; description = short instructions + generated `api_signatures(tools())`. Exclude `execute` from device-prop merge. Bump version 0.4.2 → 0.5.0 in Cargo.toml, `initialize`, root text.
- [ ] **Step 5:** Run `cargo test` in `relay/`; then `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` (fix formatting with `cargo fmt`).

### Task 2: Docs + end-to-end check

**Files:**
- Modify: `README.md` (short Code Mode section: execute tool, limits, approval unchanged, example)

- [ ] **Step 1:** README section + tools count wording update.
- [ ] **Step 2:** Run full `cargo test`; `tools/list` count test updated 32 → 33 including `execute`.
- [ ] **Step 3:** Manual smoke if device link available: `doctor` via execute. Hardware path unverified from here — say so in report, do not claim.
