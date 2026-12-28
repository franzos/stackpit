//! Removal of a user after the IdP deleted the account.

use anyhow::Result;

use crate::db::DbPool;
use crate::oidc::{grants, revocations};
use crate::queries::{orgs, users};

/// Every step can run again, so a repeated notice completes a purge that failed.
pub async fn purge_account(
    pool: &DbPool,
    iss: &str,
    sub: &str,
    revocation_ttl_secs: i64,
) -> Result<()> {
    // Written for an unknown subject too: its live MCP token would provision a user.
    let expires_at = chrono::Utc::now().timestamp() + revocation_ttl_secs;
    revocations::insert_sub(pool, iss, sub, expires_at).await?;
    grants::delete_by_sub(pool, iss, sub).await?;

    let Some(user) = users::find_by_iss_sub(pool, iss, sub).await? else {
        tracing::info!(sub, "deleted account has no user here");
        return Ok(());
    };

    for org in orgs::list_memberships(pool, user.user_id).await? {
        if org.is_personal {
            continue;
        }
        if orgs::remove_member_guarded(pool, user.user_id, org.org_id).await? == 0 {
            tracing::warn!(
                org_id = org.org_id,
                slug = %org.slug,
                user_id = user.user_id,
                "the only owner of this org deleted their account; the org needs a new owner"
            );
        }
    }
    orgs::delete_pending_invites_from(pool, user.user_id).await?;
    orgs::clear_accepted_invite_emails(pool, user.user_id).await?;
    users::clear_profile(pool, user.user_id).await?;
    tracing::info!(
        user_id = user.user_id,
        "account deleted at the IdP, user cleared"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sql;
    use crate::oidc::grants::NewGrant;
    use crate::orgs::Role;
    use crate::queries::orgs::{
        accept_invite, add_member, create_invite, create_native_org, ensure_personal_org,
        list_org_invites, list_org_members, AcceptInviteError,
    };
    use crate::queries::test_helpers::insert_test_event;
    use crate::queries::users::{upsert_from_oidc, UserRow};

    const ISS: &str = "https://id.example.com/hydra";
    const TTL: i64 = 14 * 24 * 3600;

    async fn user(pool: &DbPool, sub: &str, email: Option<&str>) -> UserRow {
        let user = upsert_from_oidc(pool, ISS, sub, email, Some("Name"))
            .await
            .unwrap();
        ensure_personal_org(pool, user.user_id).await.unwrap();
        user
    }

    async fn insert_grant(pool: &DbPool, user: &UserRow) {
        let enc = crate::util::crypto::SecretEncryptor::from_config_or_env(Some(
            &secrecy::SecretString::from("11".repeat(32)),
        ))
        .unwrap()
        .unwrap();
        grants::insert(
            pool,
            &enc,
            &NewGrant {
                user_id: user.user_id,
                iss: ISS,
                sub: &user.sub,
                sid: Some("sid"),
                access_token: "at",
                access_exp: chrono::Utc::now().timestamp() + 3600,
                refresh_token: Some("rt"),
                refresh_exp: None,
                id_token: "it",
                offline: false,
            },
        )
        .await
        .unwrap();
    }

    async fn insert_project(pool: &DbPool, project_id: i64, org_id: i64) {
        sqlx::query(sql!(
            "INSERT INTO projects (project_id, org_id) VALUES (?1, ?2)"
        ))
        .bind(project_id)
        .bind(org_id)
        .execute(pool)
        .await
        .unwrap();
        insert_test_event(
            pool,
            &format!("ev-{project_id}"),
            project_id,
            1,
            None,
            None,
            None,
        )
        .await;
    }

    /// Every row a purge could reach.
    async fn snapshot(pool: &DbPool) -> Vec<String> {
        let mut rows: Vec<String> = Vec::new();
        for query in [
            sql!("SELECT 'user ' || sub || ' ' || COALESCE(email, '-') || ' ' || COALESCE(name, '-') FROM users"),
            sql!("SELECT 'grant ' || sub FROM oidc_grants"),
            sql!("SELECT 'revoked ' || iss || ' ' || kind || ' ' || value FROM oidc_revocations"),
            sql!("SELECT 'org ' || slug FROM organizations WHERE NOT is_personal"),
            sql!("SELECT 'personal org of ' || u.sub FROM organizations o JOIN users u ON u.user_id = o.created_by WHERE o.is_personal"),
            sql!("SELECT 'member ' || u.sub || ' ' || CASE WHEN o.is_personal THEN 'personal' ELSE o.slug END || ' ' || m.role FROM organization_members m JOIN users u ON u.user_id = m.user_id JOIN organizations o ON o.org_id = m.org_id"),
            sql!("SELECT 'invite by ' || u.sub || ' ' || COALESCE(i.email, '-') FROM invites i JOIN users u ON u.user_id = i.created_by"),
            sql!("SELECT 'project ' || CAST(project_id AS TEXT) FROM projects"),
            sql!("SELECT 'event ' || event_id FROM events"),
        ] {
            rows.extend(
                sqlx::query_scalar::<_, String>(query)
                    .fetch_all(pool)
                    .await
                    .unwrap(),
            );
        }
        rows.sort();
        rows
    }

    #[tokio::test]
    async fn a_purge_clears_the_user_and_a_repeat_changes_nothing() {
        let pool = crate::db::open_test_pool().await;
        let alice = user(&pool, "alice", Some("alice@x")).await;
        let bob = user(&pool, "bob", Some("bob@x")).await;
        insert_grant(&pool, &alice).await;
        insert_grant(&pool, &bob).await;

        let personal = ensure_personal_org(&pool, alice.user_id).await.unwrap();
        let shared = create_native_org(&pool, alice.user_id, "shared", "Shared")
            .await
            .unwrap();
        add_member(&pool, bob.user_id, shared, Role::Owner)
            .await
            .unwrap();
        // Alice stays in this one as its only owner.
        let sole = create_native_org(&pool, alice.user_id, "sole", "Sole")
            .await
            .unwrap();
        for (org, email, by) in [
            (shared, "pending-shared@x", &alice),
            (sole, "pending-sole@x", &alice),
            (shared, "pending-bob@x", &bob),
        ] {
            create_invite(
                &pool,
                org,
                Role::Member,
                Some(email),
                Some(by.user_id),
                3600,
            )
            .await
            .unwrap();
        }
        let token = create_invite(&pool, sole, Role::Member, None, Some(alice.user_id), 3600)
            .await
            .unwrap();
        accept_invite(&pool, &token, bob.user_id, None)
            .await
            .unwrap();
        let from_bob = || {
            create_invite(
                &pool,
                shared,
                Role::Member,
                Some("alice@x"),
                Some(bob.user_id),
                3600,
            )
        };
        let accepted = from_bob().await.unwrap();
        accept_invite(&pool, &accepted, alice.user_id, Some("alice@x"))
            .await
            .unwrap();
        from_bob().await.unwrap();
        insert_project(&pool, 1, personal).await;
        insert_project(&pool, 2, shared).await;
        insert_project(&pool, 3, sole).await;

        purge_account(&pool, ISS, "alice", TTL).await.unwrap();
        let purged = snapshot(&pool).await;
        assert_eq!(
            purged,
            [
                "event ev-1",
                "event ev-2",
                "event ev-3",
                "grant bob",
                "invite by alice -",
                "invite by bob -",
                "invite by bob alice@x",
                "invite by bob pending-bob@x",
                "member alice personal owner",
                "member alice sole owner",
                "member bob personal owner",
                "member bob shared owner",
                "member bob sole member",
                "org __system__",
                "org shared",
                "org sole",
                "personal org of alice",
                "personal org of bob",
                "project 1",
                "project 2",
                "project 3",
                "revoked https://id.example.com/hydra sub alice",
                "user alice - -",
                "user bob bob@x Name",
            ]
        );

        purge_account(&pool, ISS, "alice", TTL).await.unwrap();
        assert_eq!(snapshot(&pool).await, purged);

        let invites = list_org_invites(&pool, shared).await.unwrap();
        assert!(invites
            .iter()
            .all(|i| i.email.is_some() != i.accepted_at.is_some()));
        assert!(matches!(
            accept_invite(&pool, &accepted, bob.user_id, None).await,
            Err(AcceptInviteError::AlreadyAccepted)
        ));

        let members = list_org_members(&pool, sole).await.unwrap();
        let left = members.iter().find(|m| m.user_id == alice.user_id).unwrap();
        assert_eq!((&left.email, &left.name), (&None, &None));
    }

    #[tokio::test]
    async fn the_same_address_signs_up_as_a_new_user() {
        let pool = crate::db::open_test_pool().await;
        let old = user(&pool, "old-sub", Some("alice@x")).await;
        create_native_org(&pool, old.user_id, "sole", "Sole")
            .await
            .unwrap();
        assert!(
            upsert_from_oidc(&pool, ISS, "new-sub", Some("alice@x"), None)
                .await
                .is_err(),
            "the address is taken while the old user holds it"
        );

        purge_account(&pool, ISS, "old-sub", TTL).await.unwrap();
        let new = upsert_from_oidc(&pool, ISS, "new-sub", Some("alice@x"), None)
            .await
            .unwrap();
        assert_ne!(new.user_id, old.user_id);
        assert_eq!(new.email.as_deref(), Some("alice@x"));
        assert!(orgs::list_memberships(&pool, new.user_id)
            .await
            .unwrap()
            .is_empty());

        // A late resend names the old subject only.
        purge_account(&pool, ISS, "old-sub", TTL).await.unwrap();
        let new = users::find_by_iss_sub(&pool, ISS, "new-sub").await.unwrap();
        assert_eq!(new.unwrap().email.as_deref(), Some("alice@x"));
    }

    #[tokio::test]
    async fn only_a_shared_org_without_another_owner_is_logged() {
        #[derive(Clone, Default)]
        struct Buffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Buffer {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let pool = crate::db::open_test_pool().await;
        let alice = user(&pool, "alice", None).await;
        let bob = user(&pool, "bob", None).await;
        create_native_org(&pool, alice.user_id, "sole", "Sole")
            .await
            .unwrap();
        let shared = create_native_org(&pool, bob.user_id, "shared", "Shared")
            .await
            .unwrap();
        add_member(&pool, alice.user_id, shared, Role::Owner)
            .await
            .unwrap();
        // Registers the callsite first: a parallel test could otherwise cache it as disabled.
        purge_account(&pool, ISS, "alice", TTL).await.unwrap();
        add_member(&pool, alice.user_id, shared, Role::Owner)
            .await
            .unwrap();

        let buffer = Buffer::default();
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.clone())
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        purge_account(&pool, ISS, "alice", TTL).await.unwrap();
        drop(guard);

        let logged = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert_eq!(logged.lines().count(), 1, "{logged}");
        assert!(logged.contains("slug=sole"), "{logged}");
        let left = list_org_members(&pool, shared).await.unwrap();
        assert!(left.iter().all(|m| m.user_id != alice.user_id));
    }
}
