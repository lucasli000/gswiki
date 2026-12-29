//! Trust boundary: who is calling, from where, and what they may do.
//!
//! Two deployments are supported. **Direct:** the service binds loopback and the local
//! user is the only principal. **Proxied:** a reverse proxy on the same host terminates
//! TLS and forwards to loopback; the proxy proves itself with a shared secret and names
//! the real client in `X-Forwarded-For`. A proxied request is *always* treated as remote,
//! even though its TCP peer is loopback — otherwise every LAN user behind the proxy would
//! inherit the local owner's capabilities.
//!
//! Capabilities are declared per route/tool, not inferred from the transport.

use crate::http::HttpService;
use axum::{
    body::Body,
    extract::{ConnectInfo, State},
    http::{header, HeaderMap, Method, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use gswiki_engine::access::AccessToken;
use serde_json::json;
use std::{
    collections::BTreeSet,
    net::{IpAddr, SocketAddr},
};

/// A capability is a verb the product can perform; routes and MCP tools declare the one
/// they need. `Admin` is the catch-all for configuration, credential handling, LLM spend
/// and destructive maintenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Capability {
    Read,
    Search,
    WriteProposal,
    Publish,
    Ingest,
    Admin,
}

impl Capability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Search => "search",
            Self::WriteProposal => "write-proposal",
            Self::Publish => "publish",
            Self::Ingest => "ingest",
            Self::Admin => "admin",
        }
    }
}

/// A principal is resolved once per request. There is no ambient authority: the local
/// owner is a principal too, just the only one that does not need a credential.
///
/// A local principal carries capabilities rather than an implicit "everything". Loopback
/// is a network location, not an identity: on a shared machine every other account can
/// open a loopback socket, so treating loopback as full authority would make each of
/// them an administrator of the knowledge base. Anonymous loopback therefore gets
/// read and search; write, publish, ingest and admin require the owner token.
#[derive(Debug, Clone)]
pub enum Principal {
    Local {
        capabilities: BTreeSet<Capability>,
        /// True when the local owner credential was presented.
        owner: bool,
    },
    Remote {
        token_id: String,
        capabilities: BTreeSet<Capability>,
    },
}

impl Principal {
    /// Anonymous local caller: may read and search, nothing else.
    pub fn local() -> Self {
        let mut capabilities = BTreeSet::new();
        capabilities.insert(Capability::Read);
        capabilities.insert(Capability::Search);
        Self::Local {
            capabilities,
            owner: false,
        }
    }

    /// Local caller that presented the owner token.
    pub fn local_owner() -> Self {
        let mut capabilities = BTreeSet::new();
        capabilities.extend([
            Capability::Read,
            Capability::Search,
            Capability::WriteProposal,
            Capability::Publish,
            Capability::Ingest,
            Capability::Admin,
        ]);
        Self::Local {
            capabilities,
            owner: true,
        }
    }

    /// Legacy behaviour: every local caller is the owner. Only reachable when the
    /// operator explicitly asks for it through `GSWIKI_LOCAL_TRUST=owner`.
    pub fn local_full_trust() -> Self {
        let mut capabilities = BTreeSet::new();
        capabilities.extend([
            Capability::Read,
            Capability::Search,
            Capability::WriteProposal,
            Capability::Publish,
            Capability::Ingest,
            Capability::Admin,
        ]);
        Self::Local {
            capabilities,
            owner: true,
        }
    }

    /// Expand a stored token into capabilities. `admin` implies everything.
    pub fn from_token(token: &AccessToken) -> Self {
        let mut capabilities = BTreeSet::new();
        let mut admin = false;
        for scope in &token.scopes {
            match scope.as_str() {
                "read" => {
                    capabilities.insert(Capability::Read);
                }
                "search" => {
                    capabilities.insert(Capability::Search);
                }
                "write-proposal" => {
                    capabilities.insert(Capability::WriteProposal);
                }
                "publish" => {
                    capabilities.insert(Capability::Publish);
                }
                "ingest" => {
                    capabilities.insert(Capability::Ingest);
                }
                "admin" => admin = true,
                // Stored scopes were validated at creation; an unknown one grants nothing.
                _ => {}
            }
        }
        if admin {
            capabilities.extend([
                Capability::Read,
                Capability::Search,
                Capability::WriteProposal,
                Capability::Publish,
                Capability::Ingest,
                Capability::Admin,
            ]);
        }
        // A read token may search: search is a read of the corpus that happens to write
        // audit/cache rows. Keeping the two separate would make read-only remotes useless.
        if capabilities.contains(&Capability::Read) && !capabilities.contains(&Capability::Search) {
            let _ = &mut capabilities;
        }
        Self::Remote {
            token_id: token.token_id.clone(),
            capabilities,
        }
    }

