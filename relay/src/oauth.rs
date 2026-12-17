//! OAuth 2.1 authorization server for Gemini Connected Apps.
//! State is in memory; a restart drops clients, codes and tokens.

use std::collections::HashMap;

use axum::{
    extract::State,
    http::{
        header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, LOCATION},
        HeaderMap, HeaderValue, StatusCode, Uri,
    },
    response::{IntoResponse, Response},
    Json,
};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine as _,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::{bearer, ct_eq, now_secs, App};

const ACCESS_TTL: u64 = 3600;
const REFRESH_TTL: u64 = 30 * 24 * 3600;
const CODE_TTL: u64 = 300;
const MAX_CLIENTS: usize = 1024;

pub(crate) struct OAuthState {
    clients: HashMap<String, Client>,
    codes: HashMap<String, AuthCode>,
    access: HashMap<String, AccessToken>,
    refresh: HashMap<String, RefreshToken>,
}

#[derive(Clone)]
struct Client {
    name: String,
    redirect_uris: Vec<String>,
    secret: Option<String>,
}

struct AuthCode {
    client_id: String,
    redirect_uri: String,
    challenge: String,
    scope: String,
    expires_at: u64,
}

struct AccessToken {
    expires_at: u64,
    refresh_token: Option<String>,
}

#[derive(Clone)]
struct RefreshToken {
    client_id: String,
    scope: String,
    expires_at: u64,
}

impl OAuthState {
    pub(crate) fn new() -> Self {
        Self {
            clients: HashMap::new(),
            codes: HashMap::new(),
            access: HashMap::new(),
            refresh: HashMap::new(),
        }
    }

    fn prune(&mut self) {
        let now = now_secs();
        self.codes.retain(|_, c| c.expires_at > now);
        self.access.retain(|_, a| a.expires_at > now);
        self.refresh.retain(|_, r| r.expires_at > now);
    }

    pub(crate) fn valid_access_token(&mut self, token: &str) -> bool {
        self.prune();
        self.access
            .get(token)
            .is_some_and(|a| a.expires_at > now_secs())
    }
}

pub(crate) async fn is_mcp_authorized(st: &App, headers: &HeaderMap) -> bool {
    let Some(tok) = bearer(headers) else {
        return false;
    };
    if ct_eq(tok, &st.mcp_token) {
        return true;
    }
    st.oauth.lock().await.valid_access_token(tok)
}

/// Public origin from the proxy headers. Falls back to http://localhost.
pub(crate) fn public_base(headers: &HeaderMap) -> String {
    let first = |name: &str| -> Option<String> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let proto = match first("x-forwarded-proto").as_deref() {
        Some(p) if p.eq_ignore_ascii_case("https") => "https",
        _ => "http",
    };
    let host = first("x-forwarded-host")
        .or_else(|| first("host"))
        .unwrap_or_else(|| "localhost".to_string());
    let host: String = host
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(*c))
        .collect();
    let host = if host.is_empty() {
        "localhost".to_string()
    } else {
        host
    };
    format!("{proto}://{host}")
}

fn json_no_store(status: StatusCode, value: Value) -> Response {
    let mut res = Json(value).into_response();
    *res.status_mut() = status;
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn oauth_err(status: StatusCode, code: &str, desc: &str) -> Response {
    json_no_store(status, json!({"error": code, "error_description": desc}))
}

fn html_response(status: StatusCode, html: String) -> Response {
    (
        status,
        [
            (CONTENT_TYPE, "text/html; charset=utf-8"),
            (CACHE_CONTROL, "no-store"),
            (
                axum::http::header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; form-action 'self'; frame-ancestors 'none'",
            ),
        ],
        html,
    )
        .into_response()
}

fn plain_error(status: StatusCode, msg: &str) -> Response {
    (
        status,
        [
            (CONTENT_TYPE, "text/plain; charset=utf-8"),
            (CACHE_CONTROL, "no-store"),
        ],
        msg.to_string(),
    )
        .into_response()
}

fn now_u64() -> u64 {
    now_secs()
}

fn random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("OS randomness unavailable");
    URL_SAFE_NO_PAD.encode(buf)
}

fn s256(verifier: &str) -> String {
    let hash = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(hash)
}

