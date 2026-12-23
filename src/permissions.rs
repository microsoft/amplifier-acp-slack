//! Installation policy and human decisions for ACP permissions, bound to one live turn.
use crate::{config::Config, model::now_ms, slack::Slack, store::Store};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

pub fn initialize(store: &Store) -> Result<()> {
    store.db.execute_batch(
        "CREATE TABLE IF NOT EXISTS permissions(
        id TEXT PRIMARY KEY, job_id TEXT NOT NULL, context TEXT NOT NULL,
        session_id TEXT NOT NULL, approver TEXT NOT NULL, config_revision INTEGER NOT NULL,
        created INTEGER NOT NULL, expires INTEGER NOT NULL, status TEXT NOT NULL,
        option_id TEXT, actor TEXT, channel TEXT NOT NULL, thread TEXT NOT NULL,
        slack_ts TEXT, shown_status TEXT NOT NULL DEFAULT '', body TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS permissions_status ON permissions(status,expires);",
    )?;
    let has_closed = store
        .db
        .prepare("PRAGMA table_info(permissions)")?
        .query_map([], |r| r.get::<_, String>(1))?
        .any(|v| v.is_ok_and(|v| v == "closed_at"));
    if !has_closed {
        store
            .db
            .execute("ALTER TABLE permissions ADD COLUMN closed_at INTEGER", [])?;
        // Upgrade recent existing cards in place, without posting new messages.
        store.db.execute("UPDATE permissions SET shown_status='' WHERE status<>'pending' AND slack_ts IS NOT NULL AND id IN (SELECT id FROM permissions ORDER BY created DESC LIMIT 100)",[])?;
    }
    Ok(())
}
/// Union of actual human-wait intervals, so concurrent requests cannot multiply
/// the execution allowance. Old closed rows do not extend new turns.
pub fn waiting_ms(store: &Store, job: &str, now: i64) -> Result<i64> {
    let mut q=store.db.prepare("SELECT created,MIN(expires,COALESCE(closed_at,CASE WHEN status='pending' THEN ?2 ELSE created END),?2) FROM permissions WHERE job_id=?1 ORDER BY created")?;
    let intervals = q
        .query_map(params![job, now], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut end = 0;
    let mut elapsed = 0;
    for (start, stop) in intervals {
        elapsed += (stop - start.max(end)).max(0);
        end = end.max(stop);
    }
    Ok(elapsed)
}
fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(
        json!({"id":r.get::<_,String>(0)?,"job_id":r.get::<_,String>(1)?,
        "context":r.get::<_,String>(2)?,"session_id":r.get::<_,String>(3)?,"approver":r.get::<_,String>(4)?,
        "created":r.get::<_,i64>(5)?,"expires":r.get::<_,i64>(6)?,"status":r.get::<_,String>(7)?,
        "option_id":r.get::<_,Option<String>>(8)?,"actor":r.get::<_,Option<String>>(9)?,
        "channel":r.get::<_,String>(10)?,"thread":r.get::<_,String>(11)?,"slack_ts":r.get::<_,Option<String>>(12)?,
        "request":serde_json::from_str::<Value>(&r.get::<_,String>(13)?).unwrap_or(Value::Null)}),
    )
}
pub fn list(store: &Store) -> Result<Vec<Value>> {
    let mut q=store.db.prepare("SELECT id,job_id,context,session_id,approver,created,expires,status,option_id,actor,channel,thread,slack_ts,body FROM permissions ORDER BY (status='pending') DESC,created DESC LIMIT 100")?;
    Ok(q.query_map([], row)?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}
fn current(store: &Store, id: &str) -> Result<Option<Value>> {
    Ok(store.db.query_row("SELECT id,job_id,context,session_id,approver,created,expires,status,option_id,actor,channel,thread,slack_ts,body FROM permissions WHERE id=?1",[id],row).optional()?)
}
/// Match the callback's trusted turn input to the current persisted source.
/// No caller-supplied identity can replace the sender recorded by Slack ingress.
/// New participant input does not revoke an active operation. Source edit/removal,
/// explicitly stopped jobs and configuration changes still invalidate it.
pub(crate) fn live_turn(db: &rusqlite::Connection, c: &Config, input: &Value) -> Result<bool> {
    if !c.enabled {
        return Ok(false);
    }
    let Some(job) = input["job_id"].as_str() else {
        return Ok(false);
    };
    let Some(ctx) = input["conversation"]["context"].as_str() else {
        return Ok(false);
    };
    let source: Option<String> = db.query_row(
        "SELECT j.trigger FROM jobs j JOIN contexts x ON x.id=j.context JOIN messages m ON m.channel=json_extract(j.trigger,'$.channel') AND m.ts=json_extract(j.trigger,'$.ts') WHERE j.id=?1 AND j.context=?2 AND m.context=j.context AND j.status='running' AND j.version>=x.control_version AND m.revision=json_extract(j.trigger,'$.revision') AND NOT json_extract(m.body,'$.deleted') AND json_extract(m.body,'$.sender')=json_extract(j.trigger,'$.sender') AND json_extract(m.body,'$.bot')=json_extract(j.trigger,'$.bot')",
        params![job,ctx], |r| r.get(0)).optional()?;
    let Some(source) = source else {
        return Ok(false);
    };
    let source: crate::model::Message = serde_json::from_str(&source)?;
    let source_value = serde_json::to_value(&source)?;
    Ok(!source.deleted
        && !source.sender.is_empty()
        && source.team == c.slack.team_id
        && source.context() == ctx
        && input["conversation"]["channel"] == source.channel
        && input["conversation"]["thread"] == source.thread
        && [
            "team", "channel", "thread", "ts", "revision", "sender", "bot",
        ]
        .iter()
        .all(|key| input["trigger"][key] == source_value[key])
        && c.allows(&source.channel, ""))
}
fn prune(store: &Store) -> Result<()> {
    // Retain active-turn intervals so pruning cannot reset the human wait budget.
    store.db.execute("DELETE FROM permissions WHERE status<>'pending' AND shown_status=status AND job_id NOT IN (SELECT id FROM jobs WHERE status='running') AND id NOT IN (SELECT id FROM permissions ORDER BY created DESC LIMIT 1000)",[])?;
    Ok(())
}
fn live(store: &Store, c: &Config, id: &str) -> Result<bool> {
    Ok(c.enabled && store.db.query_row("SELECT EXISTS(SELECT 1 FROM permissions p JOIN jobs j ON j.id=p.job_id JOIN contexts x ON x.id=j.context JOIN messages m ON m.channel=json_extract(j.trigger,'$.channel') AND m.ts=json_extract(j.trigger,'$.ts') WHERE p.id=?1 AND p.config_revision=?2 AND p.context=j.context AND m.context=j.context AND p.channel=m.channel AND p.thread=json_extract(j.trigger,'$.thread') AND p.approver=json_extract(j.trigger,'$.sender') AND NOT json_extract(j.trigger,'$.bot') AND json_extract(m.body,'$.sender')=p.approver AND NOT json_extract(m.body,'$.bot') AND j.status='running' AND j.version>=x.control_version AND m.revision=json_extract(j.trigger,'$.revision') AND NOT json_extract(m.body,'$.deleted'))", params![id,c.revision as i64], |r|r.get(0))?)
}
pub fn cancel_all(store: &Store, reason: &str) -> Result<()> {
    let changed = store.db.execute(
        "UPDATE permissions SET status='cancelled',actor=?1,closed_at=?2 WHERE status='pending'",
        params![reason, now_ms()],
    )?;
    if changed > 0 {
        store.audit(
            "permissions_cancelled",
            json!({"count":changed,"reason":reason}),
        )?;
    }
    Ok(())
}
pub fn expire(store: &Store, c: &Config) -> Result<()> {
    let pending = store
        .db
        .prepare("SELECT id,expires FROM permissions WHERE status='pending'")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, expires) in pending {
        let state = if expires <= now_ms() {
            Some("expired")
        } else if !live(store, c, &id)? {
            Some("cancelled")
        } else {
            None
        };
        if let Some(state) = state {
            store.db.execute("UPDATE permissions SET status=?2,actor='lifecycle',closed_at=?3 WHERE id=?1 AND status='pending'",params![id,state,now_ms()])?;
            store.audit("permission_closed", json!({"id":id,"status":state}))?;
        }
    }
    Ok(())
}
/// Management callers are separately authenticated administrators; they cannot
/// impersonate a Slack member. Slack callers must match the initiating human.
pub fn resolve(
    store: &Store,
    c: &Config,
    id: &str,
    option: Option<&str>,
    actor: &str,
    slack: Option<&Value>,
) -> Result<()> {
    expire(store, c)?;
    let p = current(store, id)?.context("Permission request not found")?;
    ensure!(
        p["status"] == "pending" && live(store, c, id)?,
        "Permission is no longer pending"
    );
    if let Some(payload) = slack {
        ensure!(
            payload["team"]["id"] == c.slack.team_id
                && payload["api_app_id"] == c.slack.app_id
                && payload["user"]["id"] == p["approver"]
                && payload["container"]["channel_id"] == p["channel"]
                && payload["container"]["message_ts"] == p["slack_ts"]
                && p["slack_ts"].is_string()
                && payload["user"].get("is_bot") != Some(&json!(true)),
            "This control belongs to another person or conversation"
        );
    }
    let choice = match option {
        Some(id) => Some(
            p["request"]["options"]
                .as_array()
                .context("Invalid permission options")?
                .iter()
                .find(|v| v["optionId"] == id)
                .context("Unknown permission option")?,
        ),
        None => None,
    };
    let status = match choice.and_then(|v| v["kind"].as_str()) {
        Some("allow_once" | "allow_always") => "approved",
        Some("reject_once" | "reject_always") => "denied",
        None => "cancelled",
        _ => anyhow::bail!("Unsupported permission option"),
    };
    let n = store.db.execute("UPDATE permissions SET status=?2,option_id=?3,actor=?4,closed_at=?5 WHERE id=?1 AND status='pending' AND expires>?5 AND EXISTS(SELECT 1 FROM jobs j JOIN contexts x ON x.id=j.context WHERE j.id=permissions.job_id AND j.status='running' AND j.version>=x.control_version)", params![id,status,option,actor,now_ms()])?;
    ensure!(n == 1, "Permission changed before the decision was applied");
    store.audit(
        "permission_resolved",
        json!({"id":id,"status":status,"actor":actor,"context":p["context"]}),
    )?;
    Ok(())
}
pub(crate) fn is_permission_action_id(action_id: &str) -> bool {
    action_id == "acp_permission" || action_id.starts_with("acp_permission:")
}

