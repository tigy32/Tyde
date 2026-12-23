# Subscription Capacity (Advisory)

Tyde shows the quota each backend reports for the account it is signed in to, so
a human or an orchestrator can avoid starting work on a near-exhausted
subscription.

**Capacity collection is read-only.** It never reroutes ordinary agent work or
falls back between backends, accounts, or models. It never makes a paid model
call or guesses a number. The separate opt-in usage-window wake-up feature
below can make one bounded maintenance call after a reset.

Collection is bounded and backend-native, and it does not require a
conversation. Every backend with a capacity source has an **out-of-band** one: a
short-lived provider process or connection that answers a read-only status call
and exits. The host polls those on its own schedule, so a backend nobody has
talked to still shows a real figure. No probe starts a model turn or spends
model tokens, every probe has a hard timeout, and a poll never overlaps another
for the same backend.

### Auto-start usage windows

Usage management has two independent, default-off settings:
`auto_start_short_windows` and `auto_start_weekly_windows`. Neither requires
enabling quota-based agent pausing.

The capacity poller owns an hourly wake-up pass. It waits a full hour on startup,
refreshes the enabled, installed supported backends, and selects at most one
eligible quota group. Weekly windows take priority; other groups wait for later
hours. Normal 45-minute polling, minute-level pause/resume polling, passive
updates, startup probes, manual refreshes, and post-attempt refreshes never
send maintenance messages.

A fresh zero-usage reading must have an expired provider reset timestamp, or
follow a previously observed deadline that has elapsed. Zero alone, a missing
magnitude, stale readings, and a future deadline are not evidence to spend
quota. A future deadline may reflect normal activity whose usage rounds to
zero. A rejected or near-limit reported window blocks the backend; active or
queued ordinary work takes priority. Missed wake-ups are preferable to guesses.

The selected backend receives exactly `hi` in an isolated inference-only
conversation, using the same spawn machinery as naming and summaries. It gets
no project history, MCP servers, or allowed tools, and is never registered as a
visible agent or saved Tyde session. It has a 60-second startup/turn deadline,
bounded output, and bounded shutdown, with no follow-ups or fallback. Provider
native history retention remains provider-owned, just as it is for naming.

`usage_wakeups.json`, beside the host settings store, is the spending guard.
The host-wide hourly claim and attempt are persisted before sending, under a
cross-process file lock. A failed, timed-out, or interrupted attempt remains
consumed. The ledger retains each bucket's attempted reset and a window-length
cooldown, so unchanged 0% reports, repeated ticks, clock rollback, toggle
changes, and restarts cannot keep sending `hi`. Malformed/unwritable state
fails closed. There are no automatic retries. One message can consume the
attempts for several overlapping windows, including a disabled short window
incidentally started by an enabled weekly window.

The limit is one attempt per rolling hour across the entire host, not one per
backend. Separate data directories/machines do not coordinate: enable this on
only one host per provider account. The ledger keys providers and vendor bucket
IDs rather than guessing account identity; changing login cannot bypass the
host-wide spending guard. Logs distinguish reservation, completion, and failure;
a completed response is not a claim that the timer start was confirmed. A
read-only refresh updates the normal Usage display afterward.

Supported targets:

- Claude: five-hour and weekly account windows, plus model windows recognized
  by the backend's model catalog (including Sonnet, Opus, and Fable).
  Account-wide wake-ups use Haiku; model windows use that model. Unknown model
  buckets and overage buckets are not guessed.
- Codex: primary/secondary windows classified by reported duration; credits are
  excluded. The backend's normal model is retained.
- Antigravity: Gemini and third-party quota groups are separate. Gemini uses
  its existing low-cost Gemini model; third-party uses the known Sonnet model.
  Only recognized `gemini-` and `3p-` bucket IDs are eligible.
- Grok: reported weekly billing windows, retaining the backend's normal model.
  Monthly/unknown periods and unreported short windows are not eligible.
- Kiro, Hermes, and OpenCode: no automatic wake-ups without suitable reported
  short/weekly quota windows.

Server protocol simulations cover actual hidden mock launches, exact `hi`
input, isolation, hourly limits across providers, persistent deduplication,
failures, concurrent ticks, and provider/group selection. The opt-in real
`real_inference_only_usage_wakeup` case exercises the inference-only message,
tool-free response, clean shutdown, and real capacity reads on every backend
with out-of-band capacity. It does not manufacture a reset or spend down an
account to force one, and must be separately approved before running.

The hourly-limit regression was demonstrated with the production ledger's
interval temporarily reduced to one minute: the real server launched two
hidden mock conversations within an hour, and the unchanged launch-count
assertion failed (2 versus 1). The production interval is one hour.

---

## 1. The two rules everything else follows from