fn valid_pkce_value(s: &str) -> bool {
    (43..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

fn valid_redirect_uri(uri: &str) -> bool {
    if uri.is_empty()
        || uri.len() > 2048
        || uri.chars().any(|c| c.is_control() || c.is_whitespace())
        || uri.contains('#')
    {
        return false;
    }
    if let Some(rest) = uri.strip_prefix("https://") {
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        if authority.is_empty() || authority.contains('@') {
            return false;
        }
        let google_host = authority.eq_ignore_ascii_case("oauth-redirect.googleusercontent.com")
            || authority.eq_ignore_ascii_case("oauth-redirect-sandbox.googleusercontent.com")
            || authority.eq_ignore_ascii_case("oauth-redirect-test.googleusercontent.com");
        if google_host && (path.starts_with("/r/") || path.starts_with("/a/")) {
            return true;
        }
        let host = authority.split(':').next().unwrap_or(authority);
        return host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1";
    }
    if let Some(rest) = uri.strip_prefix("http://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty() || authority.contains('@') {
            return false;
        }
        let host = authority.split(':').next().unwrap_or(authority);
        return host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1";
    }
    false
}

fn parse_pairs(s: &str) -> HashMap<String, String> {
    form_urlencoded::parse(s.as_bytes()).into_owned().collect()
}

fn urlencode(s: &str) -> String {
    form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn esc_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

struct AuthRequest {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    scope: String,
    state: String,
}

fn parse_auth_request(p: &HashMap<String, String>) -> Result<AuthRequest, String> {
    if p.get("response_type").map(String::as_str) != Some("code") {
        return Err("response_type must be code".into());
    }
    let client_id = p
        .get("client_id")
        .filter(|s| !s.is_empty())
        .ok_or("client_id is required")?
        .clone();
    let redirect_uri = p
        .get("redirect_uri")
        .filter(|s| !s.is_empty())
        .ok_or("redirect_uri is required")?
        .clone();
    let code_challenge = p
        .get("code_challenge")
        .filter(|s| !s.is_empty())
        .ok_or("code_challenge is required")?
        .clone();
    if !valid_pkce_value(&code_challenge) {
        return Err("invalid code_challenge".into());
    }
    if p.get("code_challenge_method").map(String::as_str) != Some("S256") {
        return Err("code_challenge_method must be S256".into());
    }
    let scope = p
        .get("scope")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "mcp".to_string());
    if scope.len() > 200 || !scope.chars().all(|c| c.is_ascii_graphic() || c == ' ') {
        return Err("invalid scope".into());
    }
    let state = p.get("state").cloned().unwrap_or_default();
    if state.len() > 2048 || state.chars().any(|c| c.is_control()) {
        return Err("invalid state".into());
    }
    Ok(AuthRequest {
        client_id,
        redirect_uri,
        code_challenge,
        scope,
        state,
    })
}

fn consent_page(client: &Client, req: &AuthRequest, error: Option<&str>) -> String {
    let hidden = |name: &str, value: &str| {
        format!(
            "<input type=\"hidden\" name=\"{}\" value=\"{}\">",
            esc_html(name),
            esc_html(value)
        )
    };
    let err_html = error
        .map(|e| format!("<p role=\"alert\">{}</p>", esc_html(e)))
        .unwrap_or_default();
    format!(
        concat!(
            "<!doctype html><html><head><meta charset=\"utf-8\">",
            "<title>Authorize Shizuku Relay</title></head><body>",
            "<h1>Authorize Shizuku Relay</h1>",
            "<p>Application: <strong>{}</strong></p>",
            "<p>Requested scope: {}</p>",
            "{}",
            "<form method=\"post\" action=\"/authorize\">",
            "{}",
            "<label>MCP token <input type=\"password\" name=\"password\" ",
            "autocomplete=\"off\" required></label>",
            "<button type=\"submit\">Approve</button>",
            "</form></body></html>"
        ),
        esc_html(&client.name),
        esc_html(&req.scope),
        err_html,
        [
            hidden("response_type", "code"),
            hidden("client_id", &req.client_id),
            hidden("redirect_uri", &req.redirect_uri),
            hidden("code_challenge", &req.code_challenge),
            hidden("code_challenge_method", "S256"),
            hidden("scope", &req.scope),
            hidden("state", &req.state),
        ]
        .join("")
    )
}

async fn validate_client_redirect(st: &App, req: &AuthRequest) -> Result<Client, &'static str> {
    let client = {
        let mut o = st.oauth.lock().await;
        o.prune();
        o.clients.get(&req.client_id).cloned()
    };
    let Some(client) = client else {
        return Err("invalid client_id");
    };
    if !client.redirect_uris.iter().any(|u| u == &req.redirect_uri) {
        return Err("redirect_uri is not registered for this client");
    }
    Ok(client)
}