pub fn action(store: &Store, c: &Config, payload: &Value) -> Result<()> {
    ensure!(
        payload["type"] == "block_actions",
        "Unsupported Slack interaction"
    );
    let actions = payload["actions"].as_array().context("Missing actions")?;
    ensure!(
        actions.len() == 1
            && actions[0]["action_id"]
                .as_str()
                .is_some_and(is_permission_action_id),
        "Unknown permission control"
    );
    let value = actions[0]["value"]
        .as_str()
        .context("Missing control value")?;
    let (id, index) = value.split_once(':').context("Invalid control value")?;
    let p = current(store, id)?.context("Permission not found")?;
    let option = if index == "cancel" {
        None
    } else {
        let i: usize = index.parse()?;
        Some(
            p["request"]["options"]
                .get(i)
                .and_then(|v| v["optionId"].as_str())
                .context("Unknown option")?,
        )
    };
    resolve(
        store,
        c,
        id,
        option,
        &format!("slack:{}", payload["user"]["id"].as_str().unwrap_or("")),
        Some(payload),
    )
}
pub async fn details(home: &Path, c: &Config, slack: &Slack, payload: &Value) -> Result<()> {
    // A neutral explanation still requires an authentic click on this exact card.
    // It grants neither request visibility nor permission to decide for its recipient.
    ensure!(
        payload["type"] == "block_actions"
            && payload["actions"].as_array().is_some_and(|a| a.len() == 1)
            && payload["actions"][0]["action_id"] == "permission_details"
            && payload["team"]["id"] == c.slack.team_id
            && payload["api_app_id"] == c.slack.app_id
            && payload["user"]["id"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
            && matches!(
                payload["user"].get("is_bot"),
                None | Some(Value::Bool(false))
            ),
        "Invalid permission details interaction"
    );
    let (view, notice) = {
        let store = Store::open(home)?;
        let id = payload["actions"][0]["value"]
            .as_str()
            .context("Missing request")?;
        let p = current(&store, id)?.context("Permission not found")?;
        ensure!(
            payload["container"]["channel_id"] == p["channel"]
                && payload["container"]["message_ts"] == p["slack_ts"]
                && p["slack_ts"].is_string(),
            "Permission details belong to another conversation"
        );
        if payload["user"]["id"] == p["approver"] {
            (
                details_view(&p),
                "If the request window didn't open, try View request again.",
            )
        } else {
            let notice = "Only the person who received this request can view its details.";
            (
                json!({"type":"modal","title":{"type":"plain_text","text":"Private request"},"close":{"type":"plain_text","text":"Close"},"blocks":[section(notice)]}),
                notice,
            )
        }
    };
    if let Some(trigger) = payload["trigger_id"].as_str().filter(|s| !s.is_empty())
        && slack
            .call(
                "views.open",
                json!({"trigger_id":trigger,"view":view}),
                false,
            )
            .await
            .is_ok()
    {
        return Ok(());
    }
    // An expired or missing trigger cannot open a modal. Attempt one private,
    // content-free notice to the clicking member; never retry either delivery.
    slack
        .call(
            "chat.postEphemeral",
            json!({"channel":payload["container"]["channel_id"],"user":payload["user"]["id"],"text":notice,"mrkdwn":false}),
            false,
        )
        .await
        .map_err(|_| anyhow::anyhow!("Could not deliver the private permission details notice"))?;
    Ok(())
}
// Display-only helpers. Producer text is inert plain_text, never parsed into
// approval authority. In shared channels, raw arguments, locations and scope
// stay in the requester-only private modal, never in the room message. In 1:1
// private DMs (channel IDs starting with 'D'), where the approver is the sole
// human participant, a bounded, secret-redacted plain-text summary of tool
// arguments is shown inline (and retained on closed cards) alongside the full
// "View request" modal.
fn is_hidden_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{00ad}'
            | '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

fn sanitize_inline(value: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut cleaned = String::new();
    let mut pending_space = false;
    for ch in value.chars() {
        if is_hidden_format_char(ch) {
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !cleaned.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            cleaned.push(' ');
            pending_space = false;
        }
        cleaned.push(ch);
    }
    if cleaned.chars().count() <= max_chars {
        cleaned
    } else if max_chars == 1 {
        "…".into()
    } else {
        let mut out: String = cleaned.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    }
}

fn humanize_slug(slug: &str) -> String {
    let words: Vec<&str> = slug.split(['_', '-']).filter(|w| !w.is_empty()).collect();
    if words.is_empty() {
        return slug.into();
    }
    let mut out = String::new();
    for (idx, word) in words.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        if idx == 0 {
            let mut chars = word.chars();
            if let Some(first) = chars.next() {
                out.extend(first.to_uppercase());
                out.push_str(chars.as_str());
            }
        } else {
            out.push_str(word);
        }
    }
    out
}

fn looks_like_slug(s: &str) -> bool {
    !s.is_empty()
        && !s.contains(' ')
        && s.contains(['_', '-'])
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn raw_summary(tool: &Value) -> String {
    tool["title"]
        .as_str()
        .filter(|title| !title.trim().is_empty())
        .unwrap_or("Agent action")
        .chars()
        .take(1600)
        .collect()
}

fn summary(tool: &Value) -> String {
    let raw = tool["title"]
        .as_str()
        .filter(|title| !title.trim().is_empty())
        .unwrap_or("Agent action");
    let formatted = if let Some((server, action)) = raw.split_once(" / ")
        && !server.is_empty()
        && !server.contains(' ')
        && !action.contains(' ')
        && looks_like_slug(action)
    {
        format!("{} ({})", humanize_slug(action), server)
    } else {
        raw.into()
    };
    let clean = sanitize_inline(&formatted, 1600);
    if clean.is_empty() {
        "Agent action".into()
    } else {
        clean
    }
}

fn normalize_key(key: &str) -> String {
    key.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn is_sensitive_or_omitted_key(key: &str) -> bool {
    let normalized = normalize_key(key);
    if matches!(
        normalized.as_str(),
        "command"
            | "commands"
            | "commandline"
            | "cmd"
            | "cmdline"
            | "env"
            | "envs"
            | "envvars"
            | "environment"
            | "script"
            | "key"
            | "keys"
            | "pin"
            | "pincode"
    ) {
        return true;
    }
    if normalized.ends_with("key") || normalized.ends_with("keys") {
        return true;
    }
    if normalized.contains("auth") && !matches!(normalized.as_str(), "author" | "authors") {
        return true;
    }
    [
        "secret",
        "token",
        "password",
        "passwd",
        "passphrase",
        "passcode",
        "pwd",
        "apikey",
        "accesskey",
        "privatekey",
        "signingkey",
        "sshkey",
        "cookie",
        "credential",
        "bearer",
        "sessionid",
        "otp",
        "jwt",
        "header",
        "webhook",
        "presigned",
        "signedurl",
        "signeduri",
        "signature",
        "encryption",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
}

fn is_url_key(key: &str) -> bool {
    let normalized = normalize_key(key);
    normalized.contains("url")
        || normalized.contains("uri")
        || matches!(
            normalized.as_str(),
            "link" | "links" | "href" | "endpoint" | "endpoints" | "dsn" | "origin"
        )
}

fn is_non_mcp_allowed_key(key: &str) -> bool {
    let normalized = normalize_key(key);
    matches!(
        normalized.as_str(),
        "path"
            | "filepath"
            | "file"
            | "target"
            | "destination"
            | "source"
            | "cwd"
            | "workdir"
            | "workingdirectory"
            | "directory"
            | "dir"
            | "url"
            | "uri"
            | "urls"
            | "uris"
            | "query"
            | "pattern"
            | "glob"
            | "action"
            | "operation"
            | "method"
            | "mode"
            | "name"
            | "repo"
            | "repository"
            | "owner"
            | "branch"
            | "title"
            | "summary"
            | "description"
    )
}

fn is_valid_host_port(host_port: &str) -> bool {
    if host_port.is_empty() {
        return false;
    }
    if let Some(rest) = host_port.strip_prefix('[') {
        let Some((addr, after)) = rest.split_once(']') else {
            return false;
        };
        if addr.is_empty()
            || !addr
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        {
            return false;
        }
        return if after.is_empty() {
            true
        } else if let Some(port) = after.strip_prefix(':') {
            !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && port.parse::<u16>().is_ok_and(|p| p > 0)
        } else {
            false
        };
    }
    let (host, opt_port) = match host_port.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (host_port, None),
    };
    if let Some(port) = opt_port
        && (port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || !port.parse::<u16>().is_ok_and(|p| p > 0))
    {
        return false;
    }
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || host.starts_with('-')
        || host.ends_with('-')
        || host.contains("..")
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return false;
    }
    host.eq_ignore_ascii_case("localhost") || host.contains('.')
}

fn has_secret_in_path_host(host_port: &str, path: &str) -> bool {
    let host = host_port
        .split(':')
        .next()
        .unwrap_or(host_port)
        .to_ascii_lowercase();
    let path_lower = path.to_ascii_lowercase();
    let is_discord = host == "discord.com"
        || host.ends_with(".discord.com")
        || host == "discordapp.com"
        || host.ends_with(".discordapp.com");
    host == "hooks.slack.com"
        || host.ends_with(".webhook.office.com")
        || (is_discord && path_lower.contains("/webhooks/"))
}

fn sanitize_url_host_and_path(raw: &str, max_chars: usize) -> Option<String> {
    let filtered: String = raw
        .chars()
        .filter(|ch| !is_hidden_format_char(*ch))
        .collect();
    let trimmed = filtered.trim();
    if trimmed.is_empty()
        || trimmed.contains('\\')
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return None;
    }
    let (scheme_raw, rest) = trimmed.split_once("://")?;
    let scheme = scheme_raw.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "ws" | "wss") {
        return None;
    }
    let without_qf = rest.split(['?', '#']).next().unwrap_or("");
    let qf_tail = &rest[without_qf.len()..];
    // Reject malformed userinfo containing `#` or `?` before `@` (e.g. `user:1234#x@host`).
    if qf_tail.starts_with('#') && qf_tail.contains('@') {
        return None;
    }
    if !without_qf.contains('/') && without_qf.contains(':') && qf_tail.contains('@') {
        return None;
    }
    let (authority, raw_path) = match without_qf.find('/') {
        Some(idx) => (&without_qf[..idx], &without_qf[idx..]),
        None => (without_qf, ""),
    };
    let host_port = match authority.rsplit_once('@') {
        Some((_, hp)) => hp,
        None => authority,
    };
    if !is_valid_host_port(host_port) {
        return None;
    }
    // Strip path parameters such as `;jsessionid=...`.
    let path = raw_path.split(';').next().unwrap_or("");
    if has_secret_in_path_host(host_port, path) {
        return None;
    }
    let origin = format!("{scheme}://{host_port}");
    let has_path = !path.is_empty() && path != "/";
    let formatted = if has_path {
        format!("{origin}{path}")
    } else {
        origin.clone()
    };
    // Never truncate a host (even its final character when a path causes ellipsis truncation).
    let origin_len = origin.chars().count();
    let formatted_len = formatted.chars().count();
    if origin_len > max_chars || (formatted_len > max_chars && origin_len >= max_chars) {
        return None;
    }
    let clean = sanitize_inline(&formatted, max_chars);
    (!clean.is_empty()).then_some(clean)
}

