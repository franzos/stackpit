# Changelog

## [0.4.30] - 2026-12-28

### Upgrade notes
- Needs Forseti 0.2.52 or later for account-deletion notices
- Set the Forseti client's deletion URL to `/web/auth/account-deletion`

### Added
- An account deleted at Forseti loses its sessions, tokens, memberships, email and name
- An org whose only owner is gone is logged
- HTTPS to the IdP trusts the system CA store

## [0.4.29] - 2026-12-25

### Upgrade notes
- Docker with a volume on `/app`: this is the first image that runs its own binary, older ones kept the first version pulled
- A database older than migration 034 needs `stackpit migrate` before the server starts
- In Docker, run `stackpit`, not `./stackpit`

### Security
- Removing or demoting a member deletes their pending invites
- Deliveries stop when an integration's secret can't be decrypted
- Names, slugs, versions and alert fingerprints are limited to 200 characters
- An issue keeps at most 10,000 tag rows
- `stackpit sync` refuses personal orgs and skips manually created projects
- Slack messages no longer ping `@here` from an event title
- `stackpit tail` and `events` print no control characters

### Added
- `sentry-cli releases set-commits` stores the commit
- The admin token can invite into an org and rename it
- The localhost filter matches the request URL and user IP

### Changed
- Blocked IPs and user agents no longer use up the rate limit
- `--ingest-only` nodes reload filters every 60 seconds; digests and retries need one full node
- Sessions count as errored once per session id
- Clocks more than 60 seconds ahead are corrected
- Level `log` is `info`, `critical` is `fatal`
- Digests ignore an integration's environment filter
- Threshold rules also fire for new and reopened issues
- The project list counts issues in the selected period
- Large span and navigation counts stop at 10,000

### Fixed
- Attachments with a non-ASCII name download again
- PostgreSQL: the monitors page, "discarded, last 7 days", a retention deadlock
- Replay rows in the event list open the replay page
- A filter delete keeps events that arrive after the click
- Disabled email sends and queues nothing
- A hanging mail provider no longer blocks other deliveries
- Forgejo integrations work with the plain base URL
- MCP signing keys are cached for 24 hours without `[auth.mcp]`
- Startup `ANALYZE` no longer blocks ingest
- HTTP latency samples no longer pile up without a `/metrics` scrape
- Read-only commands no longer create an empty database
- Faster trace purge, issue chart and spans page

## [0.4.28] - 2026-12-23

### Security
- One envelope yields at most 10,000 log, metric, span and session rows
- Non-finite metric values and out-of-range timestamps are dropped
- Stack trace rendering is bounded: 250 frames, 50 exceptions
- Integrations on the instance mail account only reach org members and the From domain
- Webhook URLs no longer appear in logs or delivery errors
- Digests are capped at 200 per org; filter text at 1,000 characters
- `/api/` responses carry `Cache-Control: no-store`

### Added
- Ingest accepts brotli and deflate bodies and an empty `Content-Encoding`
- Envelopes may carry the key in the header `dsn` (tunnels)
- `sentry-cli releases finalize` stores the release date
- Build provenance as GitHub attestations (`gh attestation verify`)

### Changed
- Events without a level are `error`, breadcrumbs `info`; stored issues are updated
- Clock drift under 55 minutes is not corrected
- An envelope whose first line is not JSON returns 400
- Updating an unknown release returns 404
- Alert rules and digests for another org's project are refused, also for the admin token
- Deletes finish after a disconnect and run one at a time
- Retention keeps the tags of issues that still have events
- Unresolvable webhook hosts are retried for 24 hours
- Migration 037 rebuilds the issue index at startup

### Fixed
- Go and Elixir errors have a title, stack trace and grouping; affected issues regroup once
- Bulk actions apply every filter the list shows
- Browser sessions with a handled error count as errored
- An oversized project rate limit no longer stops the server from starting
- PostgreSQL: Filters page after a dropped event, pages of events with attachments, release sorting
- Paging no longer repeats or skips tied rows; "All types" survives paging
- Transaction throughput and issue histogram dates
- Assigning a project moves its alert rules and digests; a re-sync leaves moved projects alone
- `stackpit sync` incremental runs and `--max-pages`
- Config warnings are printed at startup

## [0.4.27] - 2026-12-22

### Added
- Admin users page (`/web/admin/users`) where a superuser clears a user's email

