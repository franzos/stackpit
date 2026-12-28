use askama::Template;
use axum::extract::{DefaultBodyLimit, Path};
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::Router;

use crate::server::AppState;

pub mod admin;
pub mod alerts;
pub mod auth;
pub mod browser_defaults;
pub mod bulk;
pub mod charts;
pub(crate) mod chrome;
pub mod event_detail;
pub mod event_list;
pub mod event_type_list;
#[allow(dead_code)]
pub mod filters;
pub(crate) mod flash;
pub mod integrations;
pub mod issue_detail;
pub mod issue_list;
pub mod lang;
pub mod login;
pub mod logs;
pub mod metrics;
pub mod monitors;
pub mod new_project;
pub mod notify_queue;
pub mod orgs;
pub mod profiles;
pub mod project_filters;
pub mod project_integrations;
pub mod project_list;
pub mod project_settings;
pub mod provision;
pub mod release_detail;
pub mod release_health;
pub mod release_list;
pub mod replays;
pub mod spans;
pub mod trace_list;
pub mod transactions;
pub mod utils;

pub fn routes() -> Router<AppState> {
    let router = Router::new()
        .route(
            "/",
            get(|| async { axum::response::Redirect::permanent("/web/projects/") }),
        )
        // -- project routes --
        .route("/web/projects/", get(project_list::handler))
        .route(
            "/web/projects/new",
            get(new_project::form).post(new_project::create),
        )
        // Where `POST /web/projects/new` lands: the DSN page rebuilt from the
        // database, so a refresh cannot re-create the project.
        .route(
            "/web/projects/{project_id}/created",
            get(new_project::created),
        )
        .route("/web/projects/{project_id}/", get(issue_list::handler))
        // Looks like the parent of the issue-detail route, so people trim the
        // fingerprint off the URL and land on it. The issue stream lives one level up.
        .route(
            "/web/projects/{project_id}/issues/",
            get(redirect_to_issue_stream),
        )
        .route(
            "/web/projects/{project_id}/issues/{fingerprint}/",
            get(issue_detail::handler),
        )
        .route(
            "/web/projects/{project_id}/issues/{fingerprint}/status",
            post(issue_detail::update_status),
        )
        .route(
            "/web/projects/{project_id}/issues/{fingerprint}/discard",
            post(issue_detail::toggle_discard),
        )
        .route(
            "/web/projects/{project_id}/issues/{fingerprint}/external",
            post(issue_detail::create_external_issue),
        )
        .route(
            "/web/projects/{project_id}/issues/{fingerprint}/external/{link_id}/delete",
            post(issue_detail::delete_external_link),
        )
        .route(
            "/web/projects/{project_id}/events/{event_id}/",
            get(event_detail::handler),
        )
        .route(
            "/web/projects/{project_id}/events/{event_id}/attachments/{filename}",
            get(event_detail::download_attachment),
        )
        .route(
            "/web/projects/{project_id}/transactions/",
            get(transactions::list_handler),
        )
        .route(
            "/web/projects/{project_id}/transactions/detail",
            get(transactions::detail_handler),
        )
        .route("/web/projects/{project_id}/logs/", get(logs::list_handler))
        .route(
            "/web/projects/{project_id}/spans/",
            get(spans::list_handler),
        )
        .route(
            "/web/projects/{project_id}/metrics/",
            get(metrics::list_handler),
        )
        .route(
            "/web/projects/{project_id}/metrics/{*mri}",
            get(metrics::detail_handler),
        )
        .route(
            "/web/projects/{project_id}/profiles/",
            get(profiles::list_handler),
        )
        .route(
            "/web/projects/{project_id}/profiles/{event_id}/",
            get(profiles::detail_handler),
        )
        .route(
            "/web/projects/{project_id}/replays/",
            get(replays::list_handler),
        )
        .route(
            "/web/projects/{project_id}/replays/{event_id}/",
            get(replays::detail_handler),
        )
        .route(
            "/web/projects/{project_id}/user-reports/",
            get(event_type_list::user_reports_handler),
        )
        .route(
            "/web/projects/{project_id}/client-reports/",
            get(event_type_list::client_reports_handler),
        )
        .route(
            "/web/projects/{project_id}/health/",
            get(release_health::handler),
        )
        .route(
            "/web/projects/{project_id}/releases/{version}/",
            get(release_detail::handler),
        )
        .route(
            "/web/projects/{project_id}/monitors/",
            get(monitors::list_handler),
        )
        .route(
            "/web/projects/{project_id}/monitors/{slug}/",
            get(monitors::detail_handler),
        )
        .route(
            "/web/projects/{project_id}/settings/",
            get(project_settings::handler),
        )
        .route(
            "/web/projects/{project_id}/settings/name",
            post(project_settings::set_name),
        )
        .route(
            "/web/projects/{project_id}/settings/repos",
            post(project_settings::add_repo),
        )
        .route(
            "/web/projects/{project_id}/settings/repos/{repo_id}/delete",
            post(project_settings::delete_repo),
        )
        .route(
            "/web/projects/{project_id}/settings/retention",
            post(project_settings::set_retention),
        )
        .route(
            "/web/projects/{project_id}/settings/keys/",
            get(project_settings::keys_handler),
        )
        .route(
            "/web/projects/{project_id}/settings/keys/create",
            post(project_settings::create_key),
        )
        .route(
            "/web/projects/{project_id}/settings/keys/{public_key}/delete",
            post(project_settings::delete_key),
        )
        .route(
            "/web/projects/{project_id}/settings/sourcemaps/",
            get(project_settings::sourcemaps_handler),
        )
        .route(
            "/web/projects/{project_id}/settings/sourcemaps/generate",
            post(project_settings::generate_sourcemap_key),
        )
        .route(
            "/web/projects/{project_id}/settings/archive",
            post(project_settings::archive_project),
        )
        .route(
            "/web/projects/{project_id}/settings/unarchive",
            post(project_settings::unarchive_project),
        )
        .route(
            "/web/projects/{project_id}/settings/delete",
            post(project_settings::delete_project),
        )
        .route(
            "/web/projects/{project_id}/settings/move",
            post(project_settings::move_project),
        )
        // -- filter settings --
        .route(
            "/web/projects/{project_id}/settings/filters/",
            get(project_filters::handler),
        )
        .route(
            "/web/projects/{project_id}/settings/filters/inbound",
            post(project_filters::set_inbound_filters),
        )
        .route(
            "/web/projects/{project_id}/settings/filters/messages",
            post(project_filters::add_message_filter),
        )
        .route(
            "/web/projects/{project_id}/settings/filters/messages/{id}/delete",
            post(project_filters::delete_message_filter),
        )
        .route(
            "/web/projects/{project_id}/settings/filters/rate-limit",
            post(project_filters::set_rate_limit),
        )
        .route(
            "/web/projects/{project_id}/settings/filters/environments",
            post(project_filters::add_environment_filter),
        )
        .route(
            "/web/projects/{project_id}/settings/filters/environments/{id}/delete",
            post(project_filters::delete_environment_filter),
        )
        .route(
            "/web/projects/{project_id}/settings/filters/releases",
            post(project_filters::add_release_filter),
        )
        .route(
            "/web/projects/{project_id}/settings/filters/releases/{id}/delete",
            post(project_filters::delete_release_filter),
        )
        .route(
            "/web/projects/{project_id}/settings/filters/user-agents",
            post(project_filters::add_ua_filter),
        )
        .route(
            "/web/projects/{project_id}/settings/filters/user-agents/{id}/delete",
            post(project_filters::delete_ua_filter),
        )
        .route(
            "/web/projects/{project_id}/settings/filters/rules",
            post(project_filters::add_filter_rule),
        )
        .route(
            "/web/projects/{project_id}/settings/filters/rules/{id}/delete",
            post(project_filters::delete_filter_rule),
        )
        .route(
            "/web/projects/{project_id}/settings/filters/ip-blocks",
            post(project_filters::add_ip_block),
        )
        .route(
            "/web/projects/{project_id}/settings/filters/ip-blocks/{id}/delete",
            post(project_filters::delete_ip_block),
        )
        // -- bulk operations --
        .route("/web/events/bulk", post(bulk::events_bulk))
        .route("/web/projects/{project_id}/bulk", post(bulk::issues_bulk))
        .route(
            "/web/projects/{project_id}/user-reports/bulk",
            post(bulk::user_reports_bulk),
        )
        .route(
            "/web/projects/{project_id}/client-reports/bulk",
            post(bulk::client_reports_bulk),
        )
        .route(
            "/web/projects/{project_id}/monitors/{slug}/bulk",
            post(bulk::monitor_checkins_bulk),
        )
        // -- global settings: integrations --
        .route("/web/settings/integrations/", get(integrations::handler))
        .route(
            "/web/settings/integrations/new/webhook",
            get(integrations::new_webhook),
        )
        .route(
            "/web/settings/integrations/new/slack",
            get(integrations::new_slack),
        )
        .route(
            "/web/settings/integrations/new/email",
            get(integrations::new_email),
        )
        .route(
            "/web/settings/integrations/new/tracker",
            get(integrations::new_tracker),
        )
        .route(
            "/web/settings/integrations/create",
            post(integrations::create),
        )
        .route(
            "/web/settings/integrations/{id}/delete",
            post(integrations::delete),
        )
        .route(
            "/web/settings/integrations/{id}/global",
            post(integrations::set_global),
        )
        .route(
            "/web/settings/integrations/{id}/test",
            post(integrations::test_integration),
        )
        .route(
            "/web/settings/integrations/{id}/",
            get(integrations::detail),
        )
        .route(
            "/web/settings/integrations/{id}/exclude",
            post(integrations::exclude),
        )
        .route(
            "/web/settings/integrations/{id}/include",
            post(integrations::un_exclude),
        )
        // -- global settings: delivery queue --
        .route("/web/settings/queue/", get(notify_queue::handler))
        .route(
            "/web/settings/queue/{id}/replay",
            post(notify_queue::replay),
        )
        .route(
            "/web/settings/queue/{id}/cancel",
            post(notify_queue::cancel),
        )
        // -- global settings: browser defaults --
        .route(
            "/web/settings/defaults/",
            get(browser_defaults::handler).post(browser_defaults::save_defaults),
        )
        .route(
            "/web/settings/defaults/clear",
            post(browser_defaults::clear_defaults),
        )
        // -- locale switch --
        .route("/web/lang/{code}", get(lang::get_lang))
        .route("/web/settings/language", post(lang::post_language))
        // -- global settings: alerts & digests --
        .route("/web/settings/alerts/", get(alerts::handler))
        .route(
            "/web/settings/alerts/rules/create",
            post(alerts::create_alert_rule),
        )
        .route(
            "/web/settings/alerts/rules/{id}/delete",
            post(alerts::delete_alert_rule),
        )
        .route(
            "/web/settings/alerts/notify/update",
            post(alerts::update_notify_types),
        )
        .route(
            "/web/settings/alerts/digests/create",
            post(alerts::create_digest_schedule),
        )
        .route(
            "/web/settings/alerts/digests/{id}/delete",
            post(alerts::delete_digest_schedule),
        )
        .route(
            "/web/settings/alerts/digests/{id}/test",
            post(alerts::test_digest_schedule),
        )
        // -- per-project integrations --
        .route(
            "/web/projects/{project_id}/settings/integrations/",
            get(project_integrations::handler),
        )
        .route(
            "/web/projects/{project_id}/settings/integrations/activate",
            post(project_integrations::activate),
        )
        .route(
            "/web/projects/{project_id}/settings/integrations/{id}/update",
            post(project_integrations::update),
        )
        .route(
            "/web/projects/{project_id}/settings/integrations/{id}/delete",
            post(project_integrations::deactivate),
        )
        .route(
            "/web/projects/{project_id}/settings/integrations/{id}/test",
            post(project_integrations::test),
        )
        // -- global views --
        .route("/web/events/", get(event_list::handler))
        // The web router carries no `NormalizePath` layer, so the list and the
        // per-trace page coexist on the same prefix.
        .route("/web/traces/", get(trace_list::handler))
        .route(
            "/web/traces/{trace_id}/",
            get(spans::org_trace_detail_handler),
        )
        .route("/web/releases/", get(release_list::handler))
        // -- org switcher --
        .route(
            "/web/organizations",
            get(orgs::orgs_index).post(orgs::create_org),
        )
        .route("/web/organizations/switch", post(orgs::switch_org))
        // -- org delete --
        .route("/web/organizations/{org_id}/delete", post(orgs::delete_org))
        // -- org members --
        .route(
            "/web/organizations/{org_id}/members",
            get(orgs::org_members),
        )
        .route("/web/organizations/{org_id}/slug", post(orgs::set_org_slug))
        // -- org member mutations --
        .route(
            "/web/organizations/{org_id}/members/{user_id}/remove",
            post(orgs::remove_org_member),
        )
        .route(
            "/web/organizations/{org_id}/members/{user_id}/role",
            post(orgs::set_org_member_role),
        )
        // -- org invites --
        .route(
            "/web/organizations/{org_id}/invites",
            post(orgs::create_org_invite),
        )
        .route(
            "/web/organizations/{org_id}/invites/{invite_id}/revoke",
            post(orgs::revoke_org_invite),
        )
        .route(
            "/web/invite/{token}",
            get(orgs::get_invite_accept).post(orgs::post_invite_accept),
        )
        // -- forseti org provisioning interstitial --
        .route(
            "/web/provision",
            get(provision::provision_form).post(provision::provision_submit),
        )
        // -- login --
        .route(
            "/web/login",
            get(login::login_form).post(login::handle_login),
        )
        .route("/web/logout", post(login::handle_logout))
        // -- SSO (OAuth/OIDC) --
        .route("/web/auth/login", get(auth::login))
        .route("/web/auth/callback", get(auth::callback))
        .route(
            "/web/auth/backchannel-logout",
            post(auth::backchannel_logout),
        )
        .route(
            "/web/auth/account-deletion",
            post(auth::account_deletion)
                .layer(DefaultBodyLimit::max(auth::ACCOUNT_DELETION_BODY_LIMIT)),
        )
        // -- superuser admin --
        .route("/web/admin/unassigned", get(admin::unassigned_view))
        .route(
            "/web/admin/projects/{id}/assign",
            post(admin::assign_project),
        )
        .route("/web/admin/users", get(admin::users_view))
        .route(
            "/web/admin/users/{id}/clear-email",
            post(admin::clear_user_email),
        )
        // -- commercial license (route table lives in src/commercial/) --
        .merge(crate::commercial::settings_page::router())
        // -- legacy redirects --
        .route(
            "/web/",
            get(|| async { axum::response::Redirect::permanent("/web/projects/") }),
        )
        .route("/web/{project_id}/", get(redirect_old_project));

    // Assets get their own router so compression reaches them and nothing else:
    // pages echo the search query alongside the CSRF token (BREACH).
    let mut assets = Router::new().route("/favicon.ico", get(favicon));
    for asset in ASSET_TABLE {
        assets = assets.route(asset.path, get(move || async move { serve_asset(asset) }));
    }
    router.merge(assets.layer(asset_compression()))
}