pub(crate) async fn protected_resource_metadata(headers: HeaderMap) -> Json<Value> {
    let base = public_base(&headers);
    Json(json!({
        "resource": format!("{base}/mcp"),
        "authorization_servers": [base],
        "bearer_methods_supported": ["header"],
        "scopes_supported": ["mcp"],
    }))
}

pub(crate) async fn authorization_server_metadata(headers: HeaderMap) -> Json<Value> {
    let base = public_base(&headers);
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "registration_endpoint": format!("{base}/register"),
        "revocation_endpoint": format!("{base}/revoke"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": [
            "none",
            "client_secret_post",
            "client_secret_basic"
        ],
        "scopes_supported": ["mcp"],
    }))
}

pub(crate) async fn register(State(st): State<App>, body: String) -> Response {
    if body.len() > 16 * 1024 {
        return oauth_err(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "request body too large",
        );
    }
    let Ok(v) = serde_json::from_str::<Value>(&body) else {
        return oauth_err(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "body must be JSON",
        );
    };
    let Some(uris) = v.get("redirect_uris").and_then(Value::as_array) else {
        return oauth_err(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "redirect_uris is required",
        );
    };
    if uris.is_empty() || uris.len() > 10 {
        return oauth_err(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "redirect_uris must contain 1 to 10 entries",
        );
    }
    let mut redirect_uris = Vec::new();
    for u in uris {
        let Some(u) = u.as_str() else {
            return oauth_err(
                StatusCode::BAD_REQUEST,
                "invalid_redirect_uri",
                "redirect_uris must be strings",
            );
        };
        if !valid_redirect_uri(u) {
            return oauth_err(
                StatusCode::BAD_REQUEST,
                "invalid_redirect_uri",
                "redirect_uri must be a Google OAuth redirect URL or localhost",
            );
        }
        redirect_uris.push(u.to_string());
    }
    let name: String = v
        .get("client_name")
        .and_then(Value::as_str)
        .unwrap_or("MCP client")
        .trim()
        .chars()
        .take(100)
        .collect();
    let requested_method = v
        .get("token_endpoint_auth_method")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let method = match requested_method {
        "none" | "client_secret_post" | "client_secret_basic" => requested_method,
        _ => {
            return oauth_err(
                StatusCode::BAD_REQUEST,
                "invalid_client_metadata",
                "unsupported token_endpoint_auth_method",
            )
        }
    };
    let client_id = random_token(24);
    let secret = if method == "none" {
        None
    } else {
        Some(random_token(32))
    };
    {
        let mut o = st.oauth.lock().await;
        o.prune();
        if o.clients.len() >= MAX_CLIENTS {
            return oauth_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "too many registered clients",
            );
        }
        o.clients.insert(
            client_id.clone(),
            Client {
                name: name.clone(),
                redirect_uris: redirect_uris.clone(),
                secret: secret.clone(),
            },
        );
    }
    let mut res = json!({
        "client_id": client_id,
        "client_id_issued_at": now_u64(),
        "client_name": name,
        "redirect_uris": redirect_uris,
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": method,
    });
    if let Some(secret) = secret {
        res["client_secret"] = json!(secret);
        res["client_secret_expires_at"] = json!(0);
    }
    json_no_store(StatusCode::CREATED, res)
}

pub(crate) async fn authorize_page(State(st): State<App>, uri: Uri) -> Response {
    let params = parse_pairs(uri.query().unwrap_or(""));
    let req = match parse_auth_request(&params) {
        Ok(r) => r,
        Err(e) => return plain_error(StatusCode::BAD_REQUEST, &e),
    };
    let client = match validate_client_redirect(&st, &req).await {
        Ok(c) => c,
        Err(e) => return plain_error(StatusCode::BAD_REQUEST, e),
    };
    html_response(StatusCode::OK, consent_page(&client, &req, None))
}

