# Gemini OAuth 2.1 Support Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task.

**Goal:** Allow Gemini custom Connected Apps to connect to the shizuku-gateway MCP server via OAuth 2.1 while preserving static bearer access.

**Architecture:** Add a focused `relay/src/oauth.rs` module with signed OAuth state and route handlers. Extend the existing MCP gate to accept static tokens or OAuth access tokens and emit RFC 9728 discovery challenges.

**Tech Stack:** Rust, axum 0.8, tokio, serde_json, sha2, base64, form_urlencoded, getrandom.

**Spec:** `docs/superpowers/specs/2026-12-17-gemini-oauth-design.md`

## Global Constraints

- `MCP_HTTP_TOKEN` and `RELAY_TOKEN` remain required and distinct (>= 32 chars).
- Static `Authorization: Bearer MCP_HTTP_TOKEN` must continue to work.
- OAuth clients and tokens are signed and survive restart; codes and revocations are memory-only.
- Redirect URIs allowed: `https://oauth-redirect[.-sandbox.-test].googleusercontent.com/r/*` or `/a/*`, and localhost/127.0.0.1 HTTP(S).
- PKCE S256 only.
- Refresh token is returned unchanged on refresh.
- Tokens/codes/secrets must never be logged.
- Existing 21 tests must stay green.

## Review Focus

- Expired or revoked access tokens must be rejected with a discovery 401 challenge.
- Replayed auth codes and wrong PKCE verifiers must fail without issuing tokens.
- DCR must reject non-Google, non-localhost redirect URIs.
- Client names/state echoed into HTML must be escaped.
- Confidential clients must validate their secret; public clients must work with client_id + PKCE.

### Task 1: OAuth dependencies, state, and discovery

**Files:**
- Modify: `relay/Cargo.toml`
- Create: `relay/src/oauth.rs`
- Modify: `relay/src/main.rs`
- Test: `relay/src/main.rs` tests module

- [ ] Add deps: `base64`, `form_urlencoded`, `getrandom`, `sha2`.
- [ ] Write failing tests for protected-resource and authorization-server metadata and 401 `WWW-Authenticate`.
- [ ] Implement `OAuthState`, URL helper, metadata handlers, routes, and gate integration.
- [ ] Run `cargo test` and commit.

### Task 2: Dynamic Client Registration and authorization page

**Files:**
- Modify: `relay/src/oauth.rs`
- Modify: `relay/src/main.rs`
- Test: `relay/src/main.rs` tests module

- [ ] Write failing tests for registration accept/reject, consent page escaping, wrong password rejection, and redirect with code + state.
- [ ] Implement `/register`, `/authorize` GET/POST, validation, HTML escaping, one-time codes.
- [ ] Run `cargo test` and commit.

### Task 3: Token exchange, PKCE, refresh, revocation, MCP access

**Files:**
- Modify: `relay/src/oauth.rs`
- Modify: `relay/src/main.rs`
- Test: `relay/src/main.rs` tests module

- [ ] Write failing tests for full PKCE token flow unlocking `/mcp`, replay rejection, wrong verifier, refresh stability, revocation, and confidential client auth.
- [ ] Implement `/token`, `/revoke`, access-token validation, and expiry pruning.
- [ ] Add MCP initialize `instructions`.
- [ ] Run `cargo test`, `cargo clippy --all-targets -- -D warnings`, and commit.

### Task 4: Documentation and push

**Files:**
- Modify: `README.md`

- [ ] Document Gemini setup, OAuth endpoints, redirect restrictions, and restart-safe signed tokens.
- [ ] Run full tests/clippy; commit and push to `Pankajpavan5/shizuku-gateway`.