/// Site icon at the conventional root path, so clients that only look at the
/// host (MCP connectors, bookmarks) find it on either listener.
pub async fn favicon() -> impl IntoResponse {
    serve_asset(&ICON)
}

/// woff2 and png are already compressed; re-encoding them only burns CPU.
fn asset_compression() -> tower_http::compression::CompressionLayer<AssetCompression> {
    use tower_http::compression::predicate::{NotForContentType, Predicate, SizeAbove};

    tower_http::compression::CompressionLayer::new().compress_when(
        SizeAbove::new(512)
            .and(NotForContentType::IMAGES)
            .and(NotForContentType::const_new("font/")),
    )
}

type AssetCompression = tower_http::compression::predicate::And<
    tower_http::compression::predicate::And<
        tower_http::compression::predicate::SizeAbove,
        tower_http::compression::predicate::NotForContentType,
    >,
    tower_http::compression::predicate::NotForContentType,
>;

/// Pins the asset hash and the footer version in rendered HTML so snapshots
/// survive a CSS rebuild or a release bump.
#[cfg(test)]
pub(crate) fn redact_versions(html: String) -> String {
    html.replace(ASSET_VERSION, "ASSET_VERSION")
        .replace(&format!(">v{VERSION}<"), ">vVERSION<")
        .replace(&format!("&copy; {} ", current_year()), "&copy; YEAR ")
}

