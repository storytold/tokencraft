# Private cell qualification

These tools serve disposable, synthetic cells. Keep the fixture, private receipt endpoint and provider journal out of public deployments. Each cell has one writer in Ohio and eight synthetic tenant scopes. A standby is a failover target. All authoritative receipt checks use the writer.

```mermaid
flowchart LR
  L[Eight synthetic tenants] --> E[Private Worker]
  E -->|one dispatch per submission| A[4 API replicas]
  A -->|admit and persist| P[(PostgreSQL writer)]
  P -. replication .-> S[(HA standby)]
  R[4 request workers] -->|claim and settle| P
  W[4 workflow workers] -->|claim parent and admit children| P
  R --> F[Synthetic providers]
  F --> J[Independent job journal]
  P -->|wake or reconcile| W
  L -->|ambiguous write| O[Receipt observer]
  O -->|authenticated GET only| E
  P --> X[Final intent audit]
  J --> X
  L -->|client ledger| X
```

## Build and test

Run from the repository root with the project Node and Python toolchains.

```sh
node --experimental-vm-modules --test deploy/cloudflare/*.test.mjs scripts/private-cell/batch.test.mjs
node scripts/private-cell/recovery-stress.mjs
```

The stress script intercepts HTTPS inside its own process. It schedules 776 synthetic intents, injects an outage and slow batch responses, and checks each returned receipt hash or explicit absence. It fails on an unresolved outcome. It uses wall-clock deadlines, so capture the host load when comparing runs.

To stage a clean source tree and build the private image locally, choose a new directory outside the checkout. Run these commands from a shell with Docker and Linux amd64 support.

```sh
set -eu
parent=$(mktemp -d)
revision=$(python3 scripts/private-cell/stage.py "$parent/context")
python3 scripts/private-cell/stage.py --edge --revision "$revision" "$parent/worker-inputs"
docker build --platform linux/amd64 --target scale-cell \
  --build-arg "SOURCE_REVISION=$revision" -t "tokencraft-private:$revision" "$parent/context"
```

The staging command uses committed Git blobs. It prints the revision to bind to the image. Its optional `--revision` accepts a specific commit. Use the separate Worker inputs directory for the private cell assembler. It includes the matching release routes, Worker entry point, runtime, private replica selector and provider dependencies. Remove both temporary directories and the unneeded test image when the run finishes. Keep the normal deployment path and its release gates unchanged.

## Measurement and recovery rules

- Start with 13 writer connections per API, 22 per request worker and 10 per workflow worker. Include up to eight read connections per API. This accounts for 212 connections per fleet and 424 during overlap. Confirm at least 424 usable connections after administrative reserves and existing sessions. The trial targets 448 total connections. Stop before traffic if any request worker reports the previous 15-connection pool.
- Workflow children take the policy barrier and live parent lease before a fresh SQL snapshot checks the scoped replay key with routing inputs. A hit follows the full receipt, authorization and intent checks. No grant, lease or submission credit is cached between children.
- After an ambiguous response, issue only receipt GETs. Preserve the original 30-second window, five follow-ups at most, server retry delays and a minimum 25 ms gap between dispatches. Keep direct groups within one identity, transport, project and revision, with at most 16 distinct keys and 1,031 header bytes. Workflow checks remain individual. For a 30-second recovery with five follow-ups, save the last workflow GET until at least 24 seconds have elapsed. Queueing and jitter count against the same deadline.
- Start with ten concurrent GETs. After three slow successful responses across multiple projects in two seconds, allow up to 13 total, including at most ten direct reads. A failure, fast response or stale sample closes the extra capacity to new work. In-flight reads keep their original deadlines. Flush partial groups with 13 seconds left to leave room for retry.
- Count a checked absence separately from a confirmed receipt. Only the final writer, client ledger and provider journal reconciliation can rule out an outstanding commit. Report all unresolved checks and all failed offers, including overload refusals.
- Measure completions inside the scheduled window, then report drain separately. A local standby promotion exercises reconnection and reconciliation. Production qualification also requires managed cross-zone failover during an hour at 250 or more successful mixed requests per second, with no lost receipts, duplicate jobs or uncertain outcomes.

## Estimating a shared budget

Use `budget.whole_window` on one cycle of minute-level account totals at a time.
Pass a list of deployment start and stop pairs in UTC, widened to include setup
and retirement. Use `budget.worker_cost` once per billing cycle. This works when
a deleted Worker no longer appears under its script name. Counts include other
traffic in those minutes and analytics can be sampled.