### Changed
- Operator guide covers the email-conflict error, the claims read, and `web_audience`

## [0.4.26] - 2026-12-20

### Security
- No-auth mode rejects requests with a foreign `Host` header
- Email integrations on instance credentials send with the instance From
- zstd 0.14 (CVE-2026-124851) and AWS-LC 0.48 (CVE-2026-134056)
- Sessions older than five days are dropped; at most 100 aggregates per item
- Alert rules are capped at 200 per org; alert and digest intervals are bounded
- Client reports read at most 64 entries per array
- MCP introspection rejects refresh tokens
- `stackpit sync` no longer imports inactive keys

### Changed
- Chained exceptions are titled and grouped by the last exception; affected issues split once
- A session counts toward the total once, on its init update
- Future span and log timestamps are set to the receive time
- Search is case-insensitive on PostgreSQL
- Startup warns about non-Secure session cookies and plain-http MCP URLs
- An invalid artifact bundle returns 400; assembles run one at a time
- MCP: non-object tool `arguments` return JSON-RPC error -32602
- PostgreSQL uses four foreground write connections

### Fixed
- Events queued during shutdown are written
- Rollup sums saturate instead of overflowing
- Digests are not marked sent when a notification was dropped
- Alert cooldown no longer fires on database errors
- `stackpit sync` on PostgreSQL: new issues with a user identifier

## [0.4.25] - 2026-12-15

### Fixed
- Email: lettre 0.11.26 via polymail 0.1.9

## [0.4.24] - 2026-12-08

### Changed
- License keys are signed with ML-DSA-65 plus Ed25519; v1 keys are no longer accepted
- ES256 and EdDSA tokens are accepted only when listed in `signing_algorithms`

## [0.4.23] - 2026-12-07

### Security
- serde_json 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650)

## [0.4.22] - 2026-12-07

### Changed
- Docs: `http` issuer rule, `sslmode=require`, build requirements
- Generated config notes that `signing_algorithms` narrows MCP token algorithms

## [0.4.21] - 2026-12-07

### Added
- PostgreSQL connections support TLS (`sslmode=require`, `verify-full`)
- `auth.oauth.signing_algorithms` narrows the accepted JWT signing algorithms
- ES384, RS384, RS512, PS384 and PS512 for OIDC tokens
- Webhooks send Standard Webhooks headers (`webhook-id`, `webhook-timestamp`, `webhook-signature`)

### Changed
- `server.admin_token` must be at least 32 characters
- Outbound TLS prefers post-quantum key exchange (X25519MLKEM768)
- RSA keys below 2048 bits are refused for OIDC tokens
- Webhook secrets starting with `whsec_` must be valid base64

## [0.4.20] - 2026-12-06

### Changed
- Ingest authenticates before reading the request body
- Metric rows capped at 10,000 per envelope
- Event timestamps more than 60 s ahead become the receive time
- Tracker issue body is the issue link only
- Docker builds use `--locked`

### Fixed
- A project id near `i64::MAX` blocked creating projects
- RFC 3339 event timestamps were replaced by the receive time
- One invite link could admit several accounts
- A high-cardinality tag hid other tag keys on the issue page
- Repeated event ids in one batch inflated issue counts
- Event pages decoded every source map the event listed
- Closed-mode key lookup errors answered 401 instead of 500

### Security
- lettre, url, cookie and quinn-udp updated for RustSec advisories

## [0.4.19] - 2026-11-13

### Changed
- `STACKPIT_METRICS_TOKEN` must be at least 16 characters
- Client IP taken from the rightmost untrusted `X-Forwarded-For` entry
- `/mcp` rejects JSON-RPC responses sent by clients

### Fixed
- Attachments and user reports readable across projects
- Events with NUL bytes or oversized text failed whole batches on Postgres
- Client report quantities could overflow the rollup
- A failing aggregation flush retried forever
- Fingerprint backfill never finished on non-error events

### Security
- zstd, rmcp and rustix updated for RustSec advisories

## [0.4.18] - 2026-11-03

### Added
- `stackpit migrate` for migrations too slow to run at startup

### Changed
- Upgrading needs `stackpit migrate` with the server stopped (about an hour on 25 GB)
- Event payloads stored apart from events; SQLite files shrink by about half
- Trace, issue, transaction and release pages load in milliseconds on large databases
- Span, log and metric counts stop at 10k; transaction instance totals too
- Environment and release appear as issue tags
- Client report summary counts whole hours