const MCP_PRIORITY_KEYS: &[&str] = &[
    "account",
    "to",
    "recipients",
    "cc",
    "bcc",
    "subject",
    "title",
    "summary",
    "url",
    "uri",
    "response",
    "status",
    "action",
    "query",
    "calendar_id",
    "event_id",
    "start",
    "end",
    "label_ids",
    "add_labels",
    "remove_labels",
    "message",
    "body",
    "text",
];

const NON_MCP_PRIORITY_KEYS: &[&str] = &[
    "path",
    "file_path",
    "file",
    "target",
    "destination",
    "source",
    "cwd",
    "workdir",
    "working_directory",
    "directory",
    "url",
    "uri",
    "query",
    "pattern",
    "glob",
    "action",
    "operation",
    "method",
    "mode",
    "name",
    "repo",
    "owner",
    "branch",
    "title",
    "summary",
    "description",
];

fn ordered_summary_keys(map: &serde_json::Map<String, Value>, mcp: bool) -> Vec<&str> {
    let priority = if mcp {
        MCP_PRIORITY_KEYS
    } else {
        NON_MCP_PRIORITY_KEYS
    };
    let allowed = |k: &str| !is_sensitive_or_omitted_key(k) && (mcp || is_non_mcp_allowed_key(k));
    let mut ordered: Vec<&str> = Vec::new();
    for key in priority {
        if let Some((actual, _)) = map.get_key_value(*key)
            && allowed(actual)
        {
            ordered.push(actual.as_str());
        }
    }
    let mut rest: Vec<&str> = map
        .keys()
        .map(String::as_str)
        .filter(|k| !ordered.contains(k) && allowed(k))
        .collect();
    rest.sort_unstable();
    ordered.extend(rest);
    ordered
}

fn join_bounded_parts(
    candidates: &[String],
    total_count: usize,
    max_chars: usize,
) -> Option<String> {
    let mut kept: Vec<&str> = Vec::new();
    let mut used = 0usize;
    for (idx, item) in candidates.iter().enumerate() {
        let item_len = item.chars().count();
        let sep_len = if kept.is_empty() { 0 } else { 2 };
        let remaining_after = total_count.saturating_sub(kept.len() + 1);
        let suffix_len = if remaining_after > 0 {
            format!(" (+{remaining_after} more)").chars().count()
        } else {
            0
        };
        if used + sep_len + item_len + suffix_len <= max_chars {
            kept.push(item.as_str());
            used += sep_len + item_len;
        } else if kept.is_empty() && !item.contains("://") && idx == 0 {
            // Non-URL first element can safely shorten while keeping room for suffix.
            let budget = max_chars.saturating_sub(suffix_len);
            let cut = sanitize_inline(item, budget);
            if !cut.is_empty() {
                let omitted = total_count.saturating_sub(1);
                return Some(if omitted > 0 {
                    format!("{cut} (+{omitted} more)")
                } else {
                    cut
                });
            }
            break;
        } else {
            break;
        }
    }
    if kept.is_empty() {
        return None;
    }
    let omitted = total_count.saturating_sub(kept.len());
    Some(if omitted > 0 {
        format!("{} (+{omitted} more)", kept.join(", "))
    } else {
        kept.join(", ")
    })
}

fn format_nested_object(
    obj: &serde_json::Map<String, Value>,
    mcp: bool,
    depth: usize,
    max_chars: usize,
) -> Option<String> {
    if obj.is_empty() || depth > 2 {
        return None;
    }
    let ordered = ordered_summary_keys(obj, mcp);
    let mut parts = Vec::new();
    for key in ordered {
        if parts.len() >= 3 {
            break;
        }
        let key_label = sanitize_inline(key, 24);
        if key_label.is_empty() {
            continue;
        }
        let val = obj
            .get(key)
            .and_then(|v| format_inline_value_for_key(key, v, mcp, depth, 44));
        if let Some(val) = val {
            parts.push(format!("{key_label}={val}"));
        }
    }
    join_bounded_parts(&parts, obj.len(), max_chars)
}

fn sanitize_inline_string_value(s: &str, url_key: bool, max_chars: usize) -> Option<String> {
    if url_key || s.contains("://") {
        // Any value on a URL/URI key or containing a `://` scheme must parse as
        // a safe network URL (host+path only); otherwise omit it to the modal.
        sanitize_url_host_and_path(s, max_chars)
    } else {
        let clean = sanitize_inline(s, max_chars);
        (!clean.is_empty()).then_some(clean)
    }
}

fn format_inline_value_for_key(
    key: &str,
    v: &Value,
    mcp: bool,
    depth: usize,
    max_chars: usize,
) -> Option<String> {
    let url_key = is_url_key(key);
    match v {
        Value::String(s) => sanitize_inline_string_value(s, url_key, max_chars),
        Value::Bool(b) if !url_key => Some(b.to_string()),
        Value::Number(n) if !url_key => Some(n.to_string()),
        Value::Array(items) if !items.is_empty() => {
            let item_limit = max_chars.min(48);
            let parts: Vec<String> = items
                .iter()
                .take(3)
                .filter_map(|item| match item {
                    Value::String(s) => {
                        let limit = if url_key || s.contains("://") {
                            item_limit
                        } else {
                            item_limit.min(40)
                        };
                        sanitize_inline_string_value(s, url_key, limit)
                    }
                    Value::Number(n) if !url_key => Some(n.to_string()),
                    Value::Bool(b) if !url_key => Some(b.to_string()),
                    Value::Object(obj) if !url_key && depth < 2 => {
                        format_nested_object(obj, mcp, depth + 1, item_limit)
                    }
                    _ => None,
                })
                .collect();
            if parts.is_empty() {
                (!url_key).then(|| format!("{} item(s)", items.len()))
            } else {
                join_bounded_parts(&parts, items.len(), max_chars)
            }
        }
        Value::Object(obj) if !url_key && depth < 2 => {
            format_nested_object(obj, mcp, depth + 1, max_chars)
        }
        _ => None,
    }
}

fn dm_location_paths(tool: &Value) -> Vec<String> {
    tool.get("locations")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("path").and_then(Value::as_str))
                .filter_map(|p| sanitize_inline_string_value(p, false, 110))
                .collect()
        })
        .unwrap_or_default()
}

