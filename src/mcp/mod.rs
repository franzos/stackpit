//! MCP endpoint: Streamable HTTP transport, bearer-only auth.
//! Transport wiring lives in [`transport`]; the rmcp server in [`handler`];
//! identity and per-tool authorization in [`principal`]; the tool table in
//! [`tools`].

mod handler;
pub mod principal;
mod tools;
mod transport;

use std::num::NonZeroUsize;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::{FromRef, State};
use axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use lru::LruCache;
use parking_lot::Mutex;
use secrecy::SecretString;
use serde_json::{json, Value};
use stackpit_auth::{
    BearerGate, BearerGateConfig, JwksCache, JwtVerifierConfig, RevocationStore, UserProvisioner,
};

use crate::db::DbPool;
use crate::ingest::auth::{AuthCache, NegativeAuthCache};
use crate::oidc::client::OidcClient;
use crate::oidc::discovery::OidcSlot;
use crate::server::AppState;
use crate::util::crypto::SecretEncryptor;

pub use principal::PrincipalCache;
pub use transport::OriginPolicy;

pub const SCOPE_EVENTS_READ: &str = "stackpit:events:read";
pub const SCOPE_PROJECTS_READ: &str = "stackpit:projects:read";
pub const SCOPE_PROJECTS_WRITE: &str = "stackpit:projects:write";
/// Never advertised in `scopes_supported`: a client that sees no `scope` in the
/// challenge asks for everything published there, so listing this would make
/// every first connect prompt to create and archive projects. It arrives by
/// 403 step-up, which not every client implements -- Claude Code 2.1.220 does
/// not, so the two tools behind it are unreachable there by design.
pub const SCOPE_ADMIN: &str = "stackpit:admin";

/// The one set published to clients: `scopes_supported` in the RFC 9728
/// document and `scope` in the 401 challenge both read from here, so the two
/// surfaces cannot drift.
///
/// `openid` because OIDC Core §5.3.1 requires it for userinfo, and principal
/// resolution goes through userinfo -- Hydra doesn't enforce it, Keycloak and
/// Okta do. `offline_access` is the OIDC standard name; publishing Hydra's
/// `offline` alias instead breaks the client's refresh-token grant.
///
/// Issue triage (`SCOPE_PROJECTS_WRITE`) is published because it is the point
/// of the server, and step-up cannot deliver it to a client that doesn't
/// implement step-up. Project creation and archival stay behind
/// [`SCOPE_ADMIN`], so the destructive pair still costs a second consent.
pub const ADVERTISED_SCOPES: &[&str] = &[
    "openid",
    SCOPE_EVENTS_READ,
    SCOPE_PROJECTS_READ,
    SCOPE_PROJECTS_WRITE,
    "offline_access",
];

/// RFC 9728 §3.3: a metadata document whose `resource` does not match the
/// identifier implied by its own URL MUST be discarded, so the path suffix has
/// to mirror the resource identifier's path (`/mcp`).
pub const WELL_KNOWN_PATH: &str = "/.well-known/oauth-protected-resource/mcp";
/// Pre-RFC clients probe the bare path; kept as an alias.
const WELL_KNOWN_ROOT_PATH: &str = "/.well-known/oauth-protected-resource";

/// Shared via `AppState`. Mounted from configuration alone; the bearer gate is
/// built on the first request after OIDC discovery has landed in the slot.
pub struct McpRuntime {
    pub metadata: Arc<ResourceMetadata>,
    /// Renders challenges, including before the issuer has been discovered.
    pub challenge: BearerGate,
    gate: OnceLock<BearerGate>,
    spec: GateSpec,
    oidc: OidcSlot,
    pub origins: Arc<OriginPolicy>,
    /// Principals resolved from the IdP, keyed by token hash.
    pub principals: Arc<PrincipalCache>,
}