Carry prior charges and a reserve for uncertainty into `budget.project`. Include
all twelve containers during startup and cleanup. Recheck [container prices](https://developers.cloudflare.com/containers/pricing/),
[Worker rates](https://developers.cloudflare.com/workers/platform/pricing/) and
[Durable Object usage](https://developers.cloudflare.com/durable-objects/platform/pricing/).
Round any duration overage up to a full billing unit. The calculation estimates
costs. It cannot stop cloud resources. Use independent retirement deadlines and
keep enough budget for teardown. Run `python3 -B -m unittest discover -s scripts/private-cell`.

## Submission claim sizes

After a full batch, an independent chat or connector submission with one to three slots
can gather capacity for up to 24 ms before checking out a database connection.
Four slots end the wait early. Chat refills stop at four. The worker checks
for due chat recovery first and skips the wait when a probe returns a connection.
Media reservations can grow up to eight while acquiring
the connection and starting the transaction. The first selection freezes the
limit. The hard cap for an initial claim remains twelve. Polls and chat keep
their own budgets. A reused connection skips the wait, and a partial batch
disables gathering on the next claim.

## Checking admission limits before traffic

Use `startup_capacity.check_capacity(api, fleet)` on the parsed, authenticated
capacity snapshots for this deployment. Require all four APIs and all twelve
replicas. A 13-connection API pool reserves two slots for cancellation and
credential checks. Its admission lane leaves two more slots available, giving
nine concurrent admissions per process. The workflow limit is six per
10-connection pool. Reject a mismatch in either snapshot before sending load.

## Checking writer latency after smoke

Run the following after the authenticated smoke audit and readback, before the
260 requests/s phase. Pass the private evidence directory and verified image
revision. On failure, retain the audit and retire the trial under its existing
deadline. The check never restarts a container or provisions a replacement.

```sh
python3 -B scripts/private-cell/smoke_latency.py "$trial" "$revision"
```

A Worker placement preference cannot guarantee that all 12 containers run
near the writer. See [Cloudflare's placement rules](https://developers.cloudflare.com/containers/concepts/placement/).
Require a continuous 15 seconds of fleet coverage in the 20-second smoke,
three or more successful writer measurements per replica and zero probe
failures. Check each replica independently. The 31 ms limit on mean query
time comes from the previous Chicago and Detroit smoke maximum of 27.286 ms
plus 10%, rounded up. This conservative screen can reject noisy measurements.
A pass still requires a separate throughput test. Track checkout delay
separately to distinguish pool pressure from slow queries.

The same command reads the smoke admission counters in `smoke.samples`.
At the scheduled mix, 260 offers/s include 78 status and usage reads. Even
if every read succeeds, 250 completions/s need at least 172 admissions/s.
With 36 API permits that leaves 209.30 ms per admission if all slots are
productive. Track the separate 186 ms hold target even with this extra capacity. The screen compares this budget to cumulative permit time
divided by the number of observed holds. It rejects missing intervals,
replica changes and counter resets. Load can change the average and workers
still have to finish each job. This model cannot certify throughput.

## Ohio placement and report routing

The private assembler in `.private-scale/assemble-scale-cell.mjs` accepts
`--writer` with the validated hostname from the disposable Ohio runtime role.
Pass the host alone. After validating the writer, the assembler sets the
[Worker TCP placement hint](https://developers.cloudflare.com/workers/configuration/placement/)
to that host on port 5432. A static Ohio region hint placed all four request
workers in Dallas–Fort Worth in trial 301. Check the individual writer
latencies in the smoke test even when every replica reports ready.
Keep credentials in Worker secrets. The private Worker preserves
the Eastern North America location hint for first use of each gateway object.
[Container placement](https://developers.cloudflare.com/containers/concepts/placement/)
can differ from the object or Worker. Check live measurements before ramping.

For an authenticated default usage read, the selector prefers one healthy
replica while it is within one pending call of the least loaded replica.
This gives overlapping reads a chance to share the gateway's in-flight
aggregate after authorization. All callers still reach the gateway. The
selector stores no tokens or responses. Writes keep the normal single
dispatch rule. Run `node --test scripts/private-cell/placement.test.mjs`.

## Measuring connector checkouts

Each fenced send still requires an independent authorization. When the media
scheduler needs no immediate follow-up claim, a committed checkout can serve
a queued write before returning to SQLx. At 22 connections, six shared write
slots and one slot for completed claims fit inside one third of the pool.
The original four-use, 120 ms limits include the preceding claims. Errors,
canceled operations and open transactions cannot donate a checkout.

For each request worker, compare differences in `connector_permit_checkouts`,
`connector_permit_reused` and `connector_permit_from_claim` across the same
instance and interval. The last counter is the subset reused immediately
after a claim. An acquisition is not proof of a successful permit or send.

## Checking provider capacity after a private run

Use `dispatch_capacity.dispatch_capacity(seconds, offers, dispatched)` after
the audited 260/s phase. Pass per-operation offer counts, including errors,
and unique initial dispatch counts for chat and media from the same window.
For example, with the private phase statistics loaded as `stats`, run this
from `scripts/private-cell`.

```python
from dispatch_capacity import dispatch_capacity

offers = {op: sum(counts.values()) for op, counts in stats["by_operation"].items()}
jobs = {op: counts["dispatched_by_cutoff"]
        for op, counts in stats["provider_dispatch"]["by_adapter"].items()}
print(dispatch_capacity(stats["offered_seconds"], offers, jobs))
```

At 250 completions/s, even 78 successful reads, 78 chats and 52 direct
media calls per second leave 42 workflows to complete. Each needs two media
jobs. That requires at least 136 media and 214 total first dispatches/s.
The upper bound assumes every dispatched job succeeds before cutoff and pairs
remaining media jobs perfectly. It cannot qualify a run. A missing conditional
minimum means that even all available media jobs could not offset the chat
shortfall. Recalculate if the fixture mix or workflow definition changes.

## Replaying chat selection locally

Run this experiment with a PostgreSQL 17 installation and Python 3.12. The
runner starts a temporary server on a private Unix socket, generates synthetic
rows, and deletes the local cluster after the checks. It ignores connection
environment variables. Run it as an unprivileged user from the repository root.

```sh
python3 -B scripts/private-cell/chat-replay/replay.py "$(pg_config --bindir)"
```

The fixture models eight projects with 434 chats and 2,932 connectors waiting
for dispatch. The runner extracts the existing selection from migration 243,
checks its hash and compares three plans. They use the original indexes, an
additional partial index, and that index with a per-project limit applied
after the eligibility checks. The limit bounds the rows ranked for each
project. The scan can still visit ineligible rows. For multi-job requests, try up to four batches
of those ordered candidates to account for the other three workers. The
lateral lock skips busy rows before the final limit. The selector uses the
reference query in the same statement if locks prevent a full batch.
Single-job requests keep the original fallback on a skipped head. The result must match the reference order under the tested
lock, binding, pause, offer-hold and timing conditions.

The comparison uses a warmed generic plan with three discarded runs and
twenty timed samples per size. It measures selection and row locking only.

## Testing the private queue migration

Run the full claim check in a second disposable PostgreSQL 17 cluster.

```sh
python3 -B scripts/private-cell/chat-replay/claims.py "$(pg_config --bindir)"
```

The test invokes the batch wrapper from migration 247 and the lease update
from migration 243 on synthetic tables with the columns used by those paths.
It checks the selected IDs in order, lease writes, concurrent claimers,
rollback on disconnect, connector recovery flags and reversal. With three
open claims, a fourth worker must see the next jobs in the reference order.
Independent probes also check for excess locks on request and provider rows.
Timings cover the database statement. Pool waits, network transit and commit latency
require a hosted run.

The private controller can import `transaction()` from `chat-replay/trial.py`
for an idle, disposable schema 249 branch after provisioning. Confirm branch
identity, the migration ledger, restricted runtime grants, writer capacity
and zero live replicas first. Use the owner connection. The transaction takes
a non-waiting share lock, builds a partial index and replaces the pinned
function. It checks the function body, identity, owner, settings and grants.
Stop deployment on any mismatch. Only chat batches of 1 through 12 use the
new selector. Other paths use the existing statement. With traffic stopped,
`transaction(revert=True)` restores the original function and drops the index.

Keep this experiment outside the production migration chain and deployment
bundle. A release still needs a versioned migration, online index rollout,
mixed-version verification and sustained recovery testing.

## Testing media selection under contention

Run the media replay alongside the chat checks above.

```sh
python3 -B scripts/private-cell/chat-replay/media_replay.py "$(pg_config --bindir)"
```

The private controller can use `media.combined()` in place of the chat-only
transaction. The same idle branch checks apply. Both functions and the chat
index change atomically. Use `media.combined(revert=True)` to reverse them
on the idle branch. No production migration is included.

For connector-only batches of 1 through 12, the ordered pending scan and its
limit share one query level. Eligibility uses the pending row directly. The
initial depth is half the requested size rounded up. Any omitted eligible
job ranks in a later project round. A short result with a potentially
truncated project retries at the original depth before widening further.
The locked recheck still skips busy request and provider rows. Cooldown
locks, offer holds, the general fallback and lease writes stay in place.

The replay compares the ordered IDs with migration 247, checks that peer
transactions can lock every unclaimed pending row, and times the full
claim with zero to three competing workers. Compare execution times and
buffer hits within a single run. Hosted measurements also include network
and commit costs.

### US placement for new private cells

Use a fresh Worker and gateway namespace for each trial. The private Worker
selects the US jurisdiction for gateway Durable Objects, including API-driven
worker refreshes. The Eastern North America hint and the Ohio writer's TCP
placement target remain in effect. The jurisdiction excludes non-US gateway
containers. It cannot guarantee a particular state or latency. Keep the
per-replica writer screen before sustained load.

Jurisdiction changes the IDs for a given name. Do not apply this to a running
cell or use it as an in-place migration. This trial leaves production bindings
and the provider journal unchanged.

### Readiness and routing under load

With the regional hint omitted, the Ohio TCP target yielded eleven Dallas
replicas and one San Jose replica. All twelve exceeded the 31 ms screen.
Keep the eastern hint inside the US boundary and check actual writer latency
on each replica before sustained testing.

Record attempts and errors per API, including rejected requests. A cold
routing sample can funnel work to the first positive probe even while
other replicas have spare capacity. The private gateway gives all requests
sharing that sample one common deadline of 24 ms from the first success.
It dispatches sooner if all probes finish. Failed and unanswered probes
remain ineligible. A slow replica can join after its successful reply.
The gateway forwards each submission once.