fn dm_summary_lines(tool: &Value) -> Option<String> {
    let raw_obj = tool.get("rawInput").and_then(Value::as_object);
    let is_mcp = raw_obj.is_some_and(|raw| {
        raw.get("server").and_then(Value::as_str).is_some()
            && raw.get("tool").and_then(Value::as_str).is_some()
    });
    let args = if is_mcp {
        raw_obj.and_then(|raw| raw.get("arguments")?.as_object())
    } else {
        raw_obj
    };

    let mut lines = Vec::new();
    let mut shown = 0usize;
    let mut total_fields = 0usize;
    let mut showed_path = false;

    if let Some(args) = args {
        total_fields = args.len();
        for key in ordered_summary_keys(args, is_mcp) {
            if lines.len() >= 5 {
                break;
            }
            let key_label = sanitize_inline(&humanize_slug(key), 40);
            if key_label.is_empty() {
                continue;
            }
            if let Some(val) = args
                .get(key)
                .and_then(|v| format_inline_value_for_key(key, v, is_mcp, 0, 110))
            {
                if matches!(normalize_key(key).as_str(), "path" | "filepath" | "file") {
                    showed_path = true;
                }
                lines.push(format!("• {key_label}: {val}"));
                shown += 1;
            }
        }
    }

    if !is_mcp && !showed_path && lines.len() < 5 {
        let locations = dm_location_paths(tool);
        if !locations.is_empty()
            && let Some(loc_val) = join_bounded_parts(&locations, locations.len(), 110)
        {
            lines.push(format!("• Location: {loc_val}"));
        }
    }

    let omitted = total_fields.saturating_sub(shown);
    if omitted > 0 {
        let label = if lines.is_empty() {
            format!(
                "• ({omitted} {} — open View request to inspect)",
                if omitted == 1 { "field" } else { "fields" }
            )
        } else {
            format!(
                "• (+{omitted} more {} — open View request to inspect)",
                if omitted == 1 { "field" } else { "fields" }
            )
        };
        lines.push(label);
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn truncate_section_text(text: String, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        text
    } else if max_chars == 1 {
        "…".into()
    } else {
        let mut cut: String = text.chars().take(max_chars - 1).collect();
        cut.push('…');
        cut
    }
}

fn is_direct_message_channel(channel: &str) -> bool {
    channel.starts_with('D')
}

fn section(text: impl Into<String>) -> Value {
    json!({"type":"section","text":{"type":"plain_text","text":text.into()}})
}
fn details_accessory(id: &str) -> Value {
    json!({"type":"button","action_id":"permission_details","text":{"type":"plain_text","text":"View request"},"value":id})
}
const REMEMBERED_OPTIONS_HELP: &str = "Always choices ask the agent to remember matching requests (exact scope is shown in View request). Manage saved rules in your agent's approval settings.";
const DETAILS_LIMIT: usize = 24000;
const DETAILS_SHORTENED: &str = "Some details are shortened. Do not approve unless you can understand the complete request. The connector owner can inspect the full request in its dashboard.";

fn option_label(option: &Value, options: &[Value], index: usize) -> String {
    let label = match option["kind"].as_str() {
        Some("allow_once") => "Allow once",
        Some("reject_once") => "Deny",
        Some("allow_always") => "Always allow",
        Some("reject_always") => "Always deny",
        _ => "Review choice",
    };
    // Do not collapse multiple producer choices of the same kind. The number
    // matches the complete, unshortened choice wording in the private modal.
    if options
        .iter()
        .filter(|v| v["kind"] == option["kind"])
        .count()
        > 1
    {
        format!("{label} · {}", index + 1)
    } else {
        label.into()
    }
}

fn named_fields(value: &Value, depth: usize) -> String {
    let indent = "  ".repeat(depth.min(8));
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) if depth < 8 => items
            .iter()
            .map(|v| format!("{indent}• {}", named_fields(v, depth + 1)))
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(fields) if depth < 8 => fields
            .iter()
            .map(|(key, v)| {
                let separator = if v.is_object() || v.is_array() {
                    "\n"
                } else {
                    " "
                };
                format!("{indent}{key}:{separator}{}", named_fields(v, depth + 1))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => serde_json::to_string(value).unwrap_or_default(),
    }
}

fn readable_text(text: &str) -> (String, Option<i64>) {
    // ACP text remains text. A fully valid JSON object at the end is display
    // data only: show every field without inventing semantics from its labels.
    let split = text.rsplit_once("\n\n").unwrap_or(("", text));
    match serde_json::from_str::<Value>(split.1) {
        Ok(mut value @ Value::Object(_)) => {
            // Only format an explicit numeric Expires at field for reading.
            // This does not set or validate any authority/deadline. Keep the
            // original epoch in the private technical section.
            let epoch = value["Expires at"]
                .as_i64()
                .filter(|epoch| (0..=253402300799).contains(epoch));
            if let Some(epoch) = epoch
                && let Ok(date) = time::OffsetDateTime::from_unix_timestamp(epoch)
            {
                value["Expires at"] = json!(format!(
                    "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
                    date.year(),
                    date.month() as u8,
                    date.day(),
                    date.hour(),
                    date.minute(),
                    date.second()
                ));
            }
            let fields = named_fields(&value, 0);
            if split.0.is_empty() {
                (fields, epoch)
            } else {
                (format!("{}\n\n{fields}", split.0), epoch)
            }
        }
        _ => (text.into(), None),
    }
}

fn private_details(tool: &Value) -> (Vec<String>, Value, Vec<i64>) {
    let mut readable = Vec::new();
    let mut epochs = Vec::new();
    let mut remaining = tool.clone();
    if tool["title"]
        .as_str()
        .is_some_and(|title| title.chars().count() <= 1600)
    {
        remaining.as_object_mut().unwrap().remove("title");
    }
    if let Some(content) = tool["content"].as_array() {
        let mut unrendered = Vec::new();
        for item in content {
            if item["type"] == "content"
                && item["content"]["type"] == "text"
                && let Some(text) = item["content"]["text"].as_str()
            {
                if !text.trim().is_empty() {
                    let (text, epoch) = readable_text(text);
                    readable.push(text);
                    if let Some(epoch) = epoch {
                        epochs.push(epoch);
                    }
                }
                // Unknown annotations/fields are not silently discarded.
                let mut extra = item.clone();
                extra.as_object_mut().unwrap().remove("type");
                let nested = extra["content"].as_object_mut().unwrap();
                nested.remove("type");
                nested.remove("text");
                if nested.is_empty() {
                    extra.as_object_mut().unwrap().remove("content");
                }
                if extra.as_object().is_some_and(|v| !v.is_empty()) {
                    unrendered.push(extra);
                }
            } else {
                unrendered.push(item.clone());
            }
        }
        if unrendered.is_empty() {
            remaining.as_object_mut().unwrap().remove("content");
        } else {
            remaining["content"] = json!(unrendered);
        }
    }
    (readable, remaining, epochs)
}

fn details_view(p: &Value) -> Value {
    let tool = &p["request"]["toolCall"];
    let pending = p["status"] == "pending";
    let mut blocks = vec![
        section(raw_summary(tool)),
        section(if pending {
            "Waiting for your decision. Close this view to choose on the original message. Any permission duration is described by the agent below."
        } else {
            "This request is closed. These are the details originally supplied by the agent. Approval records permission, not whether the action ran or succeeded."
        }),
    ];
    let mut budget = DETAILS_LIMIT;
    let mut shortened = false;
    let mut append = |blocks: &mut Vec<Value>, text: &str| {
        let chars: Vec<_> = text.chars().take(budget).collect();
        if chars.len() < text.chars().count() {
            shortened = true;
        }
        budget -= chars.len();
        for chunk in chars.chunks(2800) {
            if blocks.len() >= 40 {
                shortened = true;
                break;
            }
            blocks.push(section(chunk.iter().collect::<String>()));
        }
    };
    let (readable, technical, epochs) = private_details(tool);
    let mut extra_options = Vec::new();
    if readable.is_empty() {
        append(
            &mut blocks,
            "The agent supplied technical details only. Review them below before deciding.",
        );
    } else {
        append(&mut blocks, "Request details supplied by the agent");
        for text in readable {
            append(&mut blocks, &text);
        }
    }
    if let Some(options) = p["request"]["options"].as_array() {
        if has_remembered_options(&p["request"]["options"]) {
            append(&mut blocks, REMEMBERED_OPTIONS_HELP);
        }
        append(
            &mut blocks,
            "What your choice means — full wording from the agent",
        );
        for (index, option) in options.iter().enumerate() {
            let name = option["name"].as_str().unwrap_or("Unnamed choice");
            let label = option_label(option, options, index);
            let text = if name == label {
                format!("{}. {name}", index + 1)
            } else {
                format!("{}. {label}\n{name}", index + 1)
            };
            append(&mut blocks, &text);
            let mut extra = option.clone();
            if let Some(fields) = extra.as_object_mut() {
                for name in ["optionId", "kind", "name"] {
                    fields.remove(name);
                }
                if !fields.is_empty() {
                    extra_options.push(json!({"choice":index+1,"fields":extra}));
                }
            }
        }
    }
    if !epochs.is_empty()
        || !extra_options.is_empty()
        || technical.as_object().is_none_or(|v| !v.is_empty())
    {
        append(&mut blocks, "Technical details");
        append(
            &mut blocks,
            &serde_json::to_string_pretty(&technical).unwrap_or_default(),
        );
        if !epochs.is_empty() {
            append(
                &mut blocks,
                &format!(
                    "Original numeric Expires at values (Unix seconds): {}",
                    json!(epochs)
                ),
            );
        }
        if !extra_options.is_empty() {
            append(
                &mut blocks,
                &format!(
                    "Additional choice fields: {}",
                    serde_json::to_string_pretty(&extra_options).unwrap_or_default()
                ),
            );
        }
    }
    if shortened {
        blocks.push(section(DETAILS_SHORTENED));
    }
    json!({"type":"modal","title":{"type":"plain_text","text":"Review request"},"close":{"type":"plain_text","text":"Back to request"},"blocks":blocks})
}

fn pending_blocks(
    id: &str,
    channel: &str,
    tool: &Value,
    options: &[Value],
    remaining: i64,
) -> Vec<Value> {
    let raw_header = if is_direct_message_channel(channel)
        && let Some(preview) = dm_summary_lines(tool)
    {
        format!("Approval needed: {}\n{preview}", summary(tool))
    } else {
        format!("Approval needed: {}", summary(tool))
    };
    let header = truncate_section_text(raw_header, 2800);
    let mut blocks = vec![
        json!({
            "type": "section",
            "text": {"type": "plain_text", "text": header},
            "accessory": details_accessory(id),
        }),
        section(format!(
            "Respond within about {}. This is the time to reply, not how long permission lasts.",
            remaining_wait_label(remaining)
        )),
    ];
    if has_remembered_options(&json!(options)) {
        blocks.push(section(REMEMBERED_OPTIONS_HELP));
    }
    let mut elements = Vec::with_capacity(options.len() + 1);
    for (index, option) in options.iter().enumerate() {
        let label = option_label(option, options, index);
        let mut button = json!({
            "type": "button",
            "action_id": format!("acp_permission:{index}"),
            "text": {"type": "plain_text", "text": label},
            "accessibility_label": label,
            "value": format!("{id}:{index}"),
        });
        match option["kind"].as_str() {
            Some("allow_once") => {
                button["style"] = json!("primary");
            }
            Some("reject_once" | "reject_always") => {
                button["style"] = json!("danger");
            }
            _ => {}
        }
        elements.push(button);
    }
    elements.push(json!({
        "type": "button",
        "action_id": "acp_permission:cancel",
        "text": {"type": "plain_text", "text": "Cancel"},
        "accessibility_label": "Cancel",
        "value": format!("{id}:cancel"),
    }));
    blocks.push(json!({"type": "actions", "elements": elements}));
    blocks
}

fn has_remembered_options(options: &Value) -> bool {
    options.as_array().is_some_and(|options| {
        options.iter().any(|option| {
            matches!(
                option["kind"].as_str(),
                Some("allow_always" | "reject_always")
            )
        })
    })
}

fn format_closed_card_text(raw_head: String, outcome: &str) -> String {
    let head_budget = 2800usize.saturating_sub(outcome.chars().count() + 1);
    format!(
        "{}\n{outcome}",
        truncate_section_text(raw_head, head_budget)
    )
}

fn closed_card(
    id: &str,
    channel: &str,
    status: &str,
    tool: &Value,
    selected_kind: Option<&str>,
) -> (String, Vec<Value>) {
    let outcome = match (status, selected_kind) {
        ("approved", Some("allow_always")) => {
            "Always allow selected. Manage saved rules in your agent's approval settings."
        }
        ("denied", Some("reject_always")) => "Always deny selected. No permission granted.",
        ("approved", _) => "Approved once. Permission sent to the agent.",
        ("denied", _) => "Declined. No permission granted.",
        ("expired", _) => "Expired without approval. Ask the agent to try again when ready.",
        _ => "Cancelled. No permission granted.",
    };
    let raw_head = if is_direct_message_channel(channel)
        && let Some(preview) = dm_summary_lines(tool)
    {
        format!("{}\n{preview}", summary(tool))
    } else {
        summary(tool)
    };
    let text = format_closed_card_text(raw_head, outcome);
    (
        text.clone(),
        vec![
            json!({"type":"section","text":{"type":"plain_text","text":text},"accessory":details_accessory(id)}),
        ],
    )
}
pub async fn refresh_messages(home: &Path, c: &Config, slack: &Slack) -> Result<()> {
    let rows = {
        let store = Store::open(home)?;
        expire(&store, c)?;
        let mut stmt=store.db.prepare("SELECT id,channel,slack_ts,status,body,option_id FROM permissions WHERE slack_ts IS NOT NULL AND status<>'pending' AND shown_status<>status LIMIT 20")?;
        stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (id, channel, ts, status, body, option_id) in rows {
        let request: Value = serde_json::from_str(&body)?;
        let selected_kind = option_id.as_deref().and_then(|id| {
            request["options"]
                .as_array()?
                .iter()
                .find(|option| option["optionId"] == id)?["kind"]
                .as_str()
        });
        let (text, blocks) =
            closed_card(&id, &channel, &status, &request["toolCall"], selected_kind);
        if slack
            .call(
                "chat.update",
                json!({"channel":channel,"ts":ts,"text":text,"blocks":blocks}),
                false,
            )
            .await
            .is_ok()
        {
            Store::open(home)?.db.execute(
                "UPDATE permissions SET shown_status=?2 WHERE id=?1",
                params![id, status],
            )?;
        }
    }
    Ok(())
}
struct Pending {
    home: PathBuf,
    id: String,
}
impl Drop for Pending {
    fn drop(&mut self) {
        if let Ok(s) = Store::open(&self.home) {
            let _=s.db.execute("UPDATE permissions SET status='cancelled',actor='request ended',closed_at=?2 WHERE id=?1 AND status='pending'",params![&self.id,now_ms()]);
        }
        crate::work_status::changed(&self.home);
    }
}
fn wait_label(seconds: u64) -> String {
    if seconds == 1 {
        "1 second".into()
    } else if seconds == 60 {
        "1 minute".into()
    } else if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{} minutes", seconds / 60)
    } else {
        format!("{seconds} seconds")
    }
}
fn remaining_wait_label(milliseconds: i64) -> String {
    if milliseconds < 1000 {
        "less than a second".into()
    } else {
        wait_label((milliseconds / 1000) as u64)
    }
}
pub async fn request(
    c: &Config,
    home: &Path,
    input: &Value,
    session: &str,
    params: &Value,
) -> Result<Value> {
    let cancelled = cancellation("unavailable");
    let sender = input["trigger"]["sender"].as_str().unwrap_or("");
    let ctx = input["conversation"]["context"]
        .as_str()
        .context("Missing conversation")?;
    if c.acp.client.approvals_required && (input["trigger"]["bot"] != false || sender.is_empty()) {
        Store::open(home)?.audit(
            "permission_declined",
            json!({"context":ctx,"reason":"A human must initiate a turn that requires approval"}),
        )?;
        return Ok(cancelled);
    }
    ensure!(
        params["sessionId"] == session,
        "Permission belongs to a different session"
    );
    ensure!(
        params.to_string().len() <= 65536,
        "Permission request too large"
    );
    let supplied = params["options"]
        .as_array()
        .context("Missing permission options")?;
    let mut ids = std::collections::HashSet::new();
    for option in supplied {
        let id = option["optionId"]
            .as_str()
            .context("Missing permission option ID")?;
        ensure!(
            !id.is_empty() && ids.insert(id),
            "Permission option IDs must be unique and nonempty"
        );
    }
    let options: Vec<Value> = supplied
        .iter()
        .filter(|v| {
            matches!(
                v["kind"].as_str(),
                Some("allow_once" | "reject_once" | "allow_always" | "reject_always")
            )
        })
        .filter(|v| v["optionId"].as_str().is_some_and(|s| s.len() <= 512) && v["name"].is_string())
        .take(if c.acp.client.approvals_required {
            4
        } else {
            // Automatic policy may only select allow_once. A display limit
            // must not hide it behind multiple advertised persistent choices.
            usize::MAX
        })
        .cloned()
        .collect();
    if options.is_empty() {
        return Ok(cancelled);
    }
    let id = uuid::Uuid::new_v4().to_string();
    let channel = input["conversation"]["channel"]
        .as_str()
        .context("Missing channel")?;
    let thread = input["conversation"]["thread"].as_str().unwrap_or("");
    let job = input["job_id"].as_str().context("Missing job binding")?;
    let body = json!({"toolCall":params["toolCall"],"options":options});
    let current_config = Config::load(home)?;
    if current_config.revision != c.revision
        || current_config.acp.client.approvals_required != c.acp.client.approvals_required
    {
        return Ok(cancellation("policy_changed"));
    }
    if !c.acp.client.approvals_required {
        let s = Store::open(home)?;
        // Reserve the write transaction before reading freshness. A deferred
        // read-to-write upgrade can fail immediately with SQLITE_BUSY when
        // activity/reconnect writes race the approval, bypassing busy_timeout.
        let tx =
            rusqlite::Transaction::new_unchecked(&s.db, rusqlite::TransactionBehavior::Immediate)?;
        if !live_turn(&tx, &current_config, input)? {
            s.audit("permission_declined", json!({"context":ctx,"job_id":job,"tool_call_id":params["toolCall"]["toolCallId"],"reason":"The initiating turn or source is no longer current"}))?;
            tx.commit()?;
            return Ok(cancellation("source_changed"));
        }
        let Some(choice) = options.iter().find(|v| v["kind"] == "allow_once") else {
            s.audit("permission_declined", json!({"context":ctx,"job_id":job,"reason":"Automatic approval requires an advertised single-use allow option"}))?;
            tx.commit()?;
            return Ok(cancelled);
        };
        let created = now_ms();
        prune(&s)?;
        tx.execute("INSERT INTO permissions(id,job_id,context,session_id,approver,config_revision,created,expires,status,option_id,actor,channel,thread,shown_status,body,closed_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?7,'approved',?8,'policy:automatic',?9,?10,'approved',?11,?7)", params![id,job,ctx,session,sender,c.revision as i64,created,choice["optionId"].as_str(),channel,thread,body.to_string()])?;
        s.audit("permission_auto_approved", json!({"id":id,"context":ctx,"job_id":job,"session_id":session,"option_id":choice["optionId"],"actor":"policy:automatic","config_revision":c.revision}))?;
        tx.commit()?;
        return Ok(json!({"outcome":{"outcome":"selected","optionId":choice["optionId"]}}));
    }
    if !live_turn(&Store::open(home)?.db, &current_config, input)? {
        return Ok(cancelled);
    }
    let remaining = {
        let s = Store::open(home)?;
        let created = now_ms();
        let remaining = (1000 * c.acp.client.permission_timeout_seconds as i64)
            .saturating_sub(waiting_ms(&s, job, created)?);
        if remaining <= 0 {
            s.audit("permission_declined", json!({"context":ctx,"job_id":job,"reason":"This turn has used all of its human approval time; no permission granted"}))?;
            return Ok(cancelled);
        }
        let expires = created + remaining;
        prune(&s)?;
        s.db.execute("INSERT INTO permissions(id,job_id,context,session_id,approver,config_revision,created,expires,status,channel,thread,body) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,'pending',?9,?10,?11)",params![id,job,ctx,session,sender,c.revision as i64,created,expires,channel,thread,body.to_string()])?;
        if !live(&s, c, &id)? {
            s.db.execute(
                "UPDATE permissions SET status='cancelled' WHERE id=?1",
                [&id],
            )?;
            return Ok(cancelled);
        }
        s.audit(
            "permission_requested",
            json!({"id":id,"context":ctx,"session_id":session,"approver":sender,"expires":expires}),
        )?;
        remaining
    };
    let _pending = Pending {
        home: home.to_owned(),
        id: id.clone(),
    };
    crate::work_status::changed(home);
    let slack = Slack::new(c, c.secrets(home)?)?;
    let blocks = pending_blocks(&id, channel, &params["toolCall"], &options, remaining);
    let mut post = json!({"channel":channel,"client_msg_id":id,"text":"Agent permission needs your decision","blocks":blocks,"metadata":{"event_type":"acp_permission","event_payload":{"id":id}},"unfurl_links":false,"unfurl_media":false});
    if !thread.is_empty() {
        post["thread_ts"] = json!(thread);
    }
    let result = slack.call("chat.postMessage", post, false).await;
    let ts = match result {
        Ok(ref v) => v["ts"].as_str(),
        Err(_) => None,
    };
    let Some(ts) = ts else {
        Store::open(home)?.audit("permission_delivery_failed",json!({"id":id,"reason":"Approval request was not confirmed by Slack; no permission granted"}))?;
        return Ok(cancelled);
    };
    Store::open(home)?.db.execute(
        "UPDATE permissions SET slack_ts=?2,shown_status='pending' WHERE id=?1",
        params![id, ts],
    )?;
    loop {
        let current_config = Config::load(home)?;
        let s = Store::open(home)?;
        expire(&s, &current_config)?;
        let p = current(&s, &id)?.context("Permission disappeared")?;
        match p["status"].as_str().unwrap_or("cancelled") {
            "approved" | "denied" => {
                return Ok(json!({"outcome":{"outcome":"selected","optionId":p["option_id"]}}));
            }
            "pending" => {}
            "expired" => return Ok(cancellation("expired")),
            "cancelled" => return Ok(cancellation("source_changed")),
            _ => return Ok(cancelled),
        }
        drop(s);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn cancellation(reason: &str) -> Value {
    json!({"outcome":{"outcome":"cancelled"},"_meta":{"com.microsoft.amplifier.permission":{"reason":reason}}})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn closed_cards_retain_context_and_private_details_without_decision_buttons() {
        let tool = json!({"title":"Run repository checks","kind":"execute","rawInput":{"command":"PRIVATE COMMAND","cwd":"/repo/app"}});
        for status in ["approved", "denied", "expired", "cancelled"] {
            let (text, blocks) = closed_card("request-1", "C12345", status, &tool, None);
            assert!(text.contains("Run repository checks"));
            assert!(!text.contains("PRIVATE COMMAND"));
            assert!(!text.contains("/repo/app"));
            assert!(json!(blocks).to_string().contains("permission_details"));
            assert!(!json!(blocks).to_string().contains("acp_permission"));

            let (dm_text, dm_blocks) = closed_card("request-1", "D12345", status, &tool, None);
            assert!(dm_text.contains("Run repository checks"));
            assert!(dm_text.contains("Cwd: /repo/app"));
            assert!(dm_text.contains("+1 more field"));
            assert!(!dm_text.contains("PRIVATE COMMAND"));
            assert!(json!(dm_blocks).to_string().contains("permission_details"));
            assert!(!json!(dm_blocks).to_string().contains("acp_permission"));
        }
        assert!(
            closed_card("id", "C12345", "approved", &tool, None)
                .0
                .contains("Approved once")
        );
        assert!(
            closed_card("id", "C12345", "approved", &tool, Some("allow_always"))
                .0
                .contains("Always allow selected")
        );
        assert!(
            closed_card("id", "C12345", "expired", &tool, None)
                .0
                .contains("try again")
        );
    }
    fn example_permission() -> Value {
        let scope = json!({"Changes":["Change file-access settings"],"Scopes":["local"],"Applies to":"This conversation only, until Stop, revocation, or expiry.","Expires at":1794868606});
        json!({"status":"pending","request":{
            "toolCall":{"toolCallId":"capability:example","title":"Allow configuration changes?","kind":"other","content":[{"type":"content","content":{"type":"text","text":format!("Approval-flow check only. Request temporary permission for this conversation's local file-access settings for two minutes. Do not change settings or read/write files. Revoke this exact grant after approval.\n\n{scope}")}}]},
            "options":[{"optionId":"once-exact","kind":"allow_once","name":"Allow this request"},{"optionId":"deny-exact","kind":"reject_once","name":"Deny"},{"optionId":"always-exact","kind":"allow_always","name":"Always allow matching requests across this agent's chats"}]
        }})
    }
    #[test]
    fn permission_card_and_modal_render_fixture() {
        let permission = example_permission();
        let options = permission["request"]["options"].as_array().unwrap();
        let pending = pending_blocks(
            "request",
            "C12345",
            &permission["request"]["toolCall"],
            options,
            900000,
        );
        let card = json!(pending).to_string();
        assert!(card.contains("not how long permission lasts"));
        assert!(!card.contains("Type: other"));
        assert!(!card.contains("file-access settings"));
        let action_block = pending
            .iter()
            .find(|v| v["type"] == "actions")
            .expect("actions row");
        let buttons = action_block["elements"].as_array().unwrap();
        assert_eq!(
            buttons
                .iter()
                .map(|v| v["text"]["text"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["Allow once", "Deny", "Always allow", "Cancel"]
        );
        assert_eq!(buttons[0]["style"], "primary");
        assert_eq!(buttons[1]["style"], "danger");
        for (index, button) in buttons.iter().take(3).enumerate() {
            assert_eq!(button["value"], format!("request:{index}"));
            assert_eq!(button["action_id"], format!("acp_permission:{index}"));
            assert!(button["text"]["text"].as_str().unwrap().chars().count() <= 30);
            assert_eq!(button["accessibility_label"], button["text"]["text"]);
        }
        assert_eq!(buttons[3]["action_id"], "acp_permission:cancel");
        let modal = details_view(&permission);
        let text = modal["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["text"]["text"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Changes:\n  • Change file-access settings"));
        assert!(text.contains("Applies to: This conversation only"));
        assert!(text.contains("2026-11-16 22:36:46 UTC"));
        assert!(text.contains("Original numeric Expires at values (Unix seconds): [1794868606]"));
        assert!(text.contains("Always allow matching requests across this agent's chats"));
        assert_eq!(text.matches("Approval-flow check only").count(), 1);
        assert!(!text.contains("\\n"));
        let (_, approved) = closed_card(
            "request",
            "C12345",
            "approved",
            &permission["request"]["toolCall"],
            Some("allow_once"),
        );
        println!(
            "PERMISSION_UI_RENDER {}",
            json!({"pending":pending,"modal":modal,"approved":approved,"scope":"Locally generated Block Kit, not a real Slack screenshot"})
        );
    }
    #[test]
    fn private_details_preserve_unknown_data_and_malformed_text_without_public_leaks() {
        let mut p = example_permission();
        p["request"]["toolCall"]["rawInput"] = json!({"secret":"PRIVATE_SECRET"});
        p["request"]["toolCall"]["title"] =
            json!(format!("{} IMPORTANT_TITLE_TAIL", "x".repeat(1700)));
        p["request"]["options"][0]["futureRisk"] = json!("PRIVATE_CHOICE_RISK");
        p["request"]["toolCall"]["locations"] = json!([{"path":"/private/PRIVATE_PATH"}]);
        p["request"]["toolCall"]["content"][0]["content"]["annotations"] =
            json!({"extra":"PRIVATE_ANNOTATION"});
        p["request"]["toolCall"]["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"future-content","risk":"PRIVATE_RISK"}));
        p["request"]["toolCall"]["content"].as_array_mut().unwrap().push(json!({"type":"content","content":{"type":"text","text":"Literal <@everyone> & café 🛟\n\n{malformed JSON"}}));
        let modal = details_view(&p);
        let raw = modal.to_string();
        for marker in [
            "PRIVATE_SECRET",
            "IMPORTANT_TITLE_TAIL",
            "PRIVATE_CHOICE_RISK",
            "PRIVATE_PATH",
            "PRIVATE_ANNOTATION",
            "PRIVATE_RISK",
            "<@everyone>",
            "café 🛟",
            "{malformed JSON",
        ] {
            assert!(raw.contains(marker), "{marker}");
        }
        for block in modal["blocks"].as_array().unwrap() {
            assert_eq!(block["text"]["type"], "plain_text");
        }
        // In a shared channel, NO rawInput/content/location text ever appears on the card.
        let public = json!(pending_blocks(
            "id",
            "C12345",
            &p["request"]["toolCall"],
            p["request"]["options"].as_array().unwrap(),
            1000
        ))
        .to_string();
        assert!(!public.contains("PRIVATE_"));
        assert!(!public.contains("<@everyone>"));
        // Even in a 1:1 DM, sensitive keys (like "secret") are redacted from the inline summary.
        let dm = json!(pending_blocks(
            "id",
            "D12345",
            &p["request"]["toolCall"],
            p["request"]["options"].as_array().unwrap(),
            1000
        ))
        .to_string();
        assert!(!dm.contains("PRIVATE_SECRET"));
    }
    #[test]
    fn dm_cards_show_humanized_title_and_inline_summary_while_channels_keep_arguments_private() {
        let tool = json!({
            "toolCallId": "mcp-1",
            "title": "google-workspace / gmail_send_message",
            "rawInput": {
                "server": "google-workspace",
                "tool": "gmail_send_message",
                "arguments": {
                    "account": "krabach",
                    "to": "alice@example.com",
                    "subject": "Holiday dinner plans",
                    "x-api-key": "DO_NOT_LEAK_TOKEN",
                    "url": "https://user:pass@secret.example.com/?token=123",
                    "extra_note": "See you at 6pm"
                }
            }
        });
        let opts = vec![
            json!({"optionId": "once", "kind": "allow_once", "name": "Allow once"}),
            json!({"optionId": "always", "kind": "allow_always", "name": "Always allow"}),
            json!({"optionId": "deny", "kind": "reject_once", "name": "Decline"}),
        ];
        let dm_blocks = pending_blocks("id", "D0999", &tool, &opts, 300_000);
        let dm_text = json!(dm_blocks).to_string();
        assert!(dm_text.contains("Gmail send message (google-workspace)"));
        assert!(dm_text.contains("Account: krabach"));
        assert!(dm_text.contains("To: alice@example.com"));
        assert!(dm_text.contains("Subject: Holiday dinner plans"));
        assert!(dm_text.contains("Url: https://secret.example.com"));
        assert!(dm_text.contains("+1 more field"));
        assert!(!dm_text.contains("DO_NOT_LEAK_TOKEN"));
        assert!(!dm_text.contains("user:pass"));
        assert!(!dm_text.contains("token=123"));

        // Closed DM card retains the redacted summary alongside the outcome, while closed channel card omits it.
        let (closed_dm, closed_dm_blocks) =
            closed_card("id", "D0999", "approved", &tool, Some("allow_once"));
        assert!(closed_dm.contains("Gmail send message (google-workspace)"));
        assert!(closed_dm.contains("To: alice@example.com"));
        assert!(closed_dm.contains("Url: https://secret.example.com"));
        assert!(closed_dm.contains("Approved once."));
        assert!(!closed_dm.contains("DO_NOT_LEAK_TOKEN"));
        assert!(!closed_dm.contains("user:pass"));
        assert!(
            closed_dm_blocks[0]["text"]["text"]
                .as_str()
                .unwrap()
                .chars()
                .count()
                <= 2800
        );

        let (closed_chan, _) = closed_card("id", "C0999", "approved", &tool, Some("allow_once"));
        assert!(closed_chan.contains("Gmail send message (google-workspace)"));
        assert!(closed_chan.contains("Approved once."));
        assert!(!closed_chan.contains("alice@example.com"));
        assert!(!closed_chan.contains("secret.example.com"));

        // Modal retains raw exact tool title so exact tool identity is never lost.
        let modal_text = details_view(
            &json!({"status": "pending", "request": {"toolCall": tool, "options": opts}}),
        )
        .to_string();
        assert!(modal_text.contains("google-workspace / gmail_send_message"));

        // Non-MCP tools in 1:1 DMs show safe target metadata (path/url/etc.) while omitting file body content.
        let ws_tool = json!({
            "toolCallId": "ws-1",
            "title": "Write file",
            "rawInput": {"path": "/home/user/notes.md", "content": "Explicitly approved"}
        });
        let ws_dm = json!(pending_blocks("id", "D0999", &ws_tool, &opts, 300_000)).to_string();
        assert!(ws_dm.contains("Path: /home/user/notes.md"));
        assert!(ws_dm.contains("+1 more field"));
        assert!(!ws_dm.contains("Explicitly approved"));
        let ws_chan = json!(pending_blocks("id", "C0999", &ws_tool, &opts, 300_000)).to_string();
        assert!(!ws_chan.contains("/home/user/notes.md"));
        assert!(!ws_chan.contains("Explicitly approved"));

        // Non-MCP tool with locations fallback (no path in rawInput) surfaces Location in 1:1 DM only.
        let loc_tool = json!({
            "toolCallId": "loc-1",
            "title": "Edit file",
            "locations": [{"path": "/repo/src/lib.rs"}],
            "rawInput": {"old_string": "SECRET_OLD", "new_string": "SECRET_NEW"}
        });
        let loc_dm = json!(pending_blocks("id", "D0999", &loc_tool, &opts, 300_000)).to_string();
        assert!(loc_dm.contains("Location: /repo/src/lib.rs"));
        assert!(loc_dm.contains("+2 more fields"));
        assert!(!loc_dm.contains("SECRET_OLD"));
        assert!(!loc_dm.contains("SECRET_NEW"));
        let loc_chan = json!(pending_blocks("id", "C0999", &loc_tool, &opts, 300_000)).to_string();
        assert!(!loc_chan.contains("/repo/src/lib.rs"));

        // Nested MCP objects and arrays of objects are formatted concisely with secrets redacted and URLs sanitized.
        let nested_tool = json!({
            "toolCallId": "mcp-nested",
            "title": "calendar / create_event",
            "rawInput": {
                "server": "calendar",
                "tool": "create_event",
                "arguments": {
                    "event": {
                        "summary": "Dentist",
                        "start": "2026-12-24T10:00",
                        "url": "https://user:pass@cal.example.com:8443/events/42?token=leak#frag",
                        "api_key": "NESTED_SECRET"
                    },
                    "attendees": [
                        {"email": "bob@example.com", "secret": "ATTENDEE_SECRET"}
                    ],
                    "secret_only": {"token": "NEVER_SHOW"},
                    "webhook_url": "https://hooks.slack.com/services/T1/B1/SECRET_WEBHOOK",
                    "bad_url": "https://evil.com\\@good.com/p"
                }
            }
        });
        let nested_dm =
            json!(pending_blocks("id", "D0999", &nested_tool, &opts, 300_000)).to_string();
        assert!(nested_dm.contains("summary=Dentist"));
        assert!(nested_dm.contains("start=2026-12-24T10:00"));
        assert!(nested_dm.contains("https://cal.example.com:8443/events/42"));
        assert!(nested_dm.contains("email=bob@example.com"));
        assert!(nested_dm.contains("+3 more fields"));
        for secret in [
            "NESTED_SECRET",
            "ATTENDEE_SECRET",
            "NEVER_SHOW",
            "SECRET_WEBHOOK",
            "user:pass",
            "token=leak",
            "#frag",
            "evil.com",
        ] {
            assert!(!nested_dm.contains(secret), "unexpected leak: {secret}");
        }

        // Non-MCP tools use a strict allowlist: command args, scripts, env vars, and file/patch bodies stay in the modal.
        let exec_tool = json!({
            "toolCallId": "exec-1",
            "title": "Run shell command",
            "rawInput": {
                "cwd": "/repo/app",
                "command_line": "curl -H 'Authorization: Bearer SECRET_CMD'",
                "args": ["-H", "Authorization: Bearer SECRET_ARG"],
                "env_vars": {"API_TOKEN": "SECRET_ENV"},
                "script": "echo SECRET_SCRIPT",
                "file_text": "SECRET_FILE_TEXT",
                "old_str": "SECRET_OLD_STR",
                "new_str": "SECRET_NEW_STR",
                "code": "SECRET_CODE",
                "input": "SECRET_INPUT",
                "repo": "https://user:pass@github.com/org/repo.git?token=REPO_SECRET"
            }
        });
        let exec_dm = json!(pending_blocks("id", "D0999", &exec_tool, &opts, 300_000)).to_string();
        assert!(exec_dm.contains("Cwd: /repo/app"));
        assert!(exec_dm.contains("Repo: https://github.com/org/repo.git"));
        assert!(exec_dm.contains("+9 more fields"));
        for secret in [
            "SECRET_CMD",
            "SECRET_ARG",
            "SECRET_ENV",
            "SECRET_SCRIPT",
            "SECRET_FILE_TEXT",
            "SECRET_OLD_STR",
            "SECRET_NEW_STR",
            "SECRET_CODE",
            "SECRET_INPUT",
            "REPO_SECRET",
            "user:pass",
        ] {
            assert!(
                !exec_dm.contains(secret),
                "unexpected non-MCP leak: {secret}"
            );
        }

        // URL parser edge cases, array host-truncation safety, locations URL redaction, and sensitive key boundaries.
        let edge_tool = json!({
            "toolCallId": "mcp-edge",
            "title": "net / fetch_item",
            "rawInput": {
                "server": "net",
                "tool": "fetch_item",
                "arguments": {
                    "author": "alice",
                    "assigned_to": "bob",
                    "url1": "https://user:pa#ss@host.example.com/a?t=1",
                    "urlToFetch": "https://api.example.com/items/7;jsessionid=SESS_SECRET?q=1",
                    "urls": [
                        "https://one.example.com/a/very/long/path/segment/here",
                        "https://two.example.com/b/very/long/path/segment/here",
                        "https://accounts.google.com.evil.io/login"
                    ],
                    "dsn": "postgres://dbuser:dbpass@db.example.com/prod",
                    "long_url": format!("https://{}.example.com/path", "a".repeat(120)),
                    "discord_v10": "https://canary.discord.com/api/v10/webhooks/1/DISCORD_SECRET",
                    "private_key_pem": "PEM_SECRET",
                    "apiKeyValue": "APIKEY_VAL_SECRET",
                    "access_key_id": "ACCESS_KEY_SECRET",
                    "ssh_key_data": "SSH_KEY_SECRET",
                    "signing_key_pem": "SIGNING_KEY_SECRET",
                    "encryption_key": "ENC_SECRET",
                    "client_key": "CLIENT_SECRET",
                    "keys": ["K1"],
                    "pin": "1234",
                    "signature": "SIG_SECRET"
                }
            }
        });
        let edge_dm = json!(pending_blocks("id", "D0999", &edge_tool, &opts, 300_000)).to_string();
        assert!(edge_dm.contains("Author: alice"));
        assert!(edge_dm.contains("Assigned to: bob"));
        assert!(edge_dm.contains("UrlToFetch: https://api.example.com/items/7"));
        // Array of URLs must never truncate a later host into a misleading prefix.
        assert!(!edge_dm.contains("accounts.google.com\u{2026}"));
        for secret in [
            "user:pa",
            "SESS_SECRET",
            "dbuser",
            "dbpass",
            "DISCORD_SECRET",
            "PEM_SECRET",
            "APIKEY_VAL_SECRET",
            "ACCESS_KEY_SECRET",
            "SSH_KEY_SECRET",
            "SIGNING_KEY_SECRET",
            "ENC_SECRET",
            "CLIENT_SECRET",
            "K1",
            "1234",
            "SIG_SECRET",
            "aaaaaaa",
        ] {
            assert!(!edge_dm.contains(secret), "unexpected edge leak: {secret}");
        }
        // Origin exactly max_chars long with a path must not lose its last host char.
        let exact_origin = format!("https://{}.com", "a".repeat(98));
        assert_eq!(exact_origin.chars().count(), 110);
        assert_eq!(
            sanitize_url_host_and_path(&exact_origin, 110).as_deref(),
            Some(exact_origin.as_str())
        );
        assert_eq!(
            sanitize_url_host_and_path(&format!("{exact_origin}/secret"), 110),
            None
        );

        // Non-MCP locations[].path containing a URL with credentials/query is sanitized.
        let loc_url_tool = json!({
            "toolCallId": "loc-url",
            "title": "Read resource",
            "locations": [{"path": "https://user:LOCPASS@host.example/x?token=LOCTOKEN"}]
        });
        let loc_url_dm =
            json!(pending_blocks("id", "D0999", &loc_url_tool, &opts, 300_000)).to_string();
        assert!(loc_url_dm.contains("Location: https://host.example/x"));
        assert!(!loc_url_dm.contains("LOCPASS"));
        assert!(!loc_url_dm.contains("LOCTOKEN"));

        // truncate_section_text and closed_card truncation preserve exact 2800-char cap and outcome suffix.
        assert_eq!(
            truncate_section_text("a".repeat(3000), 2800)
                .chars()
                .count(),
            2800
        );
        assert!(truncate_section_text("a".repeat(3000), 2800).ends_with('…'));
        let oversized_tool = json!({
            "toolCallId": "mcp-long",
            "title": "x".repeat(1600),
            "rawInput": {
                "server": "srv",
                "tool": "act_now",
                "arguments": {
                    "account": "a".repeat(110),
                    "to": "b".repeat(110),
                    "subject": "c".repeat(110),
                    "title": "d".repeat(110),
                    "summary": "e".repeat(110)
                }
            }
        });
        let (closed_long, closed_long_blocks) = closed_card(
            "id",
            "D0999",
            "approved",
            &oversized_tool,
            Some("allow_once"),
        );
        assert!(closed_long.chars().count() <= 2800);
        assert!(closed_long.ends_with("Approved once. Permission sent to the agent."));
        assert!(
            closed_long_blocks[0]["text"]["text"]
                .as_str()
                .unwrap()
                .chars()
                .count()
                <= 2800
        );
        // Directly verify the production closed-card helper truncates oversized heads while preserving the outcome.
        let outcome = "Approved once. Permission sent to the agent.";
        let forced = format_closed_card_text("z".repeat(3200), outcome);
        assert_eq!(forced.chars().count(), 2800);
        assert!(forced.ends_with(&format!("…\n{outcome}")));

        // Oversized or bidi-injected keys are sanitized and bounded cleanly under Slack's 3000-char limit.
        let hostile_tool = json!({
            "toolCallId": "mcp-2",
            "title": "srv / act_now",
            "rawInput": {
                "server": "srv",
                "tool": "act_now",
                "arguments": {
                    format!("k\n\u{202e}{}", "z".repeat(4000)): "val\u{2028}injected"
                }
            }
        });
        let hostile_blocks = pending_blocks("id", "D0999", &hostile_tool, &opts, 300_000);
        let header_text = hostile_blocks[0]["text"]["text"].as_str().unwrap();
        assert!(header_text.chars().count() <= 2800);
        assert!(!header_text.contains('\u{202e}') && !header_text.contains('\u{2028}'));

        let chan_text = json!(pending_blocks("id", "C0999", &tool, &opts, 300_000)).to_string();
        assert!(chan_text.contains("Gmail send message (google-workspace)"));
        assert!(!chan_text.contains("alice@example.com"));
        assert!(!chan_text.contains("Holiday dinner plans"));
        assert!(!chan_text.contains("secret.example.com"));
        assert!(!chan_text.contains("DO_NOT_LEAK_TOKEN"));
    }
    #[test]
    fn custom_choices_keep_distinct_positions_and_full_private_wording() {
        let mut p = example_permission();
        p["request"]["options"] = json!([
            {"optionId":"narrow","kind":"allow_once","name":"Only allow the selected private file α"},
            {"optionId":"broad","kind":"allow_once","name":"Allow this request including its private folder β"},
            {"optionId":"never","kind":"reject_always","name":"Never allow this exact scope again"}
        ]);
        let opts = p["request"]["options"].as_array().unwrap();
        let blocks = pending_blocks("id", "C12345", &p["request"]["toolCall"], opts, 1000);
        let action_block = blocks.iter().find(|b| b["type"] == "actions").unwrap();
        let buttons = action_block["elements"].as_array().unwrap();
        assert_eq!(buttons[0]["text"]["text"], "Allow once · 1");
        assert_eq!(buttons[1]["text"]["text"], "Allow once · 2");
        assert_eq!(buttons[1]["value"], "id:1");
        let modal = details_view(&p).to_string();
        for option in opts {
            assert!(modal.contains(option["name"].as_str().unwrap()));
        }
        assert!(!json!(blocks).to_string().contains("private file"));
    }
    #[test]
    fn private_details_are_bounded_with_explicit_truncation_and_utf8_safe_sections() {
        let mut p = example_permission();
        p["request"]["toolCall"]["content"] =
            json!([{"type":"content","content":{"type":"text","text":"🛟".repeat(25000)}}]);
        let modal = details_view(&p);
        let blocks = modal["blocks"].as_array().unwrap();
        assert!(modal.to_string().contains(DETAILS_SHORTENED));
        assert!(blocks.len() <= 41);
        for block in blocks {
            assert!(block["text"]["text"].as_str().unwrap().chars().count() <= 3000);
        }
        p["request"]["toolCall"]["content"] = json!(
            (0..500)
                .map(|_| json!({"type":"content","content":{"type":"text","text":"short"}}))
                .collect::<Vec<_>>()
        );
        let modal = details_view(&p);
        assert!(modal["blocks"].as_array().unwrap().len() <= 41);
        assert!(modal.to_string().contains(DETAILS_SHORTENED));
    }
    #[test]
    fn pending_human_decision_survives_peer_reply_and_preserves_requester() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let mut c = Config::new("Test".into(), "owner".into());
        c.enabled = true;
        c.slack.team_id = "Ttest".into();
        c.attention.settle_ms = 0;
        let source = crate::model::Message {
            team: "Ttest".into(),
            channel: "Ctest".into(),
            thread: "".into(),
            ts: "123.0".into(),
            revision: "123.0".into(),
            sender: "Uhuman".into(),
            bot: false,
            text: "Build the assigned result".into(),
            deleted: false,
            files: vec![],
        };
        store.ingest("human", &source, true).unwrap();
        let job = store.claim(&c.attention).unwrap().unwrap();
        store.db.execute("INSERT INTO permissions(id,job_id,context,session_id,approver,config_revision,created,expires,status,channel,thread,body) VALUES('approval',?1,?2,'session','Uhuman',?3,?4,?5,'pending','Ctest','',?6)", params![job.id, job.context, c.revision as i64, now_ms(), now_ms()+60000, json!({"options":[{"optionId":"once","kind":"allow_once"}]}).to_string()]).unwrap();
        let mut peer = source.clone();
        peer.ts = "124.0".into();
        peer.revision = peer.ts.clone();
        peer.sender = "Ureviewer".into();
        peer.bot = true;
        peer.text = "I will review your result".into();
        store.ingest("peer", &peer, true).unwrap();
        expire(&store, &c).unwrap();
        assert!(live(&store, &c, "approval").unwrap());
        resolve(&store, &c, "approval", Some("once"), "owner", None).unwrap();
        let value = current(&store, "approval").unwrap().unwrap();
        assert_eq!(value["status"], "approved");
        assert_eq!(value["approver"], "Uhuman");
    }
    #[test]
    fn human_wait_is_union_of_bounded_intervals_for_only_this_job() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        for (id, job, start, end, status, closed) in [
            ("a", "job", 100, 900, "approved", Some(300)),
            ("b", "job", 200, 700, "pending", None),
            ("c", "other", 1, 900, "pending", None),
            ("d", "job", 800, 900, "pending", None),
        ] {
            s.db.execute("INSERT INTO permissions(id,job_id,context,session_id,approver,config_revision,created,expires,status,channel,thread,body,closed_at) VALUES(?1,?2,'ctx','session','Uowner',1,?3,?4,?5,'Droom','','{}',?6)",params![id,job,start,end,status,closed]).unwrap();
        }
        assert_eq!(waiting_ms(&s, "job", 500).unwrap(), 400);
        assert_eq!(waiting_ms(&s, "job", 1000).unwrap(), 700);
        assert_eq!(waiting_ms(&s, "absent", 1000).unwrap(), 0);
        assert_eq!(wait_label(900), "15 minutes");
    }
}
