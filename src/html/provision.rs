use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use stackpit_auth::read_cookie;
use stackpit_auth::AuthContext;

use crate::html::chrome::Localized;
use crate::html::utils::Chrome;
use crate::locale::LanguageIdentifier;
use crate::oidc::client::OrgClaim;
use crate::queries::{orgs as orgs_queries, users};
use crate::server::AppState;
use crate::util::crypto::SecretEncryptor;

pub const PROVISION_COOKIE: &str = "sp_provision";
pub const PROVISION_COOKIE_HOST: &str = "__Host-sp_provision";

/// `__Host-` when Secure (no subdomain can plant or shadow it); the prefix
/// forces `Path=/`.
pub fn provision_cookie_name(secure: bool) -> &'static str {
    if secure {
        PROVISION_COOKIE_HOST
    } else {
        PROVISION_COOKIE
    }
}

fn provision_cookie_path(secure: bool) -> &'static str {
    if secure {
        "/"
    } else {
        "/web/provision"
    }
}
const AAD: &[u8] = b"stackpit:provision:v1";
const PROVISION_TTL_SECS: i64 = 900;

#[derive(Serialize, Deserialize)]
pub struct ProvisionState {
    pub orgs: Vec<OrgClaim>,
    pub iss: String,
    pub expires_at: i64,
    /// Owner of the cookie, bound when the interstitial is first rendered. A
    /// POST from any other session (shared browser) is refused, as is an
    /// unbound cookie.
    #[serde(default)]
    pub user_id: Option<i64>,
}

pub fn pack(enc: &SecretEncryptor, s: &ProvisionState) -> Option<String> {
    let json = serde_json::to_vec(s).ok()?;
    let ct = enc.encrypt_bytes_with_aad(&json, AAD)?;
    Some(URL_SAFE_NO_PAD.encode(ct))
}

pub fn unpack(enc: &SecretEncryptor, blob_b64: &str) -> Option<ProvisionState> {
    let ct = URL_SAFE_NO_PAD.decode(blob_b64.trim()).ok()?;
    let pt = enc.decrypt_bytes_with_aad(&ct, AAD)?;
    serde_json::from_slice(&pt).ok()
}

/// Build a fresh ProvisionState cookie blob for the given orgs + issuer, bound
/// to the user it was minted for.
pub fn new_state(orgs: Vec<OrgClaim>, iss: String, user_id: i64) -> ProvisionState {
    ProvisionState {
        orgs,
        iss,
        expires_at: chrono::Utc::now().timestamp() + PROVISION_TTL_SECS,
        user_id: Some(user_id),
    }
}

/// Returns only ids present in BOTH the signed set and the submitted set.
pub fn intersect_provisionable(signed: &[String], submitted: &[String]) -> Vec<String> {
    submitted
        .iter()
        .filter(|id| signed.contains(id))
        .cloned()
        .collect()
}

/// `SameSite=Lax`, matching the grant cookie: this is set on the IdP callback
/// response and the very next hop is the redirect to `/web/provision`, which is
/// the tail of a cross-site redirect chain. `Strict` withholds it there and the
/// interstitial can never render.
pub fn build_provision_cookie(blob: &str, secure: bool) -> HeaderValue {
    let secure_flag = if secure { "; Secure" } else { "" };
    let (name, path) = (provision_cookie_name(secure), provision_cookie_path(secure));
    let v = format!(
        "{name}={blob}; Path={path}; SameSite=Lax; HttpOnly; \
         Max-Age={PROVISION_TTL_SECS}{secure_flag}"
    );
    HeaderValue::from_str(&v).expect("provision cookie is valid ASCII")
}

fn clear_provision_cookie(secure: bool) -> HeaderValue {
    let secure_flag = if secure { "; Secure" } else { "" };
    let (name, path) = (provision_cookie_name(secure), provision_cookie_path(secure));
    let v = format!("{name}=; Path={path}; SameSite=Lax; HttpOnly; Max-Age=0{secure_flag}");
    HeaderValue::from_str(&v).expect("clear provision cookie is valid ASCII")
}

#[derive(askama::Template)]
#[template(path = "provision.html")]
struct ProvisionTemplate {
    orgs: Vec<OrgClaim>,
    csrf_token: String,
    /// Standalone page (no PageChrome), so it carries its own locale and looks
    /// strings up directly.
    locale: LanguageIdentifier,
}

