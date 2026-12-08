//! /web/admin/license — view licensee identity + status, activate a new blob,
//! deactivate. Superuser-only. Lives in commercial/ for the license boundary.

use askama::Template;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::Deserialize;

use crate::commercial::license::{classify, LicenseStatus};
use crate::commercial::{store, verify};
use crate::html::chrome::PageChrome;
use crate::html::flash;
use crate::html::render_template;
use crate::html::utils::Chrome;
use crate::orgs::extractor::{require_superuser, ActiveOrg};
use crate::server::AppState;

/// Keeps the license URL table inside `src/commercial/` (the LICENSE-COMMERCIAL
/// boundary) rather than inlined among the MIT routes in `html/mod.rs`.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/web/admin/license", get(view))
        .route("/web/admin/license/activate", post(activate))
        .route("/web/admin/license/deactivate", post(deactivate))
}

#[derive(Template)]
#[template(path = "admin_license.html")]
struct LicenseTemplate {
    chrome: PageChrome,
    state_label: &'static str,
    has_license: bool,
    customer: String,
    email: String,
    issued_at: String,
    expires_at: String,
    is_lifetime: bool,
    max_orgs_label: String,
    /// The SKU from the blob. Empty when unlicensed, or when a blob predates
    /// the claim; the page shows a dash rather than inventing a tier.
    tier: String,
    banner_kind: &'static str,
    banner_message: String,
}

async fn view(
    State(state): State<AppState>,
    active: ActiveOrg,
    Chrome(chrome): Chrome,
) -> Response {
    if let Err(r) = require_superuser(&active) {
        return r;
    }
    let status = state.license.status();
    let tpl = build_template(chrome, &status, state.license.grace_days());
    render_template(&tpl).into_response()
}

#[derive(Deserialize)]
struct ActivateForm {
    blob: String,
    #[allow(dead_code)] // consumed by csrf_middleware ahead of this handler
    csrf_token: String,
}

async fn activate(
    State(state): State<AppState>,
    active: ActiveOrg,
    axum::Form(form): axum::Form<ActivateForm>,
) -> Response {
    if let Err(r) = require_superuser(&active) {
        return r;
    }
    let outcome = match verify::decode_and_verify(state.license.verifier(), &form.blob) {
        Ok(license) => {
            let next = classify(
                license.clone(),
                state.license.grace_days(),
                chrono::Utc::now(),
            );
            match store::save(&state.writer_pool, &form.blob, &license).await {
                Ok(()) => {
                    state.license.swap(next);
                    tracing::info!(customer = %license.customer, email = %license.email, "license: activated");
                    flash::LICENSE_ACTIVATED
                }
                Err(e) => {
                    tracing::error!(error = ?e, "license: persist failed");
                    flash::LICENSE_PERSIST_FAILED
                }
            }
        }
        Err(e) => {
            let key = verify::user_message(&e);
            tracing::warn!(error = %e, flash = key, "license: activation rejected");
            key
        }
    };
    flash::redirect("/web/admin/license", outcome)
}

#[derive(Deserialize)]
struct DeactivateForm {
    #[allow(dead_code)] // consumed by csrf_middleware ahead of this handler
    csrf_token: String,
}

async fn deactivate(
    State(state): State<AppState>,
    active: ActiveOrg,
    axum::Form(form): axum::Form<DeactivateForm>,
) -> Response {
    if let Err(r) = require_superuser(&active) {
        return r;
    }
    let _ = &form.csrf_token;
    let outcome = match store::clear(&state.writer_pool).await {
        Ok(()) => {
            state.license.swap(LicenseStatus::Unlicensed);
            flash::LICENSE_DEACTIVATED
        }
        Err(e) => {
            tracing::error!(error = ?e, "license: deactivate failed");
            flash::LICENSE_CLEAR_FAILED
        }
    };
    flash::redirect("/web/admin/license", outcome)
}