impl McpRuntime {
    pub fn new(spec: GateSpec, origins: OriginPolicy, oidc: OidcSlot) -> anyhow::Result<Self> {
        Ok(Self {
            metadata: Arc::new(ResourceMetadata::new(&spec.audience, &spec.issuer)),
            challenge: BearerGate::new(spec.config(None))?,
            gate: OnceLock::new(),
            spec,
            oidc,
            origins: Arc::new(origins),
            principals: Arc::new(PrincipalCache::new()),
        })
    }

    /// `None` until discovery has published a client.
    pub(crate) fn gate(&self) -> Option<&BearerGate> {
        if let Some(gate) = self.gate.get() {
            return Some(gate);
        }
        let client = self.oidc.client()?;
        Some(self.gate.get_or_init(|| {
            BearerGate::with_client(client.http_client(), self.spec.config(Some(&client)))
        }))
    }
}

/// The configuration half of the bearer gate; the discovered client supplies the rest.
pub struct GateSpec {
    pub audience: String,
    pub issuer: String,
    pub resource_metadata_url: String,
    /// Explicit override; falls back to discovery's introspection endpoint.
    pub introspection_url: Option<String>,
    pub introspection_client_id: Option<String>,
    pub introspection_client_secret: Option<SecretString>,
    pub jwks_url: Option<url::Url>,
    pub jwks_cache_ttl_secs: u64,
    pub cache_ttl_secs: u64,
    pub cache_max_ttl_secs: u64,
    pub provisioner: Option<Arc<dyn UserProvisioner>>,
    pub revocation: Option<Arc<dyn RevocationStore>>,
}

impl GateSpec {
    /// Without `oidc` the gate validates nothing and only renders challenges.
    fn config(&self, oidc: Option<&OidcClient>) -> BearerGateConfig {
        let base = BearerGateConfig {
            introspection_url: None,
            audience: self.audience.clone(),
            resource_metadata_url: self.resource_metadata_url.clone(),
            challenge_scope: ADVERTISED_SCOPES.join(" "),
            realm: "stackpit".to_string(),
            expected_issuer: Some(self.issuer.clone()),
            // Empty disables the opaque arm's `client_id` fallback: accepting
            // the *web* client here would make every web-session token a valid
            // /mcp credential the moment introspection is configured.
            client_id: String::new(),
            jwt_login_client_id: String::new(),
            allow_audience_less_opaque: false,
            // MCP accepts only tokens the authorization server issued for this
            // resource; a static config secret is not one.
            admin_token: None,
            introspection_client_id: None,
            introspection_client_secret: None,
            cache_ttl_secs: self.cache_ttl_secs,
            cache_max_ttl_secs: self.cache_max_ttl_secs,
            provisioner: None,
            revocation: None,
            jwt: None,
        };
        let Some(oidc) = oidc else {
            return base;
        };
        // The handle's cache by default; an explicit `auth.mcp.jwks_url` gets its
        // own cache but shares the OIDC HTTP client pool.
        let jwks_override = self
            .jwks_url
            .as_ref()
            .filter(|url| **url != oidc.jwks_uri())
            .map(|url| {
                JwksCache::new(
                    oidc.http_client(),
                    url.clone(),
                    crate::oidc::client::jwks_cache_config(self.jwks_cache_ttl_secs),
                )
            });
        BearerGateConfig {
            introspection_url: self
                .introspection_url
                .clone()
                .or_else(|| oidc.introspection_endpoint()),
            jwt_login_client_id: oidc.client_id().to_string(),
            introspection_client_id: self.introspection_client_id.clone(),
            introspection_client_secret: self.introspection_client_secret.clone(),
            provisioner: self.provisioner.clone(),
            revocation: self.revocation.clone(),
            jwt: Some(JwtVerifierConfig {
                discovery: oidc.discovery_handle(),
                jwks_override,
            }),
            ..base
        }
    }
}

