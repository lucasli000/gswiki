//! Capability tokens: the credential store behind the trust boundary.
//!
//! A token is a bearer secret with an explicit scope set. Only its hash is stored, so a
//! database leak does not leak credentials; the plaintext is printed once at creation.
//! Scope expansion (`admin` implies everything) happens in the policy layer, not here:
//! this module stores what an operator asked for, the adapter decides what it means.

use crate::{EngineError, Result, Store};
use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use sha2::Digest;

/// Scopes an operator may grant. `admin` implies every other scope.
pub const SCOPES: &[&str] = &[
    "read",
    "search",
    "write-proposal",
    "publish",
    "ingest",
    "admin",
];

/// Longest accepted token lifetime, to keep a leaked token from being eternal.
const MAX_TOKEN_DAYS: i64 = 3650;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccessToken {
    pub token_id: String,
    pub label: String,
    pub scopes: Vec<String>,
    pub created_at: String,
    pub expires_at: Option<String>,
    pub last_used_at: Option<String>,
    pub revoked_at: Option<String>,
}

impl AccessToken {
    pub fn is_revoked(&self) -> bool {
        self.revoked_at.is_some()
    }

    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at
            .as_deref()
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            .map(|expires| expires.with_timezone(&Utc) <= now)
            .unwrap_or(false)
    }

    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let scopes: String = row.get(2)?;
        Ok(Self {
            token_id: row.get(0)?,
            label: row.get(1)?,
            scopes: serde_json::from_str(&scopes).unwrap_or_default(),
            created_at: row.get(3)?,
            expires_at: row.get(4)?,
            last_used_at: row.get(5)?,
            revoked_at: row.get(6)?,
        })
    }
}

/// Normalise and validate a requested scope list.
fn normalize_scopes(scopes: &[String]) -> Result<Vec<String>> {
    let mut normalized = Vec::new();
    for scope in scopes {
        let scope = scope.trim().to_ascii_lowercase();
        if scope.is_empty() {
            continue;
        }
        if !SCOPES.contains(&scope.as_str()) {
            return Err(EngineError::InvalidData(format!(
                "unknown scope {scope}; allowed: {}",
                SCOPES.join(", ")
            )));
        }
        if !normalized.contains(&scope) {
            normalized.push(scope);
        }
    }
    if normalized.is_empty() {
        return Err(EngineError::InvalidData(
            "at least one scope is required".into(),
        ));
    }
    Ok(normalized)
}

fn hash_token(plaintext: &str) -> String {
    hex::encode(sha2::Sha256::digest(plaintext.as_bytes()))
}

/// Create a token. Returns the stored record and the plaintext, which is shown once.
pub fn create_token(
    store: &Store,
    label: &str,
    scopes: &[String],
    expires_in_days: Option<i64>,
) -> Result<(AccessToken, String)> {
    let label = label.trim();
    if label.is_empty() {
        return Err(EngineError::InvalidData("token label is required".into()));
    }
    let scopes = normalize_scopes(scopes)?;
    if let Some(days) = expires_in_days {
        if days <= 0 || days > MAX_TOKEN_DAYS {
            return Err(EngineError::InvalidData(format!(
                "expires_in_days must be between 1 and {MAX_TOKEN_DAYS}"
            )));
        }
    }
    let now = Utc::now();
    let token_id = format!("tok_{}", &uuid::Uuid::new_v4().simple().to_string()[..16]);
    let plaintext = format!(
        "gswik_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let expires_at = expires_in_days.map(|days| (now + Duration::days(days)).to_rfc3339());
    store.connection().execute(
        "INSERT INTO access_token(token_id,label,token_hash,scopes,created_at,expires_at)
         VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            token_id,
            label,
            hash_token(&plaintext),
            serde_json::to_string(&scopes)?,
            now.to_rfc3339(),
            expires_at
        ],
    )?;
    let record = load_token(store, &token_id)?;
    Ok((record, plaintext))
}

