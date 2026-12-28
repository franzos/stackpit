//! User row helpers: composite key (iss, sub) for OIDC identity.
//! Email/name refreshed on every login (JIT); admin_token is a separate privilege path.

use anyhow::Result;
use sqlx::Row;

use crate::db::{sql, DbPool};

use super::types::{Page, PagedResult};

#[derive(Debug, Clone)]
pub struct UserRow {
    pub user_id: i64,
    #[allow(dead_code)]
    pub iss: String,
    #[allow(dead_code)]
    pub sub: String,
    #[allow(dead_code)]
    pub email: Option<String>,
    #[allow(dead_code)]
    pub name: Option<String>,
}

/// Look up a user by their OIDC `(iss, sub)` pair. Returns `None` if not
/// provisioned. Both halves of the key must come from verified id_token
/// claims; never pass client-supplied values here.
pub async fn find_by_iss_sub(pool: &DbPool, iss: &str, sub: &str) -> Result<Option<UserRow>> {
    let row = sqlx::query(sql!(
        "SELECT user_id, iss, sub, email, name FROM users WHERE iss = ?1 AND sub = ?2"
    ))
    .bind(iss)
    .bind(sub)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(|r| UserRow {
        user_id: r.get("user_id"),
        iss: r.get("iss"),
        sub: r.get("sub"),
        email: r.get("email"),
        name: r.get("name"),
    }))
}

/// Upsert by `(iss, sub)`. Pass `Some(addr)` only when `email_verified=true`;
/// `None` keeps a stored email, and likewise a stored name. Email is unique
/// when non-NULL; conflicts bubble up so the caller refuses the login.
pub async fn upsert_from_oidc(
    pool: &DbPool,
    iss: &str,
    sub: &str,
    verified_email: Option<&str>,
    name: Option<&str>,
) -> Result<UserRow> {
    let now = chrono::Utc::now().timestamp();

    // Atomic upsert: collapses the find-then-insert race on concurrent first logins.
    sqlx::query(sql!(
        "INSERT INTO users (iss, sub, email, name, last_seen) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT (iss, sub) DO UPDATE SET \
             email = COALESCE(excluded.email, users.email), \
             name = COALESCE(excluded.name, users.name), \
             last_seen = excluded.last_seen"
    ))
    .bind(iss)
    .bind(sub)
    .bind(verified_email)
    .bind(name)
    .bind(now)
    .execute(pool)
    .await?;

    // Round-trip the user_id to avoid SQLite/Postgres LAST_INSERT_ROWID divergence.
    let row = find_by_iss_sub(pool, iss, sub)
        .await?
        .ok_or_else(|| anyhow::anyhow!("user disappeared between upsert and read"))?;
    Ok(row)
}

/// Persist the resolved OIDC `locale` claim. `None` writes NULL (clears any
/// stale value). Dialect handling is via `sql!`, same as the rest of this file.
pub async fn set_preferred_language(
    pool: &DbPool,
    user_id: i64,
    value: Option<&str>,
) -> Result<()> {
    sqlx::query(sql!(
        "UPDATE users SET preferred_language = ?1 WHERE user_id = ?2"
    ))
    .bind(value)
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Seed `preferred_language` from an OIDC `locale` claim, first-write-wins: the
/// `WHERE ... preferred_language IS NULL` guard makes this a no-op once the user
/// has an explicit choice, so a claim sent on every login never clobbers it.
/// Atomic (no read-modify-write race).
pub async fn set_preferred_language_if_unset(
    pool: &DbPool,
    user_id: i64,
    value: &str,
) -> Result<()> {
    sqlx::query(sql!(
        "UPDATE users SET preferred_language = ?1 WHERE user_id = ?2 AND preferred_language IS NULL"
    ))
    .bind(value)
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Read the persisted `preferred_language` (nullable). `None` when the user is
/// absent or the column is NULL. Used by the locale ladder's persisted step.
pub async fn get_preferred_language(pool: &DbPool, user_id: i64) -> Result<Option<String>> {
    let row = sqlx::query(sql!(
        "SELECT preferred_language FROM users WHERE user_id = ?1"
    ))
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|r| r.get::<Option<String>, _>("preferred_language")))
}

#[derive(Debug, Clone)]
pub struct UserListItem {
    pub user_id: i64,
    pub iss: String,
    pub sub: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub last_seen: Option<i64>,
}

/// Ordered by `user_id`: NULL `last_seen` sorts differently per backend.
pub async fn list_users(pool: &DbPool, page: &Page) -> Result<PagedResult<UserListItem>> {
    let total: i64 = sqlx::query(sql!("SELECT COUNT(*) FROM users"))
        .fetch_one(pool)
        .await?
        .get::<i64, _>(0);

    let rows = sqlx::query(sql!(
        "SELECT user_id, iss, sub, email, name, last_seen FROM users \
         ORDER BY user_id DESC LIMIT ?1 OFFSET ?2"
    ))
    .bind(page.limit as i64)
    .bind(page.offset as i64)
    .fetch_all(pool)
    .await?;

    let items = rows
        .iter()
        .map(|r| UserListItem {
            user_id: r.get("user_id"),
            iss: r.get("iss"),
            sub: r.get("sub"),
            email: r.get("email"),
            name: r.get("name"),
            last_seen: r.get("last_seen"),
        })
        .collect();

    Ok(PagedResult::from_page(items, total, page))
}