async fn redirect_to_issue_stream(
    project_id: Result<Path<u64>, axum::extract::rejection::PathRejection>,
) -> axum::response::Response {
    match project_id {
        Ok(Path(id)) => {
            axum::response::Redirect::permanent(&format!("/web/projects/{id}/")).into_response()
        }
        Err(_) => html_not_found(),
    }
}

async fn redirect_old_project(
    project_id: Result<Path<u64>, axum::extract::rejection::PathRejection>,
) -> axum::response::Response {
    match project_id {
        Ok(Path(id)) => {
            axum::response::Redirect::permanent(&format!("/web/projects/{id}/")).into_response()
        }
        // A non-numeric first segment (e.g. /web/alerts/) matches this legacy
        // route; render the styled 404 rather than leaking the parse error.
        Err(_) => html_not_found(),
    }
}

/// One bundled static asset. All are served immutable: the templates stamp
/// `?v=ASSET_VERSION` on the mutable ones, fonts are versioned by filename.
struct Asset {
    path: &'static str,
    content_type: &'static str,
    body: &'static [u8],
}

/// Hash of the asset bytes, from build.rs. Edited CSS or JS gets a fresh URL,
/// which is what lets the old one sit in the browser cache for a year.
pub const ASSET_VERSION: &str = env!("STACKPIT_ASSET_VERSION");

