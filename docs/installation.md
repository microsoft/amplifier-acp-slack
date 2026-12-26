# Install and operate a Slack connection

For a Windows, Mac or Linux download, follow [native installation](native-installation.md).
It includes the connector's private Python runtime; Git, system Python and build
tools are not prerequisites. The source installation below is a separate path
for developers and server administrators.

## Install one connection from source

This source installer supports Linux service hosts. Windows, Mac, Linux, iOS
and Android can use the browser interface and Slack clients. The browser is independent of the service host operating system.

Install Git, then clone the public source:

```sh
git clone https://github.com/microsoft/amplifier-acp-slack.git
cd amplifier-acp-slack
./install.sh --label "My agent"
```

The installer builds a pinned dependency set, installs missing build prerequisites
on apt-based Linux, installs a PAM policy if needed, copies its executable into
a new private folder, and starts an unconfigured user service. It prints the URL
and opens it when a local desktop is available. Existing folders are never silently
overwritten. Python 3, systemd, and GitHub access are bootstrap requirements.

### Declare the Slack workspace

Each connection belongs to one Slack workspace. Declare it at installation,
especially when one agent gets a connection in more than one workspace:

```sh
./install.sh --label "My agent" \
  --workspace-id T0EXAMPLE1 --workspace-name "Example Workspace"
```

The workspace ID is the `T…` value after `/client/` in the workspace’s browser
address, such as `https://app.slack.com/client/T0EXAMPLE1/…`. Setup enforces the
ID; the optional name is for people. `acp-slack-adapter init` accepts the same
two options. Declaring a workspace connects nothing: the connection stays
unconfigured and paused until Slack setup finishes.