/// The slice of `AppState` the MCP surface needs, so the transport handler is
/// exercisable without building a whole `AppState`.
#[derive(Clone)]
pub struct McpState {
    /// Reconcile writes and the membership read that follows it share one pool
    /// so the read always sees the write.
    pub auth_pool: DbPool,
    /// Tool reads.
    pub pool: DbPool,
    /// Tool writes. `mcp_writer_pool` is not available here: it belongs to the
    /// JIT provisioner inside the gate.
    pub writer_pool: DbPool,
    pub oidc: Option<Arc<OidcClient>>,
    /// Decrypts integration secrets for the tracker tool.
    pub encryptor: Option<Arc<SecretEncryptor>>,
    /// Gates the tracker tool behind `Feature::Integrations`.
    pub license: crate::commercial::LicenseHandle,
    /// Ingest auth caches, flushed when a tool archives a project.
    pub auth_cache: AuthCache,
    pub negative_auth_cache: NegativeAuthCache,
    /// Absolute base for the deep links tools hand to external systems.
    pub web_base: String,
    /// `None` only defensively; the routes mount solely when MCP is configured.
    pub runtime: Option<Arc<McpRuntime>>,
}

impl FromRef<AppState> for McpState {
    fn from_ref(state: &AppState) -> Self {
        Self {
            auth_pool: state.auth_pool.clone(),
            pool: state.pool.clone(),
            writer_pool: state.writer_pool.clone(),
            oidc: state.oidc.client(),
            encryptor: state.encryptor.clone(),
            license: state.license.clone(),
            auth_cache: state.auth_cache.clone(),
            negative_auth_cache: state.negative_auth_cache.clone(),
            web_base: state.config.server.web_base(),
            runtime: state.mcp.clone(),
        }
    }
}

/// Well-known is public; `/mcp` requires a bearer token.
pub fn routes(runtime: &Arc<McpRuntime>) -> Router<AppState> {
    well_known_routes().merge(transport::routes(runtime))
}

fn well_known_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    McpState: FromRef<S>,
{
    Router::<S>::new()
        .route(WELL_KNOWN_PATH, get(well_known_handler))
        .route(WELL_KNOWN_ROOT_PATH, get(well_known_handler))
}

// RFC 9728 resource-metadata document

/// Built once at startup; Arc-shared so handlers don't re-serialize per request.
#[derive(Debug, Clone)]
pub struct ResourceMetadata {
    body: Value,
}

impl ResourceMetadata {
    /// `scopes_supported` deliberately leaves out the admin scope. A client that
    /// sees no `scope` in the challenge asks for everything advertised here, so
    /// listing it would make every first connect prompt for admin; it arrives
    /// through 403 step-up instead.
    pub fn new(audience: &str, authorization_server: &str) -> Self {
        let body = json!({
            "resource": audience,
            "authorization_servers": [authorization_server],
            "scopes_supported": ADVERTISED_SCOPES,
            "bearer_methods_supported": ["header"],
        });
        Self { body }
    }

    pub fn body(&self) -> &Value {
        &self.body
    }
}

/// RFC 9728 metadata is meant to be publicly readable, and a browser-based
/// client fetches it cross-origin before it holds any credential.
async fn well_known_handler(State(state): State<McpState>) -> impl IntoResponse {
    let public = [(ACCESS_CONTROL_ALLOW_ORIGIN, "*")];
    let body = match &state.runtime {
        Some(rt) => rt.metadata.body().clone(),
        // Defensive: route is only mounted when MCP is configured.
        None => {
            return (
                StatusCode::NOT_FOUND,
                public,
                Json(json!({ "error": "not found" })),
            )
        }
    };
    (StatusCode::OK, public, Json(body))
}

// JIT user provisioner (LRU dampens upserts during token refresh cycles)

const PROVISION_TTL: Duration = Duration::from_secs(300);
const PROVISION_LRU_CAP: usize = 1024;

pub(crate) struct DbProvisioner {
    pub pool: DbPool,
    seen: Mutex<LruCache<(String, String), Instant>>,
}