/// Label of the local owner token.
pub const OWNER_TOKEN_LABEL: &str = "owner-local";
/// File inside the data root that holds the owner token plaintext.
pub const OWNER_TOKEN_FILE: &str = "owner.token";

/// Ensure a local owner token exists and return its plaintext.
///
/// A local owner token is the credential a *local* caller presents to obtain write
/// and administrative capabilities. Without it, an anonymous loopback request would
/// have to be treated as the owner, which makes every other account on the machine an
/// administrator of the knowledge base.
///
/// The plaintext lives in `<root>/owner.token` with owner-only permissions: the
/// database stores only a hash, so without the file the token would be unrecoverable.
/// The file is the source of truth; a stale token row left behind by a deleted file is
/// revoked so the store does not accumulate unusable owner tokens.
pub fn ensure_owner_token(store: &Store, root: &std::path::Path) -> Result<String> {
    let path = root.join(OWNER_TOKEN_FILE);
    if let Ok(plaintext) = std::fs::read_to_string(&path) {
        let plaintext = plaintext.trim().to_owned();
        if !plaintext.is_empty() {
            if let Ok(Some(token)) = resolve_token(store, &plaintext) {
                if !token.is_revoked() && !token.is_expired(Utc::now()) {
                    return Ok(plaintext);
                }
            }
            // The stored token is gone or revoked; fall through and mint a new one.
        }
    }

    // Revoke every previous owner token so exactly one can ever be valid.
    for token in list_tokens(store)? {
        if token.label == OWNER_TOKEN_LABEL && token.revoked_at.is_none() {
            let _ = revoke_token(store, &token.token_id);
        }
    }

    let (_record, plaintext) = create_token(store, OWNER_TOKEN_LABEL, &["admin".to_owned()], None)?;
    write_secret_file(&path, &plaintext)?;
    Ok(plaintext)
}