## [0.4.17] - 2026-11-02

### Changed
- One platform per project, set at creation or by the first event
- Project list loads in about a second on large databases

### Fixed
- `/mcp` stayed unmounted when OIDC discovery finished after boot
- Startup `ANALYZE` could block ingest writes for minutes

## [0.4.16] - 2026-10-26

### Added
- Sign-in buttons for the upstream providers the IdP advertises

## [0.4.15] - 2026-10-24

### Security
- `tokio` 1.54.1 for RUSTSEC-2026-0386
- `ctutils` 0.4.5 for RUSTSEC-2026-0385
- Dropped unmaintained `basic-toml` (RUSTSEC-2026-0374)

## [0.4.14] - 2026-10-24

### Added
- `session_idle_ttl_secs`: SSO sessions end after 7 days idle

### Changed
- SSO sessions last 30 days by default, previously 8 hours
- Without `offline_access`, SSO sessions end when the access token expires
- Session cookie is `SameSite=Lax`
- Sign-in, SSO callback and logout routes have their own rate limits

### Fixed
- Org invites could be created for personal and IdP-managed orgs
- Signing in again left the previous SSO session active

### Security
- Logout now requires a CSRF token
- Session counts and durations clamped at ingest
- `rustls-webpki` and webpki roots for RUSTSEC-2026-0381, 0382, 0383
- `quinn-proto` 0.11.19

## [0.4.13] - 2026-10-19

### Added
- OpenSSF Scorecard badge and security policy
- Weekly fuzzing of the ingest parsers, `make fuzz` for local runs

## [0.4.12] - 2026-10-18

### Security
- `zip` 9 for RUSTSEC-2026-0367, 0368, 0369
- `rustls` 0.23.46 for RUSTSEC-2026-0346 to 0349

## [0.4.11] - 2026-10-18

### Fixed
- Site icon served at `/favicon.ico` so MCP connectors pick it up

## [0.4.10] - 2026-10-13

### Added
- Per-category retention via `[storage.retention]`
- Per-project retention overrides on the project settings page
- Trace page notice when trace data expired or was never stored

### Changed
- Upgrading starts pruning session aggregates and unreferenced auto-created releases
- Source maps follow the `errors` retention
- Retention task also runs with `retention_days = 0`

## [0.4.9] - 2026-10-12

### Security
- Outbound requests could target multicast, site-local and NAT64 addresses
- SQLite database files were readable by other local users
- `/api/0` JSON bodies were buffered without a size cap before auth
- Two concurrent first keys could both register an open-mode project
- Container binary was writable by the runtime user

### Fixed
- HTML 500s from non-database errors were not logged

### Changed
- Logs once when forwarding headers arrive from an untrusted proxy
- Faster event and span list totals
- Large `/store` bodies are parsed off the async runtime

## [0.4.8] - 2026-10-05

### Security
- An id_token could be presented as an access token and was accepted
- Logging out left the refresh token alive at the identity provider
- An opaque token with no audience was accepted on a client-id match

### Fixed
- Back-channel logout rejected every logout token Hydra sent
- SSO logout stopped at Stackpit's own form-action policy
- ID and logout tokens failed to verify against non-Hydra identity providers

### Changed
- `offline_access` is requested only when listed in `scopes`
- The browser session is the stored grant, not a per-request token check
- Startup refuses `web_audience` equal to `client_id`
- Startup refuses a `refresh_token_max_ttl_secs` of 0

## [0.4.7] - 2026-09-20

### Added
- Org-wide trace list spanning every project
- aarch64 Linux builds, signed with SLSA provenance

### Fixed
- Transaction summary pages took minutes to load on busy projects

### Changed
- Span breakdown on a transaction honours the selected period

## [0.4.6] - 2026-09-19

### Added
- Page footer showing the release version and copyright

## [0.4.5] - 2026-09-18

### Added
- Trace page showing every project on a trace, not just one
- Project legend and a `?projects=` filter on the trace page
- Per-project trace pages link to the full trace when other projects appear on it

### Fixed
- Pasting the id of a trace that spans several projects fell through to the event list
- Trace ids that were not a full 32 hex characters rendered a page instead of a 404

### Changed
- Transactions store their span id, parent span id and start time as columns

## [0.4.4] - 2026-09-17

### Security
- Updated rustls for RUSTSEC-2026-0285

## [0.4.3] - 2026-09-16