impl DbProvisioner {
    pub fn new(pool: DbPool) -> Self {
        let cap = NonZeroUsize::new(PROVISION_LRU_CAP).expect("PROVISION_LRU_CAP is non-zero");
        Self {
            pool,
            seen: Mutex::new(LruCache::new(cap)),
        }
    }
}

#[async_trait::async_trait]
impl UserProvisioner for DbProvisioner {
    async fn provision(&self, iss: &str, sub: &str) -> stackpit_auth::ProvisionResult {
        // Fast path: skip the DB write if seen within the TTL window.
        {
            let mut seen = self.seen.lock();
            if let Some(t) = seen.get(&(iss.to_string(), sub.to_string())) {
                if t.elapsed() < PROVISION_TTL {
                    return Ok(());
                }
            }
        }

        let user =
            match crate::queries::users::upsert_from_oidc(&self.pool, iss, sub, None, None).await {
                Ok(u) => u,
                Err(e) => {
                    // Don't touch the LRU; next request retries the upsert.
                    return Err(stackpit_auth::BackendError::Backend(format!("{e:#}")));
                }
            };

        if let Err(e) = crate::queries::orgs::ensure_personal_org(&self.pool, user.user_id).await {
            // Don't touch the LRU; next request retries both steps.
            return Err(stackpit_auth::BackendError::Backend(format!("{e:#}")));
        }

        self.seen
            .lock()
            .put((iss.to_string(), sub.to_string()), Instant::now());
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub const TEST_AUDIENCE: &str = "https://stackpit.example.com/mcp";
    pub const TEST_ISSUER: &str = "https://idp.test";
    pub const TEST_METADATA_URL: &str =
        "https://stackpit.example.com/.well-known/oauth-protected-resource/mcp";

    pub fn spec() -> GateSpec {
        GateSpec {
            audience: TEST_AUDIENCE.to_string(),
            issuer: TEST_ISSUER.to_string(),
            resource_metadata_url: TEST_METADATA_URL.to_string(),
            introspection_url: None,
            introspection_client_id: None,
            introspection_client_secret: None,
            jwks_url: None,
            jwks_cache_ttl_secs: 60,
            cache_ttl_secs: 0,
            cache_max_ttl_secs: 30,
            provisioner: None,
            revocation: None,
        }
    }

    /// Renders challenges only.
    pub fn gate() -> BearerGate {
        BearerGate::new(spec().config(None)).expect("test HTTP client builds")
    }

    pub fn runtime_with(oidc: OidcSlot) -> Arc<McpRuntime> {
        let origins = OriginPolicy::new(
            Some("https://stackpit.example.com/"),
            TEST_AUDIENCE,
            &["https://claude.ai".to_string()],
        );
        Arc::new(McpRuntime::new(spec(), origins, oidc).expect("test HTTP client builds"))
    }

    /// Discovery has not landed; the transport tests stub the bearer layer.
    pub fn runtime() -> Arc<McpRuntime> {
        runtime_with(OidcSlot::default())
    }

    /// No OIDC client, so principal resolution fails closed; the transport and
    /// discovery tests never need one.
    pub async fn state() -> McpState {
        state_with_pool(crate::db::open_test_pool().await).await
    }

    pub async fn state_with_pool(pool: DbPool) -> McpState {
        McpState {
            auth_pool: pool.clone(),
            pool: pool.clone(),
            writer_pool: pool,
            oidc: None,
            encryptor: None,
            license: crate::commercial::fully_licensed(),
            auth_cache: AuthCache::default(),
            negative_auth_cache: NegativeAuthCache::default(),
            web_base: "https://stackpit.example.com".to_string(),
            runtime: Some(runtime()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::oidc::discovery::OidcReady;
    use crate::queries::orgs::list_memberships;
    use crate::queries::users::find_by_iss_sub;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    async fn well_known(path: &str) -> (StatusCode, axum::http::HeaderMap, Value) {
        let resp = well_known_routes()
            .with_state(state().await)
            .oneshot(
                HttpRequest::builder()
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, serde_json::from_slice(&body).unwrap())
    }

    // RFC 9728 3.3: a document whose `resource` mismatches the identifier
    // implied by its URL MUST be discarded, so the path has to carry `/mcp`.
    #[tokio::test]
    async fn metadata_is_served_path_aware_and_at_the_root_alias() {
        for path in [WELL_KNOWN_PATH, WELL_KNOWN_ROOT_PATH] {
            let (status, _, body) = well_known(path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(body["resource"], TEST_AUDIENCE, "{path}");
            assert_eq!(
                body["authorization_servers"],
                json!([TEST_ISSUER]),
                "{path}"
            );
        }
    }

    // A browser client fetches this cross-origin before it holds a credential.
    #[tokio::test]
    async fn metadata_is_readable_cross_origin() {
        let (_, headers, _) = well_known(WELL_KNOWN_PATH).await;
        assert_eq!(headers.get(ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(), "*");
    }

    // Clients that see no `scope` in the challenge ask for everything listed
    // here, so advertising the write or admin scope would make every first
    // connect prompt for admin.
    #[tokio::test]
    async fn the_admin_scope_is_never_advertised() {
        let (_, _, body) = well_known(WELL_KNOWN_PATH).await;
        assert_eq!(
            body["scopes_supported"],
            json!([
                "openid",
                SCOPE_EVENTS_READ,
                SCOPE_PROJECTS_READ,
                SCOPE_PROJECTS_WRITE,
                "offline_access"
            ]),
        );
        assert!(
            !ADVERTISED_SCOPES.contains(&SCOPE_ADMIN),
            "advertising admin makes every first connect an admin consent",
        );
    }

    async fn post_mcp(rt: &Arc<McpRuntime>, bearer: Option<&str>) -> axum::response::Response {
        post_mcp_to(state().await, rt, bearer).await
    }

    async fn post_mcp_to(
        mut state: McpState,
        rt: &Arc<McpRuntime>,
        bearer: Option<&str>,
    ) -> axum::response::Response {
        state.runtime = Some(rt.clone());
        let mut req = HttpRequest::builder()
            .method("POST")
            .uri("/mcp")
            .header("host", "stackpit.example.com")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if let Some(token) = bearer {
            req = req.header("authorization", format!("Bearer {token}"));
        }
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-11-25" },
        });
        transport::routes::<McpState>(rt)
            .with_state(state)
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }

    fn signed_token() -> String {
        use oidc_relying_party::test_support::{rsa_key, sign_id_token, unix_now};
        let key = rsa_key();
        sign_id_token(
            &key,
            Some(key.kid()),
            &json!({
                "iss": TEST_ISSUER,
                "sub": "alice",
                "aud": [TEST_AUDIENCE],
                "scope": SCOPE_EVENTS_READ,
                "iat": unix_now(),
                "exp": unix_now() + 300,
            }),
        )
    }

    fn discovered_client() -> OidcReady {
        use oidc_relying_party::discovery::DiscoveryHandle;
        use oidc_relying_party::test_support::{jwks, rsa_key};
        let cache = JwksCache::new(
            reqwest::Client::new(),
            url::Url::parse("http://127.0.0.1:0/jwks").unwrap(),
            crate::oidc::client::jwks_cache_config(60),
        );
        cache.prime_raw(&jwks(&[rsa_key()]).to_string()).unwrap();
        let discovery =
            DiscoveryHandle::fixed(crate::oidc::client::test_discovery(TEST_ISSUER), cache);
        OidcReady {
            client: Arc::new(OidcClient::for_test("stackpit-web", discovery)),
        }
    }

    // RFC 9728 5.1: the challenge carries the metadata URL, so a client can
    // start authorizing while the issuer is still being discovered.
    #[tokio::test]
    async fn before_discovery_a_tokenless_request_gets_the_challenge() {
        let resp = post_mcp(&runtime(), None).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let www = resp.headers()[axum::http::header::WWW_AUTHENTICATE]
            .to_str()
            .unwrap();
        assert!(www.contains(TEST_METADATA_URL), "{www}");
    }

    #[tokio::test]
    async fn before_discovery_a_token_is_not_rejected_as_invalid() {
        let resp = post_mcp(&runtime(), Some(&signed_token())).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(resp
            .headers()
            .get(axum::http::header::WWW_AUTHENTICATE)
            .is_none());
    }

    #[tokio::test]
    async fn the_gate_binds_once_discovery_lands() {
        let slot = OidcSlot::default();
        let rt = runtime_with(slot.clone());
        assert!(rt.gate().is_none());

        slot.publish(discovered_client());
        let resp = post_mcp(&rt, Some(&signed_token())).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = post_mcp(&rt, Some("not-a-token")).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_live_token_of_a_deleted_account_is_refused_and_provisions_nothing() {
        let origins = || OriginPolicy::new(None, TEST_AUDIENCE, &[]);
        for known in [true, false] {
            let pool = crate::db::open_test_pool().await;
            let state = state_with_pool(pool.clone()).await;
            let live_runtime = || {
                let spec = GateSpec {
                    provisioner: Some(Arc::new(DbProvisioner::new(pool.clone()))),
                    revocation: Some(
                        crate::oidc::revocations::DbRevocationStore::new(pool.clone()).into_arc(),
                    ),
                    ..spec()
                };
                let slot = OidcSlot::ready(discovered_client());
                Arc::new(McpRuntime::new(spec, origins(), slot).unwrap())
            };
            let token = signed_token();
            if known {
                let resp = post_mcp_to(state.clone(), &live_runtime(), Some(&token)).await;
                assert_eq!(resp.status(), StatusCode::OK);
                assert!(find_by_iss_sub(&pool, TEST_ISSUER, "alice")
                    .await
                    .unwrap()
                    .is_some());
            }

            crate::oidc::account_deletion::purge_account(&pool, TEST_ISSUER, "alice", 3600)
                .await
                .unwrap();
            // A new runtime: the gate caches "not revoked" for five seconds.
            let resp = post_mcp_to(state.clone(), &live_runtime(), Some(&token)).await;
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

            let user = find_by_iss_sub(&pool, TEST_ISSUER, "alice").await.unwrap();
            assert_eq!(user.is_some(), known, "no new user row");
            if let Some(user) = user {
                assert_eq!((user.email, user.name), (None, None));
            }
        }
    }

    #[tokio::test]
    async fn provision_creates_personal_org() {
        let pool = crate::db::open_test_pool().await;
        let provisioner = DbProvisioner::new(pool.clone());

        provisioner
            .provision("https://idp.test", "sub-mcp")
            .await
            .expect("provision must succeed");

        let user = find_by_iss_sub(&pool, "https://idp.test", "sub-mcp")
            .await
            .unwrap()
            .expect("user must exist after provision");

        let memberships = list_memberships(&pool, user.user_id).await.unwrap();
        assert_eq!(memberships.len(), 1, "exactly one membership");
        assert!(
            memberships[0].is_personal,
            "membership must be personal org"
        );
    }

    #[tokio::test]
    async fn provision_personal_org_is_idempotent_via_lru_bypass() {
        let pool = crate::db::open_test_pool().await;
        let provisioner = DbProvisioner::new(pool.clone());

        // Call twice; LRU fast-path skips DB on second call, still one membership.
        provisioner
            .provision("https://idp.test", "sub-mcp-idem")
            .await
            .unwrap();
        // Clear the LRU so the second call hits the DB again.
        provisioner.seen.lock().clear();
        provisioner
            .provision("https://idp.test", "sub-mcp-idem")
            .await
            .unwrap();

        let user = find_by_iss_sub(&pool, "https://idp.test", "sub-mcp-idem")
            .await
            .unwrap()
            .unwrap();
        let memberships = list_memberships(&pool, user.user_id).await.unwrap();
        assert_eq!(
            memberships.len(),
            1,
            "idempotent: still exactly one membership"
        );
    }
}