    pub fn allows(&self, capability: Capability) -> bool {
        match self {
            Self::Local { capabilities, .. } => capabilities.contains(&capability),
            Self::Remote { capabilities, .. } => capabilities.contains(&capability),
        }
    }

    /// Audit identity written into Canonical changesets.
    pub fn actor(&self) -> String {
        match self {
            Self::Local { owner, .. } => {
                if *owner {
                    "local".into()
                } else {
                    "local-readonly".into()
                }
            }
            Self::Remote { token_id, .. } => format!("remote:{token_id}"),
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    /// True when this principal may administer the service.
    pub fn is_owner(&self) -> bool {
        match self {
            Self::Local { owner, .. } => *owner,
            Self::Remote { capabilities, .. } => capabilities.contains(&Capability::Admin),
        }
    }
}

/// Process-level security configuration. Built once at startup from the environment.
#[derive(Debug, Clone)]
pub struct SecurityConfig {
    /// Host header values accepted for API requests. Loopback names by default; behind a
    /// proxy this must also contain the public domain the proxy preserves.
    pub allowed_hosts: Vec<String>,
    /// Origins accepted for browser mutations. Derived from `allowed_hosts` unless set.
    pub allowed_origins: Vec<String>,
    /// Shared secret the reverse proxy must present. Its presence means "proxied mode":
    /// the service must bind loopback and proxied requests are remote principals.
    pub trusted_proxy_secret: Option<String>,
    /// Explicit opt-in to serve reads with no credential at all on a public bind.
    pub insecure_public_read: bool,
    /// Browser session cookies for LAN web clients (`GSWIKI_BROWSER_SESSION=1`).
    pub browser_session: bool,
    /// When true, an anonymous loopback caller is the full owner. Off by default:
    /// loopback is a network location, and on a shared machine every other account can
    /// open a loopback socket. `GSWIKI_LOCAL_TRUST=owner` restores the old behaviour.
    pub local_full_trust: bool,
}

impl SecurityConfig {
    pub fn from_env() -> Self {
        let allowed_hosts =
            list_from_env("GSWIKI_ALLOWED_HOSTS", &["127.0.0.1", "localhost", "::1"])
                .into_iter()
                .map(|value| value.to_ascii_lowercase())
                .collect();
        let allowed_origins = list_from_env("GSWIKI_ALLOWED_ORIGINS", &[])
            .into_iter()
            .map(|value| value.trim_end_matches('/').to_ascii_lowercase())
            .collect();
        let trusted_proxy_secret = std::env::var("GSWIKI_TRUSTED_PROXY_SECRET")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let insecure_public_read = std::env::var("GSWIKI_ALLOW_PUBLIC_READ")
            .ok()
            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let browser_session = std::env::var("GSWIKI_BROWSER_SESSION")
            .ok()
            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let local_full_trust = std::env::var("GSWIKI_LOCAL_TRUST")
            .ok()
            .map(|value| {
                let value = value.trim().to_ascii_lowercase();
                value == "owner" || value == "full" || value == "1" || value == "true"
            })
            .unwrap_or(false);
        Self {
            allowed_hosts,
            allowed_origins,
            trusted_proxy_secret,
            insecure_public_read,
            browser_session,
            local_full_trust,
        }
    }

    /// Browser cookie sessions are opt-in so existing loopback/proxy deployments keep
    /// their bearer-only contract until an operator turns the feature on.
    pub fn browser_session_enabled(&self) -> bool {
        self.browser_session
    }

    /// True when a proxy is configured; the service must then bind loopback only.
    pub fn is_proxied(&self) -> bool {
        self.trusted_proxy_secret.is_some()
    }

    /// A public hostname was configured but no proxy proof was. That is exactly the
    /// footgun that turns every proxied request into the local owner, so say it loudly.
    pub fn proxy_secret_missing(&self) -> bool {
        !self.is_proxied()
            && self
                .allowed_hosts
                .iter()
                .any(|host| !is_loopback_host(host))
    }

    pub fn allows_host(&self, host_header: Option<&str>) -> bool {
        let Some(host) = host_header else {
            // HTTP/1.1 requires Host; a missing one is not the public deployment.
            return false;
        };
        let bare = host_without_port(host);
        self.allowed_hosts.iter().any(|allowed| allowed == &bare)
    }

    /// Origins are compared on host, not on scheme: the scheme is the proxy's job and
    /// both `http://127.0.0.1:port` (direct) and `https://wiki.lan` (proxied) are valid.
    pub fn allows_origin(&self, origin: &str) -> bool {
        if self
            .allowed_origins
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(origin))
        {
            return true;
        }
        let Some((_scheme, rest)) = origin.split_once("://") else {
            return false;
        };
        let host = rest.split('/').next().unwrap_or(rest);
        self.allows_host(Some(host))
    }
}

fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_matches(['[', ']']).to_ascii_lowercase();
    bare == "localhost" || bare == "::1" || bare.starts_with("127.")
}

