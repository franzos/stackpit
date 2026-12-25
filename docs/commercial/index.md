# Commercial Features

Stackpit's core is everything you need to run a self-hosted, Sentry-compatible error tracker: ingestion, issue grouping, the web UI and JSON API, organizations, auth/OIDC, email alerting, source maps, monitors, retention, all of it. A commercial license unlocks a small, separate set of features on top.

This page is the buyer/operator overview: what a license unlocks today, how the offline licensing model works, and where the free/paid line sits. For the operator detail of each feature, follow the links below.

## What a license unlocks today

Two features are gated so far:

- **[Integrations](./integrations.md)**: Slack and webhook delivery for alerts, plus filing issues straight into GitHub, Forgejo, or GitLab. Email alerting is *not* gated — an unlicensed install still sends new-issue, regression, threshold, and digest mail.
- **[Observability](./observability.md)**: a Prometheus `/metrics` endpoint on the admin listener, token-gated, exposing HTTP RED metrics (request counts, latency) plus bridged ingestion counters. A stock Prometheus, Grafana Agent, or OTel Collector scrapes it as-is.

That's the whole list. Don't plan around anything else, there is nothing else shipped or gated yet.

## How licensing works

Licensing is **offline**. Stackpit never calls out to validate a license; verification runs entirely against two public keys baked in at build time (`src/commercial/pubkey.der` for licenses issued by hand, `src/commercial/web-pubkey.der` for licenses sold through the shop). There's no license server and no outbound call at runtime, which matters if you self-host in a network that can't (or won't) reach the internet.

A license is a base64 blob of about 4.8 KB, signed with ML-DSA-65 and Ed25519 together (both signatures must verify). You activate it by pasting it at **`/web/admin/license`**. A license in the older Ed25519-only format is refused with a message asking for a new license key; one already stored from an earlier release stops verifying at startup, and Stackpit keeps running unlicensed until a new key is activated. Stackpit verifies the signature itself, reads the customer name, contact email, license id, expiry, and the list of enabled features, then stores the result in the database. Each feature is unlocked independently.

- **No phone-home.** Verification is local; nothing about a license is ever sent over the network.
- **No host binding.** There's no machine fingerprint or activation server tying a license to a specific box.
- **No seat counting.** Stackpit doesn't count seats. A license can carry a `max_orgs` cap, which is enforced when an organization is created or taken over from your IdP. Personal orgs don't count.
- **The deterrent is the signed watermark, not DRM.** The customer name, contact email, and license id live inside the signed claims, surfaced on the `/web/admin/license` page and in the boot logs. Because they're inside the signature, they can't be edited without invalidating the blob: a leaked key advertises exactly who leaked it. That's a tripwire and a contractual deterrent, not a technical lock.

### Active, grace, and locked

A license can carry an expiry (lifetime licenses never expire). Stackpit checks it against the clock at startup and whenever you activate one, putting each licensed feature into one of three states:

| State | What it means operationally |
|---|---|
| **Active** | Licensed and before expiry. The feature works normally. |
| **Grace** | Past expiry but still inside the grace period. The feature keeps working read-only: `/metrics` keeps serving, and existing Slack/webhook integrations keep delivering, but you can't add or edit an integration or file a new tracker issue. |
| **Locked** | No license, the license doesn't include this feature, or the grace period has passed. `/metrics` returns 404; gated integrations stop delivering and the UI shows an upgrade prompt. |

The grace period is a fixed **30 days**, not operator-configurable. It's a safety net so a forgotten renewal doesn't silently break a monitoring dashboard or stop your alerts the moment a license expires.

Nothing is ever deleted by a lapse. An expired license stops *new* configuration and (past grace) stops delivery on gated channels; your integrations, their credentials, and your data stay exactly where they were and start working again the moment you activate a renewal.

## The MIT-core-vs-commercial split

Stackpit is dual-licensed:

- The **core** (everything outside `src/commercial/`) is **MIT**: freely usable, including commercially, with no strings attached.
- The files under `src/commercial/` are source-available under the **Stackpit Commercial License 1.0** (`LICENSE-COMMERCIAL`).
