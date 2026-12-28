# Operator Guide

Everything beyond getting the binary and starting it: the full configuration reference, authentication and OIDC setup, connecting SDKs, notifications, source maps, syncing, and the CLI. For install and first boot, see the [README](https://github.com/franzos/stackpit#readme).

## Contents

- [Configuration](#configuration)
- [PostgreSQL](#postgresql)
- [Ingestion tuning](#ingestion-tuning)
- [Retention](#retention)
- [Authentication](#authentication)
- [MCP endpoint](#mcp-endpoint)
- [Organizations & Roles](#organizations--roles)
- [Secret encryption](#secret-encryption)
- [Metrics / Observability](#metrics--observability)
- [Connecting SDKs](#connecting-sdks)
- [Notifications & Alerts](#notifications--alerts)
- [Source Maps](#source-maps)
- [Monitors](#monitors)
- [Web UI](#web-ui)
- [Syncing from Sentry](#syncing-from-sentry)
- [CLI tools](#cli-tools)
- [Edge cases](#edge-cases)

## Configuration

Config lives in `stackpit.toml` (override with `-c /path/to/config.toml`).

```toml
[server]
bind = "127.0.0.1:3000"          # admin UI/API listener
ingest_bind = "0.0.0.0:3001"     # SDK ingestion listener
# external_url = ""               # public URL of the admin/UI surface (optional; used for OIDC + cookie Secure heuristics)
# external_ingest_url = ""        # public URL of the ingest surface; falls back to external_url, then http://{ingest_bind}.
                                  # Set this when ingest lives on a different host or port than admin.
# admin_token = ""                # shared bearer token for admin auth (min 32 chars)
force_secure_cookies = false      # set true behind a TLS-terminating proxy on a non-loopback bind
trusted_proxies = []              # reverse proxy IPs/CIDRs allowed to set X-Forwarded-For / X-Real-IP
                                  # (e.g. ["172.17.0.0/16"]); loopback proxies are always trusted
no_auth_loopback_acknowledged = false  # required to run with no auth at all; loopback bind only
max_body_size = 10485760          # max decompressed body in bytes (default 10MB)
# max_compressed_body_size = ...  # max compressed body in bytes (default: max_body_size / 5)

[storage]
path = "stackpit.db"              # SQLite database path
# database_url = ""               # full URL, e.g. "postgres://user:pass@host/stackpit?sslmode=verify-full" (overrides path)
retention_days = 90               # delete data older than this many days (0 = keep forever); fallback for [storage.retention]
ingest_writers = 1                # concurrent ingest writer tasks (PostgreSQL only; SQLite always uses 1)
ingest_batch_size = 2000          # max events per ingest write transaction (see Ingestion tuning)

[storage.retention]               # per-category days, 0 = forever; unset keys use retention_days (see Retention)
# errors   = 365
# traces   = 30
# logs     = 30
# metrics  = 365
# releases = 365

[filter]
mode = "open"                     # "open" = auto-provision new projects on first ingest; "closed" = pre-register everything
rate_limit = 300                  # global max events per minute (default 0 = unlimited; `stackpit init` writes 300)
open_ingest_unlimited_acknowledged = false  # required for open mode + non-loopback ingest_bind + rate_limit = 0
max_projects = 1000               # max auto-registered projects in open mode
max_native_orgs_per_user = 10     # max organizations a single user can create
excluded_environments = []        # environment names to reject globally
blocked_user_agents = []          # user-agent glob patterns to block globally

[notifications]
rate_limit_per_project = 0        # max notifications per project per 60s (0 = unlimited)
rate_limit_global = 0             # max total notifications per 60s (0 = unlimited)
queue_retention_days = 14         # days a failed delivery stays in the queue list
queue_max_per_integration = 500   # queued deliveries kept per integration; the oldest are dropped first

# Omit the whole [email] section to leave mail unconfigured. When present it
# must name a provider. Transport + credential come from polymail's provider
# schema, flattened in: pick ONE provider and set its credential fields.
[email]
enabled = true                    # false = configured but log-and-skip (nothing is sent)
from_address = ""                 # sender for mail on these credentials; integrations with their own token inherit it when they leave From blank (required when lock = true)
from_name = ""                    # optional default display name
lock = false                      # true = sender + provider come from this config; integrations only pick the recipient

provider = "lettermint"           # "lettermint", "postmark", "sendgrid", or "smtp"
token = ""                        # lettermint / postmark API token (required when lock = true for those providers)
# api_key = ""                    # sendgrid only (its credential field is api_key, not token)

# SMTP relay (provider = "smtp"). Its credential is the whole connection block,
# so it's instance-wide and carries no per-integration token:
# host = ""                       # relay hostname (required for provider = "smtp")
# port = 0                        # omit to pick per TLS mode (465 implicit, 587 start_tls)
# tls  = "implicit"               # "implicit" (TLS from the first byte, 465), "start_tls" (upgrade on 587), or "none" (plaintext, local sinks only)
# user = ""                       # SMTP-AUTH user; omit for an anonymous relay
# pass = ""                       # SMTP-AUTH password; refused when tls = "none"
```

All fields have sane defaults, but two combinations refuse startup: no auth at all (set `server.admin_token`, configure `[auth.oauth]`, or accept the no-auth posture on a loopback bind with `no_auth_loopback_acknowledged = true`), and open mode on a non-loopback `ingest_bind` with `rate_limit = 0` (set a rate limit, switch to `mode = "closed"`, or set `open_ingest_unlimited_acknowledged = true`). For any non-loopback deployment you'll also want `external_url` set and `force_secure_cookies = true` so session cookies get the `Secure` flag.

The ingest auth-failure limiter and the admin per-IP limiter key on the client address. Behind a reverse proxy that address is the proxy's unless `trusted_proxies` lists it, so every client shares one bucket and a single noisy SDK can lock out all of them; Stackpit logs one error the first time it sees `X-Forwarded-For` or `X-Real-IP` from a peer it doesn't trust. For a tunnel, add the tunnel to `server.trusted_proxies` and have it forward `X-Forwarded-For`, or one bad client uses up the failure budget for everyone behind it.

Put a reverse proxy with a request-header timeout in front of the ingest listener. Stackpit doesn't time out a client that sends its request headers slowly or never finishes them, so such connections stay open until the client closes them. In HAProxy the setting is `timeout http-request`, in nginx `client_header_timeout`.

**Filter modes — what `open` vs `closed` controls is ingest admission, not event filtering:**

- `open` — the first event for an unknown `project_id` auto-creates the project and registers the key it was sent with. After that, only registered keys are accepted; further keys must be added explicitly via the admin UI. Convenient for solo deployments and CI bring-up.
- `closed` — every project and every key must be created up-front via the admin UI. Unknown `project_id` or unknown key → reject.

Event-level filtering (message globs, IP CIDRs, rate limits, release/environment/user-agent rules, fingerprint discards) is layered on top of either mode and managed per-project in the web UI under **Filters**. Filtering runs in two tiers so cheap checks happen before expensive ones. Before the body is even parsed, the pre-filter runs user-agent blocks, IP CIDR matches, and then rate limits (per-key, per-project, or global; the window is shared at whichever scope supplied the limit), so a blocked sender doesn't use up the budget. Once the event is parsed, the event-level filter runs in order: fingerprint discards, built-in inbound filters (browser-extension/localhost), message globs, environment excludes, release filters, and finally custom filter rules.

## PostgreSQL

SQLite is the default, but you can point stackpit at a PostgreSQL database instead:

```toml
[storage]
database_url = "postgres://user:pass@localhost/stackpit"
```

For a database on another host, add `sslmode=verify-full` so the connection uses TLS and checks the server certificate and hostname against the bundled Mozilla roots; add `sslrootcert=/path/to/ca.pem` for a private CA. `sslmode=require` insists on TLS but doesn't verify the certificate, and without `sslmode` the connection uses TLS only when the server offers it, also without verifying the certificate:

```toml
[storage]
database_url = "postgres://user:pass@db.example.com/stackpit?sslmode=verify-full"
```

When `database_url` is set it takes precedence over `path`. Migrations run automatically on startup for both backends, except the few that rewrite large tables: when one of those is pending and the database holds events, startup fails with an error naming `stackpit migrate`. Stop the server, run `stackpit migrate` (it applies every pending migration with progress output, then runs `VACUUM` and `ANALYZE` on SQLite or `ANALYZE` on Postgres), and start the server again.

## Ingestion tuning

The defaults are fine for most deployments; ingestion accepts events into a bounded in-memory queue and a writer drains it in batches, so accept latency stays low regardless of these settings. Two knobs matter when you push sustained load:

- `ingest_writers` (default 1, PostgreSQL only) — number of concurrent writer tasks draining the ingest queue. On PostgreSQL, 2 comfortably handles 2-3x the single-writer rate; beyond 2 shows little gain unless the database runs on separate hardware. SQLite is single-writer by design; the setting warns and forces 1.
- `ingest_batch_size` (default 2000, both backends) — max events committed per write transaction. The writer never waits to fill a batch: it drains whatever queued during the previous flush, capped here, so there's no latency cost when idle. Under load, larger batches amortize commit and checkpoint cost; raising it to 10000 lifted the SQLite knee by roughly 45% in our benchmarks, and 20000 by about 55%. Past 20000 there's nothing left to win - 50000 measured identically and doubled the WAL. The trade-offs: a write transaction that still fails after 12 attempts drops up to this many events (with accounting, never silently), and each transaction holds the write lock longer.

Do take the numbers with a grain of salt: they're from a single machine and one payload shape (see the README benchmark section). If you tune these, watch the server logs under your own traffic before settling. Sustained overload shows up as HTTP 503 responses to SDKs and "writer channel at N% capacity" warnings; actual data loss (only after repeated write failures) is logged as "dropping N events".

### SQLite: admin writes share the ingest writer

On SQLite, admin and web UI writes intentionally go through the same single write connection as the ingest writer, since SQLite only allows one writer at a time. A long-running admin write (org reconciliation, say) therefore holds that connection and delays ingest flushes behind it. The writer tolerates a stall only so far: each flush attempt waits up to 5 seconds for the connection, and a failed batch gets 12 attempts in total with 12.5 seconds of pauses in between, so a bulk write that blocks ingest for roughly 70 seconds causes events to be dropped (with accounting, logged as "dropping N events after repeated flush failures"). Deletes of events, issues, projects and organizations keep each hold short: they remove 500 rows per transaction and pause 100 ms in between so ingest gets its turn. They run one at a time, and a delete you started finishes even if you close the browser tab. A large one still adds load for as long as it runs, so if your ingest rate matters, schedule it off-peak. PostgreSQL deployments are unaffected: admin writes use a separate connection there.

## Retention

A background task deletes old data once an hour. `retention_days` sets one window for everything; `[storage.retention]` splits it per category, so you can keep errors for a year and traces for a month. Traces (spans plus transactions) are usually the bulk of the database, so they're the category worth shortening first.

```toml
[storage]
retention_days = 90

[storage.retention]
errors   = 365
traces   = 30
logs     = 30
metrics  = 365
releases = 365
```

Each key is a number of days, and `0` keeps that category forever. An unset key falls back to `retention_days`, so a config without `[storage.retention]` deletes the same rows as `retention_days` alone. `stackpit status` prints the effective value per category and the number of projects with overrides.

| Category | Rows |
|---|---|
| `errors` | `events` with item type `event` or `user_report`, with their attachments. Source maps follow this value. |
| `traces` | `events` with item type `transaction`, `profile` or `profile_chunk`; all `spans` |
| `logs` | `logs` |
| `metrics` | `metrics`; `transaction_metrics` (hourly rollups) and `client_report_outcomes` (hourly dropped-event totals), whole hours only |
| `releases` | auto-created `releases` rows past the cutoff (by last event, else creation) that no remaining event or session aggregate references |

`retention_days` still covers everything outside these categories: the remaining event item types (sessions, replays with their metadata, check-ins, client reports, standalone attachments), `discard_stats`, and `session_aggregates` (whole days only). The server-wide deletes go by `received_at`, the time Stackpit received the row, not the timestamp the SDK reported. One exception: on SQLite, when the event categories have different windows, a transaction or profile goes once both its `timestamp` and its `received_at` are past the `traces` cutoff.

Releases with deploy metadata (a commit SHA or a release date, as set by sync or the API) are never pruned. An auto-created release that gets pruned comes back if a new event references it.

The task also runs with `retention_days = 0`, since project overrides can apply even when the server keeps everything forever. With nothing to delete, a run costs one query.

### Per-project overrides

Project owners can shorten retention for their own project on the project settings page, with one value each for errors, traces, logs and metrics. Releases aren't overridable, and source maps ignore overrides. An override has to be shorter than the server value, which acts as the ceiling (any value works when the server keeps that category forever). If you later lower a server value below an existing override, the sweep uses the shorter of the two. Deleted data doesn't come back when an owner raises the value again.

An override deletes a row only when both its `timestamp` and its `received_at` are past the cutoff. `timestamp` comes from the SDK and can lie in the past (offline queues, clock skew), so the `received_at` check stops freshly ingested old data from being deleted the hour it arrives. A row with a future timestamp outlives the override; the server value still bounds it.

### Things to know

- Upgrading starts pruning `session_aggregates` and unreferenced auto-created `releases` past `retention_days`. Nothing else gets deleted earlier than before.
- When the categories differ, each typed `events` delete walks the `received_at` index from the oldest row and steps over rows of other categories that are still inside their own window (on SQLite the traces delete doesn't: it reads an index sorted by type and time). That's cheap with `errors` at or above `traces`, since old error rows are few. With traces outliving errors, the errors delete steps over every old transaction, and startup logs a warning.
- The trace page shows a notice instead of an empty waterfall when a trace has error events but no spans or transactions. It reads "trace data expired" when traces retention is finite and the oldest error listed on the page is older than the traces cutoff, otherwise "no trace data stored" (which also covers traces the SDK never sampled). The page lists the newest 50 errors, so the oldest of those decides. The check uses the server value, so a project with a shorter traces override can see "no trace data stored" for a trace that did expire.

## Authentication

Two paths, both optional, and they can run side-by-side:

- **Admin token** — a single shared bearer for solo deployments. Always works as a break-glass fallback, even when OAuth is on.
- **OAuth / SSO** — for multi-user setups where you delegate identity to a real IdP.

### Admin token

Set `admin_token` in `[server]` (`stackpit init` does this for you):

```toml
[server]
admin_token = "..."   # 64-char hex string (32 bytes) from `openssl rand -hex 32`, min 32 chars
```

Requests need either `Authorization: Bearer <token>` or a `stackpit_token` cookie (set via `/web/login`). The cookie holds a random per-login session handle (24h expiry, revoked on logout), never the token itself.

### OAuth / SSO

stackpit speaks standard OAuth 2.0 + OIDC, so it works with any compliant authorization server — [Ory Hydra](https://www.ory.sh/hydra/), Keycloak, Authentik, Auth0, and the like. It runs the Authorization Code + PKCE flow, verifies the id_token against the IdP's JWKS, and then issues its own session cookie (HttpOnly, SameSite=Lax). The IdP tokens themselves are stored encrypted in the `oidc_grants` table — stackpit owns session state from the callback onwards.

The example below uses Hydra, but the steps are the same for any provider: register stackpit as a confidential client, then point `[auth.oauth]` at the issuer. With Hydra:

```bash
hydra create oauth2-client \
  --endpoint https://hydra-admin.internal:4445 \
  --name "stackpit" \
  --grant-type authorization_code,refresh_token \
  --response-type code \
  --scope "openid email profile offline_access orgs" \
  --token-endpoint-auth-method client_secret_basic \
  --audience stackpit-web \
  --redirect-uri https://stackpit.example.com/web/auth/callback \
  --post-logout-callback https://stackpit.example.com/web/login \
  --backchannel-logout-callback https://stackpit.example.com/web/auth/backchannel-logout \
  --backchannel-logout-session-required
```

With Forseti as the IdP, the `orgs` claim is scoped to the client's organization, which Forseti reads from its own metadata row for the client. A client created with the Hydra CLI has no such row and only receives the Default organization, so stackpit drops the user's other Forseti-backed org memberships on their next login. Register the client through Forseti's admin UI instead, or run `forseti reconcile-client-metadata` on the Forseti host after creating it.

stackpit authenticates at the token endpoint with `client_secret_basic` by default (it also auto-detects the method from discovery, preferring basic). Register the client with a matching `--token-endpoint-auth-method`, or, if you must use `client_secret_post`, set `token_endpoint_auth_method = "client_secret_post"` under `[auth.oauth]` — otherwise the token exchange fails with `invalid_client`.

`--audience` and the `orgs` scope are Forseti/Hydra extras, both optional. With `web_audience` set, stackpit sends Hydra's non-standard `audience=` parameter so the access token carries that `aud`. The provider accepts it only for a value already registered on the client, and the `--audience stackpit-web` above is that registration; `web_audience` doesn't ask for anything new. A new resource is requested with the RFC 8707 `resource=` parameter, which is what the [MCP endpoint](#mcp-endpoint) uses. stackpit itself doesn't need it, since the access token never authenticates a browser request (see below).

The `orgs` scope is what lets stackpit map organizations and roles from your IdP; leave it out and you get personal-orgs-only. See [Organizations & Roles](#organizations--roles) for the full picture. List it under `scopes` and keep it on the client's allow-list too.

Then wire it into `stackpit.toml`:

```toml
[server]
external_url = "https://stackpit.example.com"   # required for OAuth — callback URLs are built from this

[auth.oauth]
issuer_url    = "https://hydra.example.com"
client_id     = "<from hydra output>"
client_secret = "<from hydra output>"
redirect_uri  = "https://stackpit.example.com/web/auth/callback"
# scopes      = ["openid", "email", "profile", "offline_access", "orgs"]  # default: openid email profile
# web_audience = "stackpit-web"                         # optional, Hydra/Forseti only
```

`issuer_url` must be `https://`. `http://` is accepted only for `localhost`, `127.0.0.1`, `[::1]` and `host.containers.internal`, for an IdP running on the same machine.

Outbound HTTPS trusts the system CA store in addition to the built-in root certificates, so an IdP with a certificate from a private CA works once that CA is in the store. `SSL_CERT_FILE` or `SSL_CERT_DIR` points stackpit at a different store. The store is read when a client is created; restart stackpit after changing it.

`scopes` defaults to `openid email profile`. Add `offline_access` for refresh tokens where the IdP supports it (Hydra and Forseti do; Google and Entra don't). Against Keycloak, leave it out: when stackpit is the only client in a sign-in that asks for it, Keycloak keeps just an offline session, which ends its single sign-on and makes logout at Keycloak fail.

By default, ID and logout tokens are accepted when signed with RS256, RS384, RS512, PS256, PS384, PS512 or ES384 and the IdP's discovery document lists that algorithm. ES256 and EdDSA are supported but accepted only when listed explicitly; an IdP that advertises only those fails discovery with an error naming `[auth.oauth] signing_algorithms`. RSA keys below 2048 bits are refused. `signing_algorithms` under `[auth.oauth]` replaces the default set; it applies to ID tokens, logout tokens and MCP access tokens, an unknown name refuses startup, and when none of the listed algorithms is one the IdP advertises, discovery fails:

```toml
[auth.oauth]
signing_algorithms = ["RS256", "PS256", "ES384"]
# an IdP that signs with ES256 or EdDSA:
# signing_algorithms = ["ES256", "EdDSA"]
```

A token without `kid` works when the IdP's JWKS holds exactly one key for its algorithm. An ID token addressed to more than stackpit is refused unless each extra audience is listed in `trusted_audiences` and `azp` names stackpit's client.

**Sessions.** At sign-in stackpit validates the ID token and keeps the IdP's tokens server-side; the browser gets an opaque cookie pointing at that row, and the row is the session. Access tokens are never checked per request, so any IdP works, whatever it issues as an access token (opaque, JWT, a token for another audience). The session ends when the refresh token is rejected, the IdP sends back-channel logout, the user signs out, `session_max_ttl_secs` (default 30 days) passes since login, or `session_idle_ttl_secs` (default 7 days) passes since the last request. The absolute limit counts from login and a token refresh does not extend it; the idle limit counts from the last request; `0` disables either. Without `offline_access` there's no refresh, and the session ends when the access token expires.

User rows are provisioned just-in-time on first login, linked by the OIDC `(iss, sub)` pair. What a user can see and do is scoped by organization and role, covered in the next section; the `admin_token` is a separate break-glass code path (CLI, headless ops), doesn't flow through the users table at all, and acts as a superuser above every org. Email is stored only when the IdP reports `email_verified=true`; unverified emails are ignored to keep an attacker-controlled string out of identity decisions.

**Claims.** `sub` and `iss` identify the user, and nothing else does. `email` is taken only when `email_verified` is exactly `true`: a first sign-in without it creates a user with no address, and a later one keeps the address already stored. stackpit asks for these through scopes (`openid email profile`), not the `claims` request parameter; a provider or integration that uses `claims` has to name both `email` and `email_verified`.

**Email conflict.** A stored email is unique across users. A sign-in that ends on "An account with this email already exists" means the verified address is already stored on another `(iss, sub)`, usually because the identity was deleted at the provider and the same address registered again, which gives it a new `sub`. With Forseti, the account-deletion notice described below releases the address; without it, or with another IdP, an admin does. stackpit doesn't hand an account over by email. To release the address, sign in at `/web/login` with the `admin_token`, open `/web/admin/users`, and clear the email on the old row. The old account keeps its orgs and data, and the new identity gets its own user on the next sign-in.

A "Sign in with SSO" button appears on `/web/login` whenever `[auth.oauth]` is configured. The admin_token path keeps working alongside as a break-glass. When the IdP lists upstream providers in its discovery document as `idp_hints_supported` (Forseti does), the page also shows one "Continue with <provider>" button per entry. Each goes to `/web/auth/login?idp_hint=<id>`, which adds `idp_hint` to the authorization request so the user skips the IdP's own provider chooser; an id the IdP doesn't advertise is dropped. The list follows the IdP's discovery refresh.

Signing out goes both ways. Logout in stackpit sends the browser to the IdP's `end_session_endpoint` (OIDC RP-Initiated Logout), which ends the IdP session too; the IdP only returns the browser to `post_logout_redirect_uri` if that exact URL is registered on the client, as above. A sign-out that starts at the IdP or in another app reaches stackpit through OIDC Back-Channel Logout, on `/web/auth/backchannel-logout`: register it on the client and make sure the IdP can reach it. A logout token naming a `sid` ends that browser's session only; one with just `sub` ends all of the user's sessions. `exp` is checked when present but not required, since Hydra leaves it out. Without back-channel logout, stackpit sessions outlive an IdP-side logout until they expire. An IdP without `end_session_endpoint` gets a local logout: the stackpit session ends, the IdP session stays.

**Account deletion.** Forseti posts a signed notice to an app when a user deletes their account ([RFC 8935](https://www.rfc-editor.org/rfc/rfc8935) delivery of a RISC `account-purged` event). In Forseti, set the client's "Account deletion webhook URL" to `https://stackpit.example.com/web/auth/account-deletion` and make sure Forseti can reach it. There is nothing to configure in stackpit, but Forseti has to be served at the origin of `issuer_url`: with `issuer_url = "https://id.example.com/hydra"`, stackpit fetches Forseti's configuration and signing keys from `https://id.example.com`. With Hydra on its own subdomain, stackpit can't verify the notices and answers 503.

A notice ends the user's sessions, refuses their MCP tokens, removes them from every shared organization, deletes their unaccepted invites, and clears their email and name, also on the invites they accepted. Projects, events and the personal organization stay. An organization whose only owner is gone keeps that owner, and stackpit logs a warning with its id and slug. A new account with the same address signs in as a new user and gets nothing from the old one.

The full set of OAuth knobs (`post_logout_redirect_uri`, `access_token_max_ttl_secs`, `session_max_ttl_secs`, `session_idle_ttl_secs`, etc.) is documented inline in the config that `stackpit init` writes — read that file for the authoritative reference.

## MCP endpoint

stackpit speaks [MCP](https://modelcontextprotocol.io) at `POST /mcp`, so an AI assistant can read your errors, issues, releases and traces — and, with the right scopes, resolve issues or create projects. It's bearer-only: no cookies, no admin token, only access tokens your IdP issued for this resource.

Requires `[auth.oauth]`. Add an audience and it turns on:

```toml
[auth.mcp]
# The canonical URI of the MCP endpoint. This is what clients send as the
# RFC 8707 `resource` parameter, and what must appear in the token's `aud`.
audience = "https://stackpit.example.com/mcp"
# Browser-based clients only; the CLI sends no Origin and is always allowed.
# allowed_origins = ["https://claude.ai"]
```

**The catch:** the audience has to survive the round-trip through your IdP, and not every IdP binds it the way the spec assumes. Ory Hydra ignores RFC 8707 `resource` entirely and derives the audience only from its own `audience=` parameter — which MCP clients don't send. Tokens then arrive with `aud: []` and every call 401s. If you front Hydra with [Forseti](https://git.gofranz.com/franz/forseti), list the resource there and it bridges the two:

```toml
[oauth]
allowed_resource_audiences = ["https://stackpit.example.com/mcp"]
```

Behind a reverse proxy, **both** `/mcp` and `/.well-known/oauth-protected-resource` have to reach the admin listener. The well-known one is easy to forget, and when it's missing the failure looks like a broken MCP server rather than a misrouted path — OAuth discovery starts there.

### Scopes

| Scope | Unlocks |
| --- | --- |
| `stackpit:events:read` | Issues, events, traces, releases, release health |
| `stackpit:projects:read` | Project list and metadata |
| `stackpit:projects:write` | Resolve/ignore issues, rename projects, file tracker issues |
| `stackpit:admin` | Create and archive projects |

The first three are advertised in the protected-resource metadata; `stackpit:admin` is left out, deliberately: a client that sees no `scope` in the challenge asks for everything advertised, so publishing it there would make every first connect an admin prompt. The admin scope is granted later: call a tool you don't have the scope for and stackpit answers `403` with a `WWW-Authenticate` header naming it, which a client that supports incremental consent uses to ask for exactly that scope.

### What an authorized client can see

Everything you can. Access follows your organization membership as stackpit last saw it. A disabled or revoked IdP account is refused within a minute, because every request re-checks the token with the IdP. Org membership is only refreshed on a browser login: MCP tokens don't carry the `orgs` claim (the advertised scopes leave it out, and Forseti only releases the full claim to an admin-registered client), so removing someone from an org upstream takes effect the next time they sign in to the web UI, not before. There's no per-project access control yet: authorizing an MCP client grants it every project in every org you belong to. Each tool's description says so, and it's worth knowing before you click Allow on a shared instance.

The admin token does **not** work here, by design.

### Connecting

```sh
claude mcp add --transport http stackpit https://stackpit.example.com/mcp
```

The client discovers the authorization server, registers itself, and sends you through your normal login. Call `whoami` first when something refuses — it reports the subject, OAuth client, granted scopes and reachable orgs, which is usually enough to see what's missing.

## Organizations & Roles

**This is an OIDC feature.** stackpit has no local user registration, no password signup: a user only exists once someone authenticates through your IdP (the `users` table is keyed on the OIDC `(iss, sub)` pair). So organizations, roles, membership, and invites are only meaningful when [OAuth / SSO](#oauth--sso) is configured. On an admin-token-only deployment the `admin_token` acts as a superuser that sees every org, and the org layer stays dormant: there are no member users to invite or scope.

With OIDC on, every logged-in user belongs to at least one organization, and data is scoped per org: you see the projects, issues, events, and settings for your active org, and nothing from other orgs. This replaces the old "everyone sees everything" behaviour, so a multi-user stackpit is now genuinely multi-tenant. Ingestion is unaffected: SDKs authenticate with a project key, and the project's org is what ties the incoming data to a tenant.

**Personal orgs, native orgs, and invites.** On first login you get your own personal organization and you're its owner. Beyond that, any logged-in user can create additional organizations from the **Organizations** page in the sidebar, up to a configurable per-user limit (`max_native_orgs_per_user`, default 10); you become the owner of whatever you create. To collaborate, an owner generates an invite link (with a role and an expiry) and whoever opens it while logged in joins that org. Only stackpit-native orgs take invites. A personal org stays yours alone, and orgs that come from your IdP (below) get their membership from claims. Removing or demoting a member deletes the pending invites they created in that org.

**Roles.** Within an org you're either an `owner` or a `member`:

- `owner` runs the org: create and delete projects, manage members and invites, edit filters, integrations, alerts, source-map keys, and settings.
- `member` is read-only across the org's projects, issues, and events. Members browse but don't change status, settings, or keys.

The `admin_token` sits above all of this as a superuser. It sees every org (including the system org below) and can do anything, which is why it stays the break-glass path.

**Active org and switching.** You have one active org per session. The **Organizations** page (in the sidebar) lists every org you belong to and lets you switch which one is active; every read and write is then scoped to whatever's active. The active org lives in a signed cookie, but your role is looked up live on each request, so a demotion or an IdP change takes effect without you having to clear anything.

**Auto-registered projects (open mode).** In `open` mode a brand-new DSN auto-creates its project, but there's no user or org in that request, so the project lands in a built-in system org called "Unassigned". Normal users never see it; only the `admin_token` superuser does, through the Unassigned view, where each project can be reassigned into a real org. New DSNs flow into a holding area you triage, rather than leaking into someone's org.

### Mapping orgs and roles from your IdP

If your IdP reports organization membership on its claims, stackpit maps those orgs and roles in on login, so you don't manage membership in two places. This is built around [Forseti](https://git.gofranz.com/franz/forseti)'s `orgs` claim, and any IdP that emits the same shape works.

To turn it on, add `orgs` to `scopes` under `[auth.oauth]` (alongside `openid email profile`) and make sure the IdP is registered to grant it. Without the scope the claim never arrives, and stackpit falls back to personal-orgs-only. If the scope is listed and the claim is still missing, it also logs a warning.

On each login stackpit reads the full `orgs` claim (the user's memberships, each with a role) and reconciles:

- The IdP's **default org** maps to your personal stackpit org. Nobody ever joins the default org itself.
- For a **non-default org**, an owner is prompted to create the matching stackpit org the first time they log in. Once it exists, other members of that same IdP org join it automatically on their next login, with the role the claim gives them. Members can't create the org; they wait for an owner.
- The IdP is authoritative: removals and demotions propagate on the next login.

A few safety rules keep this from misfiring. An absent `orgs` claim never removes anything, so a scope misconfiguration can't evict everyone; a claim that is present but empty means the user has no orgs, and does remove their mapped memberships. A truncated membership list disables removals for that login. The last owner of an org is never demoted or removed by sync. And because the claim is snapshotted at consent time, stackpit forces a full re-login past `session_max_ttl_secs` (default 30 days) so a demotion can't linger indefinitely behind a long-lived refresh token. Until that next login the org snapshot can be up to 30 days stale; lower the limit if demotions must propagate faster, or end the session from the IdP with back-channel logout.

**Do not pin a Forseti org (`organization_id`) on a multi-tenant deployment.** Forseti supports a per-app `organization_id` authorize parameter that scopes a login to one org and prompts non-members to join it, and stackpit exposes it as an optional `organization_id` under `[auth.oauth]`. Leave it unset for a normal multi-user, multi-org stackpit: the reconcile above already reads your full `orgs` claim, and stackpit picks the active org itself through the in-app switcher, so pinning a single org does nothing for stackpit's routing. Worse, it makes every user who is not already a member of that one org see a one-time "Join `<Org>`?" page from Forseti on each fresh login (and, if they accept, moves them out of their Forseti Default org). Only set `organization_id` for a **single-tenant** stackpit, one instance dedicated to a single Forseti org, where you actually want every new sign-in funneled into that org. For any deployment where users belong to more than one org, omit it and let the `orgs` claim flow through in full.

## Secret encryption

When OAuth is enabled, stackpit **requires** a 32-byte hex master key — OIDC tokens are stored encrypted at rest in `oidc_grants` and startup will refuse without it. The same key encrypts integration secrets (webhook signing secrets, tracker and email tokens). Without it, saving an integration with a secret is refused. An integration's URL is stored in clear, so a Slack incoming-webhook URL is readable in the database. A secret that no longer decrypts (a changed or lost key) stops that integration: its deliveries wait in the queue with that error for up to 24 hours, and go out if the right key is back by then.

Supply the key one of two ways:

```bash
export STACKPIT_MASTER_KEY=$(openssl rand -hex 32)
```

```toml
[server]
master_key = "..."   # 64-char hex string (32 bytes) from `openssl rand -hex 32`
```

The env var wins when both are set — so you can keep a key out of the config file entirely (systemd `EnvironmentFile`, a secrets manager) and still override a placeholder in `stackpit.toml`. That separation matters more than it looks: this key decrypts the secrets sitting in your database, so storing it next to the DB — same directory, same backup — defeats the point. Keep them apart if you can. A malformed key (bad hex, wrong length) fails startup fast from either source, naming whichever one it came from.

## Metrics / Observability

A Prometheus `/metrics` endpoint is available on the admin listener as a **commercial feature**: it needs a license with the `observability` capability, activated at `/web/admin/license`, plus the environment variable `STACKPIT_METRICS_TOKEN` set to the bearer token your scraper will send. Either piece missing and the endpoint 404s; both present and it serves HTTP RED metrics (request counts, latency) plus bridged ingestion counters in standard Prometheus text format.

See [Observability](commercial/observability.md) for the full setup, the metric list, and the scrape config example.

## Connecting SDKs

Any Sentry SDK works. The ingestion server speaks the standard Sentry protocol — envelope and legacy store endpoints, all auth methods (header, query param, DSN).

I've tested with the official SDKs for **JavaScript**, **Python**, **Rust**, **Go**, **Ruby**, **Java**, **C#/.NET**, **PHP**, and others. If it sends Sentry envelopes, it works.

### DSN format

```
https://<key>@<ingest-host>:<port>/<project-id>
```

For example, with the default ingestion port:

```
https://mykey@errors.example.com:3001/1
```

The host:port in the DSN comes from `external_ingest_url`, falling back to `external_url`, then `http://{ingest_bind}`. Behind a single reverse proxy that fronts both listeners on one origin, leave `external_ingest_url` unset. For split deployments or local split-port dev where admin and ingest are reachable on different hosts/ports, set both.

## Notifications & Alerts

stackpit can notify you when things go wrong. Integrations (email, Slack, webhooks) are configured in the web UI under **Settings → Integrations**, and each project can enable or disable specific triggers. Integrations, alert rules, and digest schedules all belong to your active organization (see [Organizations & Roles](#organizations--roles)); an "org-wide" alert or digest covers the projects in that org, not the whole instance.

**Email is free; Slack, webhooks, and issue trackers need a commercial license.** Every trigger below - new issue, regression, threshold, digest - works by email on an unlicensed install. Delivering the same alerts into Slack or a webhook, and filing issues into GitHub/Forgejo/GitLab, require a license carrying the `integrations` feature; the Settings → Integrations page shows those kinds as locked until one is activated. Details, including what happens when a license lapses, are in [Commercial → Integrations](commercial/integrations.md).

Email goes through [polymail](https://github.com/franzos/polymail-rs) and supports two shapes of provider: three HTTP API providers (**Lettermint**, **Postmark**, **SendGrid**) and a generic **SMTP** relay. They differ in where their credential lives:

- **API providers** authenticate with a single API token (`token` for Lettermint/Postmark, `api_key` for SendGrid). You pick the provider per integration when you add it, then drop in that provider's token and a from address; `[email]` sets the instance defaults (`provider`/credential/`from_address`/`from_name`), and an integration that reuses the instance provider inherits its token. An integration's own From applies only with its own token; one that leaves the token blank sends on the instance credential with the instance `from_address`/`from_name`. Per-integration tokens are stored encrypted (see [Secret encryption](#secret-encryption)).
- **SMTP** has no single token: its credential is a connection block (`host`, `port`, `tls`, `user`, `pass`). That's inherently instance-wide, so it lives once under `[email]` (with `provider = "smtp"`) rather than on each integration. An SMTP integration therefore carries no per-integration token and no From of its own: it sends as the instance `from_address`/`from_name`, which must be set, and needs a recipient per project. The provider dropdown only offers SMTP once the instance `provider` is itself `smtp`.

For a single shared mailer, set `[email] lock = true`: the provider and sender come from `[email]`, and integrations then only choose the recipient. A locked mailer with no `from_address` refuses to start; so does a locked API provider with an empty `token`/`api_key`. (`provider = "smtp"` always carries its `host`, since it's a required field of the provider block.)

**Recipients on the instance credential.** An integration that sends on the instance credential (no token of its own, SMTP, or `lock = true`) may only mail the verified address of a member of the organization, or an address on the domain of the instance `from_address`. If that is a public mail domain such as `gmail.com`, everyone on it is admitted. An integration with its own token may mail anyone, and superusers are exempt. A recipient is a bare address without a display name.

The check runs when a recipient is set or changed. An address that is already stored isn't checked again, so it keeps receiving mail after the member leaves or after `lock` is set. An integration whose own token can no longer be decrypted (a changed `STACKPIT_MASTER_KEY`) sends nothing; it doesn't fall back to the instance credential.

**SMTP against a local sink.** For local testing (mailcrab, MailHog, MailSlurper), point SMTP at the sink's plaintext port with TLS off:

```toml
[email]
provider = "smtp"
from_address = "alerts@example.com"
lock = true
host = "localhost"
port = 1025
tls = "none"
```

`tls = "none"` is plaintext and only appropriate for a loopback sink; startup refuses a `user` over a `none` connection so credentials never cross the wire in the clear. For a real relay use `tls = "start_tls"` (587) or `tls = "implicit"` (465) with a `user` and `pass`.

**Immediate notifications** fire during event ingestion:

- **New issue** — a fingerprint appears for the first time
- **Regression** — a previously resolved issue reappears
- **Threshold exceeded** — a custom alert rule fires (e.g. 100 events in 5 minutes)

**Digest emails** summarize activity over a configurable interval — new issues, active issue counts, and total events per project. Digest schedules can be per-project or global.

Each project integration can filter notifications by trigger type, minimum severity level, and environment. A digest covers all environments, so the environment filter doesn't apply to it. Rate limiting (configurable in `[notifications]`) prevents notification storms.

Alert rules and digest schedules are managed via the web UI under **Alerts**, or through the JSON API (`/api/v1/alerts/rules`, `/api/v1/digests`).

## Source Maps

stackpit supports source map uploads so minified stack traces resolve to original source locations.

Generate a project API key in **Settings → Source Maps**, then configure `sentry-cli` or your bundler plugin with the **ingest** URL (uploads go to the ingest listener, not the admin one — same host as your DSN):

```bash
export SENTRY_URL=https://errors.example.com   # ingest host
export SENTRY_AUTH_TOKEN=spk_...                # project API key
export SENTRY_ORG=default                       # any value works
export SENTRY_PROJECT=1                         # project ID

sentry-cli sourcemaps upload ./dist
```

Bundler plugins (`@sentry/vite-plugin`, `@sentry/webpack-plugin`, etc.) accept the same environment variables, or you can pass them as options. Source maps are matched by debug ID and applied automatically when rendering stack traces. A background task deletes upload chunks after a day and source maps after the `errors` retention (see [Retention](#retention)), so stack traces of retained errors stay symbolicated.

## Monitors

Cron job monitoring is supported via Sentry's check-in protocol. SDKs send check-in envelopes with a monitor slug, and stackpit tracks their status (OK, error, in-progress) over time.

Browse monitors per-project at `/web/projects/{id}/monitors/` to see check-in history and current state.

## Web UI

The admin UI is server-rendered HTML, no SPA. Beyond Issues and Events, each project surfaces views for **transactions, logs, spans/traces, metrics, profiles, replays, release health, monitors, user reports, and client reports** — these reflect whatever the SDK sent in the corresponding envelope items. Performance rollups (transaction percentiles, throughput, failure rate), span waterfalls, Web Vitals, and release-health crash-free rates are all derived automatically from the incoming envelopes — there's nothing to configure. Most of it is read-only browsing; the things you'd actually configure (filters, integrations, alerts, source map keys, project archival) live under each project's **Settings**.

## Syncing from Sentry

If you've got historical data in an existing Sentry instance, you can pull it in with the `sync` command. It fetches events, issue statuses, attachments, and releases.

```bash
export SENTRY_AUTH_TOKEN=<your-api-token>

stackpit sync \
  --org my-org \
  --url https://sentry.io \
  --projects web-frontend,api-server
```

| Flag | Default | Description |
|------|---------|-------------|
| `--org` | required | Sentry organization slug |
| `--url` | `https://sentry.io` | Sentry API base URL (for self-hosted) |
| `--projects` | all | Comma-separated project slugs to sync |
| `--max-pages` | unlimited | Limit pages fetched per project |

Sync is resumable — it tracks watermarks and cursors, so you can re-run it to pick up new events without starting over. It has three limits:

- The target is the stackpit org whose slug matches `--org`, created if there is none; if you rename that slug, the next sync creates a new org. A user's personal org that has this slug is refused; rename its slug first.
- A project whose id belongs to one you created in stackpit is skipped with a message, because both number their projects from small ids.
- Attachments cover at most the newest 1,000 events per project that have none stored yet.

## CLI tools

```bash
stackpit status                 # show environment & config overview (handy for debugging auth/OIDC config)
stackpit projects               # list known projects
stackpit events                 # list recent events
stackpit events -p 1 -l 50      # filter by project, set limit
stackpit event <event-id>       # show full event JSON
stackpit tail                   # stream new events in real-time
stackpit backfill-issues        # add missing fingerprints and issues for older events
stackpit migrate                # apply pending migrations, including the ones startup refuses to run
```

## Edge cases

**Issue grouping after sync:** stackpit uses its own fingerprinting (exception type+value, message template, SDK-provided fingerprint) which covers most cases but isn't identical to Sentry's server-side grouping — Sentry has additional heuristics like stack trace similarity. After syncing, new locally-received events will generally group into the correct existing issues, but exceptions where Sentry would split or merge based on stack frames may end up grouped slightly differently.

**Issue status sync requires events first:** When syncing issue statuses, stackpit matches by Sentry's group ID — which is only populated after events have been synced. If you sync statuses before events, status updates for unmatched issues are silently skipped. Always sync events first.
