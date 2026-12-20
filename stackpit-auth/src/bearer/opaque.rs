//! RFC 7662 introspection arm. Accepts `aud` containing the resource OR
//! `client_id` matching the configured client (some Hydra opaque responses
//! omit `aud`).

use secrecy::ExposeSecret;
use serde::Deserialize;

use super::cache::hash_token;
use super::{now_secs, BearerAuthOutcome, BearerGate, CachedResponse};

/// RFC 7662 fields we read; Hydra returns more.
#[derive(Debug, Deserialize)]
struct IntrospectionResponse {
    #[serde(default)]
    active: bool,
    #[serde(default)]
    sub: Option<String>,
    #[serde(default)]
    aud: Aud,
    #[serde(default)]
    scope: Option<String>,
    /// Unix seconds.
    #[serde(default)]
    exp: Option<i64>,
    #[serde(default)]
    iss: Option<String>,
    #[serde(default)]
    sid: Option<String>,
    /// RFC 7662 §2.2. Opaque path accepts this as an `aud` alternative.
    #[serde(default)]
    client_id: Option<String>,
    /// Hydra extension: `access_token` or `refresh_token`.
    #[serde(default)]
    token_use: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(untagged)]
enum Aud {
    #[default]
    None,
    One(String),
    Many(Vec<String>),
}

impl Aud {
    fn contains(&self, expected: &str) -> bool {
        match self {
            Aud::None => false,
            Aud::One(s) => s == expected,
            Aud::Many(v) => v.iter().any(|a| a == expected),
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Aud::None => true,
            Aud::One(s) => s.is_empty(),
            Aud::Many(v) => v.iter().all(String::is_empty),
        }
    }
}

impl BearerGate {
    /// RFC 7662 introspection arm.
    pub(super) async fn authorize_opaque(
        &self,
        token: &str,
        required_scope: &str,
    ) -> BearerAuthOutcome {
        let token_key = hash_token(token);

        if let Some((cached, iss)) = self.cache_lookup(&token_key) {
            if self.is_revoked_cached(&iss, &cached).await {
                self.cache_evict(&token_key);
                tracing::debug!(iss = %iss, "bearer rejected: revoked (opaque cache hit path)");
                return BearerAuthOutcome::InvalidToken;
            }
            return self.check_scope(cached, iss, required_scope);
        }

        if self.negative_cache_lookup(&token_key) {
            tracing::debug!("bearer rejected: negative cache hit (opaque)");
            return BearerAuthOutcome::InvalidToken;
        }

        let body = match self.introspect(token).await {
            Ok(body) => body,
            Err(()) => return BearerAuthOutcome::InvalidToken,
        };

        if !body.active {
            tracing::debug!("bearer rejected: active=false");
            self.negative_cache_store(token_key);
            return BearerAuthOutcome::InvalidToken;
        }

        if let Some(token_use) = body.token_use.as_deref() {
            if token_use != "access_token" {
                tracing::debug!(token_use, "bearer rejected: not an access token");
                self.negative_cache_store(token_key);
                return BearerAuthOutcome::InvalidToken;
            }
        }

        // Some IdPs omit `aud` on opaque tokens. Falling back to a `client_id`
        // match for those is OPT-IN (`allow_audience_less_opaque`): an
        // audience-less token from the same client is indistinguishable from
        // one minted for a different resource, so the fallback silently turns
        // every web-session token into a credential for this resource. Even
        // when enabled it applies only to a response with no audience at all —
        // a token bound to a *different* resource never passes.
        if !self.inner.audience.is_empty() {
            let aud_match = body.aud.contains(&self.inner.audience);
            let client_id_match = self.inner.allow_audience_less_opaque
                && body.aud.is_empty()
                && !self.inner.client_id.is_empty()
                && body
                    .client_id
                    .as_deref()
                    .map(|c| c == self.inner.client_id)
                    .unwrap_or(false);
            if !aud_match && !client_id_match {
                tracing::warn!(
                    expected_aud = %self.inner.audience,
                    got_aud = ?body.aud,
                    expected_client = %self.inner.client_id,
                    "bearer rejected: opaque aud/client_id mismatch",
                );
                self.negative_cache_store(token_key);
                return BearerAuthOutcome::InvalidToken;
            }
        }

        if let Some(expected) = &self.inner.expected_issuer {
            match &body.iss {
                Some(actual) if actual == expected => { /* ok */ }
                Some(actual) => {
                    tracing::warn!(
                        expected = %expected,
                        actual = %actual,
                        "bearer rejected: opaque iss mismatch",
                    );
                    self.negative_cache_store(token_key);
                    return BearerAuthOutcome::InvalidToken;
                }
                None => {
                    // Some Hydra setups omit iss; admin URL is the trust anchor.
                }
            }
        }

        let now = now_secs();
        if let Some(exp) = body.exp {
            if exp <= now {
                tracing::debug!(exp, now, "bearer rejected: opaque token expired");
                self.negative_cache_store(token_key);
                return BearerAuthOutcome::InvalidToken;
            }
        }

        let Some(sub) = body.sub.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            tracing::warn!("bearer rejected: introspection response missing sub");
            self.negative_cache_store(token_key);
            return BearerAuthOutcome::InvalidToken;
        };
        let sub = sub.to_string();

        // Empty `iss` would collapse to a global cache/revocation key; refuse.
        let iss = body
            .iss
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.inner
                    .expected_issuer
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        let Some(iss) = iss else {
            tracing::warn!(
                "bearer rejected: no resolvable non-empty issuer (introspection omitted iss and no expected_issuer configured)"
            );
            self.negative_cache_store(token_key);
            return BearerAuthOutcome::InvalidToken;
        };
        let iss = iss.to_string();

        let cached = CachedResponse {
            sub: sub.clone(),
            sid: body.sid.clone(),
            scope: body.scope.clone(),
            client_id: body.client_id.clone(),
        };

        if self.is_revoked_cached(&iss, &cached).await {
            tracing::warn!(iss = %iss, sub = %sub, "bearer rejected: revoked (opaque)");
            return BearerAuthOutcome::InvalidToken;
        }

        if let Some(provisioner) = &self.inner.provisioner {
            match provisioner.provision(&iss, &sub).await {
                Ok(()) => self.cache_store(token_key, &cached, &iss, body.exp, now),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        iss = %iss,
                        sub = %sub,
                        "opaque provisioning failed; skipping cache store"
                    );
                }
            }
        } else {
            self.cache_store(token_key, &cached, &iss, body.exp, now);
        }

        self.check_scope(cached, iss, required_scope)
    }

    /// Errors don't leak to client.
    async fn introspect(&self, token: &str) -> Result<IntrospectionResponse, ()> {
        let url = self.inner.introspection_url.as_deref().ok_or(())?;
        let mut req = self.inner.http.post(url).form(&[("token", token)]);
        if let Some(auth) = self.inner.basic_auth.as_ref() {
            req = req.header(reqwest::header::AUTHORIZATION, auth.expose_secret());
        }

        let resp = match req.send().await {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!(error = %err, "introspection request failed");
                return Err(());
            }
        };

        if !resp.status().is_success() {
            tracing::warn!(status = %resp.status(), "introspection returned non-2xx");
            return Err(());
        }

        resp.json::<IntrospectionResponse>().await.map_err(|err| {
            tracing::warn!(error = %err, "introspection returned unparseable JSON");
        })
    }
}
