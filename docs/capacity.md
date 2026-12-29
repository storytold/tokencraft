# Cell autoscaling and request limits

Run a small self-hosted install with one combined gateway. Hosted cells can split the API and worker roles and adopt the controller independently. Each controller owns one cell, one API deployment, and one worker deployment. PostgreSQL remains authoritative for admissions, eligibility, and leases. Deployments can place those replicas across availability zones while keeping the same cell database and artifact namespace.

[TokenCraft Operations](../deploy/monitoring/README.md#feed-the-replica-controller) can supply the probe, queue and connection signals to the replica controller from its existing sample. It uses the same deployment and provider headroom inputs as the standalone collector.

## Scale the saturated tier

| Tier | Signal | Action |
| --- | --- | --- |
| API | CPU utilization reaches 70%, concurrent SSE readers reach 75% of slots, or in-flight admissions occupy 75% of API admission slots while admissions are open | Add one API replica after 30 seconds of sustained pressure when the writer has room for its connections. HAProxy admits it after DNS discovery and readiness. |
| Worker | Oldest eligible submission, provider poll, or receipt lookup reaches 15 seconds, 75% of task slots are busy, and the provider has capacity | Add one worker after 30 seconds of sustained pressure. All workers continue claiming from the same PostgreSQL queue. |
| API scale-in | Admissions are observed open, CPU and observed admission occupancy stay at or below 35%, and the API fleet has zero active SSE readers for five minutes | With scale-in enabled, remove one API replica above the minimum. Axum handles SIGTERM with graceful HTTP shutdown. Set the platform termination grace to at least 60 seconds and verify the full ingress drain. |
| PostgreSQL | High pool waits, writer latency, or depleted connection reserves | Hold replica changes when database health is degraded. Scale-out also needs headroom for another replica's pool and must fit the cell's configured total connection budget. |
| Inference and storage | Provider quotas, model queue latency, artifact delay, or network saturation | Use those tiers' own capacity or delivery controls. Paused dispatch and cooldowns exclude new submissions from the backlog signal. Due polls and receipt lookups can continue for accepted and unconfirmed work. |
| Ingress, zones, cells, and regions | Sustained proxy saturation, insufficient capacity after zone loss, writer saturation across tenants, or residency requirements | Expand placement or the data plane through deployment operations. A replica controller changes neither tenant ownership nor provider placement. |

Each cell claims chat and connector submissions in separate database lanes. A single-adapter claim can take up to twelve jobs. Connector submission claims can overlap starting with schema 237, and chat submission claims can overlap starting with schema 239. Starting with schema 240, one-slot connector claims use the same per-project index as larger batches. When the head is locked, the worker checks the remaining queue in project turn order. Workers skip locked receipts and skip project turn updates while a peer holds the turn's lock. Each worker reserves task, destination, and connector capacity before taking a claim and applies dispatch authorization to each leased request. Workers rotate claim opportunities among chat submissions, connector submissions, and connector follow-up, skipping groups that cannot currently take work. Dispatch-control changes wait for both submission lanes.

The controller makes one replica change per observation. Scale-outs have a 60-second cooldown. Scale-ins have a 10-minute cooldown. Missing or stale data, replica count changes, and rollouts interrupt the pressure window. Changes to the probed process roster restart the affected role’s window, even when its desired count is the same. It holds while either deployment is changing. The initial worker policy scales out only, since provider, webhook, and archive loops need a coordinated drain before unattended scale-in. Keep the role minima high enough for the intended zone-loss scenario.

Every capacity change requires a fresh sample from the cell's PostgreSQL writer. A standby or an unverified database observation clears the pressure windows. An observed cell admission pause or unknown admission state also clears the API scale-in window. The five-minute window starts again when a fresh writer observation confirms admissions are open.

### Wire the controller into a hosted cell

1. Run separate API and worker deployments using the same PostgreSQL database, catalog, bindings, payload key, and artifact storage. Set an independent, generated 32-byte hex `TOKENCRAFT_CAPACITY_TOKEN` in both deployments. Collect token-authenticated `GET /internal/capacity` directly from each replica using validated HTTPS, or literal loopback HTTP for local operation. The supplied HAProxy configuration blocks public access to that path.
2. Give the collector a read-only PostgreSQL credential for the cell writer through libpq `PG*` settings. The worker sample reads up to 256 eligible items per lane with a two-second statement timeout. Grant the role SELECT access to requests, provider runs, dispatch controls, queue cooldowns, and connector completion state. For API scale-in, also grant SELECT on `public.gateway_admission_control`. The sampler checks lane-specific binding digests, due times, and leases. The probe supplies replica readiness, SSE occupancy, task slots, and binding digests.
3. Supply deployment state, direct replica probe addresses, CPU utilization, and database and provider health from your monitor. Mark a deployment stable after the desired generation is ready, updated, and available. For Kubernetes, use its deployment `metadata.resourceVersion` for `deployment_version`. Record `observed_at` as the oldest contributing observation timestamp in Unix seconds. Mark `database_healthy` true only with available pool headroom and healthy writer latency. Mark `provider_headroom` true only when the eligible supplier and self-hosted routes have spare capacity and their telemetry is fresh. Missing provider headroom disables worker scale-out. Use a 15-second sampling interval.

Example controller policy for a cell with at least 100 connections dedicated to these two fleets. Set each role's `connections_per_replica` to its configured total across all pools. The default API replica can open ten main and eight read-only connections, and the default worker replica can open ten main connections. The authenticated capacity probe reports the main pool limit and its current open and idle connection counts. The controller reserves connections for the desired replicas of both roles and checks the candidate replica against the remaining budget and the writer's observed headroom. Reserve connections separately for maintenance, rollout surge, failover, and other users.

With [separate workflow workers](deployment.md), point the replica controller at the request worker deployment and reserve connections for the workflow deployment before setting the controller's connection budget. Size the workflow deployment independently using its due queue and the authenticated probe's `worker_lanes`, `workflow_tasks`, and `workflow_capacity` fields.

Upgrade the controller before using per-role limits. Existing configurations with a top-level `connections_per_replica` use that value for any role without its own setting.

```json
{
  "cell": "cell-a",
  "context": "staging",
  "namespace": "tokencraft-cell-a",
  "connection_budget": 100,
  "api": {"deployment": "tokencraft-api", "min": 2, "max": 8, "connections_per_replica": 18, "allow_scale_in": false,
          "admission_service": "tokencraft_cell_a_writer"},
  "worker": {"deployment": "tokencraft-worker", "min": 2, "max": 6, "connections_per_replica": 10}
}
```

The monitor writes a fresh `source.json` with these fields. The example timestamp is a placeholder. Point each URL at a separate replica. Authenticated capacity probes supply a new instance ID at process startup. The collector rejects duplicate URLs, repeated instance IDs, and mixed worker binding revisions. Upgrade all probed replicas to a build that emits instance IDs before enabling this collector.

```json
{
  "cell": "cell-a",
  "observed_at": 0,
  "database_healthy": true,
  "provider_headroom": false,
  "reserve_connections": 20,
  "api": {
    "desired": 2,
    "stable": true,
    "deployment_version": "8102",
    "cpu_fraction": 0.42,
    "probe_urls": ["https://api-0.internal/internal/capacity", "https://api-1.internal/internal/capacity"]
  },
  "worker": {
    "desired": 2,
    "stable": true,
    "deployment_version": "8104",
    "probe_urls": ["https://worker-0.internal/internal/capacity", "https://worker-1.internal/internal/capacity"]
  }
}
```

Use `/internal/capacity` as the probe path on API and worker replicas. Run the collector and controller in order on each tick. For custom schedulers, the collector writes a portable JSON snapshot and the controller prints the requested scaling decision. Custom snapshot producers can supply `replica_set` for each role using the SHA-256 digest of the sorted, concatenated process instance IDs. Use a single controller and persistent state file per cell. The Kubernetes actuator checks both the observed version and expected replica count. Give it access only to the named deployments and their scale subresources. Keep HPA or any other replica writer disabled for those same deployments. [Kubernetes scale preconditions](https://kubernetes.io/docs/reference/kubectl/generated/kubectl_scale/)

Custom snapshot producers must set `database.primary` to `true` when the capacity sample comes from the cell writer. Check `NOT pg_is_in_recovery()` on the connection used to sample queue and connection capacity. Set `database.admissions_paused` to the writer's observed boolean, or to `null` when the state is unknown. Include the database observation in the snapshot's oldest contributing timestamp. Upgrade the collector or refresh the Operations sampler before applying the controller so the next snapshot includes writer evidence.

The collector and Operations adapter include `api.admission_active` and `api.admission_capacity` when every API replica reports both values. Custom producers can supply the same fleet totals. Snapshots that omit both fields use CPU and SSE occupancy for API scaling.

The authenticated capacity probe also reports `admission_rejections_by_cause` for each replica. Compare counter changes over a load interval to distinguish a full waiter queue (`waiter_limit`), a timed-out wait for an account, process, or shared-pool permit, a timed-out transaction start (`transaction_start`), and a database wait reported by an admission (`database_wait`). These counters restart with the replica. Combine them with writer latency and PostgreSQL wait events before changing admission or connection limits.

On the same authenticated probe, each of `admission_queue_time`, `admission_begin_time` and `admission_permit_time` reports cumulative samples and elapsed microseconds (`micros`). Queue time counts all attempts through permit acquisition or rejection. Begin time covers connection checkout and BEGIN through return, cancellation or timeout. Permit time includes begin time and runs until the permits are released, including asynchronous rollback. Do not add begin time to permit time. For each replica, divide the change in microseconds by the change in samples for an interval mean. Discard intervals across restarts and intervals with zero new samples. The counters are sampled independently and can differ slightly while requests finish.

```sh
python3 deploy/autoscaling/collect.py --source source.json --output snapshot.json && \
python3 deploy/autoscaling/controller.py --config policy.json \
  --snapshot snapshot.json --state plan-state.json
```

Use plan mode during a pilot. When enabling changes, add `--apply` and choose a separate state file such as `live-state.json` so live scaling starts with a fresh observation window. Use the deployment context and namespace explicitly. An external process supervisor can schedule the commands, and a different orchestrator can consume the same decision through its guarded replica API.

To apply API scale-in, set `api.admission_service` to a libpq service for the same cell's PostgreSQL writer. Configure this service in `PGSERVICEFILE` with a read-only login that can select from `public.gateway_admission_control`. Use hostname-verified TLS for a remote connection. The controller rechecks the admission state and observation age before invoking Kubernetes. It holds the shared database lock while sending the scale request, so a concurrent `admin-cli admissions pause` waits for the request to return. An unavailable guard holds scale-in and restarts its observation window. Kubernetes completes replica termination asynchronously after accepting the scale request.

## Enforce limits where identity and state are available

| Boundary | Policy |
| --- | --- |
| Trusted cell ingress | Optional per-proxy threshold of 1,000 requests per 10 seconds per verified client address. Enable `TOKENCRAFT_LB_ENABLE_IP_RATE_LIMIT=true` after measuring shared NAT and callback traffic. Returns `429 ingress_rate_limit`. |
| Durable submission | Each organization starts at **120 new submissions/minute** and a **20-submission burst** shared across all its projects and replicas. This covers native and model submissions, media, text, MCP, workflow draft tests and published runs, and their generation requests. |
| Active work | Existing organization, project, and provider concurrency caps still apply. Queued, running, and unconfirmed requests occupy slots. New admissions rejected by an active-work cap receive `429 active_request_limit` and `Retry-After: 1`. |
| Streams and reads | Each API replica defaults to 64 SSE reader slots. `TOKENCRAFT_API_STREAM_CONCURRENCY` accepts 64–128 slots. Existing receipt replay, results, status, and quote operations consume no new-work credits. |
| Credential checks | The main database pool has four credential lookup slots per API process, up to two per credential kind. A scoped API uses five slots in its separate read pool for project and workflow key lookups. The lookups wait up to 250 ms for a slot within a two-second budget. Busy checks return `503 database_busy` with `Retry-After: 2`. |
| Organization and project scope | Membership checks and project lookups use up to two of the four credential and scope slots per process, with the same queue and lookup deadlines. Browser and delegated project lookups read the live membership and project grants in one database statement. First-use default project creation uses two write slots per process and at most one per organization. Once the default exists, routine listings and lookups avoid provisioning writes. |
| Routing evidence | Scoped quotes, media dry runs, routing previews, MCP quotes, and upload and artifact metadata reads share two database slots per replica. Requests can wait up to 250 ms for a slot within a two-second read budget. Busy HTTP reads return `503 routing_evidence_busy` with `Retry-After: 2`. MCP reports a tool error with the same wait. |
| Stored input reads | Submission preparation and workflow input reuse share two database slots per process. Each read can wait up to 250 ms for a slot within a two-second read budget. Submission backpressure returns `503 input_asset_capacity` with `Retry-After: 2`. Retry the original intent and idempotency key. |
| Receipt recovery | Native request and workflow draft-test lookups share two database slots per process. A lookup can wait up to 250 ms for a slot within a two-second read budget. Busy lookups return `503 receipt_recovery_busy` with `Retry-After: 2`. |
| Request history | Native history, model history, and MCP history share two read slots per process. At most two callers can wait up to 75 ms for a slot without using a database connection. Excess callers receive `503 request_history_capacity` with `Retry-After: 2`. A history statement can run for up to four seconds. |
| Status reads | Native and model status, request events, MCP request status, and workflow run status and execution evidence share four database slots per process. Each status read can wait up to 250 ms for a slot within a two-second read budget. Busy HTTP reads return `503 status_read_busy` with `Retry-After: 2`. MCP returns a tool error with the same wait. |
| Provider results | Native result reads, MCP results, and workflow child output use two database slots per process. A database read can wait up to 250 ms for a slot within a two-second read budget. Native and MCP results share two buffer slots. Native downloads hold the slot until the transport releases the bytes. Busy HTTP reads return `503 result_read_busy` with `Retry-After: 2`. MCP returns a tool error with the same wait. |
| Retained content reads | History metadata, content retrieval, and native and workflow downloads share two database slots per process. Each database read can wait up to 250 ms for a slot within a two-second budget. External storage runs between database reads. A busy database read returns `503 content_read_busy` with `Retry-After: 2`. |
| Admission database work | Request and workflow admissions share six slots per process by default, with at most three for an organization. On the API, the admission limit is the main database pool size minus four and the organization limit is half that result, rounded down. This includes submission replays and workflow generation in worker processes. At most 24 callers wait up to 250 ms for a slot. Opening and configuring the transaction has a one-second limit. PostgreSQL limits each lock wait to 20 seconds and each statement to 24 seconds, preserving tighter operator limits. Backpressure returns `503 database_busy` with `Retry-After: 2`. Retry the original intent and idempotency key. |
| Cancellations | Native, model, MCP, and workflow cancellation share three slots per process, with at most two for one organization. One pool slot is reserved for a cancellation. Further cancellations can use the shared pool budget. PostgreSQL limits each lock wait to 3.5 seconds and each statement to five seconds, preserving tighter operator limits. Busy cancellations return `503 cancellation_busy` with `Retry-After: 2`. |
| Content maintenance | Request removal and restore scheduling share two slots per process, with at most one for each organization. PostgreSQL limits each lock wait to 3.5 seconds and each statement to five seconds, preserving tighter operator limits. Busy writes return `503 content_mutation_busy` with `Retry-After: 2`. |
| Catalog-rate verification | Scoped quotes share one database slot per replica for this advisory, with a 350 ms SQL statement limit and a 500 ms total lookup budget. A busy lookup leaves the rate marked `unverified` and returns the signed quote. |
| Event exports | Each API replica uses four shared slots for snapshot creation, snapshot page downloads, and live export polling. At most two can read or deliver archive-backed pages. Export and archive database reads share four separate slots with a two-second budget per lookup. A busy archive lane returns an available hot prefix or `503 export_capacity` with `Retry-After: 2`. |
| Worker and inference provider | Workers honor the existing submit, cooldown, and retry contracts. Provider and model headroom gate autoscaling. Organizations' submission limits and supplier quotas have independent ownership. |

Admission, bounded reads, content maintenance, and additional cancellations share the main database pool. One slot is reserved for cancellations and one for credential and scope checks. The API and worker main pools recheck a connection at checkout after it has been idle for a second. Project and workflow key lookup and chat streaming share a separate pool with up to eight read-only connections per API process. Five concurrent operations are reserved for incoming credential lookups and three for streams. A plain Chat Completions stream can read its retained completion with its final delta page. A stream checks current authorization before delivering a visible page and after waiting for its output queue. While polling for pending output, it rechecks authorization at least every second when the database is available.

A new admission checks idempotency, routing, active-work limits, and spend policy before debiting the token bucket. PostgreSQL serializes the bucket row per organization, uses its own clock, and commits the debit together with the request or workflow run. A failed admission rolls back the debit. A matching accepted replay returns the original receipt. Exhaustion returns `429 submission_rate_limit` and a numeric `Retry-After`. Retry the same intent and idempotency key. An SSE replay still needs an available reader slot.

Raise the per-replica SSE limit only after measuring full-stream occupancy, provider queue age, and the stream SQL lane under load. The authenticated capacity probe reports both SSE occupancy and current, rejected, and timed-out statement activity on the dedicated stream read lane. The monitor exports those read signals as `tokencraft_monitor_stream_reads_*`. Budget the same credential and stream database connections when changing the SSE limit.

When enabling workflow submission metering on an existing cell, move workflow submissions onto the updated API fleet together. Old API replicas can still admit unmetered workflow runs. Workers can roll independently since generation requests already share the quota.

Workflow workers read the lifecycle of their own child receipts and use the bounded result lane when retrieving completed output. Child admission takes the routing-policy barrier and verifies the parent lease in one database exchange. Admission still evaluates the current routing policy, parent budget, and submission credit.

Provider dispatch refills slots when tasks finish and checks for new work every 250 ms while idle. Chat submission and connector submission use independent worker claims. Provider polling alternates with receipt lookup. A mixed worker with 32 task slots can run one claim each for chat, connector submission, and connector follow-up. Smaller mixed workers reserve one of two claim positions for chat and share the other between connector submission and follow-up. A connector-only worker can run both connector claims concurrently. Claims reserve against the worker's existing task and destination budgets before acquiring database leases. Starting with schema 238, replicas can lease distinct polls concurrently. Each poll batch leases up to eight accepted runs, bounded by the worker's free task, destination, and artifact slots. Set `TOKENCRAFT_PROVIDER_CONCURRENCY` to 4–32 tasks per process after measuring database, destination, and artifact capacity. The default is four tasks. The per-worker database pool is configured independently.

On a mixed worker with 32 task slots, a full poll batch keeps up to four slots available for connector follow-up from the existing task and connector budgets. In-flight follow-up claims and tasks count toward those slots. A partial or empty poll releases the reserved capacity. If a nonempty claim returns fewer jobs than requested, the worker waits 75 milliseconds before its next poll claim so more due jobs can accumulate. Submissions and receipt lookups remain eligible during that wait.

A worker can reclaim an unsent first chat or connector attempt after eight seconds when the receipt still carries the current claim's pre-send marker. For a connector, it also checks for a recorded send authorization, a fenced attempt, or a received callback. The maintenance transaction releases the old lease under the same request row lock that gates dispatch. Authorized or ambiguous attempts follow the normal lease and reconciliation rules.

The per-organization row provides exact limits across API replicas and survives restart and database failover. Add cells to distribute organizations and their rows. If an organization moves, carry the quota and audit state with its requests and fence the old cell before admitting on the new writer. A hot organization can still contend on its row and surrounding admission work. Measure lock waits and rejected attempts before considering reserved quota leases or another shared limiter. Model-token quotas need a token reservation and reconciliation contract. Cross-cell supplier quotas need a separate pre-dispatch authority keyed to the supplier credential and workload.

### Isolate slow artifact storage

Each worker runs up to four provider tasks by default. In a worker serving multiple destinations, aliases sharing one origin can use at most the configured concurrency minus one slot. Workers with both chat bindings and external artifact storage reserve one quarter of the configured slots for chat, rounded up. Slow uploads from multiple media connectors can otherwise fill every slot while using the same storage backend.

The [gateway CI](https://github.com/storytold/tokencraft/blob/main/.github/workflows/ci.yml) runs the mixed-tenant rehearsal on Linux with PostgreSQL 17 and HAProxy 3.2. It starts two API replicas and a worker, stalls a synthetic connector and a signature-checking bucket, and verifies that other tenants complete chat requests while storage is stalled. It then verifies admission through one surviving API, a non-storable retry response when the pool is empty, and recovery of the original receipt when a replica returns. It reports request and queue delay percentiles, pool acquisition timings, and sampled PostgreSQL lock waits.

Run the same rehearsal locally with PostgreSQL 17 and HAProxy 3.2 or newer on the path.

```sh
python3 -B scripts/smoke_cell_faults.py target/debug/api-gateway target/debug/admin-cli
```

To collect database pool acquisition timings separately, include `sqlx::pool::acquire=debug` in the gateway's `RUST_LOG` filter. The sample includes time spent connecting or checking an acquired connection.

### Request a higher limit

Organization owners and admins can read `GET /v1/rate-limits?account_id=...` and request the next tier using `POST /v1/rate-limits/increase?account_id=...` with an authenticated console session. Project bearer keys cannot grant increases. Use the currently advertised tier as the precondition.

```json
{
  "expected_requests_per_minute": 120,
  "requested_requests_per_minute": 240
}
```

The first eligible step can be approved immediately. Further steps are available every 24 hours. The ladder is **120 → 240 → 480 → 600 requests/minute**, corresponding to burst caps of **20 → 40 → 80 → 100**. The increase records the organization, requesting admin, prior tier, and time. Concurrent repeats of the current successful step return the approved policy without duplicating the audit event. A stale request or an early increase returns `409`. Review larger exceptions through the operator-managed path. Operators can configure a different RPM in `gateway_submission_limits` and set `operator_locked`. Preserve existing credits when adjusting a tier and clamp them to the new burst. Raising the RPM leaves spend, active work, provider limits, and infrastructure budgets in force.

### Verify before rollout

From a source checkout, run `python3 scripts/soak_live_rehearsal.py` to measure mixed request throughput against a revision-pinned fixture. The driver's local loopback limit is 160 requests/sec. Its hosted limit is 48 requests/sec. For a short local capacity pass, use a provisioned rehearsal tenant, set `--seconds 120 --failover-at 0`, and choose `--rate` for the load step. Compare successful requests, queue age, stream occupancy, and database pressure at each step. If the driver falls more than one second behind schedule, it emits `stopped_early`, records outstanding responses, and exits with an error. Audit acknowledged receipts and the provider journal after draining the queues, including after an interrupted pass.

Test a two-replica burst, receipt replay, SSE exhaustion, and organization admin permissions against a disposable database with the current migrations. Run the bundled policy simulation and PostgreSQL verification. Use a staging cell to verify the metrics adapter, DNS discovery of a new API replica, database guards, provider throttling, actuation, scale-in drain, and zone loss at load.

```sh
python3 -B -m unittest discover -s deploy/autoscaling -p test_policy.py
python3 -B deploy/autoscaling/verify_postgres.py --pg-bin-dir /path/to/postgresql/bin
```

The proxy threshold, request bucket, active caps, SSE limits, and downstream throttles have distinct reasons. Track them separately from eligible queue age, PostgreSQL waits, and the controller's scale and hold decisions. [HAProxy rate tracking](https://docs.haproxy.org/3.2/configuration.html)