### Changed
- Stylesheets and scripts are served compressed

### Fixed
- Fonts, stylesheets and scripts were refetched on every page load

## [0.4.2] - 2026-09-12

### Added
- Time range filter on spans, replays, client reports, logs, profiles and user reports

### Fixed
- The default time range was ignored on transactions, release health and releases
- Bulk "delete selected" never submitted the ticked rows on events, client reports, user reports and monitor check-ins
- Picking "All time" reverted to the default time range when paging

## [0.4.1] - 2026-09-06

### Security
- Issues, discards and tag counts are keyed by project and fingerprint, so a crafted fingerprint collision from one project can no longer rewrite or hide an issue in another. **The SQLite migration rebuilds the `issues`, `discarded_fingerprints` and `issue_tag_values` tables; back up your database before upgrading.**
- An invite created for an email address can only be accepted by an account with that verified email
- The integrations list is owner-only; the URLs it shows are credentials for Slack and most webhooks
- No-auth loopback mode uses a random per-process CSRF token instead of a constant
- Unsigned webhook deliveries log only the destination host
- The container runs as an unprivileged user

### Changed
- The licence's organisation limit is enforced when creating an organisation or provisioning one from the IdP
- Admin and web requests time out after five minutes
- `stackpit-bench` is built from its own directory (`--manifest-path stackpit-bench/Cargo.toml`)

### Fixed
- Aggregation flushes wrote user sketches one row at a time while holding the write lock
- Profile items were fully parsed on ingest to read a few header fields
- The issue page ran its reads one after another and recounted events on every render

## [0.4.0] - 2026-09-05

### Breaking
- **Existing issue-tracker configuration stops working.** A tracker no longer stores an owner/repo (or a GitLab project id) of its own; which repository it files into now comes from the project's repositories, under **Project settings → Repositories**. Old targets and per-project tracker overrides are not migrated and are no longer read, so issue filing stops until each project has a repository whose URL matches the tracker's forge and host. Set the repository once and it serves both source links and issue filing.
- **The SQLite migration rebuilds the `integrations` table**, which every install has. It brings SQLite in line with PostgreSQL (`UNIQUE(org_id, name)` plus the missing organisation foreign key) and adds the org-wide routing flag. **Back up your database before upgrading.**
- **Slack, webhook and issue-tracker integrations now require a commercial license.** Existing installs without one keep their configuration and credentials, but delivery through those channels stops on upgrade; each refusal is logged rather than dropped silently. Email alerting — new issues, regressions, thresholds and digests — stays free and is unaffected. A lapsed license keeps delivering for a 30-day grace window and only blocks adding, editing, enabling or testing an integration. Nothing is ever deleted, and everything resumes on renewal. See `docs/commercial/integrations.md`.

Taken together, a free install upgrading through this release loses Slack, webhook and tracker integrations **and** has to reconfigure any tracker it was using.

### Added
- Integrations can deliver to every project in the organisation, with a per-project exclusion list
- Each integration has a page showing where it delivers, where it is customised and where it is excluded
- Email integrations carry a default recipient, used where a project has not set its own
- Failed notifications are queued and retried for 24 hours, then wait on **Settings → Delivery queue** to be replayed or discarded
- Trackers file into any of the project's repositories, and ask when more than one matches
- Repositories take a forge-type override, for self-hosted instances the hostname can't identify
- Filed issue links survive deleting their integration, and can be unlinked individually
- Issue stream: filter by environment (also in the JSON API and MCP)
- Transaction summary: span breakdown, related issues, and a percentile trend with regression markers
- Replay list: duration, URL, user, browser/OS and error count
- Traces table now pages past its first 25 rows
- Stack traces: runs of library frames collapse behind one control, plus an in-app-only filter, order toggle and per-frame copy
- Breadcrumbs: bounded scroll area and a category filter

### Changed
- A repository can carry a stack-path prefix, so a multi-repo project links each frame to the right repository. **Once any repository in a project has a prefix, only prefix matching applies and repositories without one stop producing source links.**
- Self-hosted GitHub, Gitea and Forgejo hostnames are detected, repairing source links that were silently missing
- Durations read `1.59s` and `484ms` instead of raw milliseconds
- Every list page offers the same eight time ranges
- Sidebar, heading and breadcrumb agree on each page's name; the core sections show on every project
- Sortable columns now look sortable, and the active one is marked
- `Delete all N` requires an explicit "select all N matching this filter" step
- `xhr` and `fetch` breadcrumbs read `GET https://… [200]` instead of showing an empty message