/// Release version, shown in the page footer.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Year for the footer copyright notice. Read per render so it never goes stale.
pub fn current_year() -> i32 {
    use chrono::Datelike;
    chrono::Utc::now().year()
}

const CACHE_IMMUTABLE: &str = "public, max-age=31536000, immutable";
const JS_CONTENT_TYPE: &str = "application/javascript; charset=utf-8";

const ICON: Asset = Asset {
    path: "/web/_assets/icon.png",
    content_type: "image/png",
    body: include_bytes!("../../assets/icon.png"),
};

static ASSET_TABLE: &[Asset] = &[
    Asset {
        path: "/web/_assets/style.css",
        content_type: "text/css",
        body: include_bytes!("../../templates/style.css"),
    },
    ICON,
    Asset {
        path: "/web/_assets/bulk.js",
        content_type: JS_CONTENT_TYPE,
        body: include_bytes!("../../static/bulk.js"),
    },
    Asset {
        path: "/web/_assets/chart.umd.min.js",
        content_type: JS_CONTENT_TYPE,
        body: include_bytes!("../../static/chart.umd.min.js"),
    },
    Asset {
        path: "/web/_assets/charts.js",
        content_type: JS_CONTENT_TYPE,
        body: include_bytes!("../../static/charts.js"),
    },
    Asset {
        path: "/web/_assets/confirm.js",
        content_type: JS_CONTENT_TYPE,
        body: include_bytes!("../../static/confirm.js"),
    },
    Asset {
        path: "/web/_assets/frames.js",
        content_type: JS_CONTENT_TYPE,
        body: include_bytes!("../../static/frames.js"),
    },
    Asset {
        path: "/web/_assets/select-all.js",
        content_type: JS_CONTENT_TYPE,
        body: include_bytes!("../../static/select-all.js"),
    },
    Asset {
        path: "/web/_assets/stop-propagation.js",
        content_type: JS_CONTENT_TYPE,
        body: include_bytes!("../../static/stop-propagation.js"),
    },
    Asset {
        path: "/web/_assets/email-provider.js",
        content_type: JS_CONTENT_TYPE,
        body: include_bytes!("../../static/email-provider.js"),
    },
    Asset {
        path: "/web/_assets/fonts/Inter-Regular.woff2",
        content_type: "font/woff2",
        body: include_bytes!("../../assets/fonts/Inter-Regular.woff2"),
    },
    Asset {
        path: "/web/_assets/fonts/Inter-Medium.woff2",
        content_type: "font/woff2",
        body: include_bytes!("../../assets/fonts/Inter-Medium.woff2"),
    },
    Asset {
        path: "/web/_assets/fonts/Inter-SemiBold.woff2",
        content_type: "font/woff2",
        body: include_bytes!("../../assets/fonts/Inter-SemiBold.woff2"),
    },
    Asset {
        path: "/web/_assets/fonts/Inter-Bold.woff2",
        content_type: "font/woff2",
        body: include_bytes!("../../assets/fonts/Inter-Bold.woff2"),
    },
    Asset {
        path: "/web/_assets/fonts/JetBrainsMono-Regular.woff2",
        content_type: "font/woff2",
        body: include_bytes!("../../assets/fonts/JetBrainsMono-Regular.woff2"),
    },
    Asset {
        path: "/web/_assets/fonts/JetBrainsMono-Medium.woff2",
        content_type: "font/woff2",
        body: include_bytes!("../../assets/fonts/JetBrainsMono-Medium.woff2"),
    },
];