pub(crate) async fn authorize_submit(State(st): State<App>, body: String) -> Response {
    if body.len() > 16 * 1024 {
        return plain_error(StatusCode::BAD_REQUEST, "request body too large");
    }
    let params = parse_pairs(&body);
    let req = match parse_auth_request(&params) {
        Ok(r) => r,
        Err(e) => return plain_error(StatusCode::BAD_REQUEST, &e),
    };
    let client = match validate_client_redirect(&st, &req).await {
        Ok(c) => c,
        Err(e) => return plain_error(StatusCode::BAD_REQUEST, e),
    };
    let password = params.get("password").map(String::as_str).unwrap_or("");
    if !ct_eq(password, &st.mcp_token) {
        return html_response(
            StatusCode::UNAUTHORIZED,
            consent_page(&client, &req, Some("Invalid MCP token.")),
        );
    }
    let code = random_token(32);
    {
        let mut o = st.oauth.lock().await;
        o.prune();
        o.codes.insert(
            code.clone(),
            AuthCode {
                client_id: req.client_id.clone(),
                redirect_uri: req.redirect_uri.clone(),
                challenge: req.code_challenge.clone(),
                scope: req.scope.clone(),
                expires_at: now_u64() + CODE_TTL,
            },
        );
    }
    let sep = if req.redirect_uri.contains('?') {
        '&'
    } else {
        '?'
    };
    let mut location = format!("{}{}code={}", req.redirect_uri, sep, urlencode(&code));
    if !req.state.is_empty() {
        location.push_str("&state=");
        location.push_str(&urlencode(&req.state));
    }
    let Ok(loc) = HeaderValue::from_str(&location) else {
        return plain_error(StatusCode::BAD_REQUEST, "invalid redirect_uri");
    };
    let mut res = StatusCode::FOUND.into_response();
    res.headers_mut().insert(LOCATION, loc);
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn extract_client_auth(
    headers: &HeaderMap,
    form: &HashMap<String, String>,
) -> Result<(Option<String>, Option<String>), String> {
    let mut id = form.get("client_id").cloned().filter(|s| !s.is_empty());
    let mut secret = form.get("client_secret").cloned().filter(|s| !s.is_empty());
    if let Some(auth) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if let Some((scheme, value)) = auth.split_once(' ') {
            if scheme.eq_ignore_ascii_case("Basic") {
                let decoded = STANDARD
                    .decode(value.trim())
                    .map_err(|_| "invalid basic auth".to_string())?;
                let text =
                    String::from_utf8(decoded).map_err(|_| "invalid basic auth".to_string())?;
                let (cid, csec) = text
                    .split_once(':')
                    .ok_or_else(|| "invalid basic auth".to_string())?;
                if id.as_deref().is_some_and(|v| v != cid) {
                    return Err("client_id mismatch".into());
                }
                if secret.as_deref().is_some_and(|v| v != csec) {
                    return Err("client_secret mismatch".into());
                }
                id = Some(cid.to_string());
                secret = Some(csec.to_string());
            }
        }
    }
    Ok((id, secret))
}