impl Localized for ProvisionTemplate {
    fn locale(&self) -> &LanguageIdentifier {
        &self.locale
    }
}

/// `GET /web/provision` -- render the provisioning interstitial from the signed
/// cookie, binding the cookie to the viewing user on the way out.
pub async fn provision_form(
    State(state): State<AppState>,
    Chrome(chrome): Chrome,
    opt_auth: Option<Extension<AuthContext>>,
    headers: HeaderMap,
) -> Response {
    let Some(enc) = state.encryptor.as_deref() else {
        return Redirect::to("/web/").into_response();
    };
    let Some(blob) = read_cookie(
        &headers,
        provision_cookie_name(state.config.server.cookies_should_be_secure()),
    ) else {
        return Redirect::to("/web/").into_response();
    };
    let Some(mut ps) = unpack(enc, blob) else {
        return Redirect::to("/web/").into_response();
    };
    if chrono::Utc::now().timestamp() > ps.expires_at {
        return Redirect::to("/web/").into_response();
    }

    let viewer = match opt_auth.as_ref().map(|e| &e.0) {
        Some(AuthContext::User { iss, sub, .. }) => {
            match users::find_by_iss_sub(&state.pool, iss, sub).await {
                Ok(Some(u)) => Some(u.user_id),
                Ok(None) => None,
                Err(e) => {
                    tracing::error!("find_by_iss_sub failed in provision_form: {e:#}");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            }
        }
        _ => None,
    };

    // A cookie already bound to someone else must not be shown, let alone rebound.
    let foreign = matches!((ps.user_id, viewer), (Some(owner), Some(v)) if owner != v);
    if foreign {
        let mut resp = Redirect::to("/web/").into_response();
        resp.headers_mut().append(
            SET_COOKIE,
            clear_provision_cookie(state.config.server.cookies_should_be_secure()),
        );
        return resp;
    }

    let rebound_cookie = if ps.user_id.is_none() && viewer.is_some() {
        ps.user_id = viewer;
        let secure = state.config.server.cookies_should_be_secure();
        pack(enc, &ps).map(|blob| build_provision_cookie(&blob, secure))
    } else {
        None
    };

    let mut resp = crate::html::render_template(&ProvisionTemplate {
        orgs: ps.orgs,
        csrf_token: chrome.csrf_token,
        locale: chrome.locale,
    });
    if let Some(cookie) = rebound_cookie {
        resp.headers_mut().append(SET_COOKIE, cookie);
    }
    resp
}

/// `POST /web/provision` -- validate cookie, intersect submitted ids with signed set, provision.
pub async fn provision_submit(
    State(state): State<AppState>,
    headers: HeaderMap,
    opt_auth: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let secure = state.config.server.cookies_should_be_secure();

    let Some(enc) = state.encryptor.as_deref() else {
        return Redirect::to("/web/").into_response();
    };
    let Some(blob) = read_cookie(
        &headers,
        provision_cookie_name(state.config.server.cookies_should_be_secure()),
    ) else {
        return Redirect::to("/web/").into_response();
    };
    let Some(ps) = unpack(enc, blob) else {
        let mut resp = Redirect::to("/web/").into_response();
        resp.headers_mut()
            .append(SET_COOKIE, clear_provision_cookie(secure));
        return resp;
    };
    if chrono::Utc::now().timestamp() > ps.expires_at {
        let mut resp = Redirect::to("/web/").into_response();
        resp.headers_mut()
            .append(SET_COOKIE, clear_provision_cookie(secure));
        return resp;
    }

    let (auth_iss, auth_sub) = match opt_auth.as_ref().map(|e| &e.0) {
        Some(AuthContext::User { iss, sub, .. }) => (iss.as_str(), sub.as_str()),
        _ => return StatusCode::FORBIDDEN.into_response(),
    };

    let user = match users::find_by_iss_sub(&state.pool, auth_iss, auth_sub).await {
        Ok(Some(u)) => u,
        Ok(None) => return StatusCode::FORBIDDEN.into_response(),
        Err(e) => {
            tracing::error!("find_by_iss_sub failed during provision: {e:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    // A cookie left behind by an earlier session must not provision for whoever
    // holds the browser now; unbound cookies are refused for the same reason.
    if ps.user_id != Some(user.user_id) {
        tracing::warn!(
            target: "stackpit::audit",
            user_id = user.user_id,
            "refused provision: sp_provision cookie is not bound to this session"
        );
        let mut resp = StatusCode::FORBIDDEN.into_response();
        resp.headers_mut()
            .append(SET_COOKIE, clear_provision_cookie(secure));
        return resp;
    }

    // Collect submitted org_ids from the raw form body.
    let submitted: Vec<String> = form_urlencoded::parse(&body)
        .filter(|(k, _)| k == "org_ids")
        .map(|(_, v)| v.into_owned())
        .collect();

    let signed_ids: Vec<String> = ps.orgs.iter().map(|o| o.id.clone()).collect();
    let allowed_ids = intersect_provisionable(&signed_ids, &submitted);
    let claims: Vec<&OrgClaim> = allowed_ids
        .iter()
        .filter_map(|id| ps.orgs.iter().find(|o| &o.id == id))
        .collect();

    // iss from the signed cookie, never from the form or AuthContext
    let cap_hit = match provision_claims(
        &state.pool,
        &state.writer_pool,
        &state.license.status(),
        user.user_id,
        &ps.iss,
        &claims,
    )
    .await
    {
        Ok(hit) => hit,
        Err(e) => {
            tracing::error!("count_licensed_orgs failed during provision: {e:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    // Single-use: clear the cookie on every POST (success, partial, or skip).
    let mut resp = if cap_hit {
        crate::html::flash::redirect("/web/projects/", ORG_CAP_REACHED)
    } else {
        Redirect::to("/web/").into_response()
    };
    resp.headers_mut()
        .append(SET_COOKIE, clear_provision_cookie(secure));
    resp
}

const ORG_CAP_REACHED: &str = "org-cap-reached";

/// Provision every claim the user picked. Joining an org that already exists
/// is never capped; a claim that would create a new org is skipped once the
/// licence's `max_orgs` is reached. Returns whether any claim was skipped.
async fn provision_claims(
    pool: &crate::db::DbPool,
    writer_pool: &crate::db::DbPool,
    license: &crate::commercial::LicenseStatus,
    user_id: i64,
    iss: &str,
    claims: &[&OrgClaim],
) -> anyhow::Result<bool> {
    let mut licensed_orgs =
        u32::try_from(orgs_queries::count_licensed_orgs(pool).await?).unwrap_or(u32::MAX);
    let mut cap_hit = false;

    for claim in claims {
        let name = claim.name.as_deref().unwrap_or(claim.slug.as_str());
        let is_new = match orgs_queries::org_by_ext(pool, iss, &claim.id).await {
            Ok(existing) => existing.is_none(),
            Err(e) => {
                tracing::error!("org_by_ext failed for org {}: {e:#}", claim.id);
                continue;
            }
        };
        if is_new && !crate::commercial::license::evaluate_org_cap(license, licensed_orgs) {
            tracing::warn!(
                target: "stackpit::audit",
                user_id,
                ext_org_id = %claim.id,
                "refused provision: licence org cap reached"
            );
            cap_hit = true;
            continue;
        }
        match orgs_queries::provision_forseti_org(
            writer_pool,
            user_id,
            iss,
            &claim.id,
            &claim.slug,
            name,
        )
        .await
        {
            Ok(_) if is_new => licensed_orgs = licensed_orgs.saturating_add(1),
            Ok(_) => {}
            Err(e) => tracing::error!("provision_forseti_org failed for org {}: {e:#}", claim.id),
        }
    }

    Ok(cap_hit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use askama::Template;
    use unic_langid::langid;

    #[test]
    fn provision_renders_without_missing_keys() {
        for locale in [langid!("en"), langid!("de")] {
            let tmpl = ProvisionTemplate {
                orgs: Vec::new(),
                csrf_token: "tok-123".into(),
                locale: locale.clone(),
            };
            let html = tmpl.render().expect("provision renders");
            assert!(
                !html.contains(crate::i18n::MISSING_PREFIX),
                "provision ({locale}) leaked a missing localization key: {html}"
            );
            // Without this field the POST is rejected by csrf_middleware.
            assert!(
                html.contains(r#"name="csrf_token" value="tok-123""#),
                "provision ({locale}) form must carry the csrf token: {html}"
            );
        }
    }

    #[test]
    fn provision_cookie_survives_the_idp_redirect_like_the_grant_cookie() {
        // Both are set on the /web/auth/callback response, and the next hop is a
        // cross-site redirect. Anything stricter than the grant cookie is dropped
        // there, leaving the interstitial permanently unreachable.
        let grant = crate::oidc::cookies::build_grant_cookie("deadbeef", false);
        assert!(grant.to_str().unwrap().contains("SameSite=Lax"));

        for cookie in [
            build_provision_cookie("blob", false),
            clear_provision_cookie(false),
        ] {
            let v = cookie.to_str().unwrap();
            assert!(
                v.contains("SameSite=Lax"),
                "provision cookie must match the grant cookie's SameSite: {v}"
            );
            assert!(
                v.contains("HttpOnly"),
                "provision cookie must stay HttpOnly: {v}"
            );
        }
    }

    #[tokio::test]
    async fn provision_post_is_rejected_without_csrf_token() {
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::post;
        use axum::Router;
        use tower::ServiceExt;

        async fn inject(
            mut req: Request<Body>,
            next: axum::middleware::Next,
        ) -> axum::response::Response {
            req.extensions_mut()
                .insert(crate::middleware::CsrfToken("tok-123".to_owned()));
            next.run(req).await
        }

        let app = Router::new()
            .route("/web/provision", post(|| async { StatusCode::OK }))
            .layer(axum::middleware::from_fn_with_state(
                crate::middleware::CsrfConfig {
                    max_body_size: 64 * 1024,
                },
                crate::middleware::csrf_middleware,
            ))
            .layer(axum::middleware::from_fn(inject));

        let submit = |body: &'static str| {
            app.clone().oneshot(
                Request::post("/web/provision")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };

        let missing = submit("org_ids=acme").await.unwrap();
        assert_eq!(
            missing.status(),
            StatusCode::FORBIDDEN,
            "/web/provision is in CSRF scope: a token-less POST must 403"
        );

        let present = submit("org_ids=acme&csrf_token=tok-123").await.unwrap();
        assert_ne!(
            present.status(),
            StatusCode::FORBIDDEN,
            "a valid csrf_token must reach the handler"
        );
    }

    // Cookies minted before the binding landed (and any hand-rolled one) must
    // decode as unbound, which provision_submit refuses.
    #[test]
    fn legacy_cookie_state_decodes_as_unbound() {
        let legacy =
            r#"{"orgs":[],"iss":"https://idp","expires_at":9999999999,"nonce":"deadbeef"}"#;
        let ps: ProvisionState = serde_json::from_str(legacy).expect("legacy state decodes");
        assert_eq!(ps.user_id, None);
    }

    #[test]
    fn new_state_is_bound_to_the_minting_user() {
        let ps = new_state(Vec::new(), "https://idp".into(), 42);
        assert_eq!(ps.user_id, Some(42));
        assert!(ps.expires_at > chrono::Utc::now().timestamp());
    }

    #[test]
    fn provision_selection_is_intersected_with_signed_set() {
        let signed = vec!["acme".to_string(), "widgets".to_string()];
        let submitted = vec!["acme".to_string(), "evilcorp".to_string()];
        let allowed = intersect_provisionable(&signed, &submitted);
        assert_eq!(allowed, vec!["acme".to_string()]); // evilcorp dropped: not in signed set
    }

    #[test]
    fn empty_submission_yields_empty() {
        let signed = vec!["acme".to_string()];
        let allowed = intersect_provisionable(&signed, &[]);
        assert!(allowed.is_empty());
    }

    #[test]
    fn empty_signed_set_yields_empty() {
        let submitted = vec!["acme".to_string()];
        let allowed = intersect_provisionable(&[], &submitted);
        assert!(allowed.is_empty());
    }

    fn capped_license(max_orgs: Option<u32>) -> crate::commercial::LicenseStatus {
        crate::commercial::LicenseStatus::Active(crate::commercial::license::License {
            license_id: "t".into(),
            customer: "T".into(),
            email: "t@e.test".into(),
            issued_at: chrono::Utc::now(),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::days(30)),
            features: Vec::new(),
            max_orgs,
            tier: "business".into(),
            product: "stackpit".into(),
        })
    }

    fn claim(id: &str) -> OrgClaim {
        OrgClaim {
            id: id.into(),
            slug: id.into(),
            role: "owner".into(),
            name: None,
        }
    }

    // At the cap, a claim that would create a new org is skipped while a claim
    // for an org that already exists still joins it; without a cap the same
    // new claim is provisioned.
    #[tokio::test]
    async fn provisioning_skips_only_the_over_cap_new_claim() {
        use sqlx::Row;
        let pool = crate::db::open_test_pool().await;
        let iss = "https://idp.test";
        let founder = users::upsert_from_oidc(&pool, iss, "founder", None, None)
            .await
            .unwrap();
        let existing = orgs_queries::provision_forseti_org(
            &pool,
            founder.user_id,
            iss,
            "org-existing",
            "existing",
            "Existing",
        )
        .await
        .unwrap();
        let joiner = users::upsert_from_oidc(&pool, iss, "joiner", None, None)
            .await
            .unwrap();

        let claims = [claim("org-existing"), claim("org-new")];
        let refs: Vec<&OrgClaim> = claims.iter().collect();
        let hit = provision_claims(
            &pool,
            &pool,
            &capped_license(Some(1)),
            joiner.user_id,
            iss,
            &refs,
        )
        .await
        .unwrap();
        assert!(hit, "the new claim must be refused at the cap");
        assert!(orgs_queries::org_by_ext(&pool, iss, "org-new")
            .await
            .unwrap()
            .is_none());
        let joined: i64 = sqlx::query(crate::db::sql!(
            "SELECT COUNT(*) AS cnt FROM organization_members WHERE org_id = ?1 AND user_id = ?2"
        ))
        .bind(existing)
        .bind(joiner.user_id)
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("cnt");
        assert_eq!(joined, 1, "joining an existing org is never capped");

        let hit = provision_claims(
            &pool,
            &pool,
            &crate::commercial::LicenseStatus::Unlicensed,
            joiner.user_id,
            iss,
            &refs[1..],
        )
        .await
        .unwrap();
        assert!(!hit);
        assert!(orgs_queries::org_by_ext(&pool, iss, "org-new")
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn project_list_shows_the_cap_banner() {
        use axum::body::Body;
        use axum::http::{header, Request};
        use axum::routing::{get, post};
        use tower::ServiceExt;

        let pool = crate::db::open_test_pool().await;
        let iss = "https://idp.test";
        let user = users::upsert_from_oidc(&pool, iss, "alice", None, None)
            .await
            .unwrap();
        let (mut state, _chans) = AppState::for_test(pool);
        let enc = SecretEncryptor::for_tests();
        let ps = new_state(vec![claim("org-new")], iss.into(), user.user_id);
        let cookie = format!("{PROVISION_COOKIE}={}", pack(&enc, &ps).unwrap());
        state.encryptor = Some(std::sync::Arc::new(enc));
        state.license = crate::commercial::LicenseHandle::new(capped_license(Some(0)), 0);

        let auth = AuthContext::User {
            iss: iss.into(),
            sub: "alice".into(),
            principal_id: stackpit_auth::PrincipalId::Session(uuid::Uuid::new_v4()),
        };
        let app = axum::Router::new()
            .route("/web/provision", post(provision_submit))
            .route("/web/projects/", get(crate::html::project_list::handler))
            .layer(Extension(auth))
            .layer(Extension(crate::orgs::extractor::ActiveOrg::bare(1, None)))
            .with_state(state);

        let resp = app
            .clone()
            .oneshot(
                Request::post("/web/provision")
                    .header(header::COOKIE, cookie)
                    .body(Body::from("org_ids=org-new"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let location = resp.headers()[header::LOCATION].to_str().unwrap();
        assert_eq!(location, "/web/projects/?flash=org-cap-reached");

        let page = app
            .oneshot(Request::get(location).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        let body = axum::body::to_bytes(page.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            html.contains("organization limit is reached"),
            "the banner must render: {html}"
        );
    }
}
