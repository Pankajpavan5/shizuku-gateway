# ChatGPT Custom MCP Connector OAuth Support

## Intent

ChatGPT's custom MCP server form does not accept a static `Authorization: Bearer`
header. It connects through OAuth 2.1 discovery, client registration, and
authorization code + PKCE. The relay already does this for Gemini, but its
redirect allowlist excludes ChatGPT and it lacks RFC 9207 issuer identification
and resource audience binding.

## Goals

- Allow ChatGPT OAuth redirect URIs during dynamic client registration:
  - `https://chatgpt.com/connector_platform_oauth_redirect`
  - `https://chatgpt.com/connector/oauth/<callback_id>`
- Advertise RFC 9207 issuer identification and include `iss` in successful and
  error authorization redirects.
- Accept optional `resource` on authorization and token requests, default it to
  `{base}/mcp`, reject mismatches, and bind OAuth tokens to that audience.
- Keep static `Authorization: Bearer MCP_HTTP_TOKEN`, Gemini OAuth, and the
  Android app unchanged.

## Non-goals

- Client ID Metadata Documents (CIMD). ChatGPT falls back to dynamic client
  registration, which the relay supports.
- Persistent authorization codes or revocation lists across restarts.
- Android app changes.

## Design

- `relay/src/oauth.rs`
  - Extend `valid_redirect_uri` with the ChatGPT stable and callback redirects.
    ChatGPT callback URLs are single safe path segments under
    `/connector/oauth/`.
  - Add `authorization_response_iss_parameter_supported: true` to authorization
    server metadata.
  - Validate `client_id` and `redirect_uri` before parsing the rest of an
    authorization request. Errors after that point redirect back to the client
    with `error`, `error_description`, `state`, and `iss`; invalid client or
    redirect URI continues to return a plain 400 with no redirect.
  - Accept optional `resource`; default to `{base}/mcp`; mismatch returns
    `invalid_target`.
  - Store `resource` in auth codes, include `aud` in access and refresh tokens,
    validate optional `resource` on code exchange and refresh, and verify the
    access token `aud` against `{base}/mcp`.
- `relay/src/main.rs`
  - Pass request headers into OAuth handlers that need the public origin.
  - Add tests for ChatGPT redirects, metadata, DCR + PKCE flow, `iss`, error
    redirects, resource mismatch, and wrong-audience rejection.
- `README.md`
  - Replace the ChatGPT static-Bearer instruction with OAuth custom connector
    setup steps and document the new constraints.

## Security notes

- ChatGPT redirect URIs are exact-match or constrained to `chatgpt.com` with a
  single safe callback path segment.
- Errors never redirect until both `client_id` and `redirect_uri` are validated.
- OAuth access tokens are accepted only for the expected `{base}/mcp` audience.
- Existing constant-time secret comparison, PKCE S256, one-time codes, and
  in-memory revocation stay unchanged.