**Vendor buckets are not comparable, so they are never merged.** A Codex
`primary` rolling window is not a Claude `five_hour` window. Credits are not a
percentage at all. There is no averaged score, no summed total, no single
"capacity" number anywhere in the system — `CapacityBucketId` is vendor-tagged
specifically to make cross-vendor bucket identity *unrepresentable*.

**Capacity is not token usage.** Tyde's own `TaskTokenUsage*` rollups measure
*this task*. Subscription capacity measures *your account*. They are not
summable, and token usage is **never** an input to capacity — not as a source,
not as a fallback, not as an estimate, nowhere. The token-usage popup renders
both, in separate labelled regions, precisely so the layout cannot invite the
arithmetic.

---

## 2. Where the data comes from

| Backend | Source | Out-of-band probe | Coverage |
|---|---|---|---|
| **Claude** | `get_usage` control request, with `rate_limit_event` as an early fallback | short-lived CLI in stream-json control mode | `AllVendorBuckets` |
| **Codex** | `account/read` + `account/rateLimits/read` | short-lived app-server | `AllVendorBuckets` |
| **Kiro** | `kiro-cli-chat chat --agent-engine v1 --no-interactive /usage` | the command itself | `RepresentativeBucketOnly` |
| **Antigravity** | `agy -p /usage` | the command itself | `AllVendorBuckets` |
| **IBM Bob** | Bob Shell `/status` monthly budget and usage | short-lived interactive CLI in a Tyde-owned directory | `RepresentativeBucketOnly` |
| **Grok** | `_x.ai/billing` ACP extension | ephemeral admin ACP connection | `RepresentativeBucketOnly` |
| Hermes, Opencode, custom ACP agents, Tycode | — | — | `Unsupported { BackendHasNoCapacitySource }` |

Every probe relies on the provider's own existing login; Tyde does not open
credential files or copy credentials onto the wire. When a live session happens
to be running, its already-open channel is still used — the poll is the floor,
not the only path.

`_x.ai/billing` takes no `sessionId`, unlike `_x.ai/session/usage`: it is a
connection-scoped account read, which is what makes an ephemeral connection
sufficient. Grok's ephemeral connection is an admin session, and admin sessions
are excluded from `session/list`, so the probe never appears as a conversation.

On Grok CLI 1.0.41 we observed an active weekly `currentPeriod` and
`isUnifiedBillingUser: true`, without `creditUsagePercent`, `used` or
`monthlyLimit`. The same account’s credits protobuf confirmed that active
period with an omitted zero-valued percentage. Tyde decodes the omitted
scalar only for that unified, active weekly/monthly shape; it never uses
the prepaid wallet to infer subscription usage.

**Which backends can be polled is a declared capability**, not a hardcoded list.
`BackendCapability::OutOfBandCapacity` (which requires `CapacityTelemetry`) is
what the poller, the seeded initial state, and
`BackendCapacitySnapshot::refreshable` all read. A backend that gains or loses an
out-of-band source changes one declaration and everything follows.

### Coverage is load-bearing, not a footnote

Coverage depends on the *source*, not only on the vendor, and Claude is the
reason it exists. Its passive `rate_limit_event` reports the binding limit and any vendor-provided
`unifiedWindows` — the other limits still exist, and their utilization
is *unknown, not zero*, so that path is `RepresentativeBucketOnly`. Its
`get_usage` control read returns the complete `limits` array and is
`AllVendorBuckets`. Since the host polls `get_usage`, the complete report is now
the normal case for interactive OAuth. With a setup token, normal turns
provide the usage windows. Explicit refresh runs one tool-free, nonpersistent
Haiku turn. Automatic polling never starts that turn or re-dates its reading.

`unifiedWindows` lists every account-wide rolling window. Some plans have no
five-hour window, so when the list is present the adapter names the missing
window in `CapacityReport::retired_buckets` and the host drops it. A bucket that
is merely omitted is still unknown and is kept.

Without `CapacityCoverage` on the wire a one-bucket report and a complete one
would render identically, and a user looking at a healthy row would have no way
to know a *different* limit sits at 98%. Grok reports one subscription period
and stays `RepresentativeBucketOnly`.

So **every UI surface renders coverage as text** — Settings and the
popup. Capacity has no MCP or agent-control exposure in this phase.
It is never a tooltip and never hover-only.

### Unit scales differ between vendors

Claude's `utilization` is a **fraction 0..1**. Codex's `usedPercent` is already
**0..100**, and Kiro prints a percent beside its credit totals. The backend
adapters convert these to a single 0..=100 scale exactly
once, at the boundary. This is a lossless unit conversion, not a semantic
normalization — and getting it wrong ships a 100×-off bar, so it is pinned by
tests on both the server and the UI side.