/// Read the owner token plaintext from the data root, if one was minted.
pub fn read_owner_token(root: &std::path::Path) -> Option<String> {
    let path = root.join(OWNER_TOKEN_FILE);
    let plaintext = std::fs::read_to_string(&path).ok()?;
    let trimmed = plaintext.trim().to_owned();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// Write a secret to a file that only the owner can read.
#[cfg(unix)]
fn write_secret_file(path: &std::path::Path, secret: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(secret.as_bytes())?;
    file.write_all(b"\n")?;
    drop(file);
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn write_secret_file(path: &std::path::Path, secret: &str) -> Result<()> {
    std::fs::write(path, format!("{secret}\n"))?;
    Ok(())
}

pub fn load_token(store: &Store, token_id: &str) -> Result<AccessToken> {
    store
        .connection()
        .query_row(
            "SELECT token_id,label,scopes,created_at,expires_at,last_used_at,revoked_at
             FROM access_token WHERE token_id=?1",
            [token_id],
            AccessToken::from_row,
        )
        .optional()?
        .ok_or_else(|| EngineError::NotFound(format!("access token {token_id}")))
}

/// All tokens, newest first. Hashes never leave the database.
pub fn list_tokens(store: &Store) -> Result<Vec<AccessToken>> {
    let mut statement = store.connection().prepare(
        "SELECT token_id,label,scopes,created_at,expires_at,last_used_at,revoked_at
         FROM access_token ORDER BY created_at DESC",
    )?;
    let rows = statement.query_map([], AccessToken::from_row)?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Revoke a token. Idempotent: revoking twice keeps the first revocation timestamp.
pub fn revoke_token(store: &Store, token_id: &str) -> Result<AccessToken> {
    let existing = load_token(store, token_id)?;
    if existing.revoked_at.is_some() {
        return Ok(existing);
    }
    store.connection().execute(
        "UPDATE access_token SET revoked_at=?2 WHERE token_id=?1 AND revoked_at IS NULL",
        params![token_id, Utc::now().to_rfc3339()],
    )?;
    load_token(store, token_id)
}

/// Resolve a bearer secret. Revoked/expired tokens resolve to `None`; an unknown token
/// also resolves to `None` so the caller cannot distinguish "wrong" from "revoked".
///
/// `last_used_at` is refreshed at most hourly: every request writing would put the auth
/// path on the single writer for no security benefit.
pub fn resolve_token(store: &Store, plaintext: &str) -> Result<Option<AccessToken>> {
    let hash = hash_token(plaintext);
    let record = store
        .connection()
        .query_row(
            "SELECT token_id,label,scopes,created_at,expires_at,last_used_at,revoked_at
             FROM access_token WHERE token_hash=?1",
            [hash],
            AccessToken::from_row,
        )
        .optional()?;
    let Some(record) = record else {
        return Ok(None);
    };
    if record.is_revoked() || record.is_expired(Utc::now()) {
        return Ok(None);
    }
    let stale = record
        .last_used_at
        .as_deref()
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|last| Utc::now() - last.with_timezone(&Utc) > Duration::hours(1))
        .unwrap_or(true);
    if stale {
        // Best effort: a failed bookkeeping write must not fail authentication.
        let _ = store.connection().execute(
            "UPDATE access_token SET last_used_at=?2 WHERE token_id=?1",
            params![record.token_id, Utc::now().to_rfc3339()],
        );
    }
    Ok(Some(record))
}

/// Number of live tokens. The bind-safety check uses this before serving publicly.
pub fn live_token_count(store: &Store) -> Result<u64> {
    let count: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM access_token WHERE revoked_at IS NULL
           AND (expires_at IS NULL OR expires_at > ?1)",
        [Utc::now().to_rfc3339()],
        |row| row.get(0),
    )?;
    Ok(count.max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        (directory, store)
    }

    #[test]
    fn a_token_resolves_only_before_revocation() {
        let (_directory, store) = store();
        let (record, plaintext) = create_token(
            &store,
            "laptop",
            &["read".to_owned(), "search".to_owned()],
            None,
        )
        .unwrap();
        assert!(plaintext.starts_with("gswik_"));
        assert_eq!(
            resolve_token(&store, &plaintext).unwrap().unwrap().token_id,
            record.token_id
        );
        // The database never stores the plaintext.
        let stored: String = store
            .connection()
            .query_row("SELECT token_hash FROM access_token", [], |row| row.get(0))
            .unwrap();
        assert_ne!(stored, plaintext);
        assert!(!stored.contains(&plaintext));
        revoke_token(&store, &record.token_id).unwrap();
        assert!(resolve_token(&store, &plaintext).unwrap().is_none());
        // Revocation is idempotent.
        let again = revoke_token(&store, &record.token_id).unwrap();
        assert!(again.is_revoked());
    }

    #[test]
    fn scopes_are_validated_and_deduplicated() {
        let (_directory, store) = store();
        let error = create_token(&store, "x", &["root".to_owned()], None).unwrap_err();
        assert!(matches!(error, EngineError::InvalidData(_)));
        assert!(create_token(&store, "x", &["".to_owned()], None).is_err());
        let (record, _) = create_token(
            &store,
            "d",
            &["read".to_owned(), "Read".to_owned(), "search".to_owned()],
            None,
        )
        .unwrap();
        assert_eq!(record.scopes, vec!["read".to_owned(), "search".to_owned()]);
    }

    #[test]
    fn expired_tokens_do_not_resolve() {
        let (_directory, store) = store();
        let (record, plaintext) =
            create_token(&store, "short", &["read".to_owned()], Some(1)).unwrap();
        // Force the expiry into the past instead of sleeping a day.
        store
            .connection()
            .execute(
                "UPDATE access_token SET expires_at=?2 WHERE token_id=?1",
                params![
                    record.token_id,
                    (Utc::now() - Duration::days(1)).to_rfc3339()
                ],
            )
            .unwrap();
        assert!(resolve_token(&store, &plaintext).unwrap().is_none());
        assert_eq!(live_token_count(&store).unwrap(), 0);
    }

    #[test]
    fn unknown_tokens_resolve_to_none() {
        let (_directory, store) = store();
        assert!(resolve_token(&store, "gswik_nope").unwrap().is_none());
    }
}