### Fixed
- A multi-byte character in an event, trace or span id crashed the page it appeared on; ids are now validated at ingest
- The "All events" and "All releases" pages were empty for users whose active organisation owns no projects
- Trace waterfall drew the root span full-width regardless of its duration, and the header undercounted spans
- Issue-stream chart labelled its most recent bucket with the previous day
- `/web/projects/{id}/issues/` returned 404 instead of opening the issue stream
- Long tag values ran underneath their count badge
- Issues sharing an exception type were indistinguishable in the list

## [0.3.27] - 2026-08-04

### Changed
- MCP transport now runs on the official Rust MCP SDK
- MCP: issue triage no longer needs a second consent
- MCP: the 401 challenge names the scopes a client should request
- MCP: unsupported protocol revisions are answered with the latest
- `auth.mcp.audience` is rejected unless it's an absolute URL

## [0.3.26] - 2026-08-04

### Changed
- Errors differing only by an id, hash or `key=123` value now group together

## [0.3.25] - 2026-08-04

### Fixed
- MCP: bearer tokens without an audience claim were accepted
- MCP: token not-before (`nbf`) was not validated
- MCP: `openid` was missing from the advertised scopes

## [0.3.24] - 2026-08-04

### Added
- MCP endpoint at `POST /mcp` with 17 read, write and admin tools
- OAuth scopes for MCP: events read, projects read/write, admin
- Incremental scope consent: 403 names the scope a client needs
- `[auth.mcp]` config, and MCP setup in the operator guide

### Fixed
- Trace spans were readable across organisations with a known trace id
- Access tokens carrying Hydra's `scp` claim were treated as unscoped

## [0.3.23] - 2026-08-02

### Added
- Project list now spans every organisation you belong to
- Sortable organisation column and filter on the project list
- Sidebar and breadcrumb show which organisation is active

### Changed
- `GET /api/v1/projects/` returns projects from all your organisations
- Admin token now lists projects from every organisation

### Fixed
- Project links from another of your organisations no longer 404
- Releases and events pages were empty for cross-organisation projects
- Owning one organisation no longer grants owner rights in another

## [0.3.22] - 2026-08-01

### Changed
- `stackpit init` writes the config file owner-only
- Startup warns when the config file is readable by others
- Retention now prunes discard statistics
- Organisation invite links expire within a sane range

### Fixed
- Organisation setup page was unreachable after SSO sign-in
- Organisation setup form was always rejected as a CSRF failure
- Compressed events above 2 MiB were rejected despite `max_body_size`
- Long exception titles broke new-issue notification emails
- Client clock drift pushed event timestamps into the future
- Rate-limit responses under-reported which categories were limited
- Unrecognised event levels were dropped by notification filters
- Database errors were shown to users instead of a generic message
- Profile and replay pages rendered huge payloads in full
- Event pages could issue thousands of source-map lookups

## [0.3.21] - 2026-07-31

### Added
- Release health page has a time-range filter and sortable columns

### Changed
- Releases are ordered by version everywhere, newest first
- Release list version column is sortable and no longer truncated
- Project list breakdown column is framed like the trend column

### Fixed
- React Native errors showed no description and grouped into one issue

## [0.3.20] - 2026-07-30

### Changed
- Project list shows every project, including new and dormant ones
- Archived projects are marked in the project list

### Fixed
- Issue chart now follows the release, level, status and tag filters
- Issue and project charts were blank on Postgres

## [0.3.19] - 2026-07-29

### Changed
- Releases seen on incoming events are recorded, matching Sentry
- Release list shows uploaded releases that have no events yet

### Fixed
- Uploading source maps for one release hid every other release
- Project list showed the wrong "latest release"

## [0.3.18] - 2026-07-26

### Changed
- New Stackpit logo across the web UI and favicon
- Project list is cached, and auth caches are capped

### Fixed
- Slack notifications escape mrkdwn, so event text can't forge formatting
- Truncated envelope items are skipped instead of misparsed

## [0.3.17] - 2026-07-21

### Fixed
- Per-issue sparklines failed to load on Postgres (INT4/INT8 type mismatch)

## [0.3.16] - 2026-07-21