Kiro's typed `CreditUsage` measure also preserves the exact `used` and `limit`
values (`25.13 of 50`, for example). Its reset is date-only with no timezone, so
Tyde leaves `CapacityReset` as `NotReported` instead of inventing an instant.

### Provenance is per value, not per measure

`CapacityMeasure::UsedPercent` carries two numbers and they do **not** have the
same origin:

- **`used_percent` is always the vendor's own magnitude.** Claude reports it as a
  0..1 fraction and the adapter multiplies by 100. That is a *unit conversion*,
  not a derivation. Captioning the vendor's own percentage as "derived" is a lie
  about where the number came from, and the UI must never do it.
- **`remaining_percent` is Tyde's complement** (`100 - used`) unless the vendor
  supplies it directly. It is the **only** derived value anywhere in the model.

`ValueProvenance.vendor_reported` is the wire-compatible provenance flag for
`used_percent`. The protocol's
`used_percent_provenance()` and `remaining_percent_provenance()` identify the
two values independently: vendor-reported used and derived-complement remaining.

**UIs must call those two helpers and must not read `vendor_reported`
themselves.** The flag answers exactly one question — where the *used* figure
came from — and there are two symmetric ways to get this wrong, both of which
have already been shipped once and caught in review:

- Captioning the **used** figure as derived (attributing the vendor's own number
  to Tyde).