Without these options the installation is not tied to a workspace. Setup then
shows the workspace Slack approved and asks before creating the agent’s app.
[Declare it later](#operate-without-the-browser) through the configuration API.

For an agent already installed with Constellation Instance, the optional convenience flag
prefills its ordinary ACP entrypoint and working directory:

```sh
./install.sh --label Helper \
  --home "$HOME/.local/share/acp-slack-adapter/helper" \
  --agent-home "$HOME/.local/share/agent-instance/first-agent"
```

For another ACP implementation, enter its launch command, arguments, and working
directory during setup. The agent must already be installed and authenticated.
The connector neither copies its profile nor installs a replacement agent.

The random management port becomes stable after first startup. `--port` overrides
it; `--bind` defaults to LAN access. `--public-url` advertises an already-configured
HTTPS reverse proxy, including Tailscale Serve. It does not create that proxy.
Direct LAN HTTPS uses a private per-installation CA; `/certificate/root.crt`
downloads its public certificate. Prefer a trusted HTTPS hostname when available.
PAM sign-in uses the account that installed this connector. Passwords never travel
over an HTTP management listener.

### Renew an older managed HTTPS certificate

Older generated server certificates omit Authority Key Identifier and can be
refused by strict clients, including Python 3.13's default TLS context. Newly
generated leaves include it. An upgrade alone keeps the existing leaf. Each
time the connector's HTTPS service starts, it checks the managed leaf and
renews it if 30 days or fewer remain before expiry, or if its network names
have changed.

For earlier renewal, stop this installation's service using its normal service
manager and back up its private `tls` directory. Move only `tls/cert.pem` out of
its serving path, keeping that backup private, then start the service with the
updated executable. It generates a new server certificate and leaf key under
the **same CA**. Do not remove `tls/managed.json`, `tls/root-ca.crt` or
`tls/root-ca.key`: those preserve the existing trust root and its lifetime.
Check the new certificate against that root and the intended hostname before
updating any explicitly configured leaf fingerprint pins. CA trust needs no
replacement. Never disable certificate or hostname verification as a workaround.
This procedure is for connector-managed certificates, not operator-provided
certificates or a reverse proxy's TLS configuration.

## Connect Slack

1. Open the printed URL and sign in. The installed agent is already selected. The
   page names the workspace this connection is for, or says none has been chosen.
2. Choose **Connect to Slack**, then **Copy command & open Slack**. In Slackbot,
   paste into the message box and press Enter. Choose **Confirm**, then bring the
   confirmation code back to this page. When the workspace is known, the connector
   opens its Slackbot conversation directly; otherwise choose the workspace first.
3. For a declared workspace, the connector creates the agent’s app there, obtains
   its message credentials, checks the ACP connection, and starts listening. An
   approval from any other workspace is refused: nothing is created, and the page
   names both workspaces. With no declared workspace, the page names the approved
   one and waits for **Create and connect**; **Use a different workspace** discards
   that approval instead. Image updates use the same authorization.
4. Invite the agent into a channel or open its direct messages. The connection
   page shows the workspace it is connected to.

Workspace app approval policies still apply. An administrator may need to approve
installation. Each connector keeps its own authorization and renewal state; no
shared Constellation service is involved. Guided authorization downloads a
checksum-verified Slack CLI into this installation when needed; it needs access
to GitHub and Slack on either installation path. Source installations need
Python 3; native downloads use their included interpreter. The installed agent
remains a standard ACP endpoint.

**Advanced: use existing app credentials** retains the manual manifest/token path.
Existing connections keep their apps, credentials, and conversations. They can
use **Connect image updates** when image access is missing, without
reinstalling the app. Healthy connections show status and **Open in Slack**;
additional controls live under **Settings → Advanced**. See [onboarding](onboarding.md) for the flow and boundaries.

## Operate without the browser

```sh
acp-slack-adapter --home /path/to/connection status
acp-slack-adapter --home /path/to/connection check --target all
acp-slack-adapter --home /path/to/connection stop
acp-slack-adapter --home /path/to/connection start
acp-slack-adapter --home /path/to/connection config get
acp-slack-adapter --home /path/to/connection api GET descriptor
acp-slack-adapter --home /path/to/connection api GET activity
acp-slack-adapter --home /path/to/connection api POST views --body-file view.json
```

`api METHOD PATH --body-file FILE` exposes the same operations as the UI, including
its display state. `PATH` is relative to `/api/v1`: `status`, not `api/v1/status`.
Credential values belong in private input files or password
fields, never command arguments. `secret NAME --file FILE` writes a named ACP
environment secret; `acp.secret_env` maps environment variables to those names.

Use `config set --file FILE` for online revision-checked updates. `--offline` is
available only while the service is stopped. Until the agent’s app exists, this
is also how a workspace is declared or corrected after installation: save
`config get`, set these two fields under `slack`, and apply the file.

```json
"slack": { "team_id": "T0EXAMPLE1", "workspace_name": "Example Workspace" }
```

`workspace_name` is optional and may be changed at any time. `status` reports the
declared or connected workspace as `slack_workspace`. Once a connection has been used,
changing the Slack identity or ACP endpoint requires another installation so an
unrelated agent cannot inherit its transcripts accidentally. Upgrading an agent
behind an unchanged entrypoint remains independent of this connector.

### Rotate a local Instance ACP credential without replacing the connection

On Unix, for an existing `agent-instance acp --home /absolute/instance/home` attachment,
the installation owner can use `api POST credentials/acp --body-file FILE`.
The private JSON body contains a current configuration revision, the known
Instance UUID, and the path to the new scoped ACP token file. For example:

```json
{
  "expected_revision": 42,
  "expected_instance_id": "12345678-1234-4234-8234-123456789abc",
  "credential_file": "/home/operator/private-acp/slack-next.token"
}
```

Use an absolute, canonical path to a regular file, outside the connector's
API-managed `secrets` directory. The installation user must own both the file
and its immediate parent; neither may grant any group or other permissions
(for example, `0600` for the file and `0700` for its parent). Other platforms
fail closed until equivalent credential-file privacy validation is supported.
Prepare the token through the Instance's supported token controls; do not copy
its owner/control fallback credential. For connected tools, request the intended
`acp` and `tools:use` scopes there. The connector neither issues nor broadens
Instance credentials.

Disconnect through the saved connection control, or pause a standalone
connection, and wait for its runtime and delivery to settle. Rotation refuses
pending or running jobs, pending connection operations, and ready, sending, or
uncertain deliveries. For `unsettled_work_or_delivery` caused by pending jobs or
jobs left running after a stop, reconnect (or Start for a standalone connection)
when it is safe to resume processing. An enabled runtime startup runs recovery;
pause again after queued work and delivery settle. Interrupted turns without a
durable result are not automatically replayed. Inspect uncertain delivery in
Slack; do not delete evidence or resend just to unblock rotation.

Rotation holds the installation's admission and runtime locks. It cannot overlap
conversation-mode reads or writes, including verification after a mode change.
Retry a busy conflict after the other operation finishes. Outside that conflict,
pausing the connection does not disable conversation-mode management.

Both the current and candidate attachments must initialize and report the
expected Instance UUID, with no file or terminal capabilities offered. Keep the
current attachment working until rotation is confirmed. If its token file is
missing or invalid, restore a working scoped credential for the same Instance at
the configured path through owner-controlled recovery before retrying. If the
current attachment cannot be restored, leave the connection paused and reconcile
through the Instance's owner controls: rotation cannot bypass that probe, even
with an explicit `null` reference. Rotation sends no session, prompt, or Slack
message.

Only the separate `acp.credential_file` reference and configuration revision
change. Command, target home, working directory, Slack identity, client approval
policy, conversation/session mappings, and delivery records remain unchanged.
Ordinary config writes cannot change the credential reference. The `acp.env` and
`acp.secret_env` configuration maps (including values) are fixed once the connector
has conversation history or an explicit credential reference. Admins can still
replace the contents of API-managed named secrets used by `acp.secret_env`;
rotation does not freeze those contents. They are separate from the owner-controlled
token file. Other launch profiles, including credentials embedded in argv, are
unsupported.

The connection remains paused; reconnect explicitly using its normal control.
After an unknown response, inspect the current configuration and audit revision
before another request. A successful rotation proves identity initialization,
not token scope, connected-tool access, or session restoration. Verify those
separately. On a subsequent conversation turn after reconnect, a non-authentication
`session/load` failure can create a new session from Slack context. An authentication
failure or failed `session/resume` does not replace the saved binding. See
[conversation/session routing](architecture.md#conversationsession-routing).

Before a deliberate downgrade to a binary predating `acp.credential_file`,
keep the patched binary running, pause and settle the connection, and use this
same owner-only operation with a fresh `expected_revision`, the same
`expected_instance_id`, and explicit `"credential_file": null`. The field must
be present; omission is rejected. This deliberately restores the existing
implicit credential policy, which can have broader authority: it is a rollback
operation, not a way to obtain connected-tool access. Both current and implicit
attachments must initialize as the expected Instance, under the same locks and
settled-delivery checks. Verify the new revision and that the field is omitted
from persisted configuration before invoking the maintained binary rollback.
Do not perform such a downgrade while the reference is present, or repair the
configuration on disk after a failed rollback. If implicit authentication cannot
be verified, retain the patched binary and reconcile through owner controls;
never clear bindings, delivery evidence or history. This pre-downgrade sequence
does not change the updater's recovery journal or authorize replay of an
interrupted update.

## Staying up

The service installed from source uses `Restart=always`. It comes back five
seconds after anything other than the service manager ends it: a crash, memory
pressure, or a signal from another program. A stop through the service manager
(`systemctl --user stop`) stays stopped, and so does the updater’s own stop,
because systemd does not restart a unit it stopped itself. Pausing a connection
keeps the process running and is unaffected.

`Restart=on-failure` is not enough here. The connector handles a termination
signal and exits with status 0, which systemd counts as a clean exit. For the
same reason `RestartForceExitStatus=SIGTERM` does not cover this service: it
matches a process the signal killed, not one that handled it and exited.

An installation made by an earlier installer keeps `Restart=on-failure` until
its unit is changed. Edit that line in
`~/.config/systemd/user/acp-slack-adapter-<connection id>.service`, then run
`systemctl --user daemon-reload`, which does not restart the connection. Change
the unit file itself: the [updater](updates.md) declines a service that has
drop-in overrides.

## Process boundary

Separate installation folders and processes under one OS account do not isolate
a hostile agent implementation. Select and authorize the ACP endpoint accordingly.