### Added
- Startup check refuses open-mode ingest on a public bind with no rate limit, unless `open_ingest_unlimited_acknowledged` is set; `stackpit init` now generates a default rate limit
- Admin browser logins get a random per-session cookie with 24h expiry; logout revokes it
- Create GitHub, Forgejo, or GitLab issues from a Stackpit issue

### Changed
- Rate limits now enforce their scope: a per-project limit is shared across all of the project's DSN keys, and the global limit across all ingest
- Traces list queries are bounded to the newest 50,000 spans

### Fixed
- Ingest auth no longer reads a database error as "project missing", which in open mode could let a new key register into an existing project
- Web sessions fail closed instead of falling back to the default organization when a database error occurs during org resolution

## [0.3.15] - 2026-07-13

### Added
- Move a project to another organization from its settings

## [0.3.14] - 2026-07-13

### Added
- Issue detail renders breadcrumbs, user, and extra context
- Span operation aggregation on the spans page
- Transaction duration distribution
- Cross-links between replays and traces
- Error-free sessions in Release Health

### Changed
- Styled 404 page

## [0.3.13] - 2026-07-12

### Added
- Per-release detail page: session health plus the release's issues
- Expandable spans with metadata in the trace waterfall
- Minified-stacktrace hint linking to source-map settings

### Changed
- Release Health errored/crashed counts link through to the release
- Trace waterfall compresses long idle gaps
- Client reports show per-report dropped counts and reasons
- Release versions rendered as short hashes
- Issue breadcrumbs expanded by default

### Fixed
- Long issue titles no longer overflow the issues table

## [0.3.12] - 2026-07-10

### Security
- crossbeam-epoch bumped for RUSTSEC-2026-0204

### Fixed
- Environment filter on an integration no longer drops all its notifications
- Global email "Test" button no longer a no-op with SMTP
- Org deletion no longer undercounts alert rules and digest schedules

## [0.3.11] - 2026-07-09

### Added
- Commercial license infrastructure (offline Ed25519 verification, admin activation page)
- Prometheus `/metrics` endpoint, token-authed and license-gated (Observability)
- `[email] enabled` switch to configure a mailer but skip sending

### Changed
- Email config now uses polymail's provider schema (`config` feature, polymail 0.1.6). **Breaking:** the `[email.smtp]` block collapses into `[email]`, and its fields are renamed: `username`/`password` -> `user`/`pass`, `starttls` -> `start_tls`. Omit the whole `[email]` section to leave mail unconfigured.

### Fixed
- Graceful shutdown no longer discards events that were already acknowledged
- Failed write batches retry with backoff instead of being dropped
- Sourcemap bundle assembly caps total size at 512 MiB
- Open mode: a failed key auto-registration returns 500 instead of accepting events

## [0.3.10] - 2026-07-05

### Added
- SMTP email provider via a new `[email.smtp]` block
- Test button on per-project integrations sends a real notification
- Test button on digest schedules sends a real or sample digest
- Notification emails link back to the issue and project pages

### Changed
- polymail updated to 0.1.3 (SMTP backend)

### Fixed
- Per-project "To address" field no longer shows the raw config JSON
- Recipient is validated as an email address on submit
- Missing `[filter]` config no longer rejects all ingest

## [0.3.9] - 2026-07-04

### Security
- Source maps are now isolated per project. They were keyed globally by debug id, so one tenant could read or overwrite another tenant's source maps and original source
- Ingest authentication caches denials and the open-mode project count, and caps per-IP authentication-failure floods, so a stream of unknown-key requests can no longer hammer the database

### Added
- Concurrent ingest writers, configurable via `ingest_writers` (PostgreSQL)
- Configurable ingest write batch size via `ingest_batch_size`
- `stackpit-bench`: open-loop ingestion benchmark (ramp to knee, soak, CSV + SVG chart)

### Fixed
- Event batches that hit a transient write failure and retry no longer double-count issue, tag, session, and transaction metrics, lose counts, or store unreadable double-compressed payloads
- Retried SDK envelopes no longer inflate counts; the ingest endpoint now accepts a whole envelope or none
- Retention deletion reconciles issue counts against exactly the rows it deletes
- Writer shutdown is no longer lost under a full queue, and a flush failure during drain no longer drops events without accounting

### Changed
- Payloads are compressed on the accept path instead of on the writer, raising sustained ingest throughput
- Per-project navigation badge counts are cached briefly instead of recomputed on every page render
- The writer bounds queued memory by bytes, not just message count, to avoid running out of memory under bursts of large payloads
- Admin bulk deletes run in chunks so they no longer stall ingestion
- Organization, auth, and background writes go through the write pool, and the read pool is enforced read-only

