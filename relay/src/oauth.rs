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
const REFRESH_TTL: u64 = 365 * 24 * 3600;
const CLIENT_TTL: u64 = 10 * 365 * 24 * 3600;
const CODE_TTL: u64 = 300;

pub(crate) struct OAuthState {
    key: [u8; 32],
    codes: HashMap<String, AuthCode>,
    revoked: HashMap<String, u64>,
    static_client: Option<StaticClient>,
}

struct StaticClient {
    client_id: String,
    secret_hash: String,
}

#[derive(Clone)]
struct Client {
    name: String,
    redirect_uris: Vec<String>,
    secret_hash: Option<String>,
    allow_any_redirect: bool,
}

struct AuthCode {
    client_id: String,
    redirect_uri: String,
    challenge: String,
    scope: String,
    resource: String,
    expires_at: u64,
}

impl OAuthState {
    pub(crate) fn new(mcp_token: &str) -> Self {
        let id = std::env::var("OAUTH_CLIENT_ID").ok();
        let secret = std::env::var("OAUTH_CLIENT_SECRET").ok();
        Self::new_with_client(mcp_token, id.as_deref(), secret.as_deref())
    }

    pub(crate) fn new_with_client(
        mcp_token: &str,
        client_id: Option<&str>,
        client_secret: Option<&str>,
    ) -> Self {
        let digest = Sha256::digest(format!("shizuku-oauth:{mcp_token}").as_bytes());
        let mut key = [0u8; 32];
        key.copy_from_slice(&digest);
        let static_client = match (client_id, client_secret) {
            (Some(id), Some(secret)) if !id.is_empty() && !secret.is_empty() => {
                Some(StaticClient {
                    client_id: id.to_string(),
                    secret_hash: hash_secret(secret),
                })
            }
            _ => None,
        };
        Self {
            key,
            codes: HashMap::new(),
            revoked: HashMap::new(),
            static_client,
        }
    }

    fn prune(&mut self) {
        let now = now_secs();
        self.codes.retain(|_, c| c.expires_at > now);
        self.revoked.retain(|_, exp| *exp > now);
    }

    fn sign(&self, payload: &Value) -> String {
        let body = serde_json::to_vec(payload).expect("oauth payload serializes");
        let sig = hmac_sha256(&self.key, &body);
        format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(&body),
            URL_SAFE_NO_PAD.encode(sig)
        )
    }

    fn verify(&self, token: &str) -> Option<Value> {
        if token.len() > 4096 {
            return None;
        }
        let (body, sig) = token.split_once('.')?;
        let body = URL_SAFE_NO_PAD.decode(body).ok()?;
        let expected = URL_SAFE_NO_PAD.encode(hmac_sha256(&self.key, &body));
        if !ct_eq(sig, &expected) {
            return None;
        }
        let v: Value = serde_json::from_slice(&body).ok()?;
        if v.get("exp").and_then(Value::as_u64)? <= now_secs() {
            return None;
        }
        Some(v)
    }

    fn client(&self, client_id: &str) -> Option<Client> {
        if let Some(static_client) = &self.static_client {
            if ct_eq(client_id, &static_client.client_id) {
                return Some(Client {
                    name: "Configured OAuth client".to_string(),
                    redirect_uris: Vec::new(),
                    secret_hash: Some(static_client.secret_hash.clone()),
                    allow_any_redirect: true,
                });
            }
        }
        let v = self.verify(client_id)?;
        if v.get("typ").and_then(Value::as_str) != Some("client") {
            return None;
        }
        let name: String = v
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("MCP client")
            .chars()
            .take(100)
            .collect();
        let redirect_uris: Vec<String> = v
            .get("redirect_uris")?
            .as_array()?
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()?
            .into_iter()
            .map(str::to_string)
            .collect();
        if redirect_uris.is_empty() || redirect_uris.iter().any(|u| !valid_redirect_uri(u)) {
            return None;
        }
        Some(Client {
            name,
            redirect_uris,
            secret_hash: v
                .get("secret_hash")
                .and_then(Value::as_str)
                .map(str::to_string),
            allow_any_redirect: false,
        })
    }

    fn valid_access_token(&mut self, token: &str, expected_aud: &str) -> bool {
        self.prune();
        let Some(v) = self.verify(token) else {
            return false;
        };
        if v.get("typ").and_then(Value::as_str) != Some("access") {
            return false;
        }
        if v.get("aud").and_then(Value::as_str) != Some(expected_aud) {
            return false;
        }
        let Some(gid) = v.get("gid").and_then(Value::as_str) else {
            return false;
        };
        !self.revoked.contains_key(gid)
    }

    fn revoke_grant(&mut self, gid: &str) {
        self.revoked
            .insert(gid.to_string(), now_secs() + REFRESH_TTL);
    }
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    for b in block {
        inner.update([b ^ 0x36]);
    }
    inner.update(msg);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    for b in block {
        outer.update([b ^ 0x5c]);
    }
    outer.update(inner);
    let out = outer.finalize();
    let mut result = [0u8; 32];
    result.copy_from_slice(&out);
    result
}

