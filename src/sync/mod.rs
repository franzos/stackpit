mod attachments;
mod client;
mod events;
mod issues;
mod releases;
mod state;
mod transform;

use crate::db;
use crate::queries;
use crate::util::encoding::strip_control;
use anyhow::{bail, Context, Result};

pub struct SyncArgs {
    pub org: String,
    pub url: String,
    pub projects: Option<Vec<String>>,
    pub max_pages: Option<u32>,
}

pub fn run(database_url: &str, args: SyncArgs) -> Result<()> {
    let token = std::env::var("SENTRY_AUTH_TOKEN")
        .map_err(|_| anyhow::anyhow!("SENTRY_AUTH_TOKEN environment variable not set"))?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    rt.block_on(run_async(database_url, args, &token))
}

async fn run_async(database_url: &str, args: SyncArgs, token: &str) -> Result<()> {
    let client = client::SentryClient::new(&args.url, token)?;
    let pool = db::create_writer_pool(database_url).await?;
    db::run_migrations(&pool).await?;

    println!("discovering projects for org '{}'...", args.org);
    let projects = client.list_projects(&args.org).await?;

    if projects.is_empty() {
        bail!("no projects found in org '{}'", args.org);
    }

    let projects = match &args.projects {
        Some(filter) => select_projects(projects, filter)?,
        None => projects,
    };

    println!("found {} project(s)", projects.len());
    for p in &projects {
        println!(
            "  {} (id={}, platform={})",
            p.slug,
            p.id,
            p.platform.as_deref().unwrap_or("-")
        );
    }

    let projects = sync_project_metadata(&pool, projects, &args.org, &client).await?;

    for project in &projects {
        events::sync_project_events(&pool, &client, &args.org, project, args.max_pages).await?;
        attachments::sync_attachments(&pool, &client, &args.org, project).await?;
        issues::sync_issue_statuses(&pool, &client, &args.org, project).await?;
        releases::sync_releases(&pool, &client, &args.org, project).await?;
    }

    println!("\nsync complete");
    Ok(())
}

fn select_projects(
    projects: Vec<client::SentryProject>,
    filter: &[String],
) -> Result<Vec<client::SentryProject>> {
    let unknown: Vec<&str> = filter
        .iter()
        .map(String::as_str)
        .filter(|slug| !projects.iter().any(|p| p.slug == *slug))
        .collect();
    if !unknown.is_empty() {
        bail!("unknown project slug(s): {}", unknown.join(", "));
    }
    Ok(projects
        .into_iter()
        .filter(|p| filter.contains(&p.slug))
        .collect())
}

/// Imports projects and their keys into the org named `org_slug`. Returns the imported projects.
async fn sync_project_metadata(
    pool: &db::DbPool,
    projects: Vec<client::SentryProject>,
    org_slug: &str,
    sentry_client: &client::SentryClient,
) -> Result<Vec<client::SentryProject>> {
    let org_id = queries::projects::upsert_organization(pool, org_slug, None).await?;
    check_target_org(pool, org_id as i64).await?;

    let mut imported = Vec::new();
    for project in projects {
        let info = queries::projects::get_project_info(pool, project.id).await?;
        if info.is_some_and(|i| i.source.as_deref() == Some("manual")) {
            println!(
                "  [{}] skipped: id {} belongs to a manually created project",
                project.slug, project.id
            );
            continue;
        }

        queries::projects::upsert_synced_project(pool, project.id, &project.name, org_id).await?;

        match sentry_client
            .list_project_keys(org_slug, &project.slug)
            .await
        {
            Ok(keys) => {
                let mut synced = 0u32;
                for key in &keys {
                    let label = key.label.as_deref().or(key.name.as_deref());
                    queries::projects::upsert_synced_key(
                        pool,
                        project.id,
                        &key.public_key,
                        label,
                        key.is_active,
                    )
                    .await?;
                    if key.is_active {
                        synced += 1;
                    }
                }
                if synced > 0 {
                    println!("  [{}] {} key(s) synced", project.slug, synced);
                }
            }
            Err(e) => {
                // keys endpoint fails if the token lacks project:read scope; not fatal
                println!("  [{}] warning: could not sync keys ({})", project.slug, e);
            }
        }
        imported.push(project);
    }
    Ok(imported)
}

