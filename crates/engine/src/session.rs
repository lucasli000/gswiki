//! Browser sessions: a bearer token exchanged for a short-lived HttpOnly cookie.
//!
//! The cookie value is an opaque session id; only its sha256 is stored, mirroring the
//! token store. A session never carries capabilities by itself: on every request it is
//! resolved back to its token, so revoking or expiring the token immediately invalidates
//! every browser session derived from it.
//!
//! Security properties:
//! - the raw session id is shown only in the Set-Cookie header and is never logged;
//! - `csrf_secret` is returned to the page in memory and must be sent as a header on
//!   cookie-authenticated mutations (double-submit style; it is not a cookie);
//! - sessions have an absolute TTL and an idle timeout.

use crate::{access, EngineError, Result, Store};
use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use sha2::Digest;

pub const DEFAULT_TTL_HOURS: i64 = 12;
pub const DEFAULT_IDLE_HOURS: i64 = 2;
const IDLE_TOUCH_SECONDS: i64 = 60;

#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub token_id: String,
    pub csrf_secret: String,
    pub created_at: String,
    pub expires_at: String,
    pub last_seen_at: String,
}

#[derive(Debug, Clone)]
pub struct ResolvedSession {
    pub session: SessionInfo,
    pub token: access::AccessToken,
}

fn hash_id(session_id: &str) -> String {
    hex::encode(sha2::Sha256::digest(session_id.as_bytes()))
}

fn random_secret() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn parse(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

/// Create a session for a token. Returns the plaintext session id (only time it leaves
/// the engine) and the stored metadata.
pub fn create(store: &Store, token_id: &str, ttl_hours: i64) -> Result<(String, SessionInfo)> {
    let session_id = random_secret();
    let csrf_secret = random_secret();
    let now = Utc::now();
    let expires_at = now + Duration::hours(ttl_hours.max(1));
    let info = SessionInfo {
        token_id: token_id.to_owned(),
        csrf_secret,
        created_at: now.to_rfc3339(),
        expires_at: expires_at.to_rfc3339(),
        last_seen_at: now.to_rfc3339(),
    };
    store.connection().execute(
        "INSERT INTO browser_session(
            id_hash, token_id, csrf_secret, created_at, expires_at, last_seen_at
         ) VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            hash_id(&session_id),
            info.token_id,
            info.csrf_secret,
            info.created_at,
            info.expires_at,
            info.last_seen_at
        ],
    )?;
    Ok((session_id, info))
}