fn serve_asset(asset: &Asset) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, asset.content_type),
            (header::CACHE_CONTROL, CACHE_IMMUTABLE),
        ],
        asset.body,
    )
}

/// Error type for HTML handlers. Renders through `html_error` so the page
/// looks identical. `From<anyhow::Error>` maps to 500 so query calls can use `?`.
#[derive(Debug)]
pub struct HtmlError(pub axum::http::StatusCode, pub String);

impl IntoResponse for HtmlError {
    fn into_response(self) -> axum::response::Response {
        html_error(self.0, &self.1)
    }
}

impl From<anyhow::Error> for HtmlError {
    fn from(e: anyhow::Error) -> Self {
        if !is_db_error(&e) {
            tracing::error!("{e:#}");
        }
        HtmlError(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            safe_error_message(&e),
        )
    }
}

fn is_db_error(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| cause.is::<sqlx::Error>())
}

/// Shown instead of a database error. Not localized yet: the flash/error page
/// strings it replaces come straight from `anyhow`.
const INTERNAL_ERROR_DETAIL: &str = "internal server error";

/// Message safe to render for the user. A DB error anywhere in the chain leaks
/// SQL and schema names, so it is logged in full and replaced; deliberate
/// application messages ("project not found", validation) pass through.
pub(crate) fn safe_error_message(e: &anyhow::Error) -> String {
    if is_db_error(e) {
        tracing::error!("database error: {e:#}");
        INTERNAL_ERROR_DETAIL.to_string()
    } else {
        e.to_string()
    }
}