pub(crate) async fn token(State(st): State<App>, headers: HeaderMap, body: String) -> Response {
    if body.len() > 16 * 1024 {
        return oauth_err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request body too large",
        );
    }
    let p = parse_pairs(&body);
    let (client_id, secret) = match extract_client_auth(&headers, &p) {
        Ok(v) => v,
        Err(e) => return oauth_err(StatusCode::UNAUTHORIZED, "invalid_client", &e),
    };
    let Some(client_id) = client_id else {
        return oauth_err(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "client_id is required",
        );
    };
    let (client, grant_type) = {
        let mut o = st.oauth.lock().await;
        o.prune();
        (
            o.clients.get(&client_id).cloned(),
            p.get("grant_type").cloned(),
        )
    };
    let Some(client) = client else {
        return oauth_err(StatusCode::UNAUTHORIZED, "invalid_client", "unknown client");
    };
    if let Some(expected) = &client.secret {
        let Some(given) = secret.as_deref() else {
            return oauth_err(
                StatusCode::UNAUTHORIZED,
                "invalid_client",
                "client_secret is required",
            );
        };
        if !ct_eq(given, expected) {
            return oauth_err(
                StatusCode::UNAUTHORIZED,
                "invalid_client",
                "invalid client_secret",
            );
        }
    }
    match grant_type.as_deref() {
        Some("authorization_code") => {
            let Some(code) = p.get("code").filter(|s| !s.is_empty()) else {
                return oauth_err(StatusCode::BAD_REQUEST, "invalid_grant", "code is required");
            };
            let Some(redirect_uri) = p.get("redirect_uri").filter(|s| !s.is_empty()) else {
                return oauth_err(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "redirect_uri is required",
                );
            };
            let Some(verifier) = p.get("code_verifier").filter(|s| !s.is_empty()) else {
                return oauth_err(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "code_verifier is required",
                );
            };
            let now = now_u64();
            let (access, refresh, scope) = {
                let mut o = st.oauth.lock().await;
                o.prune();
                let Some(record) = o.codes.remove(code) else {
                    return oauth_err(
                        StatusCode::BAD_REQUEST,
                        "invalid_grant",
                        "unknown or expired authorization code",
                    );
                };
                if record.expires_at <= now
                    || record.client_id != client_id
                    || record.redirect_uri != *redirect_uri
                    || !valid_pkce_value(verifier)
                    || !ct_eq(&s256(verifier), &record.challenge)
                {
                    return oauth_err(
                        StatusCode::BAD_REQUEST,
                        "invalid_grant",
                        "authorization code does not match request",
                    );
                }
                let access = random_token(32);
                let refresh = random_token(48);
                o.access.insert(
                    access.clone(),
                    AccessToken {
                        expires_at: now + ACCESS_TTL,
                        refresh_token: Some(refresh.clone()),
                    },
                );
                o.refresh.insert(
                    refresh.clone(),
                    RefreshToken {
                        client_id: client_id.clone(),
                        scope: record.scope.clone(),
                        expires_at: now + REFRESH_TTL,
                    },
                );
                (access, refresh, record.scope)
            };
            json_no_store(
                StatusCode::OK,
                json!({
                    "access_token": access,
                    "token_type": "Bearer",
                    "expires_in": ACCESS_TTL,
                    "refresh_token": refresh,
                    "scope": scope,
                }),
            )
        }
        Some("refresh_token") => {
            let Some(refresh) = p.get("refresh_token").filter(|s| !s.is_empty()) else {
                return oauth_err(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "refresh_token is required",
                );
            };
            let now = now_u64();
            let (access, scope) = {
                let mut o = st.oauth.lock().await;
                o.prune();
                let Some(record) = o.refresh.get(refresh).cloned() else {
                    return oauth_err(
                        StatusCode::BAD_REQUEST,
                        "invalid_grant",
                        "unknown or expired refresh token",
                    );
                };
                if record.expires_at <= now || record.client_id != client_id {
                    return oauth_err(
                        StatusCode::BAD_REQUEST,
                        "invalid_grant",
                        "refresh token does not match client",
                    );
                }
                if let Some(r) = o.refresh.get_mut(refresh) {
                    r.expires_at = now + REFRESH_TTL;
                }
                let access = random_token(32);
                o.access.insert(
                    access.clone(),
                    AccessToken {
                        expires_at: now + ACCESS_TTL,
                        refresh_token: Some(refresh.clone()),
                    },
                );
                (access, record.scope)
            };
            json_no_store(
                StatusCode::OK,
                json!({
                    "access_token": access,
                    "token_type": "Bearer",
                    "expires_in": ACCESS_TTL,
                    "refresh_token": refresh,
                    "scope": scope,
                }),
            )
        }
        _ => oauth_err(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "grant_type must be authorization_code or refresh_token",
        ),
    }
}

pub(crate) async fn revoke(State(st): State<App>, body: String) -> Response {
    let p = parse_pairs(&body);
    let token = p.get("token").map(String::as_str).unwrap_or("");
    if !token.is_empty() {
        let mut o = st.oauth.lock().await;
        o.prune();
        let refresh = match o.access.remove(token) {
            Some(access) => access.refresh_token,
            None => {
                if o.refresh.remove(token).is_some() {
                    Some(token.to_string())
                } else {
                    None
                }
            }
        };
        if let Some(refresh) = refresh {
            o.refresh.remove(&refresh);
            o.access
                .retain(|_, a| a.refresh_token.as_deref() != Some(refresh.as_str()));
        }
    }
    let mut res = StatusCode::OK.into_response();
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}