## [0.3.8] - 2026-06-28

### Fixed
- PostgreSQL: release-health daily sessions chart crashed on a column decode error
- Docker images failed to build after the library-crate split

## [0.3.7] - 2026-06-28

### Added
- Transaction performance monitoring: duration percentiles (p50/p75/p95), throughput, and failure rate rolled up hourly, with a transactions list and per-transaction instances view (slowest first)
- Distributed tracing: embedded child spans extracted into a spans table, and a trace detail view rendered as a time-positioned span waterfall with correlated error events
- Web Vitals card (LCP, FCP, CLS, TTFB) on event detail, derived from transaction measurements
- Release Health: crash-free users (distinct-user crash rate via HLL) and a daily sessions trend chart
- Client Reports outcomes summary (dropped events by category and reason)
- User report detail surfaces feedback fields (name, email, comments, related event) above the raw JSON

### Changed
- Transactions no longer create error-style issues; they feed a dedicated performance rollup
- Transactions tab badge now counts distinct transaction names
- Event and session charts scale to the full container width

### Fixed
- Release Health counts aggregated `sessions` envelopes instead of dropping them, no longer counts errored sessions as crashes, and dates sessions by their own start time
- Session `release`/`environment` now read from `attrs` (were silently null)
- Tag facet bars render as background fills instead of pushing values out of line

## [0.3.6] - 2026-06-19

### Added
- Master key configurable via `[server].master_key` (env var still overrides)

## [0.3.5] - 2026-06-06

### Added
- OIDC id_token `at_hash` verification
- Token-endpoint auth method auto-negotiated from discovery, overridable via config

### Fixed
- SSO logout now ends OIDC sessions, not just the admin cookie

## [0.3.4] - 2026-06-01

### Security
- Resolved RustSec advisories: dropped unused `rand`, bumped `lru` to 0.16

## [0.3.3] - 2026-06-01

### Changed
- Docker images rebased on Debian trixie

### Added
- CI scans dependencies for RustSec advisories (non-blocking)

## [0.3.2] - 2026-05-31

### Fixed
- PostgreSQL: rate-limited projects crashed with a column decode error

## [0.3.1] - 2026-05-31

### Added
- Docker images published to GHCR on release (SQLite and PostgreSQL variants)

## [0.3.0] - 2026-05-28

### Changed
- Web UI redesigned around the "Stackpit Precision Tooling" design system:
  240px fixed sidebar, dark cockpit canvas with a matching light variant,
  Inter + JetBrains Mono, dense tables, semantic status pills, tonal layers
  without shadows
- Per-project navigation moved from a horizontal tab strip into the sidebar
- CSS is now pre-built from Tailwind v4 via the standalone CLI (`make css`);
  runtime stays single-binary — no Node or `node_modules` at runtime
- Fonts are vendored as woff2 under `assets/fonts/` and served from `_assets/`
  (no external CDN)

## [0.2.1] - 2026-05-28

### Added
- Email alerts via Lettermint and SendGrid in addition to Postmark
- Global `[email]` config with optional `lock` to fix provider and sender across integrations

## [0.2.0] - 2026-05-27

### Added
- OAuth 2.0 / OIDC single sign-on (Authorization Code + PKCE) with just-in-time user provisioning
- API bearer auth via JWT (RS256/JWKS) and RFC 7662 token introspection
- MCP endpoint (`/mcp`, bearer-only)
- `external_url` / `external_ingest_url` config for deployments behind a proxy
- Operator guide (`docs/operator-guide.md`)

### Changed
- Admin token is now a break-glass fallback that runs alongside OAuth/OIDC
- OAuth requires a 32-byte master key; IdP tokens stored encrypted at rest

## [0.1.9] - 2026-05-26

### Added
- Rust integration test suite (`tests/integration/`) driving a running server
- Playwright admin-UI smoke suite (`tests/e2e/`)
- `Makefile` runner: check/clippy/test, serve/seed lifecycle, `test-integration`, `e2e`

## [0.1.8] - 2026-04-23

