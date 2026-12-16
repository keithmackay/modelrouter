# Changelog

## Unreleased

### Week of 2026-12-14

**Fixes**
- The Budgets page's Projects tab explains that a project is the name on an API key, so the key comes first: create it on the Keys page and the project's budget card appears. Creating a budget never added a key, which made it look as if a new project had not saved.

### Week of 2026-11-09

**Features**
- `GET /metrics` always serves `modelrouter_requests_in_flight` (requests this replica is serving, streams until their last byte) and `modelrouter_draining`, with or without the `prometheus` build feature, so an autoscaler can scale on concurrency. Without the feature `/metrics` used to answer 404.
- Helm chart: optional Ingress (`ingress.enabled`). With ingress-nginx it retries a request on another pod when the connection failed before the request was sent (`proxy-next-upstream: error timeout`), never replaying a POST that reached a pod, and raises the timeouts and turns off buffering for long SSE streams. `docs/deploying-replicated.md` gains a section on which failures are safe to retry, with ingress-nginx and Envoy/Istio settings and a caution on Traefik's retry. (#172)
- Helm chart 0.3.0: autoscaling that survives `helm upgrade` and scales on concurrency. With `autoscaling.enabled` the Deployment no longer sets `replicas` (an upgrade used to reset the HPA's count), each pod sizes its fallback limits by `maxReplicas`, `autoscaling.targetInFlightPerPod` adds a `Pods` metric on the in-flight gauge, and a default `behavior` scales up fast and down slowly. The chart refuses autoscaling without PostgreSQL, with the SQLite volume, with `cluster.backend: memory` or with `minReplicas` below 2. New `database.postgresUrl` / `database.existingSecret` values inject `MODELROUTER_DATABASE__POSTGRES_URL` into the migrate init container and the router; pods carry Prometheus scrape annotations. Defaults changed: `autoscaling.minReplicas` 2, `maxReplicas` 6, memory target off. `deploy/helm/test-chart.sh` checks the renders and runs in CI.
- Usage webhook deliveries are written to `webhook_deliveries` immediately after the cost-ledger row and sent by every replica. A replica claims due rows under a short lease (PostgreSQL `FOR UPDATE SKIP LOCKED`, SQLite a single-writer `UPDATE ... RETURNING`), so a crash or a rollout no longer drops a retry that lived only in memory. A connection error, timeout, 429 or 5xx is retried after 1 s, 5 s, 30 s, 2 min and 10 min; any other 4xx is not retried. The payload's `ledger_id` stays the idempotency key. Delivered rows are deleted after 7 days; a delivery that was given up stays, with `last_error`. Migrations 042 (SQLite) and 048 (PostgreSQL). (#174)
- `GET /admin/api/usage/events?since=&after_id=&limit=` reads `usage` events back by ledger id, so a receiver can backfill deliveries it missed. Each item is the webhook payload for that row without `delivery_id`; health-probe rows are left out. Pages are in id order, at most 1000 events; `next_after_id` is the cursor for the next page and `null` once caught up. Admin session required.

- Subscription mode takes caller-defined tools on `/v1/chat/completions` and `/v1/responses`. The CLIs cannot be handed tools natively, so the tool definitions and a reply contract go into the system prompt, and the model's `<tool_call name="…">` block (string arguments written raw, so code needs no JSON escaping; JSON `tool_calls` objects and `<invoke>` blocks are accepted too) comes back as OpenAI `tool_calls` with `finish_reason: "tool_calls"`. With tools in play the Claude CLI's answer is streamed and the CLI stopped once the call is complete — left alone, a model writes further calls and invented results, in one test for over ten minutes — so such turns carry output tokens estimated from the streamed text, which undercount unstreamed thinking. Assistant tool calls and `role: tool` results are rendered in the same form, so a tool result resumes the conversation's CLI session and sends only the new turn (restating a reply the stopped CLI did not save), also when the caller drops the context message it appended to the previous request. A replayed history is framed as a `<conversation>` so the model writes only its next reply. `tool_choice` travels as an instruction on the turn. Tool requests used to get a 400; `/v1/messages` still refuses them. (#187)

**Fixes**
- A subscription-mode turn stopped at its tool call is flagged as estimated (`tokens_estimated` on the ledger row, `tokens.estimated` in the usage event, `x_router.tokens.estimated` and `usage.tokens_estimated` on the response), streamed or not and when replayed from the response cache. Its output tokens are an estimate from the streamed text, but were reported as exact.
- Non-streamed subscription-mode calls recorded only the CLI's uncached input as `prompt_tokens`, leaving cache reads and writes out of the ledger's input tokens and the no-cache cost comparison. They now carry the whole prompt, as every other adapter does.
- Streamed chat completions recorded zero cache-write tokens on the ledger row, though the provider reported them and the cost included them. Streamed subscription-mode calls also now report their cache writes in the usage chunk.
- Cluster-wide background jobs run on one replica at a time. The hourly retention purge and the S3 archival pass take a job lock first (a PostgreSQL session advisory lock on a connection held for the run, released when it ends or its replica dies; always granted on SQLite) and the other replicas skip that tick. (#175)
- S3 archival no longer overwrites its own archive. Objects were keyed by the cutoff date alone, so a second pass the same day (the job runs every six hours) replaced the first pass's object after its rows had been deleted from the ledger. Keys are now `<prefix>/<date>/<first-id>-<last-id>.ndjson`. (#175)
- Rollouts and scale-downs keep admitting requests for `[server] drain_delay_secs` (default 0; the Helm chart sets 10 via `drainDelaySeconds`) after SIGTERM while `/health/ready` already answers 503, so callers are not refused during the seconds a load balancer takes to drop the pod. Chat completions and `/v1/messages` already wait for the cost row before the response. Other routes still spawn that write; after the drain, `serve` waits up to 30 s for those tasks. (#176)
- CI runs the ignored tests that need a live PostgreSQL and Redis, and the e2e tests that spawn the binary, in a job with `postgres:16` and `redis:7` (`cargo test --locked --features postgres -- --include-ignored`). The public retail-price probe stays skipped. (#170)
- The README's store section said `report`, `audit`, and the dashboard hook statistics were still SQLite-only. They read whichever store `serve` uses, including PostgreSQL. (#177)
- A chat completion's cost-ledger row is written before the caller can see the finished response. A non-streaming `/v1/chat/completions` or `/v1/messages` response waits for the insert; a stream waits before it forwards `[DONE]` or `message_stop`, including a response served from the cache. A body dropped early still records the row, and that write keeps the process in flight so a drain waits for it. (#173)
- On PostgreSQL, prompts read back by id or in a listing reported an empty `call_kind`: those reads did not select the column. SQLite was unaffected.

## 0.2.0 — 2026-11-15

Everything since 0.1.1, by week. Entries are the merged result, not every
commit; `git log v0.1.1..v0.2.0` has the detail.

### Week of 2026-11-16

**Features**
- Request fingerprints and a duplicates report. Every cost-ledger row now carries `request_fingerprint`, the hash of the normalised request body the response cache keys on, computed for every call (chat completions, messages, responses, embeddings, decisions, reranks, images, speech, transcription uploads, judgments and searches) whether or not the cache applied, so repeated work can be found without keeping any request content. `modelrouter report duplicates` and `GET /admin/api/usage/duplicates` group a window's rows by fingerprint and list each one seen more than once with its count, the repeats the cache answered, spend, savings, first and last time and the correlation ids; filters are a correlation-id prefix, a tag, a project and a user. Migration 041 (047 on Postgres) adds the column and a partial index; older rows stay NULL and are left out of the report.
- Streaming transcription. `GET /v1/audio/transcriptions/stream` is a WebSocket that takes `session.start` (session id, model, audio format, language), binary 16-bit PCM frames and `session.end`, and answers with `transcript.segment` frames as speech is recognised (partials carrying the utterance's text so far, then a final with `start_ms`/`end_ms`, `confidence` and `speaker` where the provider gives them), `session.ended` with the audio duration, or `error` with a code. One provider serves it, named in the new `[transcription]` table with a default model, idle/drain/start bounds (hours-scale idle by default), a heartbeat, a per-replica session cap and a per-minute price for the ledger. The first provider is Azure AI Foundry over its realtime surface, with the usual credential chain, resampling to the 24 kHz mono it takes and the GA or beta session message by config; a provider that cannot stream is refused by name. Sessions are metered in audio seconds as `call_kind: audio`, attribution headers apply, and no transcript text is kept.


**Features**
- `usage` webhook event. Every cost-ledger row a request writes (chat completions and `/v1/messages` streamed or not, response-cache hits, `/v1/responses`, embeddings, images, audio, search, `/v1/rerank`, `/v1/decisions`, `/v1/systemone`) emits one event carrying the row's id and time, the caller's correlation id, tags and resolved project, model, provider, token counts including prompt-cache reads and writes, `cost_usd`, `cache_hit`, `saved_usd` and `uncached_cost_usd`, and no content (`schema_version: 1`). Subscribe with `--events usage`. A webhook registered with `*` or no events now receives `usage` events as well as `completion`.
- Signed webhooks. A webhook with a signing secret (`webhook add --signing-secret-env <VAR>`, `signing_secret` on `POST /admin/api/webhooks`, or the dashboard form) sends `X-Modelrouter-Signature: sha256=<HMAC-SHA256 of "<timestamp>.<body>">` with `X-Modelrouter-Timestamp`, `X-Modelrouter-Delivery` and `X-Modelrouter-Event`. Listings show only whether a webhook is signed.
- Webhook deliveries time out after 10 s and follow no redirects. `usage` deliveries are retried on a connection error, timeout, 429 or 5xx after 1 s, 5 s, 30 s, 2 min and 10 min; at most 1000 deliveries per webhook are held in flight.
- The cost ledger records prompt-cache read and write tokens (`cache_read_tokens`, `cache_write_tokens`).
- Subscription mode. With `[subscription] enabled = true`, chat traffic for Anthropic, OpenAI and Gemini models goes through `claude -p`, `codex exec` and `gemini` on their subscription logins, on `/v1/chat/completions`, `/v1/responses` and `/v1/messages`. A request that continues a conversation resumes the same CLI session and sends only the new turn; sessions are kept per user, project, CLI and model. Calls are metered as `claude-cli`, `codex-cli` and `gemini-cli`, priced at the API rate. Text only: tool, image and document requests get a 400.
- The SQL reports (`report cost`, `report usage`, `report prompts`, `report audit`, `report hooks`, `audit`) and the dashboard's hook latency panel now work on Postgres.
- PostgreSQL backend. With `--features postgres` and `database.postgres_url` set (or `MODELROUTER_DATABASE__POSTGRES_URL`), `serve`, `migrate` and the `user`, `admin`, `key`, `budget`, `group`, `model`, `alias`, `provider`, `webhook` and `experiment` commands run on Postgres and apply `migrations/postgres/` first. Previously the setting was ignored and everything used SQLite. A binary built without the feature refuses to start with `postgres_url` set. 
- `docker-compose.postgres.yml` overlays a Postgres 17 service on a base stack and builds modelrouter with `otel,postgres`. Every service in `docker-compose.otel.yml` now restarts with Docker, and Phoenix keeps its traces in a volume.
- Readiness that means "can serve". `GET /health/ready` answers 200 only when the store answers a trivial query, the schema is at the version the binary expects, every chat provider adapter was built, and the process is not draining; otherwise 503 with a `failing` list that names each part (`database`, `migrations`, `provider`, `draining`). `GET /health/live` is a cheap process check with no I/O. `GET /health` is unchanged. `serve` now builds every chat provider adapter at start and reports a provider that fails to build through readiness instead of on its first request; the Azure adapter returns an error instead of panicking when `api_base` is missing. The Helm chart points the startup and readiness probes at `/health/ready` and liveness at `/health/live`, with timings under `probes`. (#130)
- Graceful drain. On SIGTERM or SIGINT the router flips `/health/ready` to 503 (`draining`), keeps the listener open, answers new non-probe requests with 503 and `Connection: close`, lets in-flight requests finish, streams included, until their last byte, and exits as soon as nothing is in flight or `[server] shutdown_grace_secs` elapses. The grace defaults to the longest configured tier timeout instead of a fixed 30 s. The shutdown log reports how many requests were waited for and refused. The Helm chart sets `terminationGracePeriodSeconds` to match. (#131)
- `modelrouter serve --check-config` proves a build and its config can start without serving: it loads the config, checks compiled-in provider features, the signing secret and the OIDC role, opens the database and reports applied and pending migrations without applying any, opens the prompt-log database when one is configured, and builds every chat provider adapter without calling a provider. Every check runs even after one fails and each prints `ok` or `FAIL` with its cause; the exit code is 0 only when all pass. `--version` needs no config. (#135)
- `[cluster] replicas` divides the in-memory limits across replicas. Per-user concurrency (from budget rules), per-session `tpm`/`rpm` buckets and `[server] ip_rate_limit_rpm` are counted in process memory, so N replicas behind one address enforced N times the configured value. Each replica now enforces `ceil(limit / replicas)`, never below 1 for a set limit, and 0 keeps meaning disabled. Default 1, so single-node deployments are unchanged. The Helm chart passes `replicaCount` through `MODELROUTER_CLUSTER__REPLICAS`. (#133)
- `[cluster] backend = "redis"` moves the cross-replica state into one Redis so every replica enforces the full configured limit and sees every pin: per-user concurrency as a sorted set of leased permits (refreshed while held, expiring on their own if the holder dies), per-session buckets and per-IP counters as atomically checked keys, session affinity pins with a sliding TTL, and pending OIDC logins so an admin login started on one replica can finish on another. `cluster.redis_url` and `cluster.namespace` default to the cache's. When Redis is unreachable the limiters fall back to this replica's share and pins to the local map; a login that cannot be recorded fails with a clear message rather than silently binding to one replica. (#133)
- `docs/deploying-replicated.md`: how to run several replicas on PostgreSQL with Redis for the cache and the cross-replica limits, the three probes and their timings, the drain grace, expand-only migrations, `serve --check-config`, and the rollout settings that keep one proven pod serving before an old one stops. The Helm chart gains `rollout` (maxSurge 1, maxUnavailable 0), an optional PodDisruptionBudget and optional topology spread across zones and nodes. (#136)
- Function tools on the newest OpenAI reasoning generations in Azure AI Foundry. The `gpt-6` and `gpt-6.1` families refuse a chat completion that carries function tools while they reason (*"use /v1/responses or set reasoning_effort to 'none'"*), so every agentic call to them failed and turning reasoning off was the only workaround. The `foundry` provider now sends a tool-carrying request for those families to `POST {endpoint}/openai/v1/responses` with the same credential, translating messages, tools, `tool_choice`, `max_tokens`, `reasoning_effort` and `response_format` to the Responses shape and the answer back: content, `tool_calls` keyed by `call_id`, usage with cached and reasoning tokens, `finish_reason: "length"` for an output cut at `max_output_tokens`, and streams as `chat.completion.chunk` frames with tool-call deltas and the final `usage` chunk. A request without tools stays on chat completions. The rule is a capability by model family; `tools_via_responses_api` in `[[model_capabilities]]` puts a deployment in or out of it.

**Fixes**
- A fresh PostgreSQL database could not be migrated: `migrations/postgres/` held three files numbered 035 and two numbered 037, and sqlx keys its history by version, so the first start failed inserting the second 035 (`_sqlx_migrations_pkey`) and a database that had recorded one of them failed every later start on the checksum. Each version now has one file; the files that lost their number were replayed as guarded `042`-`044`, and a store that recorded a retired file under its old version has that version released before migrating. (#153)
- The model catalog reported every configured Foundry deployment, and every id a provider's `/models` listing returned, as a chat model, so a tier picker built on it offered embedding, reranking, image and audio models that fail on their first chat call. A configured deployment is now classified like a discovered one, from the account's capability map and then its name and base model; a listing with no capability data is classified from the name (`embed`, `rerank`, `whisper`, `tts`, `dall-e`, ...). A name that says nothing is still chat.
- The config hot-reload re-read the file every 30 s and logged `config hot-reloaded` at `info` each time, changed or not (about 2,900 lines a day), and repeated a parse error's warning every tick. It now swaps the settings and logs only when the file's contents change, and warns once per distinct error until it clears. An unreadable or deleted config file keeps the running settings instead of reloading defaults.
- Retention purges on SQLite ran as one `DELETE` per table, holding the single write lock for the whole run, so request and cost logging failed with "database is locked" on a large store. Each purge now deletes in short batches, each in its own transaction, yielding between them; the usage rows that point at purged prompts are detached per batch. New indexes cover the age and link lookups the purges make (`038_purge_indexes`, `041` on Postgres), and the first tick waits five minutes after start so it does not compete with migrations and the first requests.
- Streamed `/v1/messages` calls were metered with a guess: input as characters divided by four, output and prompt-cache tokens as 0, and the row not flagged as estimated. They are now metered from the usage the stream reports, prompt-cache tokens included, with latency measured to the end of the stream. A stream that ends before `message_stop`, including when the client disconnects, is still recorded, from the counts that arrived, and flagged estimated.
- Non-streaming `/v1/messages` billed every call to the API key's project and ignored `X-Project` and the body's attribution project. It now resolves the project per request like every other route.
- Phoenix in `docker-compose.otel.yml` rejected every trace as unauthenticated: current Phoenix requires auth whenever it binds a non-loopback address, as it always does in a container. Auth is now off and the UI is published on `127.0.0.1:6006` only.
- `install-service` on macOS wrote a plist launchd could not use: `${HOME}` is not expanded by launchd, the binary was assumed to be at `/usr/local/bin`, and launchd's default `PATH` hides Homebrew-installed CLIs. It now writes absolute paths for the running binary, the selected config and the log, plus the installing shell's `PATH`, and refuses to install without a config.
- `init` writes to `--config` (or `MODELROUTER_CONFIG`) when given, instead of always `~/.modelrouter/config.toml`.
- The config `init` writes no longer has live example hooks. One was a fail-closed pipeline hook whose script does not exist, so every request on a fresh config failed.
- The Postgres implementation had never run against a database. Fixed: the migration chain (a reserved-word column, six missing columns, 32-bit integer columns read as 64-bit, a `TIMESTAMPTZ` column written as text), unquoted `window` in every budget query, `NUMERIC` token sums, a `NULL` `prompt_id` failing every cost insert, two cost-archival methods that were stubs, NULL and collation ordering differences, and errors reported as "not found". `tests/test_db_conformance.rs` now runs every repository method against both backends, plus a table-and-column parity check.
- The README's `docker run` example was unreachable (the server bound `127.0.0.1` inside the container) and kept the database outside the `/data` volume.
- The Docker build image moves to Rust 1.94 (`rust-version` 1.94.1), the minimum the locked AWS SDK crates accept.
### Week of 2026-11-02

**Features**
- `[providers.foundry] discover_deployments = true` (with `account_resource_id`): the configured `deployments` are a seed, and every other deployment the account's management-plane listing reports as `Succeeded` joins the catalog, classified from its capability map or name (`chat`, `embedding`, `rerank`, `image`, `audio`, `other`). Catalog entries now carry `source` (`configured` or `discovered`) where the provider can tell, and `kind` gains those values beside `chat` and `decision`. Default `false`: the catalog is exactly the configured list, as before.
- `[retention]` bounds the per-request tables the prompt log does not cover: `cost_ledger_days`, `request_failures_days`, `hook_metrics_days` and `audit_log_days`, each `0` (the default) keeping that table forever, purged on the hourly retention tick. The usage-row cutoff never enters the current calendar month and never passes a `total` budget rule's `window_start`; a `total` rule with no start holds the whole ledger and is named in the log, so a retention cannot make a budget under-count. After each tick the free pages are returned to the file system where the SQLite file is in incremental auto-vacuum mode; new files are created in that mode, and `modelrouter db vacuum` converts and compacts an existing one (a full `VACUUM`, for a quiet window). Postgres runs the same purges and leaves space to autovacuum.
- Expand-only migration policy. `migrations/README.md` states the rule: a migration adds tables, nullable or defaulted columns and indexes, and never drops, renames, retypes or tightens in the release that stops using the old shape; a later release ships the removal as a contract step marked `-- contract-step: <release> <reason>`. A test reads every migration in both backend directories and fails on an unmarked contracting statement, with the five pre-policy files grandfathered. A new CI workflow runs `cargo test --locked` and the `postgres` build on every pull request, the first PR-triggered CI in the repository. (#134)
- `database.postgres_url` now selects the PostgreSQL backend for `serve` and every CLI command, and runs the PostgreSQL migration set on start. The setting existed but nothing read it: the server and CLI always opened SQLite. A binary built without the `postgres` feature refuses a config that sets it. The CLI `report` and `audit` subcommands and the dashboard's hook statistics still query SQLite directly and say so on PostgreSQL. (#138)
- `modelrouter db export --out store.json` writes every table of the configured store as JSON, from SQLite or PostgreSQL, and `db import --in store.json` loads it into the configured store inside one transaction: parent-first order, values converted to the target column types (SQLite's 0/1 booleans become `BOOLEAN`, text timestamps become `TIMESTAMPTZ`), PostgreSQL sequences moved past the imported ids, per-table counts verified before commit. A non-empty target is refused unless `--merge`. Key hashes move as stored, so keys issued on the old store keep working on the new one. This is the supported way to move a SQLite store to PostgreSQL; the README has the cut-over steps. (#132)

**Fixes**
- The prompt-log purge (`prompt_retention_days`) failed on the first prompt that had a usage row: `cost_ledger.prompt_id` references `prompts(id)` with no `ON DELETE` and foreign keys are enforced, so the DELETE hit a constraint and the log was never pruned. The purge now detaches the usage rows (their `prompt_id` becomes `NULL`, the row stays) and deletes the prompts in one transaction; the exception list for retaining experiments is unchanged.
- The PostgreSQL migration set never applied on a real server: the first migration declares a `budget_rules` column named `window`, a reserved word, so `CREATE TABLE` failed before any later file ran. The column is now quoted in that file and in every query that names it. Editing a shipped migration is normally forbidden because sqlx checksums the file, but no database can have recorded this one. Six columns the PostgreSQL repositories read and write but the schema never gained (`users.spend_reset_at`, `api_keys.expires_at`, `api_keys.tag`, `api_keys.project`, `budget_rules.max_concurrent`, `budget_rules.tag`) arrive in a new expand-only migration. Integer sums in the PostgreSQL cost queries are cast to `BIGINT`; PostgreSQL returns `NUMERIC` for `SUM(BIGINT)`, which the row types could not decode. A live end-to-end test behind `MODELROUTER_TEST_POSTGRES_URL` now runs the binary, the CLI and a priced request against PostgreSQL. (#138)
### Week of 2026-10-12

**Features**
- `[storage] locked = true` (config file only) pins the prompt-log policy to `config.toml`: the dashboard's storage form is read-only and refuses a save, a policy saved there earlier is ignored at start-up (with a warning), and while `store_prompt_content = false` no request stores content, so creating an experiment with `retain_content: true` is refused and an existing retaining experiment's requests are stored as metadata only. Default `false`, so nothing changes unless it is set.

**Fixes**
- Vertex streaming no longer waits out the request timeout when the upstream accepts a streamed request and sends no byte. If neither the response headers nor a first body chunk arrive within `stream_first_byte_timeout_secs` (per provider, default 300, `0` = off), the stream is abandoned and the same request is answered by the non-streamed call, sent to the caller as an ordinary SSE stream with its usage and `[DONE]`. Only the opening is bounded: a stream that has started runs under the request timeout as before, and nothing reaches the caller before the decision, so an answer is never duplicated.

### Week of 2026-10-05

**Features**
- Claude on Azure AI Foundry: `[providers.foundry] anthropic_deployments = [...]` sends those deployments to Foundry's Anthropic Messages surface (`{resource}/anthropic/v1/messages`, `anthropic-version: 2023-06-01`) with the provider's credential (Entra bearer token for `https://ai.azure.com/.default` unless `entra_scope` is set, or `x-api-key`). Requests get the direct Anthropic translation: tools, thinking and effort, prompt caching, and streamed events translated to OpenAI chunks. Capability rules and pricing key on the deployment name, so name deployments after their model ids. Other deployments stay on the OpenAI-shaped surface.
- `[gateway.bootstrap]` (env `MODELROUTER_GATEWAY__BOOTSTRAP__USER` and `..._KEY` or `..._KEY_HASH`) creates a user and an API key at start-up if absent, so a fresh install serves a client whose key was provisioned outside the router with no manual `user create`. Idempotent: a disabled key stays disabled, rotation adds the new key without revoking the old one, and a key already held by another user refuses to start. The raw key is redacted from `Debug` and never serialized or logged.
- `[logging] format = "json"` (env `MODELROUTER_LOGGING__FORMAT=json`) writes every log line as one JSON object, with the event's fields flattened beside `timestamp`, `level` and `target`, so log collectors can query by field. The default stays `text`. Applies with and without the `otel` feature.
- `cache.require_opt_in` (default `false`): when `true`, only requests that send `x-modelrouter-cache: use` (or `refresh`) are cached; a request without the header is neither looked up nor stored, whatever its default eligibility. The stats API and `cache stats` report `require_opt_in` and `skipped_without_opt_in`. Combining it with `allow_header_opt_in = false` is refused at start-up.

**Fixes**
- A non-streamed `/v1/chat/completions` or `/v1/search` response the cache was not involved in no longer carries `x-modelrouter-cache: MISS`; it carries no cache header, as streamed and `/v1/messages` responses already did. `MISS` now always means the cache was consulted and held no entry.

### Week of 2026-09-28

**Features**
- Streamed completions are cacheable. A stream that finishes cleanly on `/v1/chat/completions` or `/v1/messages` is stored under the same key as the plain request; a hit on a `stream: true` request is replayed as SSE in the endpoint's wire format (chat chunks plus the usage-and-cost chunk and `[DONE]`, or the Anthropic `message_start` … `message_stop` sequence with final usage). Streamed and plain requests hit each other's entries. Errored, client-aborted and usage-less streams are not stored. `/v1/messages` joins the response cache for the first time, streamed or not, under the chat-completions eligibility rules.
- `x-modelrouter-cache: use|bypass|refresh` request header on `/v1/chat/completions`, `/v1/messages` and `/v1/search`. `use` caches a request the default rules would skip (e.g. a sampled temperature), `bypass` neither reads nor writes the cache, and `refresh` skips the lookup and stores the fresh answer. The response header reports `HIT`, `MISS`, `BYPASS` or `REFRESH`; an unknown value is a 400. `cache.allow_header_opt_in = false` makes the router ignore `use` and `refresh`. Requests without the header behave as before.
- `x-modelrouter-cache-ttl: <seconds>` request header sets the lifetime of the entry a request stores on the three cached endpoints; `0` asks for no expiry. Capped by the new `cache.max_ttl_seconds` (default one day; `0` lifts the cap). Unlimited entries are written to Redis without `EX`; the README covers the persistence and `maxmemory` settings they need. A malformed value is a 400.
- `x-modelrouter-cache-namespace: <name>` request header (1-64 characters from `A-Z a-z 0-9 . _ -`, otherwise a 400) labels the entries a request stores and the hits and misses it scores on the three cached endpoints. The label is not part of the key: the same prompt or query hits the same entry from any namespace. `[cache.namespaces.<name>] ttl_seconds` sets a namespace's default TTL (`0` = no expiry), below the TTL header. Per-namespace hits, misses, stores and savings appear under `live.by_namespace` in the stats API, `cache stats` and `/admin/cache` (first 256 namespaces, the rest under `*`). Purge one namespace with `POST /admin/api/cache/purge {"scope":"namespace",…}`, `modelrouter cache purge --namespace <name>` or the dashboard.
- Cost views list an uncached cost (`cost_usd + saved_usd`) beside the paid cost, so reruns of an identical workload compare at the same price instead of the last run looking cheapest because the cache served it. `uncached_cost_usd` is added to response `usage` and `x_router.cost`, `/admin/api/compare` (plus `uncached_cost_per_request` and their deltas; the compare page charts uncached cost), experiment results, attributed-usage totals, and the `report cost`, `report usage`, `report compare`, `experiment results` and attribution CLI output; the dashboard's cost, reports, compare, attribution and experiment pages gain an "Uncached" column. `report usage --format csv` gains `saved_usd` and `uncached_cost_usd` columns, and `report cost` gains "Uncached (USD)" and "Saved (USD)". Budgets and the overview page are unchanged and stay on paid cost.

**Fixes**
- The Anthropic adapter no longer drops an SSE event whose line is split across two network reads; streamed content and usage survive any chunking.
- `temperature` is no longer forwarded to Claude Opus 5.5, Sonnet 5.5, Opus 4.7 or 4.8, all of which reject it with a 400. The built-in temperature table now matches by model family, so point releases (`claude-opus-5-5`) and `@version` pins inherit their family's entry, and capability lookup strips every provider segment (`vertex/anthropic/claude-opus-5-5` reaches the same entry as `claude-opus-5-5`). Sonnet 5.5 is also listed as thinking by default, accepting effort, and unable to disable thinking.
- The router learns a model's `temperature` rejection. When a provider answers a request with a 400 that names `temperature`, the router retries it once without the parameter, records the exact model id (version included) in the new `learned_model_capabilities` table, logs one warning, and never sends `temperature` to that model again, across restarts. `GET /admin/api/model-capabilities/learned` lists entries with when they were learned, the error that taught them and how many requests each has changed since start; `DELETE /admin/api/model-capabilities/learned/:model` clears one. A `[[model_capabilities]]` config entry outranks a learned entry, which outranks the built-in table. Other 400s teach nothing.
- Built-in pricing for Claude Opus 5.5 ($4 / $20 per MTok, cache read $0.20, cache write $5) and Sonnet 5.5 ($2 / $10, cache read $0.20, cache write $2.50); Haiku 4.5 corrected from $0.80 / $4 to its $1 / $5 list price.

### Week of 2026-09-21

**Fixes**
- Slow LLM calls are no longer cut by the router. `[tier_timeouts]` defaults rise from 120s/600s/1800s to 2h/4h/6h (`fast`/`balanced`/`deep`), and the flat per-provider `timeout_secs` default from 1800s to 21600s. These are total-duration bounds that include a streamed body, so the old values killed healthy streams at 2, 10 or 30 minutes. The Vertex and Azure AI Foundry adapters now honour `[tier_timeouts]` per request instead of only their flat `timeout_secs`. A deployment that set `[tier_timeouts]` explicitly keeps its values.

### Week of 2026-08-31

**Features**
- Controlled experiments (design spec §7a/§7c). Create an experiment with 2–16 named variants, each an overlay from a requested model name to a pinned, priced `provider/model`; expiry and content retention are required with no default, and creation is refused for any target that is a pool, would fall through to the default model, names an unconfigured provider or has no pricing entry. `x-modelrouter-experiment: <id>[:<label>]` on `/v1/chat/completions` binds the request to a variant — explicit, or assigned by a stable hash of `session_id` — with no downgrade, pool, affinity, cache or fallback; an unknown experiment or variant, a missing correlation id, or the header on any other endpoint is a 400. `POST /v1/feedback` records a run's outcome (`success`/`failure`, score, rating, note) by correlation id under the caller's key. `GET /admin/api/experiments/:id/results` returns per-variant and per-run cost, tokens, turns, span, latency, failures and outcomes in one paged document, also rendered by `modelrouter experiment results` and the `/admin/experiments` page; `/admin/compare` gains a `variant` dimension. Management via `/admin/api/experiments`, the dashboard and `modelrouter experiment add|list|close`; expired experiments auto-close within 60 s; a superadmin can have an experiment retain full prompt content for its own traffic, redacted in place `content_retention_days` after close. `docs/experiments.md` Part 1 is the client guide.

**Security**
- `init` generates a real JWT secret instead of writing the published placeholder, so a fresh install can start again.
- `serve` refuses to start on an empty or placeholder `auth.jwt_secret`.
- Helm chart env-var names corrected; deployments had been signing admin sessions with an empty secret. (#48)
- MCP server registrations can only be edited or deleted by their owner. (#49)
- Langfuse/LangSmith/webhook callbacks now honour `store_prompt_content`; they no longer receive full prompts when content storage is off. (#53)

**Features**
- End-to-end test tier that runs the real binary against a mock provider — startup, auth, routing, ledger, cache, streaming. (`docs/testing/e2e-harness.md`)
- Intelligent model routing design spec, revision 16 — plugin routers, tiered pools, experiments, `/admin/compare`. Design only.
- Chat completion responses include the resolved backing model. (#46)
- `/admin/compare`, `GET /admin/api/compare` and `modelrouter report compare`: compare two arms — tag values, correlation ids, models or providers — on cost, tokens, latency percentiles, cache hits and failures, with per-arm coverage and unpriced-model flags. `docs/experiments.md` shows a client application how to run and read an experiment. Follow-up: the unpriced flag also catches rows recorded before a price existed (tokens with zero spend), CSV output carries the latency-sample and unpriced rows, and arm values are capped at 256 characters.

**Fixes**
- `serve` honours `[server] host`, `port` and `request_body_limit_mb` from config; flags override for a single run. Operators with a non-default port in config now get it. (#55)
- `/admin/webhooks` rendered a 500 — template was never registered. (#54)
- Per-model parameter deprecations (e.g. `temperature` on Claude 5 via Vertex) are routed around instead of failing, and client errors no longer trip the provider circuit breaker. (#47)
- `cargo test` builds on `main` again; eight targets had rotted.

### Week of 2026-08-10

**Features**
- Redis-backed response cache with reconnect resilience; cache block on `/health` and `/health/deep` capability probes. (#22)
- `[storage]` prompt-log policy — store rows, content, and retention, editable from the admin UI. (#28, #36)
- Dedicated `prompt_db_path` so the prompt log can live in its own SQLite file. (#36)
- Per-caller response-cache opt-out via policy rules. (#37)
- Provider catalog discovery for Vertex, OpenAI-compatible and Anthropic, aggregated at `/admin/api/models/available`. (#38, #39, #40)
- Vertex AI embedding and web-search adapters.
- Runtime model aliases and model/provider disable from the admin UI. (#15)
- Per-request project override for cost attribution; small costs display legibly. (#16)
- Failed requests are captured and shown in the admin UI; silent model substitution removed; embeddings hardened. (#17)

**Fixes**
- `/v1/models` lists routing aliases with `alias_for`. (#31)
- A provider whose cargo feature is compiled out now fails loudly instead of silently. (#26)

### Week of 2026-08-03

**Features**
- Provider prompt-cache tokens are tracked and priced.
- Web search proxying with per-engine metering, Tavily first. (#11)
- Response caching for LLM and search calls, with hit rate in usage metrics. (#12)
- Per-request cost attribution (`x-attribution-*` headers) and an attribution-filtered usage query. (#14)

### Week of 2026-07-27

**Fixes**
- Group-membership index creation moved out of an already-applied migration.

### Week of 2026-06-15

**Features**
- Session stickiness: requests in the same session stay on the same model, with a model-change override and a per-key session window.
- `X-No-Log` header skips prompt logging while keeping cost tracking.
- DB-managed webhook callbacks with admin UI and CLI (SQLite and Postgres).
- `:fastest` / `:cheapest` routing shortcuts via `[routing.shortcuts]`.
- Chinese provider docs and pricing: DeepSeek, Qwen, Doubao.
- Mailto link on key rotation.

### Week of 2026-04-20

**Features**
- GCP Vertex AI provider — Gemini and Claude-on-Vertex. (#6)

### Week of 2026-04-13

**Features**
- Reports page with spend detail tables and budget burndown charts.
- Cost breakdown: all-time window, project/group/key/model filters, per-row detail; CLI cost report aligned with the UI.
- DB-driven model registry with failover chains. (#2)
- Zscaler / corporate CA support and a `check-tls` command.
- Mailto button after API key creation. (#1)

**Fixes**
- Router fallback bug.
- Burndown chart starts at the budget ceiling and shows remaining budget.
- Currency formatting, token in/out labels, and date sorting across admin tables.

### Week of 2026-04-06

**Features**
- CI publishes multi-arch Docker images to GHCR on release; four image variants (base, otel, postgres, full).
- `modelrouter admin` CLI for creating and managing admin users.
- `modelrouter key` CLI (create / list / rotate / disable) and `group` CLI.
- `report usage` CLI with scope, window and granularity flags.
- Per-project cost tracking via keys; `--user` / `--project` / `--group` filters on `report cost`.
- Keys & Users admin pages rebuilt: create-user form, copy-to-clipboard on new keys, duplicate-key guard, key history.
- Groups: tables, admin page, inline priority editing.
- Budgets: project / global scopes, total-window support, card-per-scope admin page.
- OTel docker-compose stack (Arize Phoenix).
- `init` sets 0700/0600 on the config directory and file.

**Fixes**
- Postgres repositories synced with SQLite (missing fields, `reset_spend`).
- HTMX bundled locally rather than loaded from a CDN.
- XSS escaping in group and budget cards.
- Debian-slim runtime image; offline vendor builds.

### Week of 2026-03-30

**Features**
- Anthropic Messages API passthrough (`/v1/messages`), plus `/v1/responses`, `/v1/embeddings`, `/v1/images/generations`, `/v1/audio/speech` and `/v1/audio/transcriptions`.
- Providers: Azure OpenAI, AWS Bedrock (`--features bedrock`).
- Routing: complexity router (auto-downgrade on large prompts), fallback chains with retry, round-robin and weighted load balancing.
- Reliability: per-provider circuit breaker, transparent retry with backoff on 429/5xx, IP rate limiting, per-session TPM/RPM limits, per-user concurrency limits.
- Budgets: per-key budgets, per-tag budgets, token limits, spend reset, key expiry.
- Config-driven pricing table; config hot-reload every 30s.
- Declarative `[[policy_rules]]` matched by project/group/user/model.
- Guardrail framework with OpenAI moderation built in.
- OIDC SSO for admin login with PKCE.
- MCP server registry with CRUD endpoints and similarity-ranked discovery.
- Observability: Prometheus `/metrics` (`--features prometheus`), LangFuse and LangSmith callbacks, OTel design and implementation.
- Exact-match response cache with LRU + TTL.
- Cold-storage archival of cost rows to S3-compatible storage.
- Helm chart.

## [0.1.0] - 2026-03-31

### Added
- Full OpenAI-compatible proxy (`/v1/chat/completions`, `/v1/models`)
- Streaming and non-streaming response support
- Anthropic and OpenAI provider adapters
- Per-user budget enforcement (daily/weekly/monthly windows)
- Model allow/deny policy per user
- Rate limiting (RPM)
- Lifecycle hooks (fire-and-forget subprocess)
- Pipeline hooks (synchronous stdin/stdout JSON mutation)
- Hook permission system (operator-controlled capability grants)
- Admin REST API with JWT authentication
- Admin web dashboard at `/admin` with HTMX-powered UI
- CLI reporting: cost, usage, prompts, audit log, hook latency (table/CSV/JSON)
- Zero-downtime API key rotation with overlap window
- SQLite default database with idempotent migrations
- Postgres database support via `--features postgres`
- `modelrouter install-service` / `uninstall-service` for macOS (launchd) and Linux (systemd)
- Docker image with distroless runtime
- Single static binary, no runtime dependencies
