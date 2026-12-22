# ChatGPT OAuth Connector Support Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [x]`) syntax for tracking.

**Goal:** Let ChatGPT connect to the relay's `/mcp` endpoint as a custom MCP server using OAuth 2.1.

**Architecture:** Extend the existing `relay/src/oauth.rs` authorization server with ChatGPT redirect URIs, RFC 9207 issuer identification, and `resource`/`aud` binding. Keep static Bearer, Gemini OAuth, and Android unchanged; update `main.rs` tests and `README.md`.

**Tech Stack:** Rust, Axum, serde_json, existing Tokio tests.

**Spec:** `docs/superpowers/specs/2026-12-22-chatgpt-oauth-design.md`

## Global Constraints

- Static `Authorization: Bearer MCP_HTTP_TOKEN` stays accepted.
- Existing Gemini redirects (`oauth-redirect*.googleusercontent.com`) and
  localhost redirects stay accepted.
- PKCE `S256` remains mandatory.
- No Android app or device protocol changes.
- Never redirect before `client_id` and `redirect_uri` are validated.

## Review Focus

- ChatGPT stable and callback redirect lookalikes (`evilchatgpt.com`,
  `chatgpt.com.evil`, paths with extra segments or queries): reject at
  registration.
- Error authorization responses after redirect validation: must carry `iss`,
  `error`, and `state`.
- Resource mismatches or omitted resources: default to `{base}/mcp`, reject
  mismatches with `invalid_target`.
- Access token used against a different origin/host: reject because `aud` does
  not match `{base}/mcp`.
- Existing Gemini flow without `resource`: still works and receives default
  audience.

---

### Task 1: Redirect allowlist and metadata

**Files:**
- Modify: `relay/src/oauth.rs`
- Test: `relay/src/main.rs`

**Interfaces:**
- Produces: `valid_redirect_uri` accepts ChatGPT stable and callback URLs.
- Produces: authorization metadata includes
  `authorization_response_iss_parameter_supported: true`.

- [x] **Step 1: Add failing tests** in `relay/src/main.rs` for registering
  ChatGPT stable/callback URLs (201), rejecting lookalikes/malformed callbacks
  (400), and metadata issuer flag.
- [x] **Step 2: Run `cargo test` in `relay/` and confirm new tests fail.**
- [x] **Step 3: Extend `valid_redirect_uri` and metadata in `oauth.rs`.**
- [x] **Step 4: Run `cargo test` and confirm pass.**
- [x] **Step 5: Commit** `feat(oauth): allow ChatGPT redirect URIs`.

### Task 2: Issuer identification and authorization error redirects

**Files:**
- Modify: `relay/src/oauth.rs`
- Test: `relay/src/main.rs`

**Interfaces:**
- Consumes: Task 1 metadata and redirect allowlist.
- Produces: authorization success/error redirects include encoded `iss`
  equal to `public_base(headers)`.
- Produces: invalid client/redirect still returns 400 with no `Location`.

- [x] **Step 1: Add failing tests** for success `Location` `iss` and invalid
  PKCE method after valid client/redirect returning 302 with `error` and `iss`;
  confirm invalid `redirect_uri` still returns 400 with no `Location`.
- [x] **Step 2: Run `cargo test` in `relay/` and confirm failure.**
- [x] **Step 3: Refactor authorize handlers** to validate `client_id` and
  `redirect_uri` first, then parse remaining params; add helper to append
  `error`, `error_description`, optional `state`, and `iss`. Add `iss` to success
  redirects.
- [x] **Step 4: Run `cargo test` and confirm pass.**
- [x] **Step 5: Commit** `feat(oauth): emit RFC 9207 issuer responses`.

### Task 3: Resource and audience binding

**Files:**
- Modify: `relay/src/oauth.rs`, `relay/src/main.rs`
- Test: `relay/src/main.rs`

**Interfaces:**
- Consumes: Task 2 authorization flow.
- Produces: `AuthRequest.resource`, `AuthCode.resource`; access and refresh
  tokens contain `aud`; `valid_access_token(token, expected_aud)` checks it.
- Produces: `/mcp` OAuth gate expects `aud == "{public_base}/mcp"`.
- Produces: optional `resource` on `/authorize`, `/token` authorization_code,
  and `/token` refresh_token; mismatch returns `invalid_target`.

- [x] **Step 1: Add failing tests** for ChatGPT full DCR + PKCE + resource flow,
  authorization resource mismatch redirect, token/refresh resource mismatch,
  wrong-host access token rejection, and legacy no-resource flow.
- [x] **Step 2: Run `cargo test` in `relay/` and confirm failure.**
- [x] **Step 3: Implement resource parsing/default/mismatch, token `aud`, and
  `is_mcp_authorized` audience check.**
- [x] **Step 4: Run `cargo test` and confirm pass.**
- [x] **Step 5: Commit** `feat(oauth): bind OAuth tokens to MCP audience`.

### Task 4: README and version

**Files:**
- Modify: `README.md`, `relay/Cargo.toml` (if version bump), `relay/src/main.rs` version line if bumped.

- [x] **Step 1: Replace ChatGPT Bearer-header instruction with custom connector
  OAuth setup steps and mention stable callback + audience binding.**
- [x] **Step 2: Run `cargo fmt --check`, relevant clippy/vet if configured, and
  full `cargo test` in `relay/`.**
- [x] **Step 3: Commit** `docs: document ChatGPT OAuth connector setup`.
