//! 会话端点：登录、信息与登出。

use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct SessionLoginRequest {
    token: String,
}

/// Exchange a bearer token for a browser session cookie.
pub(super) async fn session_login(
    State(service): State<HttpService>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(request): Json<SessionLoginRequest>,
) -> axum::response::Response {
    if !service.session_enabled() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "browser session authentication is disabled"})),
        )
            .into_response();
    }
    let key = format!("session-login:{}", peer.ip());
    if let Err(retry_after) = service.session_login_allowed(&key) {
        let seconds = retry_after.as_secs().max(1);
        let mut response = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": "too many login attempts; retry later",
                "retry_after_seconds": seconds
            })),
        )
            .into_response();
        if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        return response;
    }
    match service.create_browser_session(&request.token) {
        Ok((session_id, info)) => {
            let secure = if service.cookie_secure(&headers) {
                "; Secure"
            } else {
                ""
            };
            let cookie = format!(
                "gswiki_session={session_id}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}{secure}",
                service.session_ttl_seconds()
            );
            let mut response = Json(json!({
                "authenticated": true,
                "token_id": info.token_id,
                "csrf_secret": info.csrf_secret,
                "expires_at": info.expires_at,
            }))
            .into_response();
            if let Ok(value) = HeaderValue::from_str(&cookie) {
                response.headers_mut().insert(header::SET_COOKIE, value);
            }
            response
        }
        Err(_) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "EAUTH: invalid or expired token"})),
        )
            .into_response(),
    }
}

/// Session metadata for restoring the CSRF secret after a page reload.
pub(super) async fn session_info(
    State(service): State<HttpService>,
    headers: HeaderMap,
) -> Json<Value> {
    if !service.session_enabled() {
        return Json(json!({"authenticated": false, "enabled": false}));
    }
    match crate::security::session_cookie(&headers)
        .and_then(|session_id| service.resolve_browser_session(&session_id))
    {
        Some(session) => Json(json!({
            "authenticated": true,
            "enabled": true,
            "token_id": session.session.token_id,
            "csrf_secret": session.session.csrf_secret,
            "expires_at": session.session.expires_at,
        })),
        None => Json(json!({"authenticated": false, "enabled": true})),
    }
}

pub(super) async fn session_logout(
    State(service): State<HttpService>,
    headers: HeaderMap,
) -> axum::response::Response {
    if let Some(session_id) = crate::security::session_cookie(&headers) {
        service.delete_browser_session(&session_id);
    }
    let mut response = Json(json!({"authenticated": false})).into_response();
    if let Ok(value) =
        HeaderValue::from_str("gswiki_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
    {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}
