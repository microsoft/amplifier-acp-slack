# Release notes

## 0.18.7

Expands 1:1 DM Slack approval cards to show bounded, redacted inline context for
non-MCP tools (via a strict target-metadata allowlist plus `locations` fallback),
nested MCP/tool object fields, and sanitized `url`/`uri` host+path values, and
retains the redacted DM summary on closed approval cards while preserving
shared-channel privacy and secret redaction. See
[release notes](docs/releases/0.18.7.md).

## 0.18.6

Adds optional `--tls` per-installation local CA & loopback HTTPS provisioning
for `native-setup`, offline `context.enabled = true` support with automatic
loopback `public_url` population on native installs, exclusive installation-CA
pinning in `local_api` and `native_update.py`, loopback HTTPS browser
first-account handoff, and credential-free headless `--no-browser` readiness
output. See [release notes](docs/releases/0.18.6.md).

## 0.18.5

Adds verified owner-DM cross-channel relay (`slack_post_channel`), consumer-grade
approval cards (horizontal action row, humanized titles, and redacted 1:1 DM
summaries), `slack.main_channel_replies` for non-huddle channels, ambient group
`pass` handling, headless restart resilience after `setup_complete`, typed Free
workspace CLI refusal diagnostics, out-of-band wake MCP support, and opt-in
native autostart & crash recovery. See [release notes](docs/releases/0.18.5.md).

## 0.18.4

New connector-managed HTTPS server certificates include the Authority Key
Identifier required by strict TLS clients such as Python 3.13. Existing
installations can renew their server certificate under the same CA.
See the [release notes](docs/releases/0.18.4.md) for the renewal procedure.

## 0.18.3

Read macOS native connector status from the service's own launchd properties,
without confusing nested resource-coalition fields with its state. The native
platform pin also carries the accepted Windows hostname and hidden utility
launch corrections. See [release notes](docs/releases/0.18.3.md) for scope.

## 0.18.2

Wait for readiness on the proved local HTTP connection before each management
request, preserving the same socket, credential checks and existing time limits.
See [release notes](docs/releases/0.18.2.md) for scope.

## 0.18.1

Keep native guided-setup hook paths independent of spaces and shell characters
in the installation's home. Preserve the explicit Linux PAM route and existing
authorization, deadlines and unknown outcomes. Also includes the accepted named
attachment and owner-message eligibility corrections. See
[release notes](docs/releases/0.18.1.md) for qualification scope.

## 0.17.8

Close a withdrawn approval card when the connected agent cancels that exact request, without ending the conversation or affecting another pending request. Late clicks cannot approve the withdrawn request; decisions already recorded remain intact. See [release notes](docs/releases/0.17.8.md).

## 0.17.7

Show remembered allow and deny choices in Slack when the connected agent offers them. Decisions remain bound to the original request and person; the agent owns remembered rules and their revocation. The existing automatic-approval setting continues to choose only a single-request allow option. See [release notes](docs/releases/0.17.7.md).

## 0.17.6

Bind setup to the intended Slack workspace, explain channel invitations, and improve terminal status, API errors and image synchronization. New Linux source services restart after outside termination; existing units require the documented policy change. See [release notes](docs/releases/0.17.6.md).

## 0.17.4

Inspect exact original Slack submissions and retained Instance work references without resending input. Existing sessions, work and delivery evidence are preserved. See [release notes](docs/releases/0.17.4.md).

## 0.17.1

Native downloads include a private setup runtime and a first-account browser flow for Windows, Mac and Linux. Independent native installations can check published bundles and restore their previous executable without rewinding credentials or conversation state. Existing Linux PAM/HTTPS and enrolled update ownership remain unchanged. See [native installation](docs/native-installation.md).

## 0.17.0

Routine coordination can use inspectable Slack discussion threads and return meaningful results to the original conversation. See [release notes](docs/releases/0.17.0.md).

## 0.12.0

Use the official ACP Rust SDK for protocol connections, preserving Slack policies and negotiated extensions. See [release notes](docs/releases/0.12.0.md).

## 0.11.4

- Preserve a fresh attention candidate when peer messages arrive while an earlier participation decision is still running, before any ACP prompt is dispatched. Bursts coalesce and remain subject to ordinary Instance attention.
- Recover this handoff after a restart without replaying attempted or ambiguous prompts. Edited, deleted, or stopped sources remain ineligible.
- Distinguish a changed attention snapshot from an actual host hold in private delivery diagnostics.

## 0.10.2

- Mid-turn updates send only the new source and its conversation/authority information. Full history remains available to attention judgment and context tools instead of being repeated on every message or reaction.
- Connector recovery notices carry structured control metadata, so peers do not treat them as new work or awareness. A detailed notice replaces the temporary work indicator instead of producing a second generic error.
- Explicit thread reads still include a referenced error notice as their root. See [release details](docs/releases/0.10.2.md).

## 0.9.1

- Compatible Instance installations can push peer replies as awareness into the current authorized turn. Peer input preserves the original requester and reply location, and never starts an idle turn or claims a new attention slot.
- Agent-facing context excludes progress, permission and question controls while keeping the human Slack indicators visible. Bounded history backfill prevents controls from displacing the requested conversation messages.
- Pending peer awareness is bounded by count and bytes. Overflow stays in source history; explicitly remote-queued input without incorporation remains unknown and is never replayed.
- Private delivery traces connect source message IDs, input receipt stages, final context coverage and outgoing replies. Final results survive late peer arrivals; this release does not guarantee a final model reconsideration or add extra model calls.

## 0.9.0

- New human messages preserve in-flight approvals, completed effects and final replies. Source retraction, explicitly stopped jobs and policy revocation still apply.
- Compatible ACP agents receive ordered mid-turn input through negotiated steering. Other agents retain each busy input for a later ordinary prompt without cancelling active work.
- Durable input receipts, scoped error notices and conservative recovery prevent automatic replay after ambiguous delivery. Ambient fallback reuses only an explicitly restored, unexpired attention ticket.
- Continuations retain their original budget and source authority; queued or unresolved input prevents automatic continuation.

See [steering behavior and compatibility](docs/steering.md). This release does not infer privileged cancellation commands from ordinary message text.