/// Styled 404 page for unmatched or malformed `/web/` routes. Resolves at the
/// default locale: the router fallback and extractor rejections carry no request
/// context.
pub fn html_not_found() -> axum::response::Response {
    let detail = crate::i18n::lookup(&crate::locale::default_locale(), "error-not-found");
    html_error(axum::http::StatusCode::NOT_FOUND, &detail)
}

/// Minimal styled error page. Uses the same shell language as base.html but
/// without a sidebar so the page renders standalone.
pub fn html_error(status: axum::http::StatusCode, detail: &str) -> axum::response::Response {
    // Context-free call sites (5xx internals, extractor rejections) resolve at
    // the default locale. Handlers that carry a request locale use html_error_l.
    html_error_localized(status, detail, &crate::locale::default_locale())
}

/// Locale-aware error page. Call sites that already hold a request locale (e.g.
/// a `Chrome` extractor) pass it so the frame matches the localized `detail`.
pub(crate) fn html_error_localized(
    status: axum::http::StatusCode,
    detail: &str,
    locale: &crate::locale::LanguageIdentifier,
) -> axum::response::Response {
    let escaped_detail = crate::util::encoding::escape_html(detail);
    let lang = locale.to_string();
    let dir = crate::locale::dir_for(locale);
    let page_title = crate::i18n::lookup(locale, "error-page-title");
    let heading = crate::i18n::lookup(locale, "error-heading");
    let back = crate::i18n::lookup(locale, "error-back-projects");
    let asset_v = ASSET_VERSION;
    let body = format!(
        r#"<!DOCTYPE html>
<html lang="{lang}" dir="{dir}">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><meta name="color-scheme" content="light dark"><title>{page_title}</title>
<link rel="preload" href="/web/_assets/fonts/Inter-Regular.woff2" as="font" type="font/woff2" crossorigin>
<link rel="preload" href="/web/_assets/fonts/Inter-SemiBold.woff2" as="font" type="font/woff2" crossorigin>
<link rel="stylesheet" href="/web/_assets/style.css?v={asset_v}">
<link rel="icon" type="image/png" href="/web/_assets/icon.png?v={asset_v}"></head>
<body>
<div class="min-h-screen flex items-center justify-center px-6">
<div class="card card-pad max-w-lg w-full">
<div class="flex items-center gap-2 mb-4"><img src="/web/_assets/icon.png?v={asset_v}" alt="" width="22" height="22"><span class="font-semibold">Stackpit</span></div>
<div class="page-h1 mb-2">{heading} {}</div>
<p class="text-muted">{}</p>
<div class="mt-6"><a href="/web/projects/" class="btn btn-secondary">{back}</a></div>
</div>
</div>
</body></html>"#,
        status.as_u16(),
        escaped_detail,
    );
    (status, axum::response::Html(body)).into_response()
}

