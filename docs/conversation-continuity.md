# Conversation continuity

The same agent can participate in several Slack conversations while each room
keeps its audience. Main messages and threads need enough orientation to match
what users see in Slack. Direct messages and explicit mentions normally expect
a response; ambient group participation can remain selective.

## Ownership boundaries

| Component | Responsibility |
| --- | --- |
| Slack | Conversations, membership, messages, threads and platform permissions. |
| Slack adapter | Platform credentials, event ingestion, delivery, verified audiences and bounded source retrieval. |
| Agent | Individual identity, behavior, execution and authorized use of connected sources. |
| ACP | Work/session transport and standard MCP configuration. |
| Optional context contract | Surface-neutral retrieval and explicit audience grants; not a mandatory ACP extension. |
| Browser or Toad experience | Its own conversations and display, with optional authorized source sharing. |
| Future fleet interface | Discovery, management and observation through public interfaces; not a runtime dependency. |

The adapter does not read the agent's private database or native model sessions.
The agent does not read the adapter's database to acquire Slack context. Different
rooms retain independent sessions; context is retrieved when relevant.

## Delivery and orientation

Fresh Slack metadata distinguishes a one-to-one DM from a group DM. An explicit
mention or verified one-to-one DM overrides ambient speak/pass behavior. A stale
ambient pass gets one correction that forbids repeating completed work. An
explicit request for silence may still pass. Budgets, tool permission blocks,
errors and uncertain sends remain visible outcomes.

Orientation includes the current conversation and reply destination, participants,
recent parent messages, thread references, coverage and source links. For an older
thread, a bounded excerpt around the root includes its preceding question where
available. Prompts direct the agent to retrieve referenced context proactively.
Channel-level orientation also refreshes up to three recently active threads,
even when their roots have fallen out of the latest ten parent messages. The
connector uses timestamps from up to 120 locally observed replies as discovery
hints, plus recent parent metadata; it fetches the actual content from Slack.
Each thread window contains at most four replies, with a combined 6,000-character
text budget and source links. Each refresh has a two-second limit. Deleted or
unavailable replies are never replaced with cached text, and unavailable windows
are marked explicitly. These windows are not a complete thread archive; follow
source links or use the context tools for details. Thread-only grants do not gain
access to sibling windows. Status reports must consider these newer outcomes
before repeating an older pending-work summary.

Incoming messages and live context reads preserve Slack's text fallback and append
the rows of structured table blocks it omits. Other rich-text prose is not appended
again. Message text shares one 16,000-character response budget rather than an
additional per-message cutoff. Table values share that budget and truncation reporting; reads
and literal search retain the original message identity. Reading richer content
does not rewrite stored messages or schedule another turn for an old revision.

The adapter does not claim to know the user's viewport, selection, unread state
or unsent draft.

## Read-only source interfaces

When conversation context is enabled and the ACP peer advertises HTTP MCP, normal
session setup/load supplies a short-lived HTTP MCP descriptor. The adapter exposes
`slack_context_list`, `slack_context_read`, `slack_context_search` and
`slack_context_orientation` at
`/context/mcp`. These tools cannot post messages or change Slack configuration.
For top-level human turns, the latest grant also carries a wake-only window (at most one active per conversation, invalidated by configuration changes or revoked Slack membership) exposing only the idempotent out-of-band `wake({id, note})` tool after the 30-minute turn grant expires; all read/context/turn tools remain strictly bounded to the 30-minute window.
Generic ACP agents can use them without adopting Constellation Instance's management API.

The wake window lasts 7 days by default. For an agent whose conversations can
stay quiet longer, set `context.wake_ttl_days` in the connector configuration
(`adapter.json`, or `PUT /api/v1/config`) to a number of days, or to `0` for a
window that does not expire. Wake and follow-up turns never extend a window. A
configuration change invalidates existing grants, and a lapsed grant is not
revived, so the setting applies from each conversation's next human turn. A
durable window is still replaced by a newer turn and invalidated as described
above. Releases without this setting reject a configuration that contains it, so
remove it before rolling back.

