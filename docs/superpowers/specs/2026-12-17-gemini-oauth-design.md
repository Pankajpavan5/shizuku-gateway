# Gemini Connected Apps OAuth 2.1 Support

## Intent

Gemini custom Connected Apps cannot send a static Bearer header. They connect to
a remote MCP URL through OAuth 2.1 discovery, Dynamic Client Registration, and
authorization code + PKCE. The relay currently accepts only `MCP_HTTP_TOKEN`.

## Goals

- Add OAuth 2.1 authorization server endpoints for Gemini custom Connected Apps.
- Keep static `Authorization: Bearer MCP_HTTP_TOKEN` working for existing clients.
- Require `MCP_HTTP_TOKEN` approval on the consent page before issuing tokens.
- Restrict dynamic client redirect URIs to Google OAuth redirect hosts and
  localhost for local testing.
- Support PKCE S256, refresh tokens (stable, not rotated), and token revocation.
- Keep clients and tokens valid across restarts by signing them with a key
  derived from `MCP_HTTP_TOKEN`.

## Non-goals

- Persistent authorization codes or revocation lists across restarts.
- Registering/publishing in Google Connected Console.
- Changing the Android app or device protocol.

## Design

- New module `relay/src/oauth.rs` owns OAuth state and handlers.
- Endpoints: `/.well-known/oauth-protected-resource` (also `/mcp` variant),
  `/.well-known/oauth-authorization-server`, `/register`, `/authorize`, `/token`,
  `/revoke`.
- `/mcp` and `/devices` accept either the static MCP token or a live OAuth access
  token. A 401 includes `WWW-Authenticate: Bearer resource_metadata=...`.
- Public URLs come from `X-Forwarded-Proto` / `Host` (fallback `http://localhost`).
- Client IDs, access tokens, and refresh tokens are HMAC-signed compact JSON.
  Access tokens expire after 1 hour; refresh tokens expire after 365 days and are
  returned unchanged on refresh.
- Authorization codes and the revocation set stay in memory. Rotating
  `MCP_HTTP_TOKEN` changes the signing key and invalidates all OAuth state.
- Optional `OAUTH_CLIENT_ID` and `OAUTH_CLIENT_SECRET` define a fixed client for
  Gemini's manual Client ID/secret fields. It accepts any valid Google/localhost
  redirect URI and validates the secret.

## Security notes

- Auth codes are one-time, expire after 5 minutes, and bind client, redirect URI,
  challenge, and scope.
- PKCE `S256` is mandatory; `plain` is rejected.
- Token comparisons use constant-time comparison.
- Consent page HTML escapes client-controlled values.
- Redirect URI list is validated at registration and exact-matched at authorize.