/// Resolve a cookie value to a live session and its (unexpired, unrevoked) token.
pub fn resolve(
    store: &Store,
    session_id: &str,
    idle_hours: i64,
) -> Result<Option<ResolvedSession>> {
    let row: Option<(String, String, String, String, String)> = store
        .connection()
        .query_row(
            "SELECT token_id, csrf_secret, created_at, expires_at, last_seen_at
             FROM browser_session WHERE id_hash = ?1",
            [hash_id(session_id)],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((token_id, csrf_secret, created_at, expires_at, last_seen_at)) = row else {
        return Ok(None);
    };
    let now = Utc::now();
    let Some(expires_at) = parse(&expires_at) else {
        return Ok(None);
    };
    if now > expires_at {
        return Ok(None);
    }
    if let Some(last_seen) = parse(&last_seen_at) {
        if now > last_seen + Duration::hours(idle_hours.max(1)) {
            return Ok(None);
        }
    }
    let token = match access::load_token(store, &token_id) {
        Ok(token) => token,
        Err(_) => return Ok(None),
    };
    if token.is_revoked() || token.is_expired(now) {
        return Ok(None);
    }
    Ok(Some(ResolvedSession {
        session: SessionInfo {
            token_id,
            csrf_secret,
            created_at,
            expires_at: expires_at.to_rfc3339(),
            last_seen_at,
        },
        token,
    }))
}

/// Refresh `last_seen_at` if it is older than the touch window (avoids a write per request).
pub fn touch(store: &Store, session_id: &str) -> Result<bool> {
    let now = Utc::now();
    let changed = store.connection().execute(
        "UPDATE browser_session SET last_seen_at = ?2
         WHERE id_hash = ?1
           AND (julianday(?2) - julianday(last_seen_at)) * 86400 >= ?3",
        params![hash_id(session_id), now.to_rfc3339(), IDLE_TOUCH_SECONDS],
    )?;
    Ok(changed > 0)
}

pub fn delete(store: &Store, session_id: &str) -> Result<()> {
    store.connection().execute(
        "DELETE FROM browser_session WHERE id_hash = ?1",
        [hash_id(session_id)],
    )?;
    Ok(())
}

pub fn purge_expired(store: &Store) -> Result<u64> {
    let removed = store.connection().execute(
        "DELETE FROM browser_session WHERE expires_at < ?1",
        [Utc::now().to_rfc3339()],
    )?;
    Ok(removed as u64)
}

/// Whether a token may start a browser session: a token with no scopes is useless, and
/// `admin` implies everything, so only "has at least one scope" is checked here.
pub fn ensure_token_can_login(token: &access::AccessToken) -> Result<()> {
    if token.scopes.is_empty() {
        return Err(EngineError::InvalidState(
            "token has no scopes and cannot create a browser session".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        (directory, store)
    }

    fn token(store: &Store) -> access::AccessToken {
        access::create_token(store, "browser", &["read".to_owned()], Some(30))
            .unwrap()
            .0
    }

    #[test]
    fn a_session_resolves_to_its_token_then_stops_after_logout() {
        let (_directory, store) = store();
        let token = token(&store);
        let (session_id, info) = create(&store, &token.token_id, DEFAULT_TTL_HOURS).unwrap();
        let resolved = resolve(&store, &session_id, DEFAULT_IDLE_HOURS)
            .unwrap()
            .expect("fresh session resolves");
        assert_eq!(resolved.token.token_id, token.token_id);
        assert_eq!(resolved.session.csrf_secret, info.csrf_secret);
        delete(&store, &session_id).unwrap();
        assert!(resolve(&store, &session_id, DEFAULT_IDLE_HOURS)
            .unwrap()
            .is_none());
    }

    #[test]
    fn revoking_the_token_invalidates_the_session() {
        let (_directory, store) = store();
        let token = token(&store);
        let (session_id, _) = create(&store, &token.token_id, DEFAULT_TTL_HOURS).unwrap();
        access::revoke_token(&store, &token.token_id).unwrap();
        assert!(resolve(&store, &session_id, DEFAULT_IDLE_HOURS)
            .unwrap()
            .is_none());
    }

    #[test]
    fn expired_and_idle_sessions_do_not_resolve() {
        let (_directory, store) = store();
        let token = token(&store);
        let (session_id, _) = create(&store, &token.token_id, DEFAULT_TTL_HOURS).unwrap();
        // Absolute expiry.
        store
            .connection()
            .execute(
                "UPDATE browser_session SET expires_at = '2020-01-01T00:00:00Z' WHERE id_hash = ?1",
                [hash_id(&session_id)],
            )
            .unwrap();
        assert!(resolve(&store, &session_id, DEFAULT_IDLE_HOURS)
            .unwrap()
            .is_none());

        // Idle expiry on a fresh session.
        let (session_id, _) = create(&store, &token.token_id, DEFAULT_TTL_HOURS).unwrap();
        store
            .connection()
            .execute(
                "UPDATE browser_session SET last_seen_at = '2020-01-01T00:00:00Z' WHERE id_hash = ?1",
                [hash_id(&session_id)],
            )
            .unwrap();
        assert!(resolve(&store, &session_id, DEFAULT_IDLE_HOURS)
            .unwrap()
            .is_none());
    }

    #[test]
    fn purge_removes_only_expired_sessions() {
        let (_directory, store) = store();
        let token = token(&store);
        let (_live, _) = create(&store, &token.token_id, DEFAULT_TTL_HOURS).unwrap();
        let (dead, _) = create(&store, &token.token_id, DEFAULT_TTL_HOURS).unwrap();
        store
            .connection()
            .execute(
                "UPDATE browser_session SET expires_at = '2020-01-01T00:00:00Z' WHERE id_hash = ?1",
                [hash_id(&dead)],
            )
            .unwrap();
        assert_eq!(purge_expired(&store).unwrap(), 1);
    }

    #[test]
    fn only_the_session_hash_is_stored() {
        let (_directory, store) = store();
        let token = token(&store);
        let (session_id, _) = create(&store, &token.token_id, DEFAULT_TTL_HOURS).unwrap();
        let raw: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM browser_session WHERE id_hash = ?1",
                [&session_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(raw, 0, "the plaintext session id must not be stored");
    }
}