fn hash_secret(secret: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(secret.as_bytes()))
}

pub(crate) async fn is_mcp_authorized(st: &App, headers: &HeaderMap) -> bool {
    let Some(tok) = bearer(headers) else {
        return false;
    };
    if ct_eq(tok, &st.mcp_token) {
        return true;
    }
    let expected_aud = format!("{}/mcp", public_base(headers));
    st.oauth.lock().await.valid_access_token(tok, &expected_aud)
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
                "default-src 'none'; frame-ancestors 'none'",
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
        if authority.eq_ignore_ascii_case("chatgpt.com") {
            if path == "/connector_platform_oauth_redirect" {
                return true;
            }
            if let Some(id) = path.strip_prefix("/connector/oauth/") {
                return !id.is_empty()
                    && id.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~')
                    });
            }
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

struct AuthBase {
    client_id: String,
    redirect_uri: String,
    state: String,
}

struct AuthRequest {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    scope: String,
    state: String,
    resource: String,
}

fn parse_auth_base(p: &HashMap<String, String>) -> Result<AuthBase, String> {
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
    let state = p.get("state").cloned().unwrap_or_default();
    if state.len() > 2048 || state.chars().any(|c| c.is_control()) {
        return Err("invalid state".into());
    }
    Ok(AuthBase {
        client_id,
        redirect_uri,
        state,
    })
}

fn parse_auth_rest(
    p: &HashMap<String, String>,
    base: &AuthBase,
    expected_resource: &str,
) -> Result<AuthRequest, (&'static str, String)> {
    if p.get("response_type").map(String::as_str) != Some("code") {
        return Err(("invalid_request", "response_type must be code".into()));
    }
    let code_challenge = p
        .get("code_challenge")
        .filter(|s| !s.is_empty())
        .ok_or(("invalid_request", "code_challenge is required".into()))?
        .clone();
    if !valid_pkce_value(&code_challenge) {
        return Err(("invalid_request", "invalid code_challenge".into()));
    }
    if p.get("code_challenge_method").map(String::as_str) != Some("S256") {
        return Err((
            "invalid_request",
            "code_challenge_method must be S256".into(),
        ));
    }
    let scope = p
        .get("scope")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "mcp".to_string());
    if scope.len() > 200 || !scope.chars().all(|c| c.is_ascii_graphic() || c == ' ') {
        return Err(("invalid_request", "invalid scope".into()));
    }
    let resource = match p.get("resource").filter(|s| !s.is_empty()) {
        Some(r) if r == expected_resource => r.clone(),
        Some(_) => {
            return Err((
                "invalid_target",
                format!("resource must be {expected_resource}"),
            ))
        }
        None => expected_resource.to_string(),
    };
    Ok(AuthRequest {
        client_id: base.client_id.clone(),
        redirect_uri: base.redirect_uri.clone(),
        code_challenge,
        scope,
        state: base.state.clone(),
        resource,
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
            hidden("resource", &req.resource),
        ]
        .join("")
    )
}