/// Renders an askama template; falls back to an error page on failure.
pub fn render_template(tmpl: &impl Template) -> axum::response::Response {
    match tmpl.render() {
        Ok(body) => axum::response::Html(body).into_response(),
        Err(e) => html_error(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            &e.to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db_error() -> anyhow::Error {
        anyhow::Error::from(sqlx::Error::RowNotFound)
            .context("loading project 7 from the projects table")
    }

    #[test]
    fn is_db_error_requires_sqlx_in_the_chain() {
        assert!(is_db_error(&db_error()));
        assert!(!is_db_error(&anyhow::anyhow!("x")));
    }

    #[test]
    fn db_errors_do_not_reach_the_user() {
        assert_eq!(safe_error_message(&db_error()), INTERNAL_ERROR_DETAIL);
    }

    #[test]
    fn application_messages_are_preserved() {
        let e = anyhow::anyhow!("project not found: 42");
        assert_eq!(safe_error_message(&e), "project not found: 42");
    }

    #[test]
    fn html_error_from_db_error_is_generic() {
        let err: HtmlError = db_error().into();
        assert_eq!(err.0, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(err.1, INTERNAL_ERROR_DETAIL);
    }

    // `/web/projects/{id}/issues/` looks like the parent of the issue-detail route
    // and used to 404. It now lands on the issue stream one level up.
    #[tokio::test]
    async fn issues_path_redirects_to_the_issue_stream() {
        use axum::response::IntoResponse;

        let resp = redirect_to_issue_stream(Ok(Path(42))).await;
        assert_eq!(resp.status(), axum::http::StatusCode::PERMANENT_REDIRECT);
        assert_eq!(
            resp.headers().get(axum::http::header::LOCATION).unwrap(),
            "/web/projects/42/"
        );

        // A non-numeric project id must not leak the extractor's parse error.
        let bad = html_not_found().into_response();
        assert_eq!(bad.status(), axum::http::StatusCode::NOT_FOUND);
    }

    #[test]
    fn chrome_err_masks_db_errors_but_keeps_app_messages() {
        let chrome = crate::html::chrome::PageChrome::new(
            "csrf".to_string(),
            crate::locale::default_locale(),
            "/web/projects/".to_string(),
        );
        assert_eq!(chrome.err(db_error()), "Error: internal server error");
        assert_eq!(
            chrome.err(anyhow::anyhow!("project not found: 42")),
            "Error: project not found: 42"
        );
    }

    // The per-project trace route is gone: there is one trace page and one URL
    // for it. Five of the old emitters were Askama string literals and two were
    // `format!` literals in Rust, and neither kind fails to compile when it is
    // missed — it 404s at runtime. So both trees get walked.
    #[test]
    fn nothing_emits_a_per_project_trace_url() {
        fn sources(dir: &std::path::Path, ext: &str, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).expect("read dir") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    sources(&path, ext, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some(ext) {
                    out.push(path);
                }
            }
        }

        /// Replace every Askama `{{ … }}` / `{% … %}` with a placeholder. A URL
        /// is otherwise cut at the first space, and interpolation in this
        /// codebase always carries inner spaces — so `/web/projects/{{ id
        /// }}/traces/` would read as an offender-free `/web/projects/{{`.
        fn flatten_interpolation(src: &str) -> String {
            let mut out = String::with_capacity(src.len());
            let mut rest = src;
            while let Some(at) = rest.find("{{").or_else(|| rest.find("{%")) {
                out.push_str(&rest[..at]);
                let close = if rest[at..].starts_with("{{") {
                    "}}"
                } else {
                    "%}"
                };
                match rest[at + 2..].find(close) {
                    Some(end) => {
                        let body = &rest[at..at + 2 + end + 2];
                        // Keep the newlines so reported line numbers stay true.
                        out.push('X');
                        out.extend(std::iter::repeat_n('\n', body.matches('\n').count()));
                        rest = &rest[at + 2 + end + 2..];
                    }
                    None => break,
                }
            }
            out.push_str(rest);
            out
        }

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        sources(&root.join("templates"), "html", &mut files);
        sources(&root.join("src"), "rs", &mut files);

        // Split so this file's own needle does not match itself, which lets the
        // walk cover `src/html/mod.rs` — where the deleted route lived.
        let needle = concat!("/web/", "projects/");
        let mut offenders = Vec::new();
        for path in files {
            let src = flatten_interpolation(&std::fs::read_to_string(&path).expect("read source"));
            for (idx, _) in src.match_indices(needle) {
                // Anything up to the next quote, angle bracket or newline is one
                // URL; a `/traces/` inside it is the dead route.
                let rest = &src[idx..];
                let end = rest.find(['"', '\'', '<', '>', '\n']).unwrap_or(rest.len());
                if rest[..end].contains("/traces/") {
                    let line = src[..idx].matches('\n').count() + 1;
                    offenders.push(format!(
                        "{}:{line}",
                        path.strip_prefix(root).unwrap_or(&path).display()
                    ));
                }
            }
        }

        assert!(
            offenders.is_empty(),
            "per-project trace URLs still emitted: {offenders:?}"
        );
    }

    // A nested <form> is invalid HTML: the parser drops the inner start tag and
    // lets the inner </form> close the outer one. On the bulk-action pages that
    // silently stranded the row checkboxes outside their form (so "delete
    // selected" could never submit an id) and dropped the inner form's layout
    // classes. Cheap to reintroduce, invisible in review, so guard the sources.
    #[test]
    fn no_template_nests_a_form() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("templates");
        let mut offenders = Vec::new();

        for entry in std::fs::read_dir(&dir).expect("templates dir") {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("html") {
                continue;
            }
            let src = strip_comments(&std::fs::read_to_string(&path).expect("read template"));
            let name = path.file_name().unwrap().to_string_lossy().into_owned();

            let mut depth = 0i32;
            for (idx, _) in src.match_indices('<') {
                let rest = &src[idx..];
                if rest.starts_with("</form") {
                    depth -= 1;
                } else if rest.starts_with("<form")
                    && rest[5..].starts_with(|c: char| c.is_whitespace() || c == '>')
                {
                    depth += 1;
                    if depth > 1 {
                        let line = src[..idx].matches('\n').count() + 1;
                        offenders.push(format!("{name}:{line} opens a form inside another"));
                    }
                }
            }
            assert_eq!(depth, 0, "unbalanced <form> tags in {name}");
        }

        assert!(offenders.is_empty(), "nested forms: {offenders:?}");
    }

    /// Drops Askama `{# … #}` and HTML `<!-- … -->` comments, so a `<form>`
    /// mentioned in prose does not count as markup.
    fn strip_comments(src: &str) -> String {
        let mut out = String::with_capacity(src.len());
        let mut rest = src;
        loop {
            let next = [("{#", "#}"), ("<!--", "-->")]
                .into_iter()
                .filter_map(|(open, close)| rest.find(open).map(|at| (at, open, close)))
                .min_by_key(|(at, _, _)| *at);
            let Some((at, open, close)) = next else {
                out.push_str(rest);
                return out;
            };
            out.push_str(&rest[..at]);
            match rest[at + open.len()..].find(close) {
                // Keep the newlines so reported line numbers stay true.
                Some(end) => {
                    let body = &rest[at..at + open.len() + end + close.len()];
                    out.extend(std::iter::repeat_n('\n', body.matches('\n').count()));
                    rest = &rest[at + open.len() + end + close.len()..];
                }
                None => {
                    out.push_str(&rest[at..]);
                    return out;
                }
            }
        }
    }
}
