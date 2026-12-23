# Ledger prototype: setup, results, and verdict

**This is the record of an early experiment.** The service that ships is
[`crates/companion`](../crates/companion/README.md); limits here, such as the 300 ms check timeout,
are the experiment's.

Before building the companion service, a throwaway prototype of its spending ledger and audit log
was measured under load to check that the [budget design](design.md#budgets) works: check every
budget that applies in Postgres and write an audit record before each answer, then charge each
request after the response from agentgateway's cost reports.

## Verdict

**The design holds. No change to the architecture is needed.** Several details must be built into
the companion service; they are listed under [What the companion service must do](#what-the-companion-service-must-do).

- **Check first, charge after:** holds. In 15 overspend runs, no backend check whose budget read
  saw the charge that pushed the budget past its limit allowed a request (tested exactly from each
  read's snapshot), and spending never went over by more than the cost of the requests allowed
  without seeing that charge and not yet charged, which is the bound the design states (see
  [Overspend at a limit](#overspend-at-a-limit) for how this is measured).
- **How big the overspend is:** the requests not yet charged are the ones still running plus the
  ones that finished within roughly the last second, because agentgateway sends its cost reports in
  batches (about once a second, or sooner when a few hundred are waiting). With model calls that
  take a second, 50 concurrent requests went over a $0.05 limit by exactly the 50 requests in
  flight. With an instant fake model, one user sending as fast as possible went over by about 1,000
  to 1,200 requests in the fraction of a second before the first report arrived. The design's
  description of the bound is right; it now says how large it gets.
- **Postgres ledger with group-committed audit records:** measured, but not judged against a target,
  because neither the issue nor the design set a number; #20 records the target the companion
  service must meet. Two gateways with the prototype handled about 7,200 requests per second (14,500
  checks per second) on a shared laptop, with Postgres using about 2.5 CPU cores. One request at a
  time took 0.75 ms longer at the median and 5.6 ms longer for the slowest 1%. The slowest answers
  come from Postgres waiting for the disk to confirm writes, not from the queries.
- **Refusing when Postgres is down:** holds. During a Postgres restart, callers received
  refusals for about a second, every answered request had both of its audit records, and service
  resumed on its own within half a second of Postgres accepting connections again.
- **No charge lost or doubled:** holds with the OpenTelemetry Collector and its disk-backed queue:
  reports that failed during the restart were sent again and charged once, and the ledger matched
  agentgateway's cost counter exactly. Without the collector, agentgateway drops reports that
  fail and 171 requests went uncharged; the comparison with the cost counter found exactly that
  amount. Reports sent again are never charged twice.

## What was built

The prototype is the workspace crate [`crates/ledger-prototype`](../crates/ledger-prototype/);
its README says which parts carry over to the companion service.

- **Two checks per request.** agentgateway calls the prototype's `ext_authz` gRPC service on the
  route and again before each server attempt, telling them apart with
  `protocol.grpc.context: {stage: route}` or `{stage: backend}`. The caller's identity comes from
  the access token through `protocol.grpc.metadata`:
  `agw_plus: "{'iss': jwt.iss, 'sub': jwt.sub, 'team': jwt.team, 'org': jwt.org}"`. Each check
  reads every budget of the user, their team, and their organization in one query, writes an audit
  record, waits until Postgres has it on disk, and then answers. The route check also hands out
  `x-agw-plus-request-id`. A used-up budget is refused with 429, a body naming the budget, its
  period, and reset time, and a `retry-after` header. Any error is refused with 503. The
  prototype sets no deadline of its own; a check slower than agentgateway's 300 ms timeout is
  refused by the gateway. (The throughput runs below used an earlier version with its own
  250 ms deadline; see [Changes after the measurements](#changes-after-the-measurements).)
- **Ledger tables.** `budget_usage` holds one row per budget and period start with a running total.
  A check reads only the latest row of each budget; if it belongs to an earlier period, nothing
  has been spent in the current one. `charges` has the request id as its primary key.
- **Audit log with group commit.** Checks queue their records; writer tasks each insert everything
  queued in one statement and one commit, and tell every waiting check when it is on disk.
- **What an audit record means.** An audit record is the check service's *decision*, written
  durably before the service replies; the service never replies with an allow whose record is not
  on disk. It is not necessarily what the caller received: if the gateway's own timeout refuses
  the request first, the record still shows the service's decision. What the caller received,
  including a refusal by the gateway's timeout, is in agentgateway's access log, linked to the
  audit records by `x-agw-plus-request-id`. Whether the companion service also needs one
  reconciled outcome per request is for the audit log issue (#10) to decide. Some requests cannot
  be joined by id at all, because the gateway only learns the id from the route check's allow:
  every request refused at the route check (its id exists only in the audit record), and a
  request whose route check the gateway timed out while the allow was still being committed. #10
  also decides whether that needs handling, for example by creating the id earlier, or by
  returning it in the refusal's headers and logging it.
- **Charging.** An OpenTelemetry (OTLP) log receiver takes agentgateway's access log records,
  reads `agw.ai.usage.cost.total` and `agw_plus.request_id`, and charges a whole export in one
  transaction: insert each request into `charges` unless it is already there, then add the new
  charges to every budget of the request's user, team, and organization, in the period in which
  the request started (taken from the route check's audit record). It answers only after the
  commit, and answers `UNAVAILABLE` on failure so a sender with a queue retries.

## Setup

Everything runs in Docker on one internal network, so the numbers do not include the laptop's
port forwarding into the Docker virtual machine:

- Postgres 19 (`postgres:19-alpine`, pinned by digest), default settings, password-less access on
  the internal network only.
- The prototype, one instance, with 48 database connections and 4 audit writers.
- Two agentgateway 1.8.1 containers (the image in
  [`deploy/agentgateway.image`](../deploy/agentgateway.image)) with the same configuration: strict
  token checks, the two checks above, a custom price, and the access log with the request id
  exported over OTLP. Configurations are in
  [`crates/ledger-prototype/bench/gateway/`](../crates/ledger-prototype/bench/gateway/): `baseline`
  (no checks, no cost reports), `direct` (reports sent straight to the prototype), and `collector`
  (reports sent through the collector).
- The OpenTelemetry Collector (`otel/opentelemetry-collector-contrib:0.166.0`, pinned by digest)
  with a `file_storage` sending queue on a Docker volume and unlimited retries
  ([`collector.yaml`](../crates/ledger-prototype/bench/collector.yaml)). It has no `batch`
  processor, which would hold accepted records in memory before they reach the disk-backed queue;
  the deployment's collector configuration (#32) must leave it out too. (The overspend and
  restart runs through the collector below were measured this way; the throughput run through the
  collector was measured earlier, with a `batch` processor.)
- A fake OpenAI-compatible model server that answers at once (or after a set delay) with 500 input
  and 250 output tokens. At the configured price each request costs exactly $0.001.
- A load generator: 1,000 users in 50 teams in 5 organizations, each user, team, and organization
  with an hourly and a weekly budget, so every request is checked against 6 budgets. Workers send
  chat requests back to back, alternating between the two gateways.

Before each measurement the stack is started fresh and warmed up with 20 seconds of unmeasured
load followed by a Postgres checkpoint (see [Findings](#findings-along-the-way)).

**Machine:** Apple M6, 12 cores, 24 GB, macOS 27.0.1; Docker 29.5.2 in a Colima virtual machine
(Ubuntu 24.04) with 8 CPUs and 12 GB. The laptop was shared with other jobs. Each result file
records the load average and a 1-second Postgres disk flush test (`pg_test_fsync`) taken just
before it. During the reported runs the laptop's load average was 5 to 10 and the virtual
machine's 3 to 9, and one flush took 0.17 to 0.25 ms; at busier moments, flushes took up to 44 ms.

## How to rerun

Docker must be running. From the repository root:

```sh
crates/ledger-prototype/bench/run.sh all
```

This verifies the agentgateway image's signature with `cosign` against agentgateway's release
workflow, as CI does (without `cosign` it stops, unless `SKIP_SIGNATURE_CHECK=1` is set, which it
reports), builds the prototype image, creates a throwaway token signing key, runs every
measurement, and writes JSON results to `target/ledger-prototype/results/`. A failed overspend or
restart verdict stops it with an error. It takes about 25 minutes. Single
measurements can be run on their own:

```sh
crates/ledger-prototype/bench/run.sh throughput [baseline] [direct] [collector]
crates/ledger-prototype/bench/run.sh overspend [direct:0] [direct:1000] [collector:0]
crates/ledger-prototype/bench/run.sh restart [direct] [collector]
crates/ledger-prototype/bench/run.sh duplicates
crates/ledger-prototype/bench/run.sh down    # removes everything if a run was interrupted
```

`overspend` variants are `<gateway configuration>:<model delay in milliseconds>`. Each script step
is plain `docker compose` with [`compose.yaml`](../crates/ledger-prototype/bench/compose.yaml);
`run.sh compose ...` runs any compose command with the same settings.

## Results

### Throughput and added latency

Each row is 30 seconds after 5 seconds of warm-up, with the given number of workers sending
requests back to back. Latency is measured by the load generator for successful requests.
"Added" is the prototype's latency minus the gateway alone at the same concurrency.

| Workers | Gateway alone | | | With the prototype | | | Added | |
|---|---|---|---|---|---|---|---|---|
| | requests/s | median | slowest 1% | requests/s | median | slowest 1% | median | slowest 1% |
| 1 | 6,997 | 0.14 ms | 0.26 ms | 840 | 0.89 ms | 5.8 ms | 0.75 ms | 5.6 ms |
| 16 | 24,061 | 0.53 ms | 2.8 ms | 4,027 | 3.1 ms | 16.6 ms | 2.5 ms | 13.7 ms |
| 64 | 54,160 | 1.06 ms | 3.4 ms | 7,251 | 8.3 ms | 18.2 ms | 7.2 ms | 14.8 ms |

No request with the prototype was refused in these runs. At 64 workers, Postgres used 2.45 CPU
cores, the prototype 0.93, and each gateway about 1.0; nothing was saturated, so the limit on this
machine is the time each check waits for its audit commit.

With reports sent through the collector instead, the prototype handled 1,046, 4,788, and 9,596
requests per second at 1, 16, and 64 workers (median 0.90, 2.6, and 6.2 ms; slowest 1% 1.6, 20.1,
and 13.5 ms), measured about 20 minutes later. The collector combines reports into larger exports,
so the prototype commits fewer, larger charges, which may account for part of the difference; the
rest is within the variation between runs on this laptop (the one-worker rows, where batching
plays no part, differ by a fifth).

The laptop was busier during two earlier full runs (virtual machine load up to 13; flush tests at
similar times took up to 44 ms): at 64 workers the prototype then handled 3,200 and 3,900 requests
per second, the slowest 1% took 98 and 133 ms, and 0.6% and 0.7% of requests were refused with 503
because a check waited more than the 250 ms deadline the prototype then had for its audit commit.
(Without that deadline, the gateway's 300 ms timeout refuses such requests instead.) Those refusals
are the design working as intended (refuse when unsure), but they show that the companion service
needs Postgres on storage whose flush time stays low.

### Overspend at a limit

One new user per run with a $0.05 hourly limit (50 requests' worth) and no other limit in reach.
50 workers send requests as the same user, split over both gateways; each stops at its first 429.
After the run, the measurement waits until every answered request is charged.

**Method.** Whether a check saw a charge is tested exactly, by Postgres, rather than from times:

- Each charge batch stores its transaction id (`pg_current_xact_id()`) and the time of its last
  statement before the commit. Batches charging the same user update the same running-total row,
  so they commit one after another in that order.
- Each check stores the snapshot its budget read used (`pg_current_snapshot()`, returned by the
  same query) in its audit record.
- The **crossing batch** is the first batch, in commit order, after which the user's charges reach
  the limit.
- `pg_visible_in_snapshot(crossing batch's id, check's snapshot)` says whether each check saw the
  crossing charge. Every backend allow, for every attempt of every request, that saw it is a
  **violation**: the check knew the limit was reached and allowed anyway. There is no margin and
  no "uncertain" group. Route allows do not admit a request to the model; those that saw the
  crossing are reported but are not violations.
- **Overspend** is the final spending of the user's hourly budget, read from the running totals,
  minus the limit. Whether the limit was reached is judged from the same running totals; the
  charges, a separate source, locate the crossing batch.
- The **bound** is the eventual cost of every request whose backend allows all did not see the
  crossing charge and that no earlier batch had charged: requests still running, or finished with
  their report still on its way, when the limit was reached.
- A run passes only if the running total equals the sum of the user's charge rows exactly (in
  nano-dollars), the running total reached the limit (overspend is not negative), the charges
  also cross it, at least one check refused the user after seeing the crossing charge,
  every backend allow has a snapshot, no backend allow saw the crossing charge, no charge lacks a
  backend allow, every answered request carries a request id and has a charge when settling ends,
  and overspend is at most the bound. Unit tests in `ledger-bench` show each of these failing,
  including a reviewer's example: $0.049 committed, one $0.001 charge crossing a $0.05 limit, and
  two later allows that saw it. A failed run makes `ledger-bench overspend` exit with an error,
  which stops `run.sh`.
- **What is real evidence here.** Once every charge has a backend allow that did not see the
  crossing charge and the running total equals the charges, overspend at most the bound follows
  by arithmetic: the bound is the total minus the charges before the crossing, overspend is the
  total minus the limit, and the charges before the crossing are below the limit. So the dollar
  comparison is only a consistency check. The substantive evidence is the exact visibility test
  (no backend allow saw the crossing charge) together with the running totals matching the
  charges. The overspend figures below are still the measured size of the overshoot.
- The batch rows and snapshots are recorded only when the prototype runs with
  `MEASURE_OVERSPEND=true`, which `run.sh` sets for these runs alone.

| Variant | Runs | Overspend (median, max) | Bound (median, max) | Backend allows that saw the crossing charge | Refusals that saw it (per run) |
|---|---|---|---|---|---|
| Instant model, reports sent directly | 5 | $1.086, $1.124 (1,086 and 1,124 requests) | $1.136, $1.174 | 0 of 5,665 | 50 |
| Model takes 1 s, reports sent directly | 5 | $0.050, $0.050 (50 requests) | $0.075, $0.075 | 0 of 500 | 50 |
| Instant model, reports through the collector | 5 | $1.094, $1.180 (1,094 and 1,180 requests) | $1.128, $1.181 | 0 of 5,715 | 50 |

- **The bound held in all 15 runs.** Every run reached the limit by its running total and by its
  charges; no backend allow, of any attempt, saw the crossing charge; every backend allow had a
  snapshot; every answered request had a request id and a charge; no charge lacked an allow; each
  run's 50 refusals all saw the crossing charge; and overspend was below the bound. No route
  allow saw the crossing charge either.
- Where the crossing fell: in the directly reported instant-model runs, the first charge batch
  already crossed the limit, so nothing was charged before it and the bound is the cost of every
  answered request; there the run could fail on an allow that saw the crossing (or a charge
  without an allow), not on the arithmetic. Through the collector, which now forwards records
  without batching them first, $0.004 to $0.049 was charged before the crossing batch, and the
  closest run came within $0.001 of its bound ($1.180 against $1.181). The 1-second runs crossed
  after $0.025.
- With the instant model, this one user reached several thousand requests per second across both
  gateways, and the cost reports arrived a median of 87 to 103 ms after their requests finished
  (141 to 428 ms through the collector). That was enough for about 1,100 requests to finish
  before the limit was reached: the bound is the request rate times the reporting delay, plus
  the requests running. With the 1-second model, all 50 workers' first and second requests were
  decided before the crossing charge, so the overspend equals the 50 requests in flight; the 75
  in the bound were 50 still running and 25 finished whose reports were still on their way
  (reports took a median of 0.56 to 0.73 s).
- Realistic model calls take seconds, so the realistic overspend is about the cost of a caller's
  concurrent requests. A caller who can make many cheap requests per second can overshoot a small
  limit by many times; a per-user concurrency or request-rate limit would cap that if it matters.
- These runs used the final version of the prototype and collector configuration (laptop load
  average 6.5 to 8.5, virtual machine 4.5 to 7, disk flush 0.23 to 0.49 ms). Earlier versions of
  the measurement, based on transaction times, gave similar amounts but could not tell exactly
  whether a check had seen the crossing charge.

### Postgres restart under load

16 workers for 40 seconds; after 10 seconds `docker compose restart postgres` (a fast shutdown and
restart). Afterwards the measurement waits until no new charges arrive for 15 seconds, then gives
its verdict and exits with an error if it fails: the measured run must have overlapped the outage,
with successful requests in the time before the restart was requested, at least one refusal (503
from the prototype or 403 from the gateway's timeout) between the request and a second after
`docker compose restart` returned, and successful requests after that; every answered request must
have a request id and both audit records, and every running total must equal its charges.
Reconciliation covers only the measured run: the ledger total and agentgateway's cost counter are
recorded once the warm-up's charges have settled, just before the run, and subtracted. Through the
collector no answered request may be uncharged. With reports sent directly, lost reports are
expected (agentgateway does not resend a failed export), so the verdict requires instead that
agentgateway's cost counter exceed the ledger by exactly the cost of the uncharged requests:
reconciliation must find exactly the gap. These runs used the final version of the prototype (no
deadline of its own) and of the collector configuration (no `batch` processor).

| | Reports sent directly | Reports through the collector |
|---|---|---|
| Requests answered in the measured run | 191,992 | 147,129 |
| Of which answered at least a second after the restart | 146,250 | 113,535 |
| Refused with 503 by the prototype during the restart | 1,680 | 1,739 |
| Refused with 403 by the gateway's own 300 ms timeout | 16 | 16 |
| Time from shutdown to the first successful request | at most 1.03 s | at most 1.02 s |
| Of which Postgres was not accepting connections | 0.62 s | 0.74 s |
| Answered requests without a request id, a route, or a backend audit record | 0 | 0 |
| Answered requests never charged | 171 | 0 |
| Measured run: ledger compared with agentgateway's cost counter | $191.821 against $191.992 | $147.129 against $147.129 |
| Running totals that differ from the sum of their charges | 0 | 0 |
| Verdict | passed: the gap is exactly the 171 uncharged requests | passed |

- Callers saw only refusals, never an allow without a check: every answered request has both
  audit records. The 16 refusals with 403 came from the gateway's own timeout while checks were
  waiting on the restarting database; the audit records of those checks, if any were written,
  show the service's decision (see [What was built](#what-was-built)).
- The prototype needed no restart: its connection pool replaced the closed connections, and
  checks succeeded again within half a second of Postgres accepting connections.
- agentgateway does not resend an export that failed, so without the collector the reports in
  the exports refused during the restart were lost. The comparison with
  `agentgateway_gen_ai_client_cost_usd_total` over the measured run shows the missing $0.171
  exactly, as the design's reconciliation expects. With the collector, its queue sent the
  refused exports again, and nothing was lost.
- The running totals were recomputed from the charges with Postgres's own date functions, which
  also cross-checks the prototype's period arithmetic.
- Two earlier runs of each variant gave the same picture: 349 and 427 uncharged requests found
  exactly by reconciliation when sent directly, none through the collector.

### Duplicate reports

After 10 seconds of load with reports sent directly, every answered request had been charged and
the ledger matched agentgateway's cost counter ($237.34 for both). Then 200 already charged
reports were sent to the receiver again, each twice in one export, and that export three times,
together with one report for a request id the ledger never handed out (1,203 reports in all). The
number of charges (237,340) and the sum of all running totals ($1,424.04) did not change; the
prototype counted 1,200 duplicates and 3 reports it could not match. The collector run of the
restart test also had its failed exports resent without any double charge. The unit tests cover
duplicates within one export.

## Findings along the way

- **Commits stall on a fresh database.** For the first minute, a new Postgres creates its 16 MB
  write-ahead log files as it goes, and on this laptop those writes held up every commit for 100
  to 650 ms. A long-running server reuses its log files, so the measurements warm up first. The
  companion service's deployment should size `min_wal_size` so log files are reused, and alert on
  503 refusals.
- **A plan chosen on an empty table stays in use.** When the usage table was analysed while empty,
  Postgres planned the check's usage lookup as a full table scan, kept that plan for every check,
  and used three times the CPU until automatic analysis replaced it. The companion service should
  not analyse empty tables at setup, and its tests should check the query plans of the check and
  the charge on a filled ledger.
- **The collector compresses with gzip.** The prototype's receiver first refused gzip, and the
  collector treated that as a permanent error and dropped every report without retrying. The
  receiver must accept gzip and must answer transient failures only with retryable codes
  (`UNAVAILABLE`), never with codes the collector treats as permanent.
- **agentgateway expands a dollar sign followed by a name or digit anywhere in its configuration
  file, even in comments.** A comment mentioning a price such as "$1" stopped the gateway from
  starting ("environment variable not found").
- **agentgateway exports access log records in batches**: about once a second at low request
  rates (reports in the 1-second-model runs arrived 0.85 to 1 s after their requests finished), and
  every few hundred records at high rates. This sets the reporting delay and so the overspend.
- **The audit log and the charges grow by two rows and one row per request**, so they will need a
  retention plan.

## What the companion service must do

These follow from the results; none changes the design.

1. Keep the schema, the one-query budget read, the idempotent batch charge, and group commit for
   audit records ([`crates/ledger-prototype`](../crates/ledger-prototype/README.md) lists the files).
2. Receive cost reports only through the OpenTelemetry Collector with a disk-backed queue and
   unlimited retries; accept gzip; answer transient failures with `UNAVAILABLE`.
3. Run Postgres on storage with low, steady flush times, and alert on refusals; the gateway's
   300 ms check timeout turns slow commits into refusals.
4. Test the query plans of the check and the charge, and do not analyse empty tables at setup.
5. Describe the expected overspend in user documentation as the cost of a caller's requests in
   flight plus about one second of their requests; add a per-user concurrency limit later only if
   that is too much.

Known gaps in the carry-over code are left for later issues. Charging adds to the budgets that
exist when the report arrives, not the ones that applied when the request was checked; #11 decides
which is right. Charging also accepts a request whose route check allowed it even if no backend
check ever did; #11 decides whether a charge needs a backend allow. A failed audit batch is retried
one record at a time, serially, which is slow for a large batch; and the audit writer treats every
error Postgres reports for a batch as a problem with the batch's data, so it retries record by
record even when the cause is, for example, a full disk. #20 revisits both. (The companion
service now refuses a whole batch at once for such causes and finds a bad record by splitting
the batch; see [its README](../crates/companion/README.md#the-audit-writer).)

## Changes after the measurements

Reviews after the measurements fixed these faults. The throughput and duplicate results above
were measured before these changes and not measured again; the overspend and restart results
were measured again after all of them.

- A reported cost above $10,000 for one request, or a record whose request id is not one the
  route check could have handed out, is refused and counted; the rest of its export is still
  charged. Running totals stop at the largest 64-bit count instead of overflowing, so no report
  can make an export fail forever.
- Charges are inserted in request id order, so overlapping exports cannot deadlock.
- Identity values that Postgres cannot store (a NUL character) or that are over 512 bytes make
  only that check refuse; if Postgres still refuses an audit batch for its data, the batch is
  written again record by record.
- The check reads the latest usage row that starts no later than now, so an instance whose clock
  runs ahead cannot hide the current period's spending. Custom periods are limited to 366 days.

- The overspend measurement was redone as described under [Overspend at a
  limit](#overspend-at-a-limit) so that it can fail.
- To support it, each check can store the snapshot of its budget read, and each charge batch can
  write one `charge_batches` row with its transaction id and one timestamp update. Both happen
  only when the prototype runs with `MEASURE_OVERSPEND=true`, which `run.sh` sets for the
  overspend runs alone.
- The prototype's own 250 ms check deadline was removed, together with machinery that tried to
  make the audit log end with a refusal when that deadline cut off an allow already queued. The
  audit record is now defined as the service's decision (see
  [What was built](#what-was-built)); a slow check is refused by the gateway's 300 ms timeout.

Three of these touch the path every check takes: the usage lookup has one more condition on the
index it already uses (and returns the snapshot only when measuring overspend), identity values get
a length and character check, and the service no longer cuts checks off at 250 ms. None adds a query
or a write, so they are not expected to change the throughput or latency numbers measurably; during
disk stalls, refusals now come from the gateway's timeout (at 300 ms) instead of the service (at 250
ms).

Other changes:

- The prototype answers `GET /ready` (port 9100) only once its schema is applied; the measurement
  setup waits for it before creating budgets.
- Budget anchors must be finite timestamps, and a budget row the code cannot read is skipped when
  charging (its owner's checks refuse) instead of failing everyone's charges.
- Answers without the echoed request id now count as failures in the restart verification
  (`answered_without_request_id`) instead of being dropped.
- An overspend run fails, rather than passes, whenever it cannot be judged (see
  [Overspend at a limit](#overspend-at-a-limit)), and whether a check saw the crossing charge is
  now tested exactly from its snapshot instead of from a window of times.
- The restart verification exits with an error on any answered request without a request id or
  an audit record, or on running totals that differ from their charges. Through the collector
  any uncharged answered request fails it; with reports sent directly, lost reports are allowed
  only if the cost counter exceeds the ledger by exactly their cost. It also requires that the
  measured run overlapped the outage (successes before the restart, at least one refusal during
  it, successes after it) and reconciles only the measured run, not the warm-up. The restart runs
  were measured again with the reconciliation and recovery checks; the overlap check was added
  afterwards and, applied to the saved results of all three pairs of restart runs, passes every
  one (at least 29,015 successes before, 1,338 refusals during, and 104,931 successes after).
- An overspend run also fails if the user's running total differs from the sum of their charge
  rows. The overspend runs above were not measured again for this: in every one of them the
  running total equalled the charged amount (one $0.001 charge per answered request).
- The collector has no `batch` processor (see [Setup](#setup)).
- `run.sh` verifies the agentgateway image's signature before starting (see
  [How to rerun](#how-to-rerun)).
- The load generator runs as the user who runs `run.sh`, so it can write keys and results on
  Linux, where a bind mount keeps the host's ownership. Checked by writing keys into a Docker
  volume owned by the host user (uid 550): as the image's own user (65534) the tool failed with
  "Permission denied"; as the host user it succeeded.

## Limits of these measurements

- One laptop, shared with other jobs, with every component (including Postgres and the load
  generator) on the same 8 virtual CPUs. Absolute numbers will differ on servers; the comparisons
  between configurations measured minutes apart are more reliable than any single number.
- One prototype instance. The prototype holds no state between requests, so more instances should
  share the load, but that was not measured.
- Only hourly and weekly budgets were exercised under load; day, month, and custom periods are
  covered by unit tests.
- The fake model answers instantly, so the throughput figures overstate what a real deployment
  sends through the checks; real model calls make the checks a smaller share of each request.