fn push_query(location: &mut String, key: &str, value: &str) {
    location.push(if location.contains('?') { '&' } else { '?' });
    location.push_str(&urlencode(key));
    location.push('=');
    location.push_str(&urlencode(value));
}

fn redirect_response(location: &str) -> Response {
    let Ok(loc) = HeaderValue::from_str(location) else {
        return plain_error(StatusCode::BAD_REQUEST, "invalid redirect_uri");
    };
    let mut res = StatusCode::FOUND.into_response();
    res.headers_mut().insert(LOCATION, loc);
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn oauth_error_redirect(
    redirect_uri: &str,
    issuer: &str,
    state: &str,
    error: &str,
    desc: &str,
) -> Response {
    let mut location = redirect_uri.to_string();
    push_query(&mut location, "error", error);
    push_query(&mut location, "error_description", desc);
    if !state.is_empty() {
        push_query(&mut location, "state", state);
    }
    push_query(&mut location, "iss", issuer);
    redirect_response(&location)
}

async fn validate_client_redirect(
    st: &App,
    client_id: &str,
    redirect_uri: &str,
) -> Result<Client, &'static str> {
    let client = {
        let mut o = st.oauth.lock().await;
        o.prune();
        o.client(client_id)
    };
    let Some(client) = client else {
        return Err("invalid client_id");
    };
    let redirect_ok = if client.allow_any_redirect {
        valid_redirect_uri(redirect_uri)
    } else {
        client.redirect_uris.iter().any(|u| u == redirect_uri)
    };
    if !redirect_ok {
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
        "authorization_response_iss_parameter_supported": true,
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
                "redirect_uri must be a Google, ChatGPT, or localhost URL",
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
    let secret = if method == "none" {
        None
    } else {
        Some(random_token(32))
    };
    let issued = now_u64();
    let payload = json!({
        "typ": "client",
        "name": name,
        "redirect_uris": redirect_uris,
        "secret_hash": secret.as_deref().map(hash_secret),
        "method": method,
        "iat": issued,
        "exp": issued + CLIENT_TTL,
    });
    let client_id = st.oauth.lock().await.sign(&payload);
    if client_id.len() > 4096 {
        return oauth_err(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "redirect_uris are too large",
        );
    }
    let mut res = json!({
        "client_id": client_id,
        "client_id_issued_at": issued,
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

pub(crate) async fn authorize_page(
    State(st): State<App>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let params = parse_pairs(uri.query().unwrap_or(""));
    let issuer = public_base(&headers);
    let base = match parse_auth_base(&params) {
        Ok(b) => b,
        Err(e) => return plain_error(StatusCode::BAD_REQUEST, &e),
    };
    let client = match validate_client_redirect(&st, &base.client_id, &base.redirect_uri).await {
        Ok(c) => c,
        Err(e) => return plain_error(StatusCode::BAD_REQUEST, e),
    };
    let expected_resource = format!("{issuer}/mcp");
    let req = match parse_auth_rest(&params, &base, &expected_resource) {
        Ok(r) => r,
        Err((code, desc)) => {
            return oauth_error_redirect(&base.redirect_uri, &issuer, &base.state, code, &desc)
        }
    };
    html_response(StatusCode::OK, consent_page(&client, &req, None))
}

pub(crate) async fn authorize_submit(
    State(st): State<App>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if body.len() > 16 * 1024 {
        return plain_error(StatusCode::BAD_REQUEST, "request body too large");
    }
    let params = parse_pairs(&body);
    let issuer = public_base(&headers);
    let base = match parse_auth_base(&params) {
        Ok(b) => b,
        Err(e) => return plain_error(StatusCode::BAD_REQUEST, &e),
    };
    let client = match validate_client_redirect(&st, &base.client_id, &base.redirect_uri).await {
        Ok(c) => c,
        Err(e) => return plain_error(StatusCode::BAD_REQUEST, e),
    };
    let expected_resource = format!("{issuer}/mcp");
    let req = match parse_auth_rest(&params, &base, &expected_resource) {
        Ok(r) => r,
        Err((code, desc)) => {
            return oauth_error_redirect(&base.redirect_uri, &issuer, &base.state, code, &desc)
        }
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
                resource: req.resource.clone(),
                expires_at: now_u64() + CODE_TTL,
            },
        );
    }
    let mut location = req.redirect_uri.clone();
    push_query(&mut location, "code", &code);
    if !req.state.is_empty() {
        push_query(&mut location, "state", &req.state);
    }
    push_query(&mut location, "iss", &issuer);
    redirect_response(&location)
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
    let expected_aud = format!("{}/mcp", public_base(&headers));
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
        (o.client(&client_id), p.get("grant_type").cloned())
    };
    let Some(client) = client else {
        return oauth_err(StatusCode::UNAUTHORIZED, "invalid_client", "unknown client");
    };
    if let Some(expected) = &client.secret_hash {
        let Some(given) = secret.as_deref() else {
            return oauth_err(
                StatusCode::UNAUTHORIZED,
                "invalid_client",
                "client_secret is required",
            );
        };
        if !ct_eq(&hash_secret(given), expected) {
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
                if let Some(requested) = p.get("resource").filter(|s| !s.is_empty()) {
                    if requested != &record.resource {
                        return oauth_err(
                            StatusCode::BAD_REQUEST,
                            "invalid_target",
                            "resource does not match authorization request",
                        );
                    }
                }
                let gid = random_token(16);
                let access = o.sign(&json!({
                    "typ": "access",
                    "gid": gid,
                    "jti": random_token(8),
                    "cid": client_id.clone(),
                    "aud": record.resource.clone(),
                    "scope": record.scope.clone(),
                    "exp": now + ACCESS_TTL,
                }));
                let refresh = o.sign(&json!({
                    "typ": "refresh",
                    "gid": gid,
                    "cid": client_id.clone(),
                    "aud": record.resource.clone(),
                    "scope": record.scope.clone(),
                    "exp": now + REFRESH_TTL,
                }));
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
                let Some(record) = o.verify(refresh) else {
                    return oauth_err(
                        StatusCode::BAD_REQUEST,
                        "invalid_grant",
                        "unknown or expired refresh token",
                    );
                };
                if record.get("typ").and_then(Value::as_str) != Some("refresh")
                    || record.get("cid").and_then(Value::as_str) != Some(client_id.as_str())
                {
                    return oauth_err(
                        StatusCode::BAD_REQUEST,
                        "invalid_grant",
                        "refresh token does not match client",
                    );
                }
                let Some(gid) = record.get("gid").and_then(Value::as_str) else {
                    return oauth_err(
                        StatusCode::BAD_REQUEST,
                        "invalid_grant",
                        "malformed refresh token",
                    );
                };
                if o.revoked.contains_key(gid) {
                    return oauth_err(
                        StatusCode::BAD_REQUEST,
                        "invalid_grant",
                        "refresh token was revoked",
                    );
                }
                let aud = record
                    .get("aud")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| expected_aud.clone());
                if let Some(requested) = p.get("resource").filter(|s| !s.is_empty()) {
                    if requested != &aud {
                        return oauth_err(
                            StatusCode::BAD_REQUEST,
                            "invalid_target",
                            "resource does not match refresh token",
                        );
                    }
                }
                let scope = record
                    .get("scope")
                    .and_then(Value::as_str)
                    .unwrap_or("mcp")
                    .to_string();
                let access = o.sign(&json!({
                    "typ": "access",
                    "gid": gid,
                    "jti": random_token(8),
                    "cid": client_id.clone(),
                    "aud": aud,
                    "scope": scope.clone(),
                    "exp": now + ACCESS_TTL,
                }));
                (access, scope)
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
        if let Some(v) = o.verify(token) {
            if let Some(gid) = v.get("gid").and_then(Value::as_str) {
                o.revoke_grant(gid);
            }
        }
    }
    let mut res = StatusCode::OK.into_response();
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}
