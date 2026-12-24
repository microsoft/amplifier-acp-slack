# Public speech, activity and source continuity

The shared [interaction agreement](https://github.com/microsoft/amplifier-constellation/blob/main/contracts/interaction.md)
owns the meaning of public speech and delivery. This document describes its
Slack placement and optional attention integration. [Work status](work-status.md)
owns temporary indicators and their cleanup.

## Public speech

Thinking and tool activity are temporary status indicators. Completed public commentary
is a new, permanent Slack message, so people and other agents can reply between
contributions. Spoken messages are never edited into later answers. Explicit corrections
are new messages.

When an agent negotiates the shared ACP message-completion capability, commentary can be
delivered before its turn ends. Without that capability, explicitly identified
commentary waits for a successful turn result. Plain ACP and opaque agents still work; a
pause in text or an unfinished draft is not assumed to be a message boundary. Private
thought chunks are never published. Final-answer selection remains separate from
commentary.

A durable per-message delivery record prevents automatic replay after uncertain sends.
Confirmed Slack events or history can settle a missing receipt. Commentary and the final
answer share the turn’s existing reply allowance. The status API exposes `public_speech`
delivery counts, and Activity records bounded delivery receipts without duplicating
message contents.

## Optional shared attention

When an ACP endpoint advertises enabled `com.microsoft.amplifier.attention` v1,
ambient group events use its `_amplifier/attention` method after session setup.
The connector supplies bounded public channel/thread facts and the original Slack
timestamp. It checks the source again before attaching the returned one-use offer
to `session/prompt`. Instance owns the evaluator and budgets; no decision provider,
credential or evaluator executable is configured in this adapter. A hold creates
no prompt; an offer skips the legacy LLM participation preflight. The agent still
may return pass. Ordinary ACP endpoints retain the existing bounded preflight;
DMs, accepted-work continuation and explicit mentions-only installations retain
their existing behavior. Do not run the superseded adapter-owned helper alongside
this path. Source changes, permission checks and delivery receipts still apply.

ACP chunks reach this adapter as they arrive. Ordinary group final-response
output is buffered until its speak/pass decision, so private drafts and pass
envelopes do not leak into Slack. Completed commentary follows the separate
public-speech path above, including delivery before turn end when negotiated.
Work/tool progress uses separate activity indicators. Attention admission does
not itself turn a draft into completed speech.

## Source continuity

When the Instance advertises source-delivery v1, active updates and attention
use the same source ID, revision and original timestamp. The Instance's verified
delivery facts inform its social judgment. They do not grant task authority,
prove completion or automatically suppress another reply. An ordinary ACP agent
without this capability retains the existing input path.

See the [work continuity agreement](https://github.com/microsoft/amplifier-constellation/blob/main/contracts/work-continuity.md).

## Inspect an original submission

`POST /api/v1/submissions/inspect` uses the existing management `observe` scope.
Supply `{"sources":[{"team":"T…","channel":"C…","thread":"","ts":"…","revision":"…","sender":"U…"}]}`
with 1–16 exact Slack references. It searches retained jobs, including settled
records outside the recent prompt projection. Current configured team/channel
access and every supplied source field must match. Missing or mismatched records
return `unknown` without text. Each attempt separates processing, actual outbox
publication (including uncertain/multipart sends), and any last observed Instance
receipt. Inspection is local and read-only; it never prompts, resends or creates work.

When an endpoint advertises the existing Instance source-delivery profile with
`ordinaryPrompts`, `promptRetry: inspectOnly` and `workReferences`, actual response prompts carry the original
source revision/time and stable job input ID. The existing Conversation grant
establishes the actor and audience when enabled; context-off snapshots explicitly
report `audience_binding: unavailable`. Quiet participation checks and scheduled work
continuations do not redeliver the original source. The connector retains a
bounded receipt snapshot on its existing job after a terminal response; a lost
transport remains unknown. Multiple work references are preserved, including
`proposed` records that are not accepted work. Snapshots expose their observation
time and do not claim current work state. A retained `receipt_query` supplies
the exact existing host method and source/session arguments for authorized
inspection, never replay. Old jobs without a snapshot stay unknown;
unadvertised endpoints stay ordinary ACP and report unsupported linkage.

The profile's authoritative shape and retention limits belong to
[Instance's harness interface](https://github.com/microsoft/amplifier-constellation-instance/blob/main/docs/harness.md).
A terminal response, a published Slack message and completed work remain separate
under the umbrella [work-continuity agreement](https://github.com/microsoft/amplifier-constellation/blob/main/contracts/work-continuity.md).

## Inspect prospective ACP tool observations

`POST /api/v1/submissions/tools/inspect` is a read-only management operation,
advertised in the descriptor operations and OpenAPI. It uses the existing
management `observe` credential, which authorizes local records of the configured
connection. **This is not same-audience ACP authorization.** Knowing a source
tuple or session ID is a selector, not a grant. The endpoint does not issue,
refresh, replace or bypass an ACP conversation grant. Observe credentials can
now read retained tool/server names as well as call IDs and statuses within this
configured-connection scope. Names and IDs are chosen by the selected endpoint;
bounded machine-token validation does not guarantee they contain no sensitive
data. Treat this management role and its retained observations accordingly.

The request has exactly one required `source` with the six fields used above,
required `session_id`, required `limit` (1–100 records), and optional integer
`cursor` (zero initially). Unknown fields and invalid selectors are rejected.
Every read checks the current configured team/channel scope and the exact source,
context and session. A nonzero cursor must itself belong to that same retained
source/session; an expired or mismatched cursor requires a restart with zero.
The service returns at most `limit` items and a `next_cursor` or null. Pages are
a current projection, not a snapshot: restart at zero to refresh updates to
previously paged calls. Empty pages mean unknown, not "no tools ran."
Each cursor admission and page read shares one database read transaction, so
retention cannot remove a cursor between admission and that page's snapshot.
Invalid selectors/expired cursors return 400; storage errors return a safe 500
with `coverage: unknown` and `storage_failure: true`, never raw database details.

Each prompt has a `kind: prompt` record, even if no tool notification arrived.
Tool records (`kind: tool_call`) repeat their attempt metadata and contain only:

- bounded machine-token ACP `call_id`, plus the endpoint's optional status enum
  (`pending`, `in_progress`, `completed`, `failed`);
- optional strictly validated structured identity under the advertised profile
  below, and `dispatched_seen` (whether `in_progress` was observed);
- local observation timestamps for the initial `tool_call` notification and
  terminal status, if each was seen, with explicit missing-start/terminal flags;
- job, context, exact session, prompt request ID and an endpoint digest, never
  its command, environment or credentials;
- prompt transport state/time and coverage flags for malformed/oversize updates,
  retention truncation and ledger write errors.

Every attempt also records connector control-flow `origin` (`source_prompt`,
`direct_retry`, `continuation`, `agent_wake`, or `unknown`), its ambient flag,
and whether the configured local huddle records identify its exact conversation
as a huddle (null if unavailable). Scheduled continuations and wakes can copy an
old human trigger: their source tuple is a historical linkage, **not a new human
request**. A source prompt may itself be bot-originated; origin is not human
identity proof. Reconsideration prompts have separate attempts. Ambient and
huddle flags are independent of origin.

`status_source: acp_endpoint` identifies the boundary of this evidence.
Standard ACP alone supplies no structured tool identity. If this selected
transport's initialize result advertises
`agentCapabilities._meta["com.microsoft.amplifier.tool"] = {"version":1}`,
the first live `tool_call` may supply the same namespace in `_meta`:
`{"version":1,"kind":"builtin","name":"clock"}` or
`{"version":1,"kind":"mcp","server":"sensors","name":"observe"}`.
Only these exact fields are accepted. Names, server and call IDs are machine
tokens of 1–128 ASCII alphanumeric or underscore, hyphen, period or colon characters.
Only retained call ID/status/kind and the dedicated identity fields are validated
for size, type and allowed values; arbitrary discarded content is not serialized,
cloned or subjected to an evidence-layer update-size limit. Large tool output
therefore does not erase valid metadata. The transport's separate framing limits
still apply. Unsupported, missing or invalid identities remain unknown. No later
announcement can upgrade an initially unknown identity. Conflicting or invalid
subsequent identity clears it permanently; omitted metadata on ordinary terminal
updates is expected and preserves the initial binding.
An initial call with omitted status defaults to pending, as specified by ACP;
an omitted status on a later update leaves the current status unchanged.

Each call has a permanent `conflict` flag. Conflicting terminal statuses in
either order, reusing a terminal call ID for another initial announcement, or
conflicting identity makes the record non-proving: identity and status become
null, and no later notification can restore them. Observation timestamps and
previously seen dispatch are not erased, but cannot prove a successful result.
The attempt's malformed flag also records this condition.

The profile's producer contract defines identity from its resolved tool registry,
not model arguments. A retained identity reports
`identity_coverage: advertised_endpoint_registry_v1`; this remains the selected
endpoint's claim, not independent trust in an arbitrary peer. Otherwise the
identity is null with an explicit unknown/unsupported reason. Titles, `toolName`,
arbitrary `_meta`, raw input/output, arguments, content, reasoning and raw errors
are never projected or persisted. Identity is never inferred from display text.
Synthetic ACP `kind: think` calls retain only bounded `kind: non_tool` markers
with a null tool projection and cannot supply external-tool identity proof.
Invalid first sightings may retain bounded `kind: invalid_update` markers with a
null tool projection, so later metadata cannot rehabilitate an invalid identity.

`dispatched_seen: true` means an endpoint `in_progress` status was seen, not
independently proven dispatch. Its source is `acp_endpoint_in_progress`.
An initial pending announcement followed by failed (for example a denied call)
does not imply dispatch. Initial `started_observed_at` is the announcement time,
not the action's start. Missing dispatch updates remain unknown.

There is no separate negotiated semantic outcome contract: `tool_success` stays
`unknown`, including for `completed` and `failed`. For example, the inspected
native runtime maps completed to an `Ok` result with neither `isError: true` nor
`success: false`; failed also covers rejected/failed paths. That is a producer
implementation interpretation, not a generic domain-success guarantee and not
an excuse to parse `rawOutput` or infer completion of the user's objective.
Prompt `end_turn`, a tool's status and Slack publication are separate facts.

Capture starts only after an actual non-participation `session/prompt` is sent
and closes on its first terminal response. Session setup/load requests and their
ordinary replay processing happen outside this window, as do participation
decisions and source-receipt reads. **Queued/delayed same-session notifications
can still arrive inside a later window:** ACP does not independently correlate
these updates to a specific prompt. The connector cannot exclude that case or
upgrade the window relationship to independently proven fresh named-tool work.
Updates processed after a prompt terminal are not captured for that prompt.
A retry that actually sends a new response prompt gets a separate
attempt; the reader never sends a prompt. Source linkage identifies the
originating job, not an exclusive causal source after in-flight steering.
ACP updates lack per-call source/request correlation; the recorded relationship
is the exact-session active-prompt observation window, not stronger proof.

The SQLite projection keeps at most 1,000 prompt attempts globally, with at most
100 calls per attempt (plus its prompt record), discarding the oldest attempts.
Call overflow and invalid/oversize retained fields leave explicit coverage flags.
Rows whose jobs are gone cannot be read. A crash leaves an open prompt and
unknown terminal; ordinary early exit/transport loss is explicitly unknown.
Persistence failure never stops or retries the actual work, and never establishes
full coverage. Each observation's call state and coverage updates share one
transaction. A failed write is flagged immediately and retried on subsequent
observation, finish and Drop, including early exits. If storage remains unwritable
even that flag cannot be durably established: open/absent/error coverage remains
unknown, never complete. Missing updates remain unknown even when no flag was set.
Evidence schema initialization is nonfatal to connector operation, uses complete
additive table definitions rather than check-then-ALTER, and does not migrate
unreleased experimental schemas. A failed/incompatible evidence store yields safe
storage failure on inspection instead of stopping actual connector work.
Retention is bounded independently of job lifetime; there is no historical
backfill or synthesis from messages, model claims or work reports.

For source fixtures, `tool_evidence::{initialize, Recorder, Inspect, inspect}`
is public. `Recorder::begin(&store, job_id, session_id, endpoint, &request_id)`
uses standard ACP with no optional identity assumed.
`Recorder::begin_with_init(&store, job_id, session_id, endpoint, &request_id, &init)`
also accepts the actual initialize result from that transport for profile
validation. These compatibility constructors leave origin unknown.
`Recorder::begin_with_context(&store, job_id, session_id, endpoint, &request_id, capture)`
accepts `CaptureContext { init, origin, ambient }`; the driver obtains it via
`CaptureContext::from_input(&init, input, ambient, direct_retry)` using actual
continuation/wake/retry control flow. All constructors must be called only after a real response prompt send; `observe(&update)` takes
the update object from an exact-session live notification; `finish(&response)`
takes its matching prompt response. Dropping an unfinished recorder preserves
unknown outcome. `Store::open` initializes the additive tables. These helpers do
not themselves authenticate HTTP callers; the management route does.