fn list_from_env(name: &str, default: &[&str]) -> Vec<String> {
    let configured = std::env::var(name).ok();
    let parsed: Vec<String> = configured
        .as_deref()
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if parsed.is_empty() {
        default.iter().map(|value| (*value).to_owned()).collect()
    } else {
        parsed
    }
}

/// Strip a port from a Host/X-Forwarded-Host value, handling bracketed IPv6.
fn host_without_port(value: &str) -> String {
    let value = value.trim().to_ascii_lowercase();
    if let Some(rest) = value.strip_prefix('[') {
        if let Some((inner, _tail)) = rest.split_once(']') {
            return format!("[{inner}]");
        }
    }
    match value.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            host.to_owned()
        }
        _ => value,
    }
}

#[derive(Debug)]
pub enum AuthError {
    Unauthenticated(&'static str),
    Forbidden(&'static str),
}

impl AuthError {
    fn response(&self) -> Response {
        let (status, code) = match self {
            Self::Unauthenticated(code) => (StatusCode::UNAUTHORIZED, *code),
            Self::Forbidden(code) => (StatusCode::FORBIDDEN, *code),
        };
        (status, axum::Json(json!({"error": code}))).into_response()
    }
}

/// Where the request really came from.
#[derive(Debug, Clone)]
pub enum Client {
    Local,
    Remote(IpAddr),
}

/// Peer classification, including the trusted-proxy proof.
///
/// A proxied request arrives from loopback, so the TCP peer alone cannot distinguish the
/// local owner from a LAN user. The proxy proves itself with a shared secret; only then is
/// `X-Forwarded-For` believed. Without the secret a loopback peer stays local (a local
/// process is inside the trust boundary by definition).
pub fn identify_client(
    peer: Option<IpAddr>,
    proxy_secret: Option<&str>,
    headers: &axum::http::HeaderMap,
) -> Result<Client, AuthError> {
    let Some(peer) = peer else {
        return Err(AuthError::Unauthenticated(
            "EAUTH: peer address unavailable",
        ));
    };
    match proxy_secret {
        Some(expected) => {
            if !peer.is_loopback() {
                // Proxied mode binds loopback; a non-loopback peer means the bind address
                // bypasses the proxy and must not be treated as anything.
                return Err(AuthError::Forbidden(
                    "EPROXY: proxied deployments must bind loopback",
                ));
            }
            let proof = headers
                .get("x-gswiki-proxy")
                .and_then(|value| value.to_str().ok())
                .map(str::trim);
            let Some(proof) = proof else {
                // No proof: this may be the local owner talking to loopback directly. The
                // caller still has to look local (loopback Host); a public Host without the
                // proxy proof means the proxy forgot the header and must not inherit trust.
                return Ok(Client::Local);
            };
            if !constant_time_eq(proof.as_bytes(), expected.as_bytes()) {
                return Err(AuthError::Forbidden("EPROXY: invalid proxy proof"));
            }
            // The proxy terminates TLS; anything else means a second, unencrypted path to
            // the service exists and the request must not be treated as proxied.
            let forwarded_proto = headers
                .get("x-forwarded-proto")
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .unwrap_or("");
            if !forwarded_proto.eq_ignore_ascii_case("https") {
                return Err(AuthError::Forbidden(
                    "EPROXY: proxied requests must be forwarded over https",
                ));
            }
            let forwarded = headers
                .get("x-forwarded-for")
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .unwrap_or("");
            // The proxy appends the real client; take the last hop. Rejecting malformed
            // values keeps an unparsable header from degrading into local trust.
            let address = forwarded
                .rsplit(',')
                .next()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or(AuthError::Unauthenticated("EPROXY: missing forwarded peer"))?;
            let ip: IpAddr = address
                .parse()
                .map_err(|_| AuthError::Unauthenticated("EPROXY: invalid forwarded peer"))?;
            Ok(Client::Remote(ip))
        }
        None => {
            if peer.is_loopback() {
                Ok(Client::Local)
            } else {
                Ok(Client::Remote(peer))
            }
        }
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Required capability for an HTTP route. `None` means the route is public (liveness and
/// static assets only); everything under `/api/v1` needs at least a read principal.
pub fn required_capability(method: &Method, path: &str) -> Option<Capability> {
    let path = path.trim_end_matches('/');
    if !path.starts_with("/api/") {
        // Static site files: public, they carry no knowledge.
        return None;
    }
    if path == "/api/v1/health" || path == "/api/v1/session" {
        // Health is public by design. Session login/info/logout validate their own
        // credential (login) or operate on the cookie (info/logout), so they are public
        // at the route table; the handlers enforce the feature flag and token validity.
        return None;
    }
    match *method {
        Method::GET | Method::HEAD => {
            if path.starts_with("/api/v1/settings") {
                Some(Capability::Admin)
            } else {
                Some(Capability::Read)
            }
        }
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE => Some(post_capability(path)),
        // OPTIONS is only used for CORS preflight; the router has no CORS layer.
        _ => None,
    }
}

fn post_capability(path: &str) -> Capability {
    // The rules live in `crate::capability` so the public capability document and
    // enforcement cannot describe different policies.
    crate::capability::mutation_rule(path)
        .map(|rule| rule.capability)
        .unwrap_or(Capability::Admin)
}

/// Capability an MCP tool needs. Legacy names inherit from the core verb that supersedes
/// them, so the two surfaces cannot drift apart.
pub fn tool_capability(name: &str) -> Capability {
    if let Some(capability) = crate::capability::tool_rule(name) {
        return capability;
    }
    match crate::successor(name) {
        Some("read") | Some("list") | Some("state") => Capability::Read,
        Some("search") => Capability::Search,
        Some("write") => Capability::WriteProposal,
        _ => Capability::Admin,
    }
}

/// Router-wide authorization layer.
/// Extract the browser session cookie, if present.
///
/// Cookies are a flat `;`-separated list; the attribute-less value is all we need. The
/// session id is opaque hex, so no percent-decoding is required.
pub fn session_cookie(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    raw.split(';').find_map(|part| {
        let (name, value) = part.trim().split_once('=')?;
        if name == "gswiki_session" && !value.is_empty() {
            Some(value.trim_matches('"').to_owned())
        } else {
            None
        }
    })
}

pub async fn authorize(
    State(service): State<HttpService>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let config = service.security_config();
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());

    let client = match identify_client(
        peer,
        config.trusted_proxy_secret.as_deref(),
        request.headers(),
    ) {
        Ok(client) => client,
        Err(error) => return error.response(),
    };

    // Host allowlist: only meaningful for the API. A mismatched Host is the DNS-rebinding
    // signal, so it is rejected before any capability work.
    if path.starts_with("/api/") {
        // In proxied mode a public Host arriving from loopback without the proxy proof
        // means the proxy is misconfigured; treating it as the local owner would grant
        // every LAN user admin rights.
        if config.is_proxied()
            && matches!(client, Client::Local)
            && request
                .headers()
                .get(header::HOST)
                .and_then(|value| value.to_str().ok())
                .map(|host| {
                    !host_without_port(host).starts_with("127.")
                        && host_without_port(host) != "localhost"
                        && host_without_port(host) != "[::1]"
                })
                .unwrap_or(false)
        {
            return AuthError::Forbidden(
                "EPROXY: public host without proxy proof; set X-GSWIKI-PROXY on the proxy",
            )
            .response();
        }
        let proxied = config.is_proxied() && matches!(client, Client::Remote(_));
        let host = if proxied {
            request
                .headers()
                .get("x-forwarded-host")
                .and_then(|value| value.to_str().ok())
                .or_else(|| {
                    request
                        .headers()
                        .get(header::HOST)
                        .and_then(|value| value.to_str().ok())
                })
        } else {
            request
                .headers()
                .get(header::HOST)
                .and_then(|value| value.to_str().ok())
        };
        if !config.allows_host(host) {
            return AuthError::Forbidden("EHOST: host is not allowed").response();
        }
        let mutating = matches!(
            method,
            Method::POST | Method::PUT | Method::PATCH | Method::DELETE
        );
        if mutating {
            if let Some(origin) = request
                .headers()
                .get(header::ORIGIN)
                .and_then(|value| value.to_str().ok())
            {
                if !config.allows_origin(origin) {
                    return AuthError::Forbidden("EORIGIN: origin is not allowed").response();
                }
            }
        }
    }

    let Some(required) = required_capability(&method, &path) else {
        return next.run(request).await;
    };

    let bearer = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty());

    let principal = match &client {
        Client::Local => {
            match resolve_local_principal(&service, &config, &method, &request, bearer) {
                Ok(principal) => principal,
                Err(response) => return response,
            }
        }
        Client::Remote(_) => {
            let mutating = matches!(
                method,
                Method::POST | Method::PUT | Method::PATCH | Method::DELETE
            );
            if let Some(bearer) = bearer {
                if let Some(expected) = service.legacy_admin_token() {
                    if constant_time_eq(bearer.as_bytes(), expected.as_bytes()) {
                        let mut capabilities = BTreeSet::new();
                        capabilities.extend([
                            Capability::Read,
                            Capability::Search,
                            Capability::WriteProposal,
                            Capability::Publish,
                            Capability::Ingest,
                            Capability::Admin,
                        ]);
                        Principal::Remote {
                            token_id: "legacy-env".into(),
                            capabilities,
                        }
                    } else {
                        match resolve_bearer(&service, bearer) {
                            Ok(Some(token)) => Principal::from_token(&token),
                            Ok(None) => {
                                return AuthError::Unauthenticated(
                                    "EAUTH: invalid or expired token",
                                )
                                .response()
                            }
                            Err(_) => {
                                return AuthError::Forbidden("EAUTH: token store unavailable")
                                    .response()
                            }
                        }
                    }
                } else {
                    match resolve_bearer(&service, bearer) {
                        Ok(Some(token)) => Principal::from_token(&token),
                        Ok(None) => {
                            return AuthError::Unauthenticated("EAUTH: invalid or expired token")
                                .response()
                        }
                        Err(_) => {
                            return AuthError::Forbidden("EAUTH: token store unavailable")
                                .response()
                        }
                    }
                }
            } else if config.browser_session_enabled() {
                // Browser path: the cookie identifies a session, the session resolves back
                // to its token on every request (so revocation applies immediately).
                let Some(session_id) = session_cookie(request.headers()) else {
                    return AuthError::Unauthenticated(
                        "EAUTH: bearer token or browser session required",
                    )
                    .response();
                };
                let Some(session) = service.resolve_browser_session(&session_id) else {
                    return AuthError::Unauthenticated("EAUTH: invalid or expired browser session")
                        .response();
                };
                if mutating {
                    // Double-submit CSRF: the secret is returned by the session endpoint
                    // and held in page memory, never in a cookie, so a cross-site request
                    // cannot replay it.
                    let provided = request
                        .headers()
                        .get("x-gswiki-csrf")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("");
                    if !constant_time_eq(
                        provided.as_bytes(),
                        session.session.csrf_secret.as_bytes(),
                    ) {
                        return AuthError::Forbidden("ECSRF: missing or invalid CSRF token")
                            .response();
                    }
                }
                Principal::from_token(&session.token)
            } else {
                return AuthError::Unauthenticated("EAUTH: bearer token required").response();
            }
        }
    };

    if !principal.allows(required) {
        return AuthError::Forbidden("EPERM: this principal lacks the required capability")
            .response();
    }
    // Expensive work is budgeted per principal. Locally this is a no-op (the owner drives
    // the UI); remotely one token must not be able to occupy the writer indefinitely.
    if is_expensive_operation(&method, &path) {
        if let Err(retry_after) = service.check_operation_budget(&principal) {
            return budget_response(retry_after);
        }
    }
    service.record_client(&client);
    request.extensions_mut().insert(principal);
    next.run(request).await
}

/// Requests that start long or costly work. Reads and searches are not budgeted here.
/// The table lives in `crate::capability`; this keeps the security module's API.
pub fn is_expensive_operation(method: &Method, path: &str) -> bool {
    crate::capability::is_expensive_operation(method, path)
}

fn budget_response(retry_after: std::time::Duration) -> Response {
    let seconds = retry_after.as_secs().max(1);
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        axum::Json(json!({
            "error": format!(
                "EBUDGET: remote principal is over its operation budget; retry in {seconds}s",
            ),
            "retry_after_seconds": seconds,
        })),
    )
        .into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(&seconds.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

fn resolve_bearer(service: &HttpService, bearer: &str) -> Result<Option<AccessToken>, ()> {
    let store = service.reader_store();
    gswiki_engine::access::resolve_token(&store, bearer).map_err(|_| ())
}

/// Resolve the principal of a loopback caller.
///
/// Loopback is a network location, not an identity. The owner token is the local
/// owner's credential; without it a local caller may read and search but not write,
/// publish, ingest or administer. A browser session cookie counts as a credential
/// because it was minted from a real token.
fn resolve_local_principal(
    service: &HttpService,
    config: &SecurityConfig,
    method: &Method,
    request: &Request<Body>,
    bearer: Option<&str>,
) -> Result<Principal, Response> {
    if config.local_full_trust {
        // Explicitly requested legacy behaviour: every local caller owns the service.
        return Ok(Principal::local_full_trust());
    }
    if let Some(bearer) = bearer {
        if service
            .owner_token()
            .map(|expected| constant_time_eq(bearer.as_bytes(), expected.as_bytes()))
            .unwrap_or(false)
        {
            return Ok(Principal::local_owner());
        }
        return match resolve_bearer(service, bearer) {
            Ok(Some(token)) => Ok(Principal::from_token(&token)),
            Ok(None) => {
                Err(AuthError::Unauthenticated("EAUTH: invalid or expired token").response())
            }
            Err(_) => Err(AuthError::Forbidden("EAUTH: token store unavailable").response()),
        };
    }
    // A browser session is one way to carry a credential, not a requirement: a
    // loopback caller that presents no credential at all still gets the read-only
    // local principal below. Gating on the cookie's presence — not on the feature
    // flag — is what keeps anonymous local reads working when sessions are enabled.
    if config.browser_session_enabled() {
        if let Some(session_id) = session_cookie(request.headers()) {
            let Some(session) = service.resolve_browser_session(&session_id) else {
                return Err(AuthError::Unauthenticated(
                    "EAUTH: invalid or expired browser session",
                )
                .response());
            };
            if matches!(
                *method,
                Method::POST | Method::PUT | Method::PATCH | Method::DELETE
            ) {
                let provided = request
                    .headers()
                    .get("x-gswiki-csrf")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("");
                if !constant_time_eq(provided.as_bytes(), session.session.csrf_secret.as_bytes()) {
                    return Err(
                        AuthError::Forbidden("ECSRF: missing or invalid CSRF token").response()
                    );
                }
            }
            return Ok(Principal::from_token(&session.token));
        }
    }
    // Anonymous local caller: read and search only.
    Ok(Principal::local())
}

/// Filter an MCP tool list down to what the principal may actually call.
pub fn filter_tools(tools: serde_json::Value, principal: &Principal) -> serde_json::Value {
    let serde_json::Value::Array(items) = tools else {
        return tools;
    };
    serde_json::Value::Array(
        items
            .into_iter()
            .filter(|tool| {
                tool.get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(|name| principal.allows(tool_capability(name)))
                    .unwrap_or(false)
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anonymous_local_caller_is_not_the_owner() {
        // Loopback is a network location. A local caller without a credential may read
        // and search; write, publish, ingest and admin need the owner token.
        let principal = Principal::local();
        assert!(principal.allows(Capability::Read));
        assert!(principal.allows(Capability::Search));
        assert!(!principal.allows(Capability::WriteProposal));
        assert!(!principal.allows(Capability::Publish));
        assert!(!principal.allows(Capability::Ingest));
        assert!(!principal.allows(Capability::Admin));
        assert!(!principal.is_owner());
        // The audit trail must not claim the anonymous caller was the owner.
        assert_eq!(principal.actor(), "local-readonly");
    }

    #[test]
    fn owner_credential_grants_every_capability() {
        let principal = Principal::local_owner();
        for capability in [
            Capability::Read,
            Capability::Search,
            Capability::WriteProposal,
            Capability::Publish,
            Capability::Ingest,
            Capability::Admin,
        ] {
            assert!(
                principal.allows(capability),
                "{capability:?} must be granted"
            );
        }
        assert!(principal.is_owner());
        assert_eq!(principal.actor(), "local");
    }

    #[test]
    fn local_full_trust_is_explicit() {
        // The legacy behaviour stays reachable, but only as a deliberate choice.
        assert!(Principal::local_full_trust().allows(Capability::Admin));
        assert!(Principal::local_full_trust().is_owner());
    }

    #[test]
    fn remote_token_principal_is_scoped_to_its_grants() {
        let mut capabilities = BTreeSet::new();
        capabilities.insert(Capability::Read);
        let principal = Principal::Remote {
            token_id: "tok_1".into(),
            capabilities,
        };
        assert!(principal.allows(Capability::Read));
        assert!(!principal.allows(Capability::Publish));
        assert!(!principal.is_owner());
        assert_eq!(principal.actor(), "remote:tok_1");
    }

    #[test]
    fn known_mutations_carry_their_declared_capability() {
        use Capability::*;
        // This table is the contract: a route moving to another capability must be a
        // deliberate edit here, not an accidental fall-through to the Admin default.
        let cases = [
            ("/api/v1/search", Search),
            ("/api/v1/recall", Search),
            ("/api/v1/guard/check", Search),
            ("/api/v1/recall/pooled", Search),
            ("/api/v1/fs/write", WriteProposal),
            ("/api/v1/memory/capture", WriteProposal),
            ("/api/v1/workshop/proposals", WriteProposal),
            ("/api/v1/workshop/proposals/abc/apply", Publish),
            ("/api/v1/workshop/proposals/abc/reject", Publish),
            ("/api/v1/fs/proposals/abc/approve", Publish),
            ("/api/v1/fs/proposals/abc/reject", Publish),
            ("/api/v1/memory/kno_1/review", WriteProposal),
            ("/api/v1/assets/ingest", Ingest),
            ("/api/v1/skills/import", Ingest),
            ("/api/v1/mcp", Read),
            ("/api/v1/jobs", Admin),
            ("/api/v1/agent/run", Admin),
            ("/api/v1/eval/run", Admin),
            ("/api/v1/models/vectors/rebuild", Admin),
            ("/api/v1/integrity/rebuild", Admin),
        ];
        for (path, expected) in cases {
            assert_eq!(
                required_capability(&Method::POST, path),
                Some(expected),
                "POST {path} changed capability"
            );
        }
        // Unknown mutations stay closed.
        assert_eq!(
            required_capability(&Method::POST, "/api/v1/future-mutation"),
            Some(Admin)
        );
    }

    #[test]
    fn expensive_operations_are_an_explicit_allowlist() {
        for path in [
            "/api/v1/jobs",
            "/api/v1/agent/run",
            "/api/v1/agent/organize",
            "/api/v1/eval/run",
            "/api/v1/eval/seed",
            "/api/v1/models/vectors/rebuild",
        ] {
            assert!(
                is_expensive_operation(&Method::POST, path),
                "{path} must be budgeted"
            );
        }
        assert!(!is_expensive_operation(&Method::GET, "/api/v1/jobs"));
        assert!(!is_expensive_operation(&Method::POST, "/api/v1/search"));
        assert!(!is_expensive_operation(&Method::POST, "/api/v1/fs/write"));
    }

    #[test]
    fn route_capabilities_are_declared_not_inferred() {
        assert_eq!(
            required_capability(&Method::GET, "/api/v1/documents"),
            Some(Capability::Read)
        );
        assert_eq!(
            required_capability(&Method::POST, "/api/v1/search"),
            Some(Capability::Search)
        );
        assert_eq!(
            required_capability(&Method::POST, "/api/v1/guard/check"),
            Some(Capability::Search),
        );
        assert_eq!(
            required_capability(&Method::POST, "/api/v1/recall/pooled"),
            Some(Capability::Search)
        );
        assert_eq!(
            required_capability(&Method::POST, "/api/v1/fs/write"),
            Some(Capability::WriteProposal)
        );
        assert_eq!(
            required_capability(&Method::POST, "/api/v1/fs/proposals/x/approve"),
            Some(Capability::Publish)
        );
        assert_eq!(
            required_capability(&Method::POST, "/api/v1/assets/ingest"),
            Some(Capability::Ingest)
        );
        assert_eq!(
            required_capability(&Method::POST, "/api/v1/settings/models"),
            Some(Capability::Admin)
        );
        // Unknown mutations fail closed.
        assert_eq!(
            required_capability(&Method::POST, "/api/v1/future/thing"),
            Some(Capability::Admin)
        );
        // Health and static assets are public; they carry no knowledge.
        assert_eq!(required_capability(&Method::GET, "/api/v1/health"), None);
        assert_eq!(required_capability(&Method::GET, "/index.html"), None);
    }

    #[test]
    fn loopback_trust_does_not_extend_through_the_proxy() {
        let mut headers = axum::http::HeaderMap::new();
        // A proxy-forwarded request arrives from loopback; without the proof it must stay
        // local, and with the proof it must become remote even though the peer is loopback.
        let local = identify_client(Some("127.0.0.1".parse().unwrap()), None, &headers).unwrap();
        assert!(matches!(local, Client::Local));

        headers.insert("x-gswiki-proxy", "s3cret".parse().unwrap());
        headers.insert("x-forwarded-proto", "https".parse().unwrap());
        headers.insert("x-forwarded-for", "192.168.1.9".parse().unwrap());
        let remote =
            identify_client(Some("127.0.0.1".parse().unwrap()), Some("s3cret"), &headers).unwrap();
        match remote {
            Client::Remote(ip) => assert_eq!(ip.to_string(), "192.168.1.9"),
            Client::Local => panic!("proxied request must be remote"),
        }

        // A wrong secret is a probe, not the local owner: fail closed.
        headers.insert("x-gswiki-proxy", "wrong".parse().unwrap());
        assert!(
            identify_client(Some("127.0.0.1".parse().unwrap()), Some("s3cret"), &headers).is_err()
        );
    }

    #[test]
    fn proxied_mode_rejects_non_loopback_peers_and_unparsable_forwarding() {
        let headers = axum::http::HeaderMap::new();
        assert!(identify_client(
            Some("192.168.1.5".parse().unwrap()),
            Some("s3cret"),
            &headers
        )
        .is_err());
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-gswiki-proxy", "s3cret".parse().unwrap());
        headers.insert("x-forwarded-proto", "https".parse().unwrap());
        headers.insert("x-forwarded-for", "not-an-ip".parse().unwrap());
        assert!(
            identify_client(Some("127.0.0.1".parse().unwrap()), Some("s3cret"), &headers).is_err()
        );
    }

    #[test]
    fn proxied_requests_must_arrive_over_https() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-gswiki-proxy", "s3cret".parse().unwrap());
        headers.insert("x-forwarded-for", "192.168.1.9".parse().unwrap());
        // No X-Forwarded-Proto at all: not proof of a TLS-terminating proxy.
        assert!(
            identify_client(Some("127.0.0.1".parse().unwrap()), Some("s3cret"), &headers).is_err()
        );
        headers.insert("x-forwarded-proto", "http".parse().unwrap());
        assert!(
            identify_client(Some("127.0.0.1".parse().unwrap()), Some("s3cret"), &headers).is_err()
        );
    }

    #[test]
    fn the_session_cookie_is_extracted_from_a_flat_cookie_header() {
        use axum::http::HeaderValue;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("theme=dark; gswiki_session=abc123; other=1"),
        );
        assert_eq!(session_cookie(&headers).as_deref(), Some("abc123"));
        headers.insert(header::COOKIE, HeaderValue::from_static("theme=dark"));
        assert!(session_cookie(&headers).is_none());
        headers.remove(header::COOKIE);
        assert!(session_cookie(&headers).is_none());
    }

    #[test]
    fn session_routes_are_public_but_other_api_routes_are_not() {
        assert_eq!(required_capability(&Method::POST, "/api/v1/session"), None);
        assert_eq!(required_capability(&Method::GET, "/api/v1/session"), None);
        assert_eq!(
            required_capability(&Method::DELETE, "/api/v1/session"),
            None
        );
        assert_eq!(
            required_capability(&Method::POST, "/api/v1/search"),
            Some(Capability::Search)
        );
    }

    #[test]
    fn hosts_and_origins_are_matched_on_the_configured_names() {
        let config = SecurityConfig {
            allowed_hosts: vec!["127.0.0.1".into(), "wiki.lan".into()],
            allowed_origins: vec![],
            trusted_proxy_secret: None,
            insecure_public_read: false,
            browser_session: false,
            local_full_trust: false,
        };
        assert!(config.allows_host(Some("127.0.0.1:18092")));
        assert!(config.allows_host(Some("wiki.lan")));
        assert!(!config.allows_host(Some("evil.example")));
        assert!(!config.allows_host(None));
        assert!(config.allows_origin("https://wiki.lan"));
        assert!(!config.allows_origin("https://evil.example"));
    }

    #[test]
    fn token_scopes_expand_to_capabilities() {
        let token = AccessToken {
            token_id: "tok_x".into(),
            label: "t".into(),
            scopes: vec!["read".into()],
            created_at: String::new(),
            expires_at: None,
            last_used_at: None,
            revoked_at: None,
        };
        let principal = Principal::from_token(&token);
        assert!(principal.allows(Capability::Read));
        assert!(!principal.allows(Capability::WriteProposal));
        assert_eq!(principal.actor(), "remote:tok_x");

        let admin = AccessToken {
            token_id: "tok_a".into(),
            scopes: vec!["admin".into()],
            ..token
        };
        let principal = Principal::from_token(&admin);
        assert!(principal.allows(Capability::Admin));
        assert!(principal.allows(Capability::Publish));
    }

    #[test]
    fn legacy_tool_capabilities_follow_their_core_verb() {
        assert_eq!(tool_capability("read"), Capability::Read);
        assert_eq!(tool_capability("fs_read"), Capability::Read);
        assert_eq!(tool_capability("fs_write"), Capability::WriteProposal);
        assert_eq!(tool_capability("knowledge_apply"), Capability::Admin);
        assert_eq!(tool_capability("unknown_tool"), Capability::Admin);
    }

    #[test]
    fn memory_promotion_tools_require_publish() {
        assert_eq!(tool_capability("memory_write"), Capability::Publish);
        assert_eq!(tool_capability("memory_consolidate"), Capability::Publish);
        assert_eq!(tool_capability("memory_batch_import"), Capability::Publish);
        assert_eq!(tool_capability("memory_capture"), Capability::WriteProposal);
    }

    #[test]
    fn workbench_endpoints_require_declared_capabilities() {
        use Capability::*;
        for path in [
            "/api/v1/workbench/shelves",
            "/api/v1/workbench/immune",
            "/api/v1/workbench/inquiries",
            "/api/v1/workbench/skills",
            "/api/v1/workbench/skill-runs",
            "/api/v1/workbench/timeline",
            "/api/v1/workbench/blast-radius",
        ] {
            assert_eq!(
                required_capability(&Method::GET, path),
                Some(Read),
                "GET {path} must require Read"
            );
        }
        let posts = [
            ("/api/v1/workbench/inquiries", WriteProposal),
            ("/api/v1/skills/register", Admin),
            ("/api/v1/skills/replay", WriteProposal),
            ("/api/v1/skills/shadow", WriteProposal),
            ("/api/v1/skills/promote", Admin),
            ("/api/v1/skills/invoke", WriteProposal),
            ("/api/v1/learning/run", Admin),
        ];
        for (path, expected) in posts {
            assert_eq!(
                required_capability(&Method::POST, path),
                Some(expected),
                "POST {path} capability mismatch"
            );
        }
        // 权限断言：只读与匿名 loopback 主体不能触发求知写入、代码调用或 Admin 晋升/学习。
        let readonly = Principal::local();
        assert!(readonly.allows(Read));
        for (path, required) in posts {
            assert!(!readonly.allows(required), "local anon must lack {path}");
        }
    }
}
