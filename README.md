<div align="center">
  <img src="assets/logo.png" alt="Stackpit" width="128" />

  # Stackpit

  A drop-in, self-hosted replacement for Sentry's event ingestion and browsing. Single binary, single SQLite file, no external dependencies.

  [![CI](https://github.com/franzos/stackpit/actions/workflows/ci.yml/badge.svg)](https://github.com/franzos/stackpit/actions/workflows/ci.yml)
  [![Release](https://github.com/franzos/stackpit/actions/workflows/release.yml/badge.svg)](https://github.com/franzos/stackpit/actions/workflows/release.yml)
  [![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/franzos/stackpit/badge)](https://scorecard.dev/viewer/?uri=github.com/franzos/stackpit)
  [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
  [![Container](https://img.shields.io/badge/ghcr.io-stackpit-097aba?logo=docker&logoColor=white)](https://github.com/franzos/stackpit/pkgs/container/stackpit)

</div>

I got tired of paying for Sentry on smaller projects and self-hosting the official thing is... a lot. The thing is, most of what I need is ingestion, grouping, and a way to browse errors. So I built this — point your existing Sentry SDKs at it, browse errors in the web UI, or query via the JSON API.

<p align="center">
  <img src="docs/screenshots/01-projects.png" alt="Project dashboard" width="24%">
  <img src="docs/screenshots/02-issue-detail.png" alt="Issue detail with stacktrace" width="24%">
  <img src="docs/screenshots/03-releases.png" alt="Releases with adoption" width="24%">
  <img src="docs/screenshots/04-logs.png" alt="Logs" width="24%">
</p>

## Features

- **Drop-in Sentry protocol** — envelope and legacy store endpoints, all auth methods. Any Sentry SDK works, no code changes.
- **Single binary, no dependencies** — one process, one SQLite file. PostgreSQL optional.
- **Issue grouping** — fingerprint-based grouping with regressions and resolution tracking.
- **Server-rendered web UI** — browse issues, events, transactions, logs, traces, replays, monitors, and more.
- **Performance & tracing** — transaction percentiles, throughput, and failure rates, span waterfalls across traces, Web Vitals, and release-health crash-free rates.
- **JSON API** — query everything the UI shows.
- **Notifications & alerts** — email (Lettermint, Postmark, SendGrid, or SMTP) with digests and threshold rules. Slack and webhook delivery need a license; see [OSS vs Commercial](#oss-vs-commercial).
- **Source maps** — upload via `sentry-cli` so minified traces resolve to original source.
- **Monitors** — cron check-in tracking via Sentry's protocol.
- **Auth your way** — a shared admin token for solo use, or OAuth/OIDC SSO for teams.
- **[MCP endpoint](#mcp-hand-it-to-your-assistant)** — point Claude Code (or any MCP client) at `/mcp` and ask it why production is broken. OAuth-gated, scoped to your orgs, with read, write and admin tool tiers.
- **Organizations & roles.** Every user gets a personal org and can create more, invite others as owners or members, and manage membership and org slugs from the UI; data is scoped per org, mutations are owner-gated, and if your IdP emits org claims (Forseti-style), those orgs and roles map straight in.
- **Migrate in** — pull historical events, issues, and releases from an existing Sentry instance.
- **Integrations (commercial)** — Slack and webhook delivery, plus filing issues straight into GitHub, Forgejo, or GitLab from an issue page or the MCP tool. Email alerting stays free.
- **Observability (commercial)** — a token-gated Prometheus `/metrics` endpoint on the admin listener: HTTP request rates and latency, plus ingestion accept/reject/drop counters. Requires a license; see [OSS vs Commercial](#oss-vs-commercial) below.

## MCP: hand it to your assistant

Debugging with an assistant usually goes the same way: find the issue in the UI, copy the stacktrace, paste it into a chat window, repeat for the next event. Stackpit speaks [MCP](https://modelcontextprotocol.io) at `POST /mcp`, so the assistant can go read the data itself.

```sh
claude mcp add --transport http stackpit https://stackpit.example.com/mcp
```

The client discovers the authorization server, registers itself, and sends you through your normal SSO login. From there it gets 17 tools: list and search issues and events, pull a full event with its stacktrace, walk a trace's spans, check releases and crash-free rates, resolve an issue, file a tracker issue (the one tool that needs a license), and - behind a second consent - create or archive a project. "Why did checkout start failing after yesterday's release?" turns into a question it can actually answer, with real event IDs attached.

It's bearer-only: no cookies, no admin token (deliberately), only access tokens your IdP issued for this exact resource. Every request re-checks the token with the IdP, so a disabled account is out within the minute. Organization membership and role are refreshed at browser login, so a demotion upstream lands the next time that person signs in to the web UI. Scopes come in tiers - `stackpit:events:read`, `stackpit:projects:read`, `stackpit:projects:write`, `stackpit:admin`. The first three are what the resource metadata advertises, so one login covers browsing and triage; `stackpit:admin` is deliberately left out, which is what makes creating and archiving projects cost a separate, explicit consent. Call a tool you don't hold the scope for and you get a `403` naming the one you're missing, which a client with incremental consent turns into a prompt for exactly that scope - though not every client implements the step-up, and Claude Code currently doesn't, so the two admin tools are out of reach there.

**The catch:** there's no per-project access control yet. Authorizing a client grants it every project in every org you belong to. Worth knowing before you click Allow on a shared instance.

**On the IdP side:** this needs an authorization server that binds the RFC 8707 `resource` parameter into the token's `aud`, and not all of them do. Ory Hydra ignores `resource` and derives the audience from its own parameter, which MCP clients don't send; tokens then arrive with `aud: []` and every call 401s. [Forseti](https://github.com/franzos/forseti) bridges that - list the resource once and it binds - and it's the same IdP that emits the `orgs` claim Stackpit maps organizations and roles from, so it's the combination this is built against.

Setup, scopes, and the audience gotcha in full are in the [operator guide](docs/operator-guide.md#mcp-endpoint).

## OSS vs Commercial

Stackpit's core is free and MIT-licensed: ingestion, grouping, the web UI and JSON API, organizations, auth/OIDC, email alerting, retention, everything you need to run it in production. Two features are gated behind a commercial license today.

| Capability | OSS (unlicensed) | Commercial |
|------------|-------------------|------------|
| Ingestion, grouping, source maps, monitors | Yes | Yes |
| Web UI + JSON API | Yes | Yes |
| Organizations, roles, IdP claim mapping | Yes | Yes |
| Auth: admin token, OAuth/OIDC SSO | Yes | Yes |
| MCP endpoint | Yes | Yes |
| Email alerts, digests, threshold rules | Yes | Yes |
| Retention & syncing from Sentry | Yes | Yes |
| Slack & webhook delivery (Integrations) | Unavailable | Yes |
| Issue trackers: GitHub, Forgejo, GitLab (Integrations) | Unavailable | Yes |
| Prometheus `/metrics` (Observability) | Unavailable (404) | Token-gated, on the admin listener |

Alerting itself is never gated: an unlicensed install still sends email for new issues, regressions, thresholds, and digests. What a license adds is delivery into Slack and webhooks, and filing issues into a tracker.

Licensing is offline (no phone-home, no host binding, no seat counting) and verified against public keys baked into the binary. Activate a license by pasting the blob at `/web/admin/license`; see [`docs/commercial/index.md`](docs/commercial/index.md) for how it works and the reasoning behind the MIT-core / commercial-gate split.

## Stackpit vs Sentry

Stackpit covers the everyday error-tracking workflow and a useful slice of performance monitoring, then deliberately stops short of Sentry's heavier features. It's a drop-in for the common case, not a full reimplementation. Here's roughly how they line up:

| Capability | Stackpit | Sentry |
|------------|----------|--------|
| Error ingestion (Sentry protocol, any SDK) | Yes | Yes |
| Issue grouping, regressions, resolution | Yes (own fingerprinting) | Yes (richer heuristics) |
| Source maps | Yes | Yes |
| Releases & release health (crash-free users/sessions) | Yes | Yes |
| Performance monitoring | Basic (percentiles, throughput, failure rate) | Full APM |
| Distributed tracing | Basic (span waterfalls) | Full |
| Web Vitals | Yes | Yes |
| Logs | Yes | Yes |
| Cron monitors | Yes | Yes |
| Session replay | Stores/browses what the SDK sends | Full player |
| Profiling | View-only | Full |
| Alerts (email, Slack, webhook, digests, thresholds) | Yes (Slack/webhook commercial) | Yes |
| Auth / SSO | Admin token + OAuth/OIDC | Yes |
| Organizations & roles | Self-serve orgs, per-org scoping, owner/member, invites, IdP claim mapping | Yes |
| Deployment | Single binary, one SQLite file | Many services (PostgreSQL, ClickHouse, Kafka, Redis) |
| Storage backend | SQLite or PostgreSQL | PostgreSQL + ClickHouse + Kafka |
| License | MIT, self-hosted | SaaS or heavy self-host |

Do take this with a grain of salt: the "basic" rows are genuinely basic, and the gaps are intentional. If deep APM, full-fidelity replay, or profiling are load-bearing for you, run the real thing.

## How fast is it?

One instance, SQLite, ~2.9 KiB error envelopes across 100 distinct issues, on a Hetzner CCX43 with eight dedicated vCPU (AMD EPYC Milan) given to Stackpit and the rest to the load generator; storage is ext4 on NVMe, no disk encryption. "Sustained" is a rate held for a five-minute soak with zero rejections.

| `ingest_batch_size` | Sustained | Knee | Accept p50 / p99 | Max WAL |
|---|---|---|---|---|
| 2000 (default) | 16,200 events/s | 18,000/s | 1.6 / 3.2 ms | 11.3 MiB |
| 10000 | 23,400 events/s | 26,000/s | 1.6 / 3.3 ms | 23.8 MiB |
| 20000 | 25,200 events/s | 28,000/s | 1.6 / 3.4 ms | 41.4 MiB |
| 50000 | 25,200 events/s | 28,000/s | 1.6 / 3.4 ms | 91.1 MiB |

<img src="docs/benchmark.svg" alt="Ingestion benchmark: target vs accepted vs persisted events/sec" width="100%">

The chart is the default batch size. "Knee" is where the write path starts falling behind; above it the ingest endpoint sheds the excess with HTTP 503 and accounts for what it refuses, so nothing disappears quietly.

**Sizing.** Throughput tracks core count up to about eight, then flattens, because every write goes through one SQLite writer thread:

| vCPU for Stackpit | Knee at `ingest_batch_size = 20000` |
|---|---|
| 4 | 20,000/s |
| 8 | 28,000/s |
| 12 | 28,000/s |

Past eight cores there's nothing more to get out of SQLite, so put the budget into disk and batch size instead. At the low end two cores carry 10,800 events/s at the default batch size, which covers most self-hosted installs.

**Batch size.** The writer commits up to `ingest_batch_size` events per transaction (`[storage]`). Larger transactions amortize SQLite's commit and checkpoint cost; 10000-20000 is the useful range, and 50000 measures identically to 20000 while doubling the WAL. The cost is a bigger all-or-nothing unit: a transaction that still fails after 12 attempts (12.5 s of pauses, plus the time spent waiting for the write lock) drops up to that many events, and each one holds the write lock longer.

**Disk.** WAL mode with `synchronous = NORMAL` skips the fsync per commit but still pays one per checkpoint, so sync latency sets the floor. The reference machine does a 4 KiB `O_DSYNC` write in 1.26 ms; an encrypted consumer SSD is closer to 5 ms and will land well below these numbers. I haven't measured how much of that is the disk alone.

**PostgreSQL.** The bottleneck is Stackpit's write path, not the database. PostgreSQL isn't stuck with one writer: set `ingest_writers` in `[storage]` and ingestion fans out across concurrent writer tasks, good for 2-3x the single-writer rate.

To reproduce, against a fresh database (`mode = "open"` auto-provisions the project on the first envelope). Set `ingest_bind = "127.0.0.1:3001"` and `rate_limit = 0` under `[filter]` in `stackpit.toml` first: `stackpit init` writes a default rate limit, and unlimited open-mode ingest wants a loopback bind, or an explicit `open_ingest_unlimited_acknowledged = true`:

```bash
cargo build --release --manifest-path stackpit-bench/Cargo.toml
stackpit serve &
./stackpit-bench/target/release/stackpit-bench \
  --url http://127.0.0.1:3001 --project 1 --key 0123456789abcdef0123456789abcdef \
  --db stackpit.db --ramp-start 10000 --ramp-step 2000 --ramp-interval 60 \
  --out bench-results
```

`stackpit-bench` ramps until the knee, soaks at 90% of it for five minutes, and writes a per-second CSV plus the chart above. Run the generator on separate cores from the server - `taskset` is enough - or you're measuring the generator. One machine and one payload shape, so take the numbers with a grain of salt.

## Install

| Method | Command |
|--------|---------|
| Cargo | `cargo install stackpit` |
| Debian/Ubuntu | Download [`.deb`](https://github.com/franzos/stackpit/releases) — `sudo dpkg -i stackpit_*_amd64.deb` |
| Fedora/RHEL | Download [`.rpm`](https://github.com/franzos/stackpit/releases) — `sudo rpm -i stackpit-*.x86_64.rpm` |
| Guix | `guix install -L <panther> stackpit` ([Panther channel](https://github.com/franzos/panther)) |
| Docker | `docker pull ghcr.io/franzos/stackpit:latest` ([all tags](https://github.com/franzos/stackpit/pkgs/container/stackpit)) |

Pre-built binaries for Linux (x86_64, aarch64) on [GitHub Releases](https://github.com/franzos/stackpit/releases).

## Running

```bash
stackpit init            # writes stackpit.toml with a fresh admin_token
stackpit serve           # start both ingestion + admin UI
stackpit serve --ingest-only  # ingestion only, no admin UI/API
```

`stackpit init` generates a random 32-byte admin token and writes it into the config, so the admin UI is usable on first boot without any extra steps.

### Docker

Images are published to the GitHub Container Registry on every release — a default **SQLite** image and a **PostgreSQL** variant (same tags, `-postgres` suffix):

```bash
docker pull ghcr.io/franzos/stackpit:latest            # SQLite
docker pull ghcr.io/franzos/stackpit:latest-postgres   # PostgreSQL

# first run: generate stackpit.toml (with an admin token) into the volume
docker run --rm -v stackpit-data:/app ghcr.io/franzos/stackpit:latest stackpit init

# then serve
docker run -d --name stackpit \
  -p 3000:3000 -p 3001:3001 \
  -v stackpit-data:/app \
  ghcr.io/franzos/stackpit:latest
```

The SQLite file and `stackpit.toml` live in the working directory (`/app`) — mount a volume there to persist them. Note the admin listener binds to `127.0.0.1` by default, so set `bind = "0.0.0.0:3000"` in `stackpit.toml` for the mapped `3000` port to be reachable from outside the container.

To upgrade, pull the new tag and recreate the container. If you pass a command yourself, use `stackpit ...`, not `./stackpit ...`: a volume on `/app` that was created by v0.4.28 or older holds a copy of that version's binary, and `./stackpit` runs it.

### Ports

stackpit runs two listeners:

| Port | Default | Purpose |
|------|---------|---------|
| Admin | `127.0.0.1:3000` | Web UI + JSON API (localhost only) |
| Ingestion | `0.0.0.0:3001` | Receives SDK traffic (all interfaces) |

The admin port serves the browsing UI and API. The ingestion port is where your SDKs send events — it's the address you put in your DSN. I've found that keeping these separate makes deployment quite a bit more flexible.

`--ingest-only` skips the admin listener entirely, useful if you want dedicated ingestion nodes. At least one full node (plain `stackpit serve`) has to run next to them: it sends the digests and retries failed notifications. Ingest-only nodes pick up filter changes within 60 seconds.

## Documentation

Full documentation is published at **<https://franzos.github.io/stackpit/>**, including the [user guide](docs/user-guide.md) for browsing and triaging errors in the web UI.

Everything past first boot — the full `stackpit.toml` reference, PostgreSQL, authentication and OIDC/SSO setup, connecting SDKs, notifications, source maps, monitors, syncing from Sentry, and the CLI — lives in the **[Operator Guide](docs/operator-guide.md)**:

- [Configuration](docs/operator-guide.md#configuration) — the full config reference, filter modes, [PostgreSQL](docs/operator-guide.md#postgresql), [ingestion tuning](docs/operator-guide.md#ingestion-tuning)
- [Authentication](docs/operator-guide.md#authentication) — admin token, OAuth/SSO (OIDC), [secret encryption](docs/operator-guide.md#secret-encryption)
- [MCP endpoint](docs/operator-guide.md#mcp-endpoint) — connecting an AI assistant, scopes, and what an authorized client can reach
- [Connecting SDKs](docs/operator-guide.md#connecting-sdks) — supported SDKs and DSN format
- [Notifications & Alerts](docs/operator-guide.md#notifications--alerts), [Source Maps](docs/operator-guide.md#source-maps), [Monitors](docs/operator-guide.md#monitors), [Web UI](docs/operator-guide.md#web-ui)
- [Syncing from Sentry](docs/operator-guide.md#syncing-from-sentry), [CLI tools](docs/operator-guide.md#cli-tools)

## Acknowledgements

This project wouldn't be possible without [Sentry](https://sentry.io) and is not meant to be a replacement, but rather a lightweight drop-in with limited features. If you need the full power of Sentry — profiling, full-fidelity session replay, advanced performance monitoring, and so on — use the real thing.

## Building

Requires Rust 1.94+ (sqlx 0.9's floor) and a C toolchain: the bundled SQLite and aws-lc-sys compile from C source.

```bash
cargo build --release
```