### Security
- SSRF: decode IPv6-embedded IPv4 in 6to4, NAT64, Teredo, and IPv4-compatible forms before private-range checks
- SSRF: block additional v4 ranges (0.0.0.0/8, limited broadcast, 198.18.0.0/15 benchmark, 240.0.0.0/4 class E)
- Webhook test client refuses HTTP redirects to keep DNS-pinning effective
- API key validation runs constant-time compare on hit, miss, and DB-error paths

### Changed
- Filter engine snapshot switched from `RwLock<Arc<_>>` to `arc_swap::ArcSwap` for lock-free reads
- Release profile `opt-level` raised from `"s"` to `3`
- Source map artifact bundle parsing moved off the async runtime via `spawn_blocking`
- Threshold alert accumulators use `BTreeMap` for deterministic iteration

### Added
- Background tasks run under a panic-observing supervisor that logs instead of silently dropping
- Chunk upload enforces per-request field count and total byte caps
- Artifact bundle parser caps entry count and per-entry size

### Fixed
- Envelope and notification dispatch no longer panic on unknown `level`/`type` values

## [0.1.7] - 2026-04-04

### Fixed
- Source map and release uploads via sentry-cli
- Upload chunk isolation and write safety

## [0.1.6] - 2026-04-04

### Added
- Per-project API keys for source map and release uploads (`spk_` prefix, SHA-256 hashed)
- Source Maps settings page with key generation, setup guide for `sentry-cli`
- API key auth on all Sentry-compatible upload endpoints (`/api/0/`)

### Fixed
- Project "First Seen" no longer changes with the time filter
- "All time" filter now propagates correctly to project detail views

### Added
- Browser defaults: configurable default filters (status, level, period) stored as a cookie
- Settings page at `/web/settings/defaults/` to manage defaults
- List pages redirect to fill in missing filter params from saved defaults

## [0.1.5] - 2026-04-03

### Changed
- Event detail page queries run concurrently instead of sequentially
- Event navigation (prev/next/total) consolidated from 3 queries to 1
- Project list replaces correlated subquery with a pre-aggregated JOIN
- Tag facet lookups covered by a new composite index
- CSRF middleware rejects missing cookie before consuming request body
- ORDER BY columns use static pushes instead of format interpolation

### Fixed
- SVG sanitizer no longer re-allocates on each loop iteration
- Partial sentry keys no longer logged on auth failure
- Infallible parse calls use `expect` instead of `unwrap`

## [0.1.4] - 2026-04-02

### Fixed
- SVG text escaping order causing double-encoded ampersands in chart labels
- SVG sanitizer bypasses for unquoted attribute values and long handler names
- Missing master key now blocks startup if encrypted integration secrets exist
- Compression failures no longer corrupt stored events (read path falls back to raw JSON)
- zstd compression no longer blocks the async runtime (`block_in_place`)
- `WriteError` now implements `std::error::Error` for proper error chain composition

### Changed
- Event severity `level` field is now a typed enum instead of a free-form string
- Nav badge counts consolidated from 9 subqueries to a single events table scan
- Filtered events now return `X-Sentry-Discarded` header so operators can detect drops

## [0.1.3] - 2026-03-12

### Fixed
- RPM build failing due to missing `package.metadata.generate-rpm` config
- GitHub Actions Node.js 20 deprecation warnings (checkout v5, artifact actions v6)
- Added explicit deb packaging metadata

## [0.1.2] - 2026-03-12

### Added
- Logout mechanism with nav bar button
- Security headers on all admin responses (CSP, X-Frame-Options, X-Content-Type-Options, Referrer-Policy)
- Login-specific rate limiting (10/min per IP, separate from general admin limit)
- Periodic eviction of stale notification rate limiter entries

### Fixed
- CSRF cookie no longer set as HttpOnly, allowing JS double-submit injection to work
- Login cookie stores a SHA-256 derivative instead of the raw admin token
- CSRF body size limit now uses configured `max_body_size` instead of hardcoded 10MB
- Notification rate limiter no longer wastes per-project budget when global limit rejects
- Discard stats flush no longer double-counts on partial DB write failures
- Threshold alert state update failures are now logged instead of silently dropped

## [0.1.1] - 2026-03-09

### Added
- Landing page for the ingest port

### Changed
- Updated dependencies (`rand`, `reqwest`, `zip`, `toml`)

## [0.1.0] - 2026-03-08

### Added
- Initial release
- Sentry-compatible error tracking and event ingestion
- SQLite and PostgreSQL support
- Web dashboard with project management
- Source map processing
- CSRF protection
- Webhook notifications