- Reinterpreting `vendor_reported` as the **remaining** figure's provenance
  (attributing Tyde's arithmetic to the vendor). `remaining_percent_provenance()`
  is `DerivedComplement` *always*; there is no input under which it is not.

### Vendor labels and bucket identity

The server derives `bucket.label` from the vendor's own naming rule:

| Claude `rateLimitType` | Server label |
|---|---|
| `five_hour` | "session limit" |
| `seven_day` | **"weekly limit"** |
| `seven_day_overage_included` | **"Fable 5 limit"** |
| `seven_day_opus` | "Opus limit" |
| `seven_day_sonnet` | "Sonnet limit" |
| `overage` | "overage limit" |

Codex labels are built the same way, from the vendor's own `limitName`:
`"{limitName} primary limit"` and `"{limitName} secondary limit"` (e.g.
`"subscription primary limit"`), plus `"credits"`.

Every label above is **distinct** — `seven_day` and `seven_day_overage_included`
no longer collide. Every surface nonetheless renders the vendor's own bucket type
alongside the label (`claude seven_day`, `claude seven_day_overage_included`,
`codex primary`, …), spelled exactly as the vendor spells it. The type is the
durable identity: it stays correct if a vendor's naming changes again, and it is
what keeps a Codex `primary` from reading as a Claude `five_hour`.

Three rules follow, all enforced in code:

- **Never invent a label.** The server's label is the authority; if it were ever
  absent, the UI falls back to the vendor bucket type, not to a made-up name. No
  model-family, plan-specific, or `limitName`-derived label is hardcoded in the
  frontend — including "weekly limit" and "Fable 5 limit", which the frontend
  only ever echoes.
- **Never derive the bucket type from `Debug`.** That prints
  `sevendayoverageincluded` — a name the vendor does not use.
- **Never treat a label as an identity.** Compare `CapacityBucketId`, never the
  display string.

### What Claude does and does not report

Worth stating because it is easy to assume otherwise, and because UI fixtures
must not invent it. Claude's **passive** path emits no scope, no window, no plan
label, and always a vendor status. Claude's **`get_usage`** path emits
`Account` scope, rolling windows, a plan label taken from the vendor's own
`subscription_type`, and no status. The two are different shapes from the same
backend, which is why fixtures must say which source they model. Codex
emits rolling windows on its two percentage buckets, **never** a status, and a
credits bucket with no window or reset. Codex's window buckets are scoped
`Individual` when the vendor sets `individualLimit`, and `Account` otherwise; the
credits bucket takes its scope from `rateLimitReachedType`, which reports a
workspace or organization condition when there is one and `NotReported`
otherwise.

The adapters mark a directly printed percentage as vendor-reported. If a source
reports only exact totals, the percentage may instead be derived from those
totals and is marked accordingly.

### Not sources — and why

- **`~/.claude/stats-cache.json`** — local *token* history. Inferring quota from
  token usage is the thing this feature must never do.
- **`~/.claude/policy-limits.json`** — enterprise policy, not quota, despite the
  name.
- **Codex `account/usage/read`** — experimental, returns token counts, not quota.
- **`anthropic-ratelimit-unified-*` headers** — land inside the Claude Code
  process; Tyde runs it as a subprocess and never sees them. (`rate_limit_event`
  is Claude's own forwarding of this data, including its reported windows.)
- **`~/.claude/.credentials.json` for the plan label** — a secret-bearing file
  Tyde has never opened (and on some installs the data is in the Keychain
  instead, so a file read would be silently machine-dependent). Unnecessary
  anyway: `get_usage` reports `subscription_type` directly.
- **ACP `/usage`** — Kiro's ACP implementation reduces the response to a plan
  name and bucket count, discarding the numeric values. The V1 non-interactive
  CLI command is therefore the numeric source.

---

## 3. The state model

Six states, no more (`BackendCapacityState` in `protocol/src/types.rs`):

| State | Meaning |
|---|---|
| `Known` | Supported data retrieved and understood. |
| `Stale` | Last known report, past its freshness threshold **or kept alive through a failed refresh**. **The report is carried** — a stale number with an explicit stale marker beats no number, provided the UI says so. `last_error` says which of the two it is. |
| `Unavailable` | Supported source, no usable data right now. |
| `Unsupported` | This backend/version/account exposes no capacity source at all. |
| `AuthError` | Local credentials cannot authorize the status source. |
| `RateLimited` | The status source itself refused collection. |

"No data yet" is **not** a seventh state. It is
`Unavailable { AwaitingFirstReport }` — a typed *reason*, distinct from a
transport failure. It is **not zero usage and not "OK"**. It means neither
vendor has reported anything since this host started. A received incomplete
Codex notification becomes `Unavailable { MalformedReport }`, never a partial
report or a false awaiting state.

`Unavailable { MalformedReport }` is the other honest refusal: a report that
failed validation is discarded whole. Its values are not partially trusted and
no figure is shown.

**`Stale` is the normal steady state, not an error.** An idle account's data
simply ages. That is designed for and labelled, not hidden.

### A failed reading does not erase a good one

When a poll fails over a report the host already holds, the snapshot degrades to
`Stale` carrying that report plus `last_error`, rather than being replaced by
`Unavailable`. Replacing it renders as "no capacity data" while the host still
knows a real, recent figure — the worst available answer.

Two details are load-bearing:

- **The stored `retrieved_at_ms` stays at the original collection time.** A
  backend failing every retry must report its true age, not reset to "just now"
  on each failure. Freshness is recomputed from that original instant.
- **`MalformedReport` is deliberately *not* absorbed.** Unreachable and timed-out
  mean no answer arrived, so the last good number is still the best available.
  Malformed means an answer arrived and could not be interpreted — evidence the
  source has changed under us. Keeping an older figure alive on top of that hides
  a real breakage behind something that still looks like a reading. `Unsupported`
  is likewise never absorbed: it is a real retraction of the source.

`Unsupported { BackendNotInstalled }` is separate from
`BackendHasNoCapacitySource`: a backend that reports quota when installed, but is
not installed here, has a source — there is just no account to read. A host that
is configured not to probe real backends claims neither, and leaves the honest
`AwaitingFirstReport`.

None of `Unavailable`, `Unsupported`, `Stale`, `AuthError`, or `RateLimited` may
ever render as "has capacity". A hidden row reads as "fine", and an empty
progress bar reads as "0% used" — both are the exact lie this feature exists to
prevent.

### Freshness is the server's verdict, and only the server's

`CapacityFreshness` is `Fresh { age_ms }` or `Stale { age_ms, threshold_ms }`,
with a **60-minute** threshold for every backend. Clients render it **verbatim**
and never run a clock against `retrieved_at_ms` to second-guess it. If they did,
desktop and mobile would disagree about the same snapshot and both could drift
from the server's verdict.

The host recomputes `age_ms` from `retrieved_at_ms` on every emit and replay.
The stored timer still owns the one-hour state transition, but a late subscriber
receives its truthful current age rather than a frozen zero.

So a client can receive three real freshness shapes, and both UIs are tested
against all three: a just-recorded `Fresh { age_ms: 0 }` ("reported just now"); a
**late-joining** subscriber's `Fresh { age_ms }` with a real age, which must
render that age and never "just now"; and a report past the threshold, emitted as
`Stale`, which keeps the last known figure and marks it.

---

## 4. Ownership and scoping

Capacity is a property of **(host, backend)** — never global, never per-agent.

There is a subtlety worth stating plainly: reports are collected through a
**per-agent process**, but describe **account-wide** state. So the host actor
stores the snapshot at (host, backend),
accepts reports from *any* agent's connection for that backend, and never keys
it by agent. Closing an agent does not clear the snapshot.

Capacity fans out on the owning host's stream only. It never crosses a host
boundary, never lands on an agent/project/terminal stream, and never enters
session artifacts. A remote host runs its own Claude/Codex install signed in to
its own vendor account, so its capacity is that host's alone.

The initial typed replay follows the canonical host bootstrap ordering. It is
released after the first routed client request when one arrives during bootstrap,
or after a bounded idle grace for an otherwise idle client, so a required browse
or terminal bootstrap cannot be interleaved behind capacity.

### The polling schedule

One task per installed pollable backend, so a slow or wedged provider delays only
its own next reading:

- **First poll shortly after startup**, staggered per backend by up to 4 seconds.
  Deliberately small — showing capacity without starting a conversation is the
  point, so the first reading must not sit behind interval-scale jitter.
- **Then every 45 minutes**, plus up to 10% deterministic jitter. Under the
  60-minute freshness threshold on purpose: a healthy backend refreshes before
  its snapshot ages out, instead of flickering between fresh and stale.
- **On failure, retry from 5 minutes**, doubling to at most the base interval.
- **Never two polls at once for one backend.** A manual refresh arriving while a
  poll is in flight coalesces into it rather than starting a second provider
  process, so repeated clicking cannot stack up work.
- **`Unsupported` is an answer, not a failure.** An account that cannot report
  quota gets a full interval, not the failure backoff — otherwise the host would
  respawn a provider process every few minutes to be told the same thing.
- **The loop holds a weak host handle** and stops when the host is dropped.
  A strong one would keep every host that ever started polling alive, still
  spawning provider processes for hosts nobody is using.
- **Every probe bounds its own exchange and then tears down regardless.** The
  timeout wraps the read, never the cleanup: a timeout that dropped the whole
  future would orphan the provider process, and a poll on a timer would
  accumulate those.

A host configured not to probe real backends (`skip_real_backend_probe`) does not
poll at all and claims nothing about what is installed.

`BackendCapacityRefresh` is the client's on-demand request. It is refused for a
backend with no out-of-band source rather than silently ignored.

### Nothing is persisted

Snapshots are memory-only and recollected after restart. A rehydrated snapshot
from a previous server lifetime would render as `Known` while being arbitrarily
old — precisely the "silently treated as healthy capacity" failure. Quota moves;
a stale-but-confident number is worse than an honest absence.

The frontends follow the same rule: `backend_capacity` is cleared on host
disconnect, and the server replays the current snapshot on the next subscribe.

---

## 5. Privacy

- **No secrets are read.** Not `.credentials.json`, not the Keychain, not
  Codex's `auth.json`. Codex's `planType` arrives inside the rate-limits payload
  — a plan tier, not an identity.
- **No raw vendor payloads leave the server.** The typed snapshot is the only
  thing on the wire. This also guarantees Claude's `@internal` Slack telemetry
  fields (`overagePeriodMonthly`, `overagePeriodChannel`) are dropped at the
  adapter and can never escape.
- **No account identifiers** anywhere — no `account_id`, `accountUuid`,
  `organizationUuid`, or email — in payloads, logs, or artifacts.
- **`CapacityErrorDetail.summary` is curated.** Vendor error text is logged
  server-side and never echoed verbatim to a UI, so a token or header cannot ride
  out inside an error string.
- **Vendor payloads are untrusted input.** Out-of-range percentages and bad
  timestamps become `Unavailable { MalformedReport }` — never a silent clamp,
  never a default.

---

## 6. What the UI must do

The frontends are a pure projection of the server snapshot. They keep no cache,
run no freshness timer, and infer nothing. The refresh button asks the *server*
to collect; a frontend never reads a provider itself.

**The refresh button is rendered only where `BackendCapacitySnapshot.refreshable`
is true.** That flag is the server's answer to "can this host collect for this
backend", and it depends on what is installed here — which a frontend cannot
know. A UI must never derive the affordance from the backend kind, or it will
offer a dead button on a host where that CLI is absent.

**Desktop** — `frontend/src/components/backend_capacity.rs`:

- `SubscriptionCapacitySection` (Settings → Usage) is the full authoritative
  view: every backend the host reports, **including the unsupported ones**; the
  state and its explanation; the mandatory coverage line; the plan label when
  reported (and "plan not reported by this source" when not); and one row per
  vendor bucket carrying its label, the vendor's bucket type, its measure with
  per-value provenance, its scope, its window, its reset, and its vendor status
  — each of which may honestly be "not reported".
- `TaskCapacityLimits` sits beside each backend's task rollup in the compact
  popup and expanded Overview. Account limits and task tokens have separate
  labelled regions; no quota value is derived from task tokens.

**Mobile** — `mobile-frontend/src/components/backend_capacity.rs`: the same
states, the same coverage caveat, the same absolute timestamps, the same error
states, in a stacked layout. There is no mobile-only capacity model and no
mobile-only freshness maths.

### Rendering rules

- **A progress bar is drawn only for a vendor-reported `used_percent`** on a
  `Known` or `Stale` report. Never for credits (a balance is not a percentage),
  never for a bucket the vendor acknowledged without a magnitude, and never for a
  state with no report — an empty bar reads as "0% used".
- **Used and remaining render only when the vendor reported a magnitude**, and
  each carries its own provenance, taken from `used_percent_provenance()` and
  `remaining_percent_provenance()` (§2). The vendor's used figure is never
  captioned as derived, and the remaining complement is never attributed to the
  vendor.
- **Every bucket renders the vendor's own type** next to the server's label. The
  labels are distinct today; the type is the durable identity, and it is what
  keeps a Codex `primary` from reading as a Claude `five_hour`. The frontend
  hardcodes no label of its own.
- **Task views show every reported non-balance bucket inline.** Each plain
  scope/window label is outside a short matte rounded track, its percentage is
  inside, and its reset is outside. Derived percentages remain labelled text,
  not authoritative bars. Model-family windows stay together; neither windows
  nor providers are combined. Freshness and representative-only coverage remain
  visible. Credit balances stay on the existing Settings surface.
- **Absolute time is authoritative**; relative durations ("resets in 2d 4h") are
  presentation only, derived from the server's absolute value, and always
  accompanied by the absolute time in the accessible text. A reset already in
  the past is stated as such — never a negative countdown, never clamped, never
  hidden. A missing reset is reported as missing and is **never** synthesized
  from the window duration (a rolling window's start is unknown).
- **Accessibility:** the bar is decorative (`role="img"`), and its `aria-label`
  carries the same sentence the text does — label, vendor bucket type, used % and
  its provenance, remaining % and its provenance, absolute reset, vendor status.
  Severity is never carried by colour alone. The coverage caveat is text, present
  in the accessible name.

---

## 7. Factual agent-control projection

The authenticated `tyde_list_launch_options` call projects a backend only when
Tyde holds an actual `CapacityReport` for it. The projection reuses the
canonical report, including factual buckets, coverage, source, and observation
time, and adds the host retrieval timestamp. Limits remain backend-scoped;
launch profiles map to that backend through the existing catalog rather than
duplicating quota per profile.

Known and retained stale reports use the same factual shape. The projection
does not expose or invent `Known`, `Stale`, `Unavailable`, `Unsupported`,
`AuthError`, or `RateLimited` classifications, health states, predictions, or
guesses. With no actual report, the backend is omitted. The agent bearer
credential is required so anonymous loopback callers cannot read account quota.

`tyde_spawn_agent` behavior is **unchanged**: no capacity input, no automatic
backend or model selection, no fallback, no downgrade, no reroute.

---

## 8. Explicitly not built

Stated plainly so none of it is mistaken for a gap to be quietly filled later.

- **Probes that cost tokens.** Every source above is a read-only status call. An
  opt-in "monitor limits" mode that spends quota to discover quota has no
  qualifying backend — every backend with a source already has a free one — and
  would contradict the rule that this feature never makes a paid model call.
- **A separate capacity MCP tool or routing policy.** See §7; list-options is a
  factual advisory projection only.
- **Claude capacity from `/api/oauth/usage`.** Out of scope — it is undocumented, would require Tyde to hold the user's OAuth token,
  and its `refreshOAuth: true` means a "status read" can *rotate stored
  credentials*.
- **Capacity before the first successful provider read** — represented as
  `AwaitingFirstReport`, never 0%.
- **Dollar amounts for Claude** — never reported by these sources.
- **Cross-vendor comparison, or any merged percentage.**
- **Org/workspace/seat disambiguation beyond what the vendor states** —
  `CapacityScope::NotReported` is a real, common, correct answer.
- **Any inference from token usage, local usage caches, plan names, or
  historical consumption.**
- **Automatic routing, fallback, model downgrade, or backend switching on
  capacity.** Not in this feature, at any layer, ever.


## Opt-in usage limit management

Host Settings → Usage → Quota management connects account capacity to agent
scheduling. Usage management and automatic compaction both default off. The
initial thresholds are 90% quota used and 60% context occupancy; each accepts
1–100%. These settings are independent of the model-based supervisor.

While enabled, capacity polling refreshes approximately once a minute. A fresh
reported bucket at or above the threshold pauses the host's agents on that
backend, interrupts active turns, and holds queued messages. Buckets remain
separate: percentages are never added or averaged. This is a conservative
backend-wide gate, including model-specific buckets reported by that backend.
Other backends continue normally. Reports can lag and already-running work or
compaction can consume quota, so the threshold is not a hard spending cap.

When enabled and context occupancy is known to exceed its threshold, automatic
compaction uses the existing context-compaction coordinator after the turn and
tools settle. It does not run a supervisor verdict. At 100% or without a fresh
quota reading, compaction waits for recovery rather than spending against an
exhausted account. A quota-rejected compaction with no observed session mutation
may retry once after a newer report confirms recovery. Other failures, uncertain
mutation, or a failed retry hold automatic continuation with an explanation.
Disabling usage management releases held work after any in-flight compaction
settles. Unknown context occupancy does not trigger compaction.

Resumption requires fresh usage strictly below 50% for every held bucket (or
below the configured pause percentage if it is lower), with no other bucket at
or above the pause threshold. A small dip below the pause percentage, or raising
that percentage, does not release an existing pause. Reset timestamps remain
informational: a sufficiently low corrected reading can restore capacity without
a new reset marker. A bucket the vendor's reading shows no longer exists
(`retired_buckets`) stops holding work. Missing buckets, unknown magnitudes, expired timestamps and unavailable readings alone never release
work. Both collection age and any supplied observation age must be at most two
minutes. A provider that silently returns cached data without observation
metadata cannot have its true observation age established by Tyde.

Capacity merges and publication are atomic so simultaneous partial readings
cannot overwrite one another's updates. Older observations from the same source
cannot replace a newer held observation or refresh its collection age. Pause and
release logs include the backend, threshold, report, triggering buckets and
continuation decision; raw incoming reports are retained at debug level. Pause notices identify the actual
triggering buckets and percentages rather than only repeating the threshold.

The server must remain running for the pause and continuation cycle; automatic
continuation state is not restored after a server restart. Queued messages use
the existing persisted queue.

Desktop and mobile chat distinguish waiting for quota, deferred compaction,
waiting for tools to settle, compacting, and failed recovery. The coordinator
finishes compaction before releasing queued work. Queued user work supersedes
supervisor nudges; otherwise repeated nudges coalesce into one continuation.
Supervision results arriving during a pause cannot start a competing recovery.
An empty queue with no interrupted turn reports that no continuation is pending.

Desktop and mobile chat display the pause. “Cancel continuation” cancels the
interrupted task's automatic follow-up; explicitly queued messages remain queued.
Idle agents do not receive unsolicited continuation prompts.

The server capacity tests exercise this policy through a running server and
protocol clients, including compaction, queue release and cancellation. Recovery
regressions failed before the fix waiting for a corrected 3% report to release
work and trying to send work against an old 98% observation. The concurrent
partial-report regression replayed an obsolete Fable value of 42% instead of the
new 21%. The delayed-observation regression showed an older 1% reading replacing
a newer 98% reading and dispatching held work. Browser tests cover the opt-in
controls, recovery explanation and cancellation from an idle composer.

The September 20 quota-recovery regressions failed against the previous policy:
the real-server flow dispatched held work at 89% after pausing at 98%, and a
quota-rejected compaction never entered deferred recovery. The previous test
expecting a raised pause threshold to release 95% usage was updated for the
explicit below-50% recovery contract; it now verifies that raising the threshold
keeps work held and a 49% reading releases it exactly once.

## Task usage scope and timing

The task scope is the current root agent and its descendants, including closed
children. It is not a feature identity, work item, or a manager's lifetime
allocated to a feature. Each agent contributes its own usage once; inclusive
provider child totals and inherited fork context are not additional own usage.
The latest observed model is labelled as such, not used to invent historical
per-model allocations. Reported zero and missing usage remain different states.
Cached tokens are an input subset; reasoning tokens are an output subset.

The status-bar summary retains input/cache, output/reasoning, agent count and
partial coverage. Its popup is one dense flat backend list with account limits
inline beside each backend's task tokens. Limits retain their family, window,
reset, freshness, provenance and bucket coverage. Only authoritative reported
utilization receives a percent track; derived and unreported readings remain
plain labelled values. Credit balances and sign-in links do not belong here.

Expand opens Overview, Time breakdown and Agents. Overview uses the same server
backend rollups and capacity primitives; Agents supports search, backend filters,
tree/flat views and own-usage drilldown. Navigation is bound to the source host
and exact agent/session, not a name match. Closed context can be resumed only
when its saved context and owning parent are available. Removing saved chat
context disables navigation without erasing already observed task accounting.
The expanded view supports tab keys, heading focus, Escape and back/close without
trapping focus or stealing focus on outside dismissal.

### Observed timing, not inferred performance

The server observes typed live tool requests, completions and cancellations with
monotonic elapsed time. The retained span range includes possible unobserved
gaps. Summed parallel classified tool round-trips are not wall-clock duration,
model compute or actual process lifetime. Typed child waits carry causal target
IDs and are excluded from the tool sum; child work is not added to parent wait
time. Commands are runs, not agents. An exact `./dev.sh check` request receives a
check-run label. Opaque calls, including unclassified command-wait interactions,
are shown separately and do not create additional command executions.

Each agent also has a server-owned exclusive wall-clock account
(`AgentTimeAccount`). Phase edges are stamped where `AgentStatusHandle` applies
`TypingStatusChanged`, activity and queue state, and the actor's live tool
stream: Starting, then while working the highest of dependency wait, foreground
command, other foreground tool, else model response; otherwise waiting on the
user, queued, idle or not running. Background tools are not foreground work,
and an idle edge retires any foreground tool its turn left unfinished.
Model response is observable latency between tool results and the next request
or turn end — network, provider queueing, streaming and harness time included —
not provider-internal compute. Every moment is counted once, so totals equal
the observed interval. The task interval is the root account's wall clock;
summed agent time across accounts is labelled separately and may exceed it.
Growing open time alone is re-sent only while an agent is working or waiting,
once its youngest such phase has grown by a tenth and at least a second
later; a resting task's growing idle time arrives with its next change.
Accounts persist on resting edges, close and graceful restart (the downtime is
not running). After a crash the last durable open phase is interrupted and the
gap is unobserved. Each agent retains 256 phases and each task payload at most
2048; older boundaries are compacted, counted, and kept in the totals. Records
without an account show only their spans; nothing is reconstructed from
transcripts or inferred from gaps.

Process lifetime, provider-request round-trip, model compute and CPU have typed
unsupported states: existing source events do not attest those boundaries.
Background tool return is not process exit. Review state has round identities
but no typed terminal timestamp for a truthful review duration. That hook is
reserved for the separate review lifecycle item; no review core is changed.

Each agent retains 64 spans and each task payload at most 256, with explicit
dropped/omitted counts and bounded identifiers, command labels and causal links.
Aggregates cover retained observations, not lifetime coverage. Existing host
subscriptions carry changes; no transcript is re-read per timing update. Replay
is not new execution. Restored open spans become interrupted at the last durable
endpoint, never invented active downtime.

### Durable accounting and lifecycle

Canonical message accounting ownership is stored independently of chat-authority
markers. Resume hydrates own-session accounting before backend startup, then
projects canonical chat after AgentStart; provider history cannot duplicate it
or replace the required accounting source. Imported/unowned history remains
display-only. Storage migrates legacy own/inherited ownership once; the actor
never interprets historical event identities. Native request counters use typed
absolute checkpoints, including reported zero, not guessed message allocations.

Missing, damaged or unwritable journals durably mark accounting incomplete. New
turns and structurally intact replacement journals cannot certify lost history
complete. Coverage refreshes on accounting mutations independently of display
stats. Failure to save required coverage or native checkpoints stops the source
explicitly rather than certifying an older checkpoint complete.

SQLite task descriptors persist independently of resumable chat. Native relays
archive live own usage, lineage and bounded spans, including while their source
stream stays open. A hard restart marks those observations interrupted/partial.
Descriptors replace prior descriptors for the same session across close/resume
cycles. Close and graceful restart consume the actor's settled final checkpoint;
a missing checkpoint or failed required commit is an explicit failure, not an
empty replacement or a successful restart acknowledgement. Storage recovery
allows an explicit retry.

Close preparation reserves subtree admission before storage and stays reversible
until settled-marker cleanup succeeds. Resume, marker withdrawal and deletion
use host-owned completion reservations, not session mutexes held across awaits.
Actual live/in-flight ownership prevents deletion; retained restoration intent
alone does not. Native relay activation follows its required session-row commit.

### Validation boundaries

The protocol sim flow exercises live rollups, missing/zero counts, closed and
native descendants, close/resume deduplication, faulted accounting writes,
restart/replay, timing overlap, cancellation and retention. Injected clock ticks
control timing assertions; completion events and explicit gates synchronize work.
The real-DOM flow covers 87 agents across eight backends, limits/grouping, live
updates, navigation, tab/focus behavior and viewport/tree geometry. The new
backend-grouping assertion failed against the former agent-row popup; disabling
live timing observation failed the overlap flow with zero rather than two spans.

Collateral gate fixes retain launcher isolation assertions without the obsolete
106-second cutoff sleep, and allocate mobile browser tests a per-run loopback
port rather than sharing port 4173 with other workbenches. These do not change
process-launcher primitives or the mobile settings product UI.

### Associated analyzer accounting

Task totals retain the server's explicitly associated self-improvement analyzer
batches. Backend rows include each attached batch once under its reported
backend, including backends with no task agent. Analyzer batches are labelled
separately, never counted as agents or assigned historical model allocations.
A batch shared by multiple source roots is not apportioned between tasks. Agent
rows remain own usage only; analyzer timing remains explicitly unobserved.
If analyzer accounting cannot be read, the task total remains explicitly partial
without guessing which backend supplied the missing usage.

Simultaneously open cards of one saved session cannot independently attribute
shared history or concurrent requests. Those cards remain usable, but task
accounting reports `SharedSessionAccounting` as unavailable, never as zero or
as two copies of the same tokens. The session's ownership conflict is durable:
closing a card or restarting cannot restore certainty about that history.
Its shared timing history is likewise unobserved. A new session has an
independent accounting source; no historical allocation is guessed.