fn build_template(chrome: PageChrome, status: &LicenseStatus, grace_days: i64) -> LicenseTemplate {
    let (state_label, banner_kind, banner_message): (&'static str, &'static str, String) =
        match status {
            LicenseStatus::Unlicensed => ("Unlicensed", "", String::new()),
            LicenseStatus::Active(_) => ("Active", "", String::new()),
            LicenseStatus::Grace(l) => {
                let now = chrono::Utc::now();
                let days_past = l.expires_at.map(|e| (now - e).num_days()).unwrap_or(0);
                let remaining = (grace_days - days_past).max(0);
                (
                    "Grace",
                    "warning",
                    format!("License expired, still accepted for {remaining} more day(s). Renew to keep premium features."),
                )
            }
            LicenseStatus::Expired(_) => (
                "Expired",
                "danger",
                "License expired and grace period ended.".into(),
            ),
        };
    match status.license() {
        Some(l) => LicenseTemplate {
            chrome,
            state_label,
            has_license: true,
            customer: l.customer.clone(),
            email: l.email.clone(),
            issued_at: l.issued_at.format("%Y-%m-%d").to_string(),
            expires_at: l
                .expires_at
                .map(|d| d.format("%Y-%m-%d").to_string())
                .unwrap_or_default(),
            is_lifetime: l.expires_at.is_none(),
            max_orgs_label: l
                .max_orgs
                .map_or_else(|| "Unlimited".into(), |n| n.to_string()),
            tier: l.tier.clone(),
            banner_kind,
            banner_message,
        },
        None => LicenseTemplate {
            chrome,
            state_label,
            has_license: false,
            customer: String::new(),
            email: String::new(),
            issued_at: String::new(),
            expires_at: String::new(),
            is_lifetime: false,
            max_orgs_label: String::new(),
            tier: String::new(),
            banner_kind,
            banner_message,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commercial::license::License;
    use chrono::Utc;
    use unic_langid::langid;

    fn active_status() -> LicenseStatus {
        LicenseStatus::Active(License {
            license_id: "abc".into(),
            customer: "Stackpit Test".into(),
            email: "test@stackpit.test".into(),
            issued_at: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            expires_at: chrono::DateTime::from_timestamp(1_900_000_000, 0),
            features: Vec::new(),
            max_orgs: Some(50),
            tier: "business".into(),
            product: "stackpit".into(),
        })
    }

    fn chrome(locale: unic_langid::LanguageIdentifier) -> PageChrome {
        PageChrome::new(
            "test-csrf-token".into(),
            locale,
            "/web/admin/license".into(),
        )
    }

    #[test]
    fn license_page_active_renders_stable() {
        let tpl = build_template(
            chrome(langid!("en")),
            &active_status(),
            crate::commercial::GRACE_DAYS,
        );
        insta::assert_snapshot!(
            "license_active_en",
            crate::html::redact_versions(tpl.render().unwrap())
        );
    }

    #[test]
    fn license_page_unlicensed_renders_stable() {
        let tpl = build_template(
            chrome(langid!("en")),
            &LicenseStatus::Unlicensed,
            crate::commercial::GRACE_DAYS,
        );
        insta::assert_snapshot!(
            "license_unlicensed_en",
            crate::html::redact_versions(tpl.render().unwrap())
        );
    }

    #[tokio::test]
    async fn a_full_size_license_activates_through_the_settings_form() {
        use crate::commercial::verify::test_issuer::TestIssuer;
        use crate::commercial::{LicenseHandle, GRACE_DAYS};
        use axum::body::Body;
        use axum::http::{header, Request, StatusCode};
        use sqlx::Row;
        use tower::ServiceExt;

        let issuer = TestIssuer::new();
        let blob = issuer.issue(
            "stackpit",
            "business",
            None,
            &["observability", "integrations"],
        );
        assert!(blob.len() > 4_500, "v2 blob is only {} chars", blob.len());

        let pool = crate::db::open_test_pool().await;
        let (mut state, _chans) = AppState::for_test(pool.clone());
        state.license = LicenseHandle::new(LicenseStatus::Unlicensed, GRACE_DAYS)
            .with_verifier(issuer.verifier());
        let app = router()
            .layer(axum::Extension(ActiveOrg::bare(1, None)))
            .with_state(state.clone());

        let form = serde_urlencoded::to_string([("blob", blob.as_str()), ("csrf_token", "t")])
            .expect("form encodes");
        let resp = app
            .oneshot(
                Request::post("/web/admin/license/activate")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(form))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            resp.headers().get(header::LOCATION).unwrap(),
            "/web/admin/license?flash=license-activated"
        );
        assert!(matches!(*state.license.status(), LicenseStatus::Active(_)));

        let stored: String = sqlx::query(crate::db::sql!(
            "SELECT blob FROM stackpit_license WHERE id = 1"
        ))
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("blob");
        assert_eq!(stored, blob, "the blob must be stored whole");
        let reloaded = store::load(&pool, &issuer.verifier(), GRACE_DAYS).await;
        assert!(matches!(reloaded, LicenseStatus::Active(_)));
    }

    #[test]
    fn license_page_no_missing_keys() {
        let now = Utc::now();
        let grace = LicenseStatus::Grace(License {
            license_id: "g".into(),
            customer: "Grace Co".into(),
            email: "g@grace.test".into(),
            issued_at: now,
            expires_at: Some(now - chrono::Duration::days(5)),
            features: Vec::new(),
            max_orgs: None,
            tier: "business".into(),
            product: "stackpit".into(),
        });
        for locale in [langid!("en"), langid!("de")] {
            for status in [&active_status(), &LicenseStatus::Unlicensed, &grace] {
                let tpl = build_template(
                    chrome(locale.clone()),
                    status,
                    crate::commercial::GRACE_DAYS,
                );
                let html = tpl.render().expect("license page renders");
                assert!(
                    !html.contains(crate::i18n::MISSING_PREFIX),
                    "license page ({locale}) leaked a missing localization key: {html}"
                );
            }
        }
    }
}