An expired grant is refused with HTTP 401 and `detail.code` set to
`grant_expired`; other rejected tokens carry no code. The code applies to the
requested capability: after the turn window ends, a non-wake call can return
`grant_expired` while the same grant's wake window is still open. The code is
best-effort: once an expired grant has been cleaned up, its token is an ordinary
401.

For cross-experience retrieval, the optional `agent-instance.context/1` provider
uses `/context/v1/query`, authenticated with a dedicated token carrying `context`
access. Register provider `slack:<adapter-id>` in the agent's context registry.
The operations are `authorize`, `list`, `read`, `search` and `orientation`; outputs identify
the source, freshness and completeness. Listings and message windows are bounded;
this release does not promise exhaustive archive search or automatic pagination
through all history.

`search` matches case-insensitive literal text in one authorized conversation or
thread window. Supply `query` (1–200 characters), then follow `next_cursor` to
inspect another window. An empty result can still have a continuation. Matching
uses only the bounded text that `read` would return; coverage retains truncation,
the number of scanned messages, and the original message IDs and source links.
Conversation-root searches do not implicitly search thread replies. Search does
not alter the audience rules or invoke Slack's workspace-wide search API.

A source link is the address Slack itself gives for that conversation or message
(Copy link, `chat.getPermalink`):
`https://<workspace>.slack.com/archives/<conversation>/p<timestamp digits>`, with
`?thread_ts=<root>&cid=<conversation>` for a message in a thread. Slack opens that
form in the client a reader is using, and shows it as a message reference when it
is written into a message. The workspace address comes from `auth.test` at
startup and is kept with the installation's state. Until a start has recorded
it, links keep the web client's form,
`https://app.slack.com/client/<workspace ID>/<conversation>?message_ts=<timestamp>`.
Delivery receipts use the same links. Once the address is known, each prompt also
carries `links` for the conversation, its thread and the triggering message, and
tells the agent that Slack shows its reply as standard Markdown, so
`[words](address)` is a link.

Each prompt and the `context_tools_setup` activity record distinguish disabled
context, a peer without HTTP MCP, and a supplied descriptor. Supplying a descriptor
does not verify that the peer registered the tools or successfully authenticated
to the provider; that requires an actual tool result. A resumed session reports
the same distinction rather than assuming its old tools are still usable.

The optional ACP metadata `io.github.bkrabach.conversation` carries a provider ID
and temporary audience grant. It never includes Slack credentials or an adapter
administrator token. Constellation Instance validates that grant before exposing its own
cross-provider context tools. The agent adds those tools independently of which
native ACP client is attached, including Toad.

A trusted reachable HTTPS public URL and HTTP MCP support are required for these
context tools. Ordinary ACP work remains a separate capability; a source failure
must be reported as unavailable context rather than evidence of no history.

## Audience checks

Connection settings offer **Restrict thread grants to their originating thread**
(`context.thread_only_grants`). It defaults to false to preserve existing room
navigation. When enabled, a non-owner grant originating in a thread can read,
search, and orient only within that thread; parent-room and sibling-thread reads
are denied. Prompt orientation obeys the same boundary. Room-level grants retain
room access, and verified owner-private grants retain their existing shared
membership policy. `authorize` reports the effective `scope`.

- The configured owner Slack ID is an explicit identity link. Only a verified
  one-to-one DM from that user receives owner-private authority. Another person's
  DM and group DMs do not acquire it through a display name or channel-ID prefix.
- Owner retrieval requires current access for both the owner and bot. Another
  person's DM is excluded. With no owner link, the adapter can still supply a
  grant for the current room but cannot authorize owner-wide retrieval.
- A shared room's grant is restricted to that room, including its parent and
  threads. Private browser, Toad and DM content is unavailable in that audience.