/// Prints the org and its owners; fails on a personal org, whose slug its user can choose freely.
async fn check_target_org(pool: &db::DbPool, org_id: i64) -> Result<()> {
    let org = queries::orgs::get_org(pool, org_id)
        .await?
        .context("target org not found")?;
    if org.is_personal {
        bail!(
            "'{}' is a user's personal org; rename its slug before syncing",
            org.slug
        );
    }

    let owners: Vec<String> = queries::orgs::list_org_members(pool, org_id)
        .await?
        .iter()
        .filter(|m| m.role == "owner")
        .map(|m| {
            let name = m.name.as_deref().unwrap_or("-");
            let email = m.email.as_deref().unwrap_or("no email");
            strip_control(&format!("{name} <{email}>"))
        })
        .collect();
    let owners = if owners.is_empty() {
        "none".to_string()
    } else {
        owners.join(", ")
    };
    println!(
        "target org: {} ({}), owners: {owners}",
        strip_control(org.name.as_deref().unwrap_or("-")),
        org.slug
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sql;
    use crate::queries::test_helpers::open_test_db;
    use axum::extract::Path;
    use axum::routing::get;
    use axum::{Json, Router};
    use client::{SentryClient, SentryProject};

    fn project(id: u64, slug: &str) -> SentryProject {
        SentryProject {
            id,
            slug: slug.to_string(),
            name: format!("upstream {slug}"),
            platform: None,
        }
    }

    /// Answers every project's key listing with one key, `<slug>-key`.
    async fn fake_sentry() -> SentryClient {
        let app = Router::new().route(
            "/api/0/projects/{org}/{slug}/keys/",
            get(|Path((_, slug)): Path<(String, String)>| async move {
                Json(serde_json::json!([{"public": format!("{slug}-key"), "isActive": true}]))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        SentryClient::new(&format!("http://{addr}"), "token").unwrap()
    }

    async fn keys(pool: &db::DbPool) -> Vec<(i64, String)> {
        sqlx::query_as(sql!(
            "SELECT project_id, public_key FROM project_keys ORDER BY project_id, public_key"
        ))
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn personal_org_is_refused_and_nothing_is_imported() {
        let pool = open_test_db().await;
        let user = queries::users::upsert_from_oidc(&pool, "iss", "sub", None, None)
            .await
            .unwrap();
        let org_id = queries::orgs::ensure_personal_org(&pool, user.user_id)
            .await
            .unwrap();
        sqlx::query(sql!(
            "UPDATE organizations SET slug = 'acme' WHERE org_id = ?1"
        ))
        .bind(org_id)
        .execute(&pool)
        .await
        .unwrap();

        let result =
            sync_project_metadata(&pool, vec![project(5, "svc")], "acme", &fake_sentry().await)
                .await;

        assert!(result.is_err());
        let info = queries::projects::get_project_info(&pool, 5).await.unwrap();
        assert!(info.is_none());
        assert!(keys(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn manual_project_with_the_same_id_is_left_alone() {
        let pool = open_test_db().await;
        for insert in [
            "INSERT INTO projects (project_id, name, source, org_id) VALUES (5, 'local', 'manual', 1)",
            "INSERT INTO project_keys (public_key, project_id, status) VALUES ('local-key', 5, 'active')",
        ] {
            sqlx::query(insert).execute(&pool).await.unwrap();
        }

        let synced = sync_project_metadata(
            &pool,
            vec![project(5, "clash"), project(6, "svc")],
            "acme",
            &fake_sentry().await,
        )
        .await
        .unwrap();

        let ids: Vec<u64> = synced.iter().map(|p| p.id).collect();
        assert_eq!(ids, [6]);
        let info = queries::projects::get_project_info(&pool, 5)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(info.name.as_deref(), Some("local"));
        assert_eq!(info.source.as_deref(), Some("manual"));
        assert_eq!(
            keys(&pool).await,
            [(5, "local-key".to_string()), (6, "svc-key".to_string())]
        );
    }

    #[test]
    fn unknown_project_slug_fails_by_name() {
        let upstream = || vec![project(1, "api"), project(2, "web")];
        let slugs = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        let selected = select_projects(upstream(), &slugs(&["web"])).unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].slug, "web");

        let err = select_projects(upstream(), &slugs(&["web", "wbe", "apu"]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("wbe, apu"), "{err}");
    }
}