/// Returns true when a row changed.
pub async fn clear_email(pool: &DbPool, user_id: i64) -> Result<bool> {
    let res = sqlx::query(sql!(
        "UPDATE users SET email = NULL WHERE user_id = ?1 AND email IS NOT NULL"
    ))
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

pub async fn clear_profile(pool: &DbPool, user_id: i64) -> Result<()> {
    sqlx::query(sql!(
        "UPDATE users SET email = NULL, name = NULL WHERE user_id = ?1"
    ))
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn preferred_language_round_trips() {
        let pool = crate::db::open_test_pool().await;
        let user = upsert_from_oidc(&pool, "https://idp", "sub-lang", None, None)
            .await
            .unwrap();

        // Fresh row defaults to NULL.
        assert_eq!(
            get_preferred_language(&pool, user.user_id).await.unwrap(),
            None
        );

        set_preferred_language(&pool, user.user_id, Some("de"))
            .await
            .unwrap();
        assert_eq!(
            get_preferred_language(&pool, user.user_id).await.unwrap(),
            Some("de".to_string())
        );

        // None clears the stored value back to NULL.
        set_preferred_language(&pool, user.user_id, None)
            .await
            .unwrap();
        assert_eq!(
            get_preferred_language(&pool, user.user_id).await.unwrap(),
            None
        );

        // Absent user reads as None, not an error.
        assert_eq!(get_preferred_language(&pool, 999_999).await.unwrap(), None);
    }

    #[tokio::test]
    async fn name_survives_an_upsert_without_one() {
        let pool = crate::db::open_test_pool().await;
        let upsert = |name| upsert_from_oidc(&pool, "https://idp", "sub-name", None, name);

        upsert(Some("Alice")).await.unwrap();
        assert_eq!(upsert(None).await.unwrap().name.as_deref(), Some("Alice"));
        assert_eq!(
            upsert(Some("Alice B")).await.unwrap().name.as_deref(),
            Some("Alice B")
        );
    }

    #[tokio::test]
    async fn list_users_pages_newest_first() {
        let pool = crate::db::open_test_pool().await;
        let mut ids = Vec::new();
        for sub in ["sub-1", "sub-2", "sub-3"] {
            let u = upsert_from_oidc(&pool, "https://idp", sub, None, None)
                .await
                .unwrap();
            ids.push(u.user_id);
        }

        let page = Page::new(Some(1), Some(1));
        let res = list_users(&pool, &page).await.unwrap();
        assert_eq!(res.total, 3);
        assert_eq!(res.items.len(), 1);
        assert_eq!(res.items[0].user_id, ids[1]);
        assert_eq!(res.items[0].sub, "sub-2");
        assert!(res.items[0].last_seen.is_some());
        assert!(res.has_prev());
        assert!(res.has_next());
    }

    #[tokio::test]
    async fn clear_email_nulls_address_and_keeps_identity() {
        let pool = crate::db::open_test_pool().await;
        let user = upsert_from_oidc(&pool, "https://idp", "sub-clear", Some("c@x"), None)
            .await
            .unwrap();

        assert!(clear_email(&pool, user.user_id).await.unwrap());
        let after = find_by_iss_sub(&pool, "https://idp", "sub-clear")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.user_id, user.user_id);
        assert_eq!(after.email, None);

        assert!(!clear_email(&pool, user.user_id).await.unwrap());
        assert!(!clear_email(&pool, 999_999).await.unwrap());
    }

    #[tokio::test]
    async fn clear_email_frees_address_for_new_identity() {
        let pool = crate::db::open_test_pool().await;
        let a = upsert_from_oidc(&pool, "https://idp", "sub-a", Some("a@x"), None)
            .await
            .unwrap();

        assert!(
            upsert_from_oidc(&pool, "https://idp", "sub-b", Some("a@x"), None)
                .await
                .is_err()
        );

        assert!(clear_email(&pool, a.user_id).await.unwrap());
        let b = upsert_from_oidc(&pool, "https://idp", "sub-b", Some("a@x"), None)
            .await
            .unwrap();
        assert_eq!(b.email.as_deref(), Some("a@x"));
        assert_ne!(b.user_id, a.user_id);
    }

    #[tokio::test]
    async fn set_preferred_language_if_unset_is_first_write_wins() {
        let pool = crate::db::open_test_pool().await;
        let user = upsert_from_oidc(&pool, "https://idp", "sub-seed", None, None)
            .await
            .unwrap();

        // NULL pref: the claim seeds it.
        set_preferred_language_if_unset(&pool, user.user_id, "de")
            .await
            .unwrap();
        assert_eq!(
            get_preferred_language(&pool, user.user_id).await.unwrap(),
            Some("de".to_string())
        );

        // Non-NULL pref: a later claim must not overwrite the user's choice.
        set_preferred_language_if_unset(&pool, user.user_id, "en")
            .await
            .unwrap();
        assert_eq!(
            get_preferred_language(&pool, user.user_id).await.unwrap(),
            Some("de".to_string())
        );
    }
}