- Slack metadata/membership is checked on retrieval. Unavailable permission
  evidence denies access. Grants are random, stored hashed, expire after thirty
  minutes and become invalid when the configuration revision changes.
- Constellation Instance binds resumed context to its recorded audience. A legacy session
  with no audience record is rebuilt from the authorized Slack projection. A
  private owner session cannot be reused as a group session.

These are API and working-context boundaries, not hostile-code isolation between
processes running as one OS account. Backend executables and their native tools
must be trusted or independently constrained. Revocation cannot erase text already
incorporated into a backend's working history.

## Verification

Deterministic tests cover room isolation, owner linking, group DMs, parent/thread
navigation, missing membership, expiry/revocation, resume and explicit silence.
The [opt-in continuity probe](continuity-check.md) can check a separately
configured installation. No private deployment transcript is included here.

## Interrupted work and reconnects

A new human message still invalidates the older turn's pending actions. When
that turn is superseded, a bounded handoff carries its original request, plan,
and observed tool lifecycle into the successor in the same room and endpoint.
The agent must reassess against the newest instruction: answer status questions
and continue authorized unfinished work, honor cancellation, and verify existing
artifacts before repeating effects. Tool lifecycle observations are not proof of
external completion. Edited/deleted sources and other endpoints are excluded.
Delivery receipts include the job's withholding reason, even without an outbox.

Work-status messages and their edits/deletions are control traffic. They do not
enter the transcript or invalidate active work. A bounded remembered identifier
set handles cleanup events that omit metadata.

After a verified Socket Mode connection, the connector checks up to 24 hours of
accessible top-level history since its last checkpoint for unseen human messages.
It reuses ordinary ingress, scope checks, coalescing and deduplication. It never
replays accepted, interrupted, completed or uncertain jobs. Pagination is bounded;
errors retain the checkpoint, rate limits delay retries, and a first installation
starts at the present. Known-thread replies are also recovered as described below;
this is not a complete Slack event archive.

When an endpoint advertises the optional context-snapshot version 1 extension,
the connector marks its repeated projection with a conversation-specific key and
retains each triggering message plus continuation/handoff state. The newest
projection replaces older projections only in the runtime's model view. Generic
ACP endpoints continue receiving ordinary text, and original history stays saved.

## Recovering after a connection outage

A verified reconnect reads up to 24 hours of missed human messages in allowed
conversations. It also reads replies to threads already recorded locally or
discovered in recovered parent messages, including roots older than the outage.
Replies keep their original thread. Accepted, interrupted, uncertain or completed
work is not replayed by history recovery. Rate limits and incomplete pagination
retain the checkpoint for retry. Each room is bounded to 500 known threads and
each history/thread read to ten pages. Capacity failures are reported in activity.

Slack does not provide an all-recent-thread-replies endpoint: a new reply on an
old root that this installation has never observed may remain undiscoverable.
This is bounded recovery, not a guarantee that every offline event is delivered.
See [Slack's thread history API](https://docs.slack.dev/reference/methods/conversations.replies/).

## Prompt projection composition

Context message excerpts include their Slack message ID, channel and source
revision. Within a prompt, an orientation excerpt whose ID, revision, actor and
text match the fuller `history` entry uses `text_in_history` to reference it.
Truncated excerpts can reference a matching full prefix; changed, unverified or
deleted messages are never elided. Coverage and source links remain present.
This only changes prompt presentation, not durable messages or retrieval tools.

An Instance advertising `continuity.connectorProjectionVersion: 1` may receive
`_meta["com.microsoft.amplifier.conversation-projection"]` with `version: 1`,
`provider_id`, `conversation_id` and `thread_id` (null for the main conversation).
Slack supplies this only when its authorized orientation is present. Instance
validates the existing lease and exact binding before omitting its second
provider orientation fetch; its own memory, responsibilities and authorized
activity remain. Older endpoints receive the ordinary self-contained projection.
