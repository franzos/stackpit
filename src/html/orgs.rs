use askama::Template;
use axum::extract::{Extension, Form, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect};
use serde::Deserialize;
use stackpit_auth::AuthContext;

use crate::db::DbPool;
use crate::html::chrome::{Localized, PageChrome};
use crate::html::utils::Chrome;
use crate::html::{
    filters, html_error, html_error_localized, is_db_error, render_template, safe_error_message,
    HtmlError, ASSET_VERSION,
};
use crate::locale::LanguageIdentifier;
use crate::orgs::extractor::{pack, ActiveOrg, ACTIVE_ORG_COOKIE};
use crate::orgs::{OrgKind, Role, SYSTEM_ORG_ID};
use crate::queries::orgs::{
    accept_invite, archive_org_projects, count_owners, count_projects_in_org,
    count_user_native_orgs, create_invite, create_native_org, delete_org_guarded,
    get_invite_preview, get_org, is_current_owner, list_all_orgs, list_memberships,
    list_org_invites, list_org_members, member_role, remove_member_guarded, rename_org_slug,
    revoke_invite, set_member_role_guarded, slugify, AcceptInviteError, DeleteOrgOutcome,
    RenameOutcome,
};
use crate::queries::users;
use crate::server::AppState;

#[derive(Deserialize)]
pub struct SwitchOrgForm {
    org_id: i64,
}

/// Superusers may switch anywhere; members must be listed and cannot target SYSTEM_ORG_ID.
pub fn can_switch_to(target: i64, memberships: &[i64], is_superuser: bool) -> bool {
    if target == SYSTEM_ORG_ID && !is_superuser {
        return false;
    }
    if is_superuser {
        return true;
    }
    memberships.contains(&target)
}

/// Display-only; real enforcement is the atomic SQL in remove_member_guarded/set_member_role_guarded.
pub fn strands_org(target_is_owner: bool, owner_count: i64) -> bool {
    target_is_owner && owner_count <= 1
}

pub async fn switch_org(
    State(state): State<AppState>,
    active_org: ActiveOrg,
    opt_auth: Option<Extension<AuthContext>>,
    Form(form): Form<SwitchOrgForm>,
) -> impl IntoResponse {
    let is_superuser = active_org.role.is_none();

    let member_ids: Vec<i64> = if is_superuser {
        vec![]
    } else {
        let (iss, sub) = match opt_auth.as_ref().map(|e| &e.0) {
            Some(AuthContext::User { iss, sub, .. }) => (iss.as_str(), sub.as_str()),
            _ => return StatusCode::FORBIDDEN.into_response(),
        };
        let user = match users::find_by_iss_sub(&state.pool, iss, sub).await {
            Ok(Some(u)) => u,
            Ok(None) => return StatusCode::FORBIDDEN.into_response(),
            Err(e) => {
                tracing::error!("find_by_iss_sub failed in org switch: {e:#}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };
        match list_memberships(&state.pool, user.user_id).await {
            Ok(ms) => ms.iter().map(|m| m.org_id).collect(),
            Err(e) => {
                tracing::error!("list_memberships failed in org switch: {e:#}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
    };

    if !can_switch_to(form.org_id, &member_ids, is_superuser) {
        return StatusCode::FORBIDDEN.into_response();
    }

    let Some(enc) = state.encryptor.as_deref() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(packed) = pack(enc, form.org_id) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    let secure = state.config.server.cookies_should_be_secure();
    let secure_flag = if secure { "; Secure" } else { "" };
    let cookie =
        format!("{ACTIVE_ORG_COOKIE}={packed}; Path=/; SameSite=Strict; HttpOnly{secure_flag}");

    let mut resp = axum::response::Redirect::to("/web/").into_response();
    if let Ok(val) = cookie.parse() {
        resp.headers_mut().append("set-cookie", val);
    }
    resp
}

const DEFAULT_INVITE_TTL_SECS: i64 = 7 * 24 * 3600;
const MIN_INVITE_TTL_SECS: i64 = 3600;
const MAX_INVITE_TTL_SECS: i64 = 30 * 24 * 3600;

/// The form value is unvalidated i64; unclamped it yields instantly-expired
/// (negative) or effectively permanent invites.
fn clamp_invite_ttl(ttl_secs: i64) -> i64 {
    ttl_secs.clamp(MIN_INVITE_TTL_SECS, MAX_INVITE_TTL_SECS)
}

#[derive(Deserialize)]
pub struct CreateInviteForm {
    role: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default, deserialize_with = "crate::html::utils::empty_string_as_none")]
    ttl_secs: Option<i64>,
}

#[derive(Template)]
#[template(path = "invite_accept.html")]
struct InviteAcceptTemplate {
    token: String,
    org_name: String,
    role: String,
    csrf_token: String,
    error: Option<String>,
    /// Standalone page (no PageChrome), so it carries its own locale and looks
    /// strings up directly.
    locale: LanguageIdentifier,
}

impl Localized for InviteAcceptTemplate {
    fn locale(&self) -> &LanguageIdentifier {
        &self.locale
    }
}

/// `POST /web/organizations/:org_id/invites`: create an invite for a native org.
/// Requires the caller to be an owner of the PATH org (not the active org).
pub async fn create_org_invite(
    State(state): State<AppState>,
    active_org: ActiveOrg,
    opt_auth: Option<Extension<AuthContext>>,
    Path(path_org_id): Path<i64>,
    Form(form): Form<CreateInviteForm>,
) -> impl IntoResponse {
    let created_by = match opt_auth.as_ref().map(|e| &e.0) {
        Some(AuthContext::User { iss, sub, .. }) => {
            match users::find_by_iss_sub(&state.pool, iss, sub).await {
                Ok(Some(u)) => Some(u.user_id),
                Ok(None) => return StatusCode::FORBIDDEN.into_response(),
                Err(e) => {
                    tracing::error!("find_by_iss_sub failed in create_org_invite: {e:#}");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            }
        }
        _ if active_org.role.is_none() => None,
        _ => return StatusCode::FORBIDDEN.into_response(),
    };

    // Owner of the PATH org (not the active org; IDOR prevention) and native
    // only: personal and Forseti-backed orgs render no invite list, so an
    // invite created there could never be seen or revoked.
    if let Err(resp) =
        check_native_org_owner(&state.pool, &active_org, &opt_auth, path_org_id).await
    {
        return resp;
    }

    let role = Role::parse(&form.role);
    let email = form.email.as_deref().filter(|s| !s.is_empty());
    let ttl_secs = clamp_invite_ttl(form.ttl_secs.unwrap_or(DEFAULT_INVITE_TTL_SECS));

    let token = match create_invite(
        &state.writer_pool,
        path_org_id,
        role,
        email,
        created_by,
        ttl_secs,
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("create_invite failed: {e:#}");
            return org_error(StatusCode::FORBIDDEN, &e);
        }
    };

    let base = state
        .config
        .server
        .external_url
        .as_deref()
        .unwrap_or("")
        .trim_end_matches('/');
    let invite_url = format!("{base}/web/invite/{token}");
    let escaped = crate::util::encoding::escape_html(&invite_url);

    let ttl_label = if ttl_secs % 86400 == 0 {
        format!("{} day(s)", ttl_secs / 86400)
    } else if ttl_secs % 3600 == 0 {
        format!("{} hour(s)", ttl_secs / 3600)
    } else {
        format!("{} seconds", ttl_secs)
    };

    // No request context on this confirmation page, so its strings resolve at
    // the default locale (English), like html_error.
    let locale = crate::locale::default_locale();
    let page_title = crate::i18n::lookup(&locale, "invite-created-page-title");
    let heading = crate::i18n::lookup(&locale, "invite-created-heading");
    let back_members = crate::i18n::lookup(&locale, "invite-created-back-members");
    let mut share_args: std::collections::HashMap<
        std::borrow::Cow<'static, str>,
        fluent_templates::fluent_bundle::FluentValue,
    > = std::collections::HashMap::new();
    share_args.insert(std::borrow::Cow::Borrowed("ttl"), ttl_label.into());
    let share = crate::i18n::lookup_args(&locale, "invite-created-share", &share_args);

    let asset_v = ASSET_VERSION;
    let body = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><meta name="color-scheme" content="light dark"><title>{page_title}</title>
<link rel="preload" href="/web/_assets/fonts/Inter-Regular.woff2" as="font" type="font/woff2" crossorigin>
<link rel="preload" href="/web/_assets/fonts/Inter-SemiBold.woff2" as="font" type="font/woff2" crossorigin>
<link rel="stylesheet" href="/web/_assets/style.css?v={asset_v}">
<link rel="icon" type="image/png" href="/web/_assets/icon.png?v={asset_v}"></head>
<body class="min-h-screen flex items-center justify-center px-4">
<div class="w-full max-w-md">
<div class="flex flex-col items-center mb-6">
<div class="flex items-center gap-2 mb-4"><img src="/web/_assets/icon.png?v={asset_v}" alt="" width="28" height="28"><span class="text-xl font-semibold tracking-tight">Stackpit</span></div>
<h1 class="page-h1">{heading}</h1>
</div>
<div class="card card-pad space-y-4">
<p class="text-[13px] text-muted">{share}</p>
<pre class="codeblock select-all">{}</pre>
<a href="/web/organizations/{path_org_id}/members" class="btn btn-secondary w-full justify-center h-10">{back_members}</a>
</div>
</div>
</body></html>"#,
        escaped
    );
    axum::response::Html(body).into_response()
}

#[derive(Deserialize)]
pub struct RenameSlugForm {
    slug: String,
}

/// `POST /web/organizations/:org_id/slug`: rename the org's slug (owner of the PATH org, incl. personal).
/// Superusers bypass the owner check; non-owners get 403 (IDOR-safe against the path org).
pub async fn set_org_slug(
    State(state): State<AppState>,
    active_org: ActiveOrg,
    opt_auth: Option<Extension<AuthContext>>,
    Chrome(chrome): Chrome,
    Path(path_org_id): Path<i64>,
    Form(form): Form<RenameSlugForm>,
) -> impl IntoResponse {
    let is_superuser = active_org.role.is_none();

    // Verify caller owns the PATH org (not the active org; IDOR prevention).
    if !is_superuser {
        let (iss, sub) = match opt_auth.as_ref().map(|e| &e.0) {
            Some(AuthContext::User { iss, sub, .. }) => (iss.as_str(), sub.as_str()),
            _ => return StatusCode::FORBIDDEN.into_response(),
        };
        let user = match users::find_by_iss_sub(&state.pool, iss, sub).await {
            Ok(Some(u)) => u,
            Ok(None) => return StatusCode::FORBIDDEN.into_response(),
            Err(e) => {
                tracing::error!("find_by_iss_sub failed in set_org_slug: {e:#}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };
        match is_current_owner(&state.pool, user.user_id, path_org_id).await {
            Ok(true) => {}
            Ok(false) => return StatusCode::FORBIDDEN.into_response(),
            Err(e) => {
                tracing::error!("is_current_owner check failed in set_org_slug: {e:#}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
    }

    match rename_org_slug(&state.writer_pool, path_org_id, &form.slug).await {
        Ok(RenameOutcome::Renamed) => {
            Redirect::to(&format!("/web/organizations/{path_org_id}/members")).into_response()
        }
        Ok(RenameOutcome::Taken) => html_error_localized(
            StatusCode::CONFLICT,
            &crate::i18n::lookup(&chrome.locale, "orgs-err-slug-taken"),
            &chrome.locale,
        ),
        Err(e) => org_error(StatusCode::BAD_REQUEST, &e),
    }
}

/// `refused` is the status for an application error; a database error is a 500.
fn org_error(refused: StatusCode, e: &anyhow::Error) -> axum::response::Response {
    let status = if is_db_error(e) {
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        refused
    };
    html_error(status, &safe_error_message(e))
}

/// `GET /web/invite/:token`: show the invite accept page.
pub async fn get_invite_accept(
    State(state): State<AppState>,
    Path(token): Path<String>,
    Chrome(chrome): Chrome,
) -> impl IntoResponse {
    let now = chrono::Utc::now().timestamp();

    match get_invite_preview(&state.pool, &token).await {
        Ok(Some(preview)) => {
            let error = if preview.accepted_at.is_some() {
                Some(crate::i18n::lookup(&chrome.locale, "invite-error-accepted"))
            } else if now > preview.expires_at {
                Some(crate::i18n::lookup(&chrome.locale, "invite-error-expired"))
            } else {
                None
            };
            let org_name = preview.org_name.unwrap_or(preview.org_slug);
            render_template(&InviteAcceptTemplate {
                token,
                org_name,
                role: preview.role,
                csrf_token: chrome.csrf_token,
                error,
                locale: chrome.locale,
            })
        }
        Ok(None) => html_error_localized(
            StatusCode::NOT_FOUND,
            &crate::i18n::lookup(&chrome.locale, "orgs-err-invite-not-found"),
            &chrome.locale,
        ),
        Err(e) => {
            tracing::error!("get_invite_preview failed: {e:#}");
            html_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to look up invite.",
            )
        }
    }
}

/// `POST /web/invite/:token`: accept the invite for the authenticated user.
pub async fn post_invite_accept(
    State(state): State<AppState>,
    opt_auth: Option<Extension<AuthContext>>,
    Chrome(chrome): Chrome,
    Path(token): Path<String>,
) -> impl IntoResponse {
    let (iss, sub) = match opt_auth.as_ref().map(|e| &e.0) {
        Some(AuthContext::User { iss, sub, .. }) => (iss.as_str(), sub.as_str()),
        _ => return StatusCode::FORBIDDEN.into_response(),
    };

    let user = match users::find_by_iss_sub(&state.pool, iss, sub).await {
        Ok(Some(u)) => u,
        Ok(None) => return StatusCode::FORBIDDEN.into_response(),
        Err(e) => {
            tracing::error!("find_by_iss_sub failed in post_invite_accept: {e:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    match accept_invite(
        &state.writer_pool,
        &token,
        user.user_id,
        user.email.as_deref(),
    )
    .await
    {
        Ok(_) => Redirect::to("/web/").into_response(),
        Err(AcceptInviteError::Internal(e)) => {
            tracing::error!("accept_invite failed: {e:#}");
            html_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to accept invite.",
            )
        }
        Err(e) => {
            let key = match e {
                AcceptInviteError::AlreadyAccepted => "invite-error-accepted",
                AcceptInviteError::Expired => "invite-error-expired",
                AcceptInviteError::EmailMismatch => "invite-error-email-mismatch",
                AcceptInviteError::NotFound
                | AcceptInviteError::SystemOrg
                | AcceptInviteError::Internal(_) => "orgs-err-invite-not-found",
            };
            html_error_localized(
                StatusCode::FORBIDDEN,
                &crate::i18n::lookup(&chrome.locale, key),
                &chrome.locale,
            )
        }
    }
}

struct MemberView {
    user_id: i64,
    name: String,
    email: Option<String>,
    role: String,
    joined_at: i64,
    can_remove: bool,
    can_demote: bool,
}

struct InviteView {
    invite_id: i64,
    role: String,
    email: Option<String>,
    created_at: i64,
    expires_at: i64,
    status: String,
}

#[derive(Template)]
#[template(path = "org_members.html")]
struct OrgMembersTemplate {
    org_id: i64,
    org_name: String,
    kind: String,
    is_native: bool,
    can_manage: bool,
    can_rename: bool,
    current_slug: String,
    members: Vec<MemberView>,
    invites: Vec<InviteView>,
    chrome: PageChrome,
    can_delete: bool,
    project_count: i64,
    member_count: i64,
    slug: String,
}

struct OrgRow {
    org_id: i64,
    name: String,
    slug: String,
    kind: String,
    role: Option<String>,
    active: bool,
}

#[derive(Template)]
#[template(path = "orgs.html")]
struct OrgsTemplate {
    rows: Vec<OrgRow>,
    show_create: bool,
    chrome: PageChrome,
}

/// `GET /web/organizations`: list the caller's orgs (or all orgs for a superuser) and offer creation.
pub async fn orgs_index(
    State(state): State<AppState>,
    active_org: ActiveOrg,
    opt_auth: Option<Extension<AuthContext>>,
    Chrome(chrome): Chrome,
) -> Result<axum::response::Response, HtmlError> {
    let is_superuser = active_org.role.is_none();

    if is_superuser {
        let orgs = list_all_orgs(&state.pool).await?;
        let rows = orgs
            .into_iter()
            .map(|o| {
                let kind = OrgKind::classify(o.org_id, o.is_personal, o.ext_iss.is_some());
                OrgRow {
                    org_id: o.org_id,
                    name: o.name.unwrap_or_else(|| o.slug.clone()),
                    slug: o.slug,
                    kind: kind.label().to_owned(),
                    role: None,
                    active: o.org_id == active_org.session_org_id,
                }
            })
            .collect();
        return Ok(render_template(&OrgsTemplate {
            rows,
            show_create: false,
            chrome,
        }));
    }

    let (iss, sub) = match opt_auth.as_ref().map(|e| &e.0) {
        Some(AuthContext::User { iss, sub, .. }) => (iss.as_str(), sub.as_str()),
        _ => return Ok(StatusCode::FORBIDDEN.into_response()),
    };
    let Some(user) = users::find_by_iss_sub(&state.pool, iss, sub).await? else {
        return Ok(StatusCode::FORBIDDEN.into_response());
    };
    let memberships = list_memberships(&state.pool, user.user_id).await?;
    let rows = memberships
        .into_iter()
        .map(|m| {
            let kind = OrgKind::classify(m.org_id, m.is_personal, m.ext_iss.is_some());
            OrgRow {
                org_id: m.org_id,
                name: m.name.unwrap_or_else(|| m.slug.clone()),
                slug: m.slug,
                kind: kind.label().to_owned(),
                role: Some(m.role),
                active: m.org_id == active_org.session_org_id,
            }
        })
        .collect();
    Ok(render_template(&OrgsTemplate {
        rows,
        show_create: true,
        chrome,
    }))
}

#[derive(Deserialize)]
pub struct CreateOrgForm {
    name: String,
    #[serde(default)]
    slug: Option<String>,
}

/// `POST /web/organizations`: create a native org owned by the caller. Regular users only.
pub async fn create_org(
    State(state): State<AppState>,
    _active_org: ActiveOrg,
    opt_auth: Option<Extension<AuthContext>>,
    Chrome(chrome): Chrome,
    Form(form): Form<CreateOrgForm>,
) -> Result<axum::response::Response, HtmlError> {
    // Only a real user can own an org; the admin token and every other context get 403.
    let (iss, sub) = match opt_auth.as_ref().map(|e| &e.0) {
        Some(AuthContext::User { iss, sub, .. }) => (iss.as_str(), sub.as_str()),
        _ => return Ok(StatusCode::FORBIDDEN.into_response()),
    };

    let name = form.name.trim();
    if name.is_empty() {
        return Ok(html_error_localized(
            StatusCode::BAD_REQUEST,
            &crate::i18n::lookup(&chrome.locale, "orgs-err-name-required"),
            &chrome.locale,
        ));
    }

    let Some(user) = users::find_by_iss_sub(&state.pool, iss, sub).await? else {
        return Ok(StatusCode::FORBIDDEN.into_response());
    };

    let cap = state.config.filter.max_native_orgs_per_user;
    if count_user_native_orgs(&state.pool, user.user_id).await? >= i64::from(cap) {
        return Ok(html_error_localized(
            StatusCode::FORBIDDEN,
            &chrome.tv_count("orgs-err-limit-reached", i64::from(cap)),
            &chrome.locale,
        ));
    }

    let licensed = crate::queries::orgs::count_licensed_orgs(&state.pool).await?;
    let current = u32::try_from(licensed).unwrap_or(u32::MAX);
    if !crate::commercial::license::evaluate_org_cap(&state.license.status(), current) {
        return Ok(html_error_localized(
            StatusCode::FORBIDDEN,
            &crate::i18n::lookup(&chrome.locale, "orgs-err-license-cap-reached"),
            &chrome.locale,
        ));
    }

    let slug_src = form
        .slug
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(name);
    let slug = slugify(slug_src);

    if let Err(e) = create_native_org(&state.writer_pool, user.user_id, &slug, name).await {
        return Ok(org_error(StatusCode::BAD_REQUEST, &e));
    }
    Ok(Redirect::to("/web/organizations").into_response())
}

#[derive(Deserialize)]
pub struct RoleForm {
    role: String,
}

/// Auth-before-kind preamble: Ok only if caller owns the native org at path_org_id, else Err(response); order hides org kind from non-owners.
#[allow(clippy::result_large_err)]
async fn check_native_org_owner(
    pool: &DbPool,
    active_org: &ActiveOrg,
    opt_auth: &Option<Extension<AuthContext>>,
    path_org_id: i64,
) -> Result<(), axum::response::Response> {
    let is_superuser = active_org.role.is_none();
    if !is_superuser {
        let (iss, sub) = match opt_auth.as_ref().map(|e| &e.0) {
            Some(AuthContext::User { iss, sub, .. }) => (iss.as_str(), sub.as_str()),
            _ => return Err(StatusCode::FORBIDDEN.into_response()),
        };
        let user = match users::find_by_iss_sub(pool, iss, sub).await {
            Ok(Some(u)) => u,
            Ok(None) => return Err(StatusCode::FORBIDDEN.into_response()),
            Err(e) => {
                tracing::error!("find_by_iss_sub failed in org member mutation: {e:#}");
                return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
        };
        // 404 for non-member hides org existence; 403 only for confirmed members.
        match member_role(pool, user.user_id, path_org_id).await {
            Ok(Some(Role::Owner)) => {}
            Ok(Some(Role::Member)) => return Err(StatusCode::FORBIDDEN.into_response()),
            Ok(None) => return Err(StatusCode::NOT_FOUND.into_response()),
            Err(e) => {
                tracing::error!("member_role check failed: {e:#}");
                return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
        }
    }
    // Superuser or confirmed owner: verify org exists and is native.
    let org = match get_org(pool, path_org_id).await {
        Ok(Some(o)) => o,
        Ok(None) => return Err(StatusCode::NOT_FOUND.into_response()),
        Err(e) => {
            tracing::error!("get_org failed in org member mutation: {e:#}");
            return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
    };
    if OrgKind::classify(org.org_id, org.is_personal, org.ext_iss.is_some()) != OrgKind::Native {
        return Err(StatusCode::FORBIDDEN.into_response());
    }
    Ok(())
}

/// `POST /web/organizations/{org_id}/members/{user_id}/remove`: remove a member from the org.
pub async fn remove_org_member(
    State(state): State<AppState>,
    active_org: ActiveOrg,
    opt_auth: Option<Extension<AuthContext>>,
    Chrome(chrome): Chrome,
    Path((org_id, target_user_id)): Path<(i64, i64)>,
) -> axum::response::Response {
    if let Err(resp) = check_native_org_owner(&state.pool, &active_org, &opt_auth, org_id).await {
        return resp;
    }
    match member_role(&state.pool, target_user_id, org_id).await {
        Ok(None) => {
            return Redirect::to(&format!("/web/organizations/{org_id}/members")).into_response()
        }
        Ok(Some(_)) => {}
        Err(e) => {
            tracing::error!("member_role check failed in remove_org_member: {e:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    match remove_member_guarded(&state.writer_pool, target_user_id, org_id).await {
        Ok(0) => html_error_localized(
            StatusCode::FORBIDDEN,
            &crate::i18n::lookup(&chrome.locale, "orgs-err-last-owner-remove"),
            &chrome.locale,
        ),
        Ok(_) => Redirect::to(&format!("/web/organizations/{org_id}/members")).into_response(),
        Err(e) => {
            tracing::error!("remove_member_guarded failed: {e:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// `POST /web/organizations/{org_id}/members/{user_id}/role`: change a member's role.
pub async fn set_org_member_role(
    State(state): State<AppState>,
    active_org: ActiveOrg,
    opt_auth: Option<Extension<AuthContext>>,
    Chrome(chrome): Chrome,
    Path((org_id, target_user_id)): Path<(i64, i64)>,
    Form(form): Form<RoleForm>,
) -> axum::response::Response {
    if let Err(resp) = check_native_org_owner(&state.pool, &active_org, &opt_auth, org_id).await {
        return resp;
    }
    let new_role = Role::parse(&form.role);
    match member_role(&state.pool, target_user_id, org_id).await {
        Ok(None) => {
            return Redirect::to(&format!("/web/organizations/{org_id}/members")).into_response()
        }
        Ok(Some(_)) => {}
        Err(e) => {
            tracing::error!("member_role check failed in set_org_member_role: {e:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    match set_member_role_guarded(&state.writer_pool, target_user_id, org_id, new_role).await {
        Ok(0) if new_role == Role::Member => html_error_localized(
            StatusCode::FORBIDDEN,
            &crate::i18n::lookup(&chrome.locale, "orgs-err-last-owner-demote"),
            &chrome.locale,
        ),
        Ok(_) => Redirect::to(&format!("/web/organizations/{org_id}/members")).into_response(),
        Err(e) => {
            tracing::error!("set_member_role_guarded failed: {e:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// `POST /web/organizations/{org_id}/invites/{invite_id}/revoke`: revoke a pending invite.
pub async fn revoke_org_invite(
    State(state): State<AppState>,
    active_org: ActiveOrg,
    opt_auth: Option<Extension<AuthContext>>,
    Path((org_id, invite_id)): Path<(i64, i64)>,
) -> axum::response::Response {
    if let Err(resp) = check_native_org_owner(&state.pool, &active_org, &opt_auth, org_id).await {
        return resp;
    }
    if let Err(e) = revoke_invite(&state.writer_pool, invite_id, org_id).await {
        tracing::error!("revoke_invite failed: {e:#}");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    Redirect::to(&format!("/web/organizations/{org_id}/members")).into_response()
}

/// `GET /web/organizations/{org_id}/members`: list members and pending invites for an org.
pub async fn org_members(
    State(state): State<AppState>,
    active_org: ActiveOrg,
    opt_auth: Option<Extension<AuthContext>>,
    Path(org_id): Path<i64>,
    Chrome(chrome): Chrome,
) -> Result<axum::response::Response, HtmlError> {
    // Who is asking, resolved once: the superuser path has no user row to look up.
    enum Caller {
        Superuser,
        User(i64),
    }
    let caller = if active_org.role.is_none() {
        Caller::Superuser
    } else {
        let (iss, sub) = match opt_auth.as_ref().map(|e| &e.0) {
            Some(AuthContext::User { iss, sub, .. }) => (iss.as_str(), sub.as_str()),
            _ => return Ok(StatusCode::FORBIDDEN.into_response()),
        };
        let Some(user) = users::find_by_iss_sub(&state.pool, iss, sub).await? else {
            return Ok(StatusCode::FORBIDDEN.into_response());
        };
        Caller::User(user.user_id)
    };

    let not_found = || {
        html_error_localized(
            StatusCode::NOT_FOUND,
            &crate::i18n::lookup(&chrome.locale, "orgs-err-org-not-found"),
            &chrome.locale,
        )
    };

    // View gate: non-members get 404 to avoid leaking org existence.
    if let Caller::User(caller_id) = caller {
        if member_role(&state.pool, caller_id, org_id).await?.is_none() {
            return Ok(not_found());
        }
    }

    let Some(org) = get_org(&state.pool, org_id).await? else {
        return Ok(not_found());
    };

    let kind = OrgKind::classify(org.org_id, org.is_personal, org.ext_iss.is_some());
    let is_native = kind == OrgKind::Native;

    let is_org_owner = match caller {
        Caller::Superuser => true,
        Caller::User(caller_id) => is_current_owner(&state.pool, caller_id, org_id).await?,
    };
    let can_manage = is_org_owner && is_native;
    // Owners may rename native and personal org slugs; system/Forseti slugs are managed elsewhere.
    let can_rename = is_org_owner && matches!(kind, OrgKind::Native | OrgKind::Personal);
    let current_slug = org.slug.clone();

    let raw_members = list_org_members(&state.pool, org_id).await?;

    let owner_count = if can_manage {
        count_owners(&state.pool, org_id).await?
    } else {
        0
    };

    let members: Vec<MemberView> = raw_members
        .into_iter()
        .map(|m| {
            let name = m
                .name
                .as_deref()
                .filter(|n| !n.is_empty())
                .map(str::to_owned)
                .or_else(|| m.email.clone().filter(|e| !e.is_empty()))
                .unwrap_or_else(|| {
                    chrome.tv1("orgs-member-fallback", "id", &m.user_id.to_string())
                });
            let is_owner = m.role == "owner";
            let can_remove = can_manage && !strands_org(is_owner, owner_count);
            let can_demote = can_manage && !strands_org(is_owner, owner_count);
            MemberView {
                user_id: m.user_id,
                name,
                email: m.email,
                role: m.role,
                joined_at: m.joined_at,
                can_remove,
                can_demote,
            }
        })
        .collect();

    let invites = if can_manage {
        let now = chrono::Utc::now().timestamp();
        list_org_invites(&state.pool, org_id)
            .await?
            .into_iter()
            .map(|r| {
                let status = if r.accepted_at.is_some() {
                    "accepted".to_owned()
                } else if now > r.expires_at {
                    "expired".to_owned()
                } else {
                    "pending".to_owned()
                };
                InviteView {
                    invite_id: r.invite_id,
                    role: r.role,
                    email: r.email,
                    created_at: r.created_at,
                    expires_at: r.expires_at,
                    status,
                }
            })
            .collect()
    } else {
        vec![]
    };

    let can_delete = is_org_owner && matches!(kind, OrgKind::Native | OrgKind::Forseti);
    let member_count = members.len() as i64;
    let project_count = if can_delete {
        count_projects_in_org(&state.pool, org_id).await?
    } else {
        0
    };
    let slug = current_slug.clone();

    let org_name = org.name.unwrap_or_else(|| org.slug.clone());
    Ok(render_template(&OrgMembersTemplate {
        org_id,
        org_name,
        kind: kind.label().to_owned(),
        is_native,
        can_manage,
        can_rename,
        current_slug,
        members,
        invites,
        chrome,
        can_delete,
        project_count,
        member_count,
        slug,
    }))
}

#[derive(Deserialize)]
pub struct DeleteOrgForm {
    confirm_slug: String,
}

/// `POST /web/organizations/{org_id}/delete`: hard-delete a native or Forseti org.
pub async fn delete_org(
    State(state): State<AppState>,
    active_org: ActiveOrg,
    opt_auth: Option<Extension<AuthContext>>,
    Chrome(chrome): Chrome,
    Path(org_id): Path<i64>,
    Form(form): Form<DeleteOrgForm>,
) -> axum::response::Response {
    let is_superuser = active_org.role.is_none();

    let org = match get_org(&state.pool, org_id).await {
        Ok(Some(o)) => o,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!("get_org failed in delete_org: {e:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    if !is_superuser {
        let (iss, sub) = match opt_auth.as_ref().map(|e| &e.0) {
            Some(AuthContext::User { iss, sub, .. }) => (iss.as_str(), sub.as_str()),
            _ => return StatusCode::FORBIDDEN.into_response(),
        };
        let user = match users::find_by_iss_sub(&state.pool, iss, sub).await {
            Ok(Some(u)) => u,
            Ok(None) => return StatusCode::FORBIDDEN.into_response(),
            Err(e) => {
                tracing::error!("find_by_iss_sub failed in delete_org: {e:#}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };
        match is_current_owner(&state.pool, user.user_id, org_id).await {
            Ok(true) => {}
            Ok(false) => return StatusCode::NOT_FOUND.into_response(),
            Err(e) => {
                tracing::error!("is_current_owner failed in delete_org: {e:#}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
    }

    if form.confirm_slug != org.slug {
        return html_error_localized(
            StatusCode::BAD_REQUEST,
            &crate::i18n::lookup(&chrome.locale, "orgs-err-confirm-slug"),
            &chrome.locale,
        );
    }

    let kind = OrgKind::classify(org.org_id, org.is_personal, org.ext_iss.is_some());
    let actor = opt_auth
        .as_ref()
        .map(|e| e.0.source())
        .map(|s| format!("{s:?}"))
        .unwrap_or_else(|| "unknown".to_owned());
    let owned = state.clone();
    let deleted = crate::util::run_to_completion(async move {
        let forget_keys = |project_ids: &[i64]| {
            for pid in project_ids {
                crate::ingest::auth::invalidate_project(
                    &owned.auth_cache,
                    &owned.negative_auth_cache,
                    *pid as u64,
                );
            }
        };
        forget_keys(&archive_org_projects(&owned.writer_pool, org_id).await?);
        let outcome = delete_org_guarded(&owned.writer_pool, org_id).await?;
        if let DeleteOrgOutcome::Deleted(counts) = &outcome {
            // Again, for a request that read the status before the archive and cached it after.
            forget_keys(&counts.project_ids);
            tracing::warn!(
                target: "stackpit::audit",
                actor = %actor,
                org_id,
                org_kind = ?kind,
                projects = counts.projects,
                members = counts.members,
                invites = counts.invites,
                integrations = counts.integrations,
                alert_rules = counts.alert_rules,
                digest_schedules = counts.digest_schedules,
                "organization deleted"
            );
        }
        Ok(outcome)
    })
    .await;

    match deleted {
        Ok(DeleteOrgOutcome::NotDeletable) => html_error_localized(
            StatusCode::BAD_REQUEST,
            &crate::i18n::lookup(&chrome.locale, "orgs-err-not-deletable"),
            &chrome.locale,
        ),
        Ok(DeleteOrgOutcome::Deleted(_)) => {
            let mut resp = Redirect::to("/web/organizations").into_response();
            if active_org.session_org_id == org_id {
                let secure = state.config.server.cookies_should_be_secure();
                let secure_flag = if secure { "; Secure" } else { "" };
                let clear = format!(
                    "{ACTIVE_ORG_COOKIE}=; Path=/; SameSite=Strict; HttpOnly; Max-Age=0{secure_flag}"
                );
                if let Ok(val) = clear.parse() {
                    resp.headers_mut().append("set-cookie", val);
                }
            }
            resp
        }
        Err(e) => {
            tracing::error!("delete_org_guarded failed: {e:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use askama::Template;
    use unic_langid::langid;

    fn chrome(locale: &LanguageIdentifier) -> PageChrome {
        PageChrome::new("csrf".into(), locale.clone(), "/web/projects/".into())
    }

    fn assert_no_missing(label: &str, locale: &LanguageIdentifier, html: &str) {
        assert!(
            !html.contains(crate::i18n::MISSING_PREFIX),
            "{label} ({locale}) leaked a missing localization key: {html}"
        );
    }

    // Renders the org list, the full members page (all owner-only sections via
    // empty collections), the two non-native notes, and the standalone invite
    // page in en and de, asserting no Fluent placeholder leaks.
    #[test]
    fn orgs_templates_render_without_missing_keys() {
        for locale in [langid!("en"), langid!("de")] {
            let list = OrgsTemplate {
                rows: Vec::new(),
                show_create: true,
                chrome: chrome(&locale),
            }
            .render()
            .expect("orgs list renders");
            assert_no_missing("orgs list", &locale, &list);

            let members = OrgMembersTemplate {
                org_id: 1,
                org_name: "Acme".into(),
                kind: "Native".into(),
                is_native: true,
                can_manage: true,
                can_rename: true,
                current_slug: "acme".into(),
                members: Vec::new(),
                invites: Vec::new(),
                chrome: chrome(&locale),
                can_delete: true,
                project_count: 0,
                member_count: 0,
                slug: "acme".into(),
            }
            .render()
            .expect("org members (native) renders");
            assert_no_missing("org members native", &locale, &members);

            for kind in ["Forseti", "Personal"] {
                let non_native = OrgMembersTemplate {
                    org_id: 1,
                    org_name: "Acme".into(),
                    kind: kind.into(),
                    is_native: false,
                    can_manage: false,
                    can_rename: false,
                    current_slug: "acme".into(),
                    members: Vec::new(),
                    invites: Vec::new(),
                    chrome: chrome(&locale),
                    can_delete: false,
                    project_count: 0,
                    member_count: 0,
                    slug: "acme".into(),
                }
                .render()
                .expect("org members (non-native) renders");
                assert_no_missing("org members non-native", &locale, &non_native);
            }

            let invite = InviteAcceptTemplate {
                token: "tok".into(),
                org_name: "Acme".into(),
                role: "owner".into(),
                csrf_token: "csrf".into(),
                error: None,
                locale: locale.clone(),
            }
            .render()
            .expect("invite accept renders");
            assert_no_missing("invite accept", &locale, &invite);
        }
    }

    #[test]
    fn non_member_org_is_rejected() {
        assert!(!can_switch_to(42, &[10, 11], false));
    }

    #[test]
    fn member_org_is_allowed() {
        assert!(can_switch_to(11, &[10, 11], false));
    }

    #[test]
    fn system_org_rejected_for_normal_user() {
        // Even if somehow a user is listed as a member of org 1, they can't switch to it.
        assert!(!can_switch_to(SYSTEM_ORG_ID, &[SYSTEM_ORG_ID, 10], false));
    }

    #[test]
    fn superuser_may_switch_to_any_org_including_system() {
        assert!(can_switch_to(SYSTEM_ORG_ID, &[], true));
        assert!(can_switch_to(42, &[], true));
        assert!(can_switch_to(99, &[], true));
    }

    #[test]
    fn strands_org_sole_owner_strands() {
        assert!(strands_org(true, 1));
    }

    #[test]
    fn strands_org_owner_with_second_owner_does_not_strand() {
        assert!(!strands_org(true, 2));
    }

    #[test]
    fn strands_org_non_owner_never_strands() {
        assert!(!strands_org(false, 1));
    }

    // Browsers submit a blank optional expiry as `ttl_secs=`; that must default,
    // not 400 (regression: F4).
    #[test]
    fn invite_form_blank_ttl_deserializes_to_none() {
        let form: CreateInviteForm =
            serde_urlencoded::from_str("role=member&ttl_secs=").expect("blank ttl must parse");
        assert_eq!(form.role, "member");
        assert_eq!(form.ttl_secs, None);
    }

    #[test]
    fn invite_form_numeric_ttl_parses() {
        let form: CreateInviteForm = serde_urlencoded::from_str("role=member&ttl_secs=3600")
            .expect("numeric ttl must parse");
        assert_eq!(form.ttl_secs, Some(3600));
    }

    #[test]
    fn invite_ttl_is_clamped_to_sane_bounds() {
        assert_eq!(clamp_invite_ttl(i64::MAX), MAX_INVITE_TTL_SECS);
        assert_eq!(clamp_invite_ttl(i64::MIN), MIN_INVITE_TTL_SECS);
        assert_eq!(clamp_invite_ttl(-1), MIN_INVITE_TTL_SECS);
        assert_eq!(clamp_invite_ttl(0), MIN_INVITE_TTL_SECS);
        assert_eq!(clamp_invite_ttl(DEFAULT_INVITE_TTL_SECS), 7 * 24 * 3600);
        assert_eq!(clamp_invite_ttl(3600), 3600);
    }

    #[test]
    fn invite_form_invalid_ttl_still_errors() {
        let res: Result<CreateInviteForm, _> =
            serde_urlencoded::from_str("role=member&ttl_secs=abc");
        assert!(
            res.is_err(),
            "non-numeric ttl must not be silently swallowed"
        );
    }

    #[tokio::test]
    async fn database_errors_stay_off_the_org_pages() {
        let closed = crate::db::open_test_pool().await;
        closed.close().await;
        let pool = crate::db::open_test_pool().await;
        let (mut state, _channels) = AppState::for_test(pool.clone());
        let iss = "https://idp.test";
        let user = users::upsert_from_oidc(&pool, iss, "db-error", None, None)
            .await
            .unwrap();
        let org = create_native_org(&pool, user.user_id, "acme", "Acme")
            .await
            .unwrap();

        let auth = || {
            Some(Extension(AuthContext::User {
                iss: iss.into(),
                sub: "db-error".into(),
                principal_id: stackpit_auth::PrincipalId::Session(uuid::Uuid::new_v4()),
            }))
        };
        let active = || ActiveOrg::bare(org, Some(Role::Owner));
        let rename = |state: AppState, slug: &str| {
            set_org_slug(
                State(state),
                active(),
                auth(),
                Chrome(chrome(&langid!("en"))),
                Path(org),
                Form(RenameSlugForm { slug: slug.into() }),
            )
        };
        async fn read(resp: axum::response::Response) -> (StatusCode, String) {
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        }

        let (status, body) = read(rename(state.clone(), "!").await.into_response()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("slug cannot be empty"), "{body}");

        state.writer_pool = closed;
        let renamed = rename(state.clone(), "new-slug").await.into_response();
        let invited = create_org_invite(
            State(state),
            active(),
            auth(),
            Path(org),
            Form(serde_urlencoded::from_str("role=member").unwrap()),
        )
        .await
        .into_response();
        for resp in [renamed, invited] {
            let (status, body) = read(resp).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert!(body.contains("internal server error"), "{body}");
            assert!(!body.contains("pool"), "{body}");
        }
    }

    #[tokio::test]
    async fn admin_token_can_invite_and_rename() {
        let pool = crate::db::open_test_pool().await;
        let (state, _channels) = AppState::for_test(pool.clone());
        let org = crate::queries::projects::upsert_organization(&pool, "synced", None)
            .await
            .unwrap() as i64;
        let auth = || Some(Extension(AuthContext::Admin));
        let active = || ActiveOrg::bare(SYSTEM_ORG_ID, None);

        let invited = create_org_invite(
            State(state.clone()),
            active(),
            auth(),
            Path(org),
            Form(serde_urlencoded::from_str("role=owner").unwrap()),
        )
        .await
        .into_response();
        assert_eq!(invited.status(), StatusCode::OK);
        assert_eq!(list_org_invites(&pool, org).await.unwrap().len(), 1);

        let renamed = set_org_slug(
            State(state),
            active(),
            auth(),
            Chrome(chrome(&langid!("en"))),
            Path(org),
            Form(RenameSlugForm {
                slug: "renamed".into(),
            }),
        )
        .await
        .into_response();
        assert_eq!(renamed.status(), StatusCode::SEE_OTHER);
        assert_eq!(get_org(&pool, org).await.unwrap().unwrap().slug, "renamed");
    }

    // Native creation is refused with the localized message once the licence's
    // org cap is reached, and allowed again when the licence lifts it.
    #[tokio::test]
    async fn create_org_is_refused_at_the_licence_cap() {
        let pool = crate::db::open_test_pool().await;
        let (state, _channels) = AppState::for_test(pool.clone());
        let iss = "https://idp.test";
        let user = users::upsert_from_oidc(&pool, iss, "cap-user", None, None)
            .await
            .unwrap();
        let personal = crate::queries::orgs::ensure_personal_org(&pool, user.user_id)
            .await
            .unwrap();

        let capped =
            crate::commercial::LicenseStatus::Active(crate::commercial::license::License {
                license_id: "t".into(),
                customer: "T".into(),
                email: "t@e.test".into(),
                issued_at: chrono::Utc::now(),
                expires_at: Some(chrono::Utc::now() + chrono::Duration::days(30)),
                features: Vec::new(),
                max_orgs: Some(0),
                tier: "business".into(),
                product: "stackpit".into(),
            });
        state.license.swap(capped);

        let call = |name: &str| {
            create_org(
                State(state.clone()),
                ActiveOrg::bare(personal, Some(Role::Owner)),
                Some(Extension(AuthContext::User {
                    iss: iss.into(),
                    sub: "cap-user".into(),
                    principal_id: stackpit_auth::PrincipalId::Session(uuid::Uuid::new_v4()),
                })),
                Chrome(chrome(&langid!("en"))),
                Form(CreateOrgForm {
                    name: name.into(),
                    slug: None,
                }),
            )
        };

        let resp = call("Capped").await.into_response();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(
            body.contains("organization limit is reached"),
            "expected the localized cap message, got: {body}"
        );
        assert_eq!(
            count_user_native_orgs(&pool, user.user_id).await.unwrap(),
            0
        );

        state
            .license
            .swap(crate::commercial::LicenseStatus::Unlicensed);
        let resp = call("Allowed").await.into_response();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            count_user_native_orgs(&pool, user.user_id).await.unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn create_org_with_an_oversized_name_is_400() {
        let pool = crate::db::open_test_pool().await;
        let (state, _channels) = AppState::for_test(pool.clone());
        let iss = "https://idp.test";
        let user = users::upsert_from_oidc(&pool, iss, "long-name", None, None)
            .await
            .unwrap();
        let resp = create_org(
            State(state),
            ActiveOrg::bare(SYSTEM_ORG_ID, Some(Role::Member)),
            Some(Extension(AuthContext::User {
                iss: iss.into(),
                sub: "long-name".into(),
                principal_id: stackpit_auth::PrincipalId::Session(uuid::Uuid::new_v4()),
            })),
            Chrome(chrome(&langid!("en"))),
            Form(CreateOrgForm {
                name: "n".repeat(201),
                slug: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(
            body.contains("name must be at most 200 characters"),
            "{body}"
        );
        assert_eq!(
            count_user_native_orgs(&pool, user.user_id).await.unwrap(),
            0
        );
    }
}
