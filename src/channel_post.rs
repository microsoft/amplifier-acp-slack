//! An owner-authorized post from the agent's 1:1 DM with its owner into a Slack
//! channel that both the bot and the owner belong to. Delivery stays in the
//! ordinary public-speech journal, so an uncertain send is reconciled, never
//! repeated.
//!
//! The tool is offered only in a direct human turn inside the configured owner's
//! 1:1 DM — never in group channels, non-owner DMs, or unattended wake/follow-up
//! turns. Before queueing and again before every delivery attempt, the connector
//! verifies that the triggering DM still stands, the sender is the configured
//! owner, the target is an allowed non-DM/non-MPIM channel, and both the bot and
//! the owner are active members of that channel.
use crate::{
    config::Config,
    model::{Message, now_ms},
    slack::{Presence, Slack},
    store::Store,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;
use uuid::Uuid;

pub const TOOL: &str = "slack_post_channel";
const MAX_CHARS: usize = 8_000;
const MAX_PER_RESPONSE: i64 = 3;
const PREFIX: &str = "channel-post:";
const UNCONFIRMED_FOR_MS: i64 = 120_000;
const RECHECK_MS: i64 = 15_000;

const CHANGED: &str = "Not sent: the source DM, the configured owner, channel allowlist, or this connection changed after the post was accepted";
const MEMBERSHIP_LOST: &str = "Not sent: the bot or your owner is no longer a member of the target channel, or the channel is archived";
const UNCONFIRMED: &str =
    "Not sent: Slack could not confirm target channel membership or source DM";
const WAITING: &str =
    "Not sent yet: Slack could not confirm target channel membership or source DM";

#[derive(Clone, Serialize, Deserialize)]
struct Binding {
    adapter_id: String,
    team: String,
    bot_user: String,
    owner: String,
    target_channel: String,
    target_thread: String,
    #[serde(default)]
    text_sha256: String,
    source: Message,
}

impl Binding {
    fn new(
        c: &Config,
        target_channel: &str,
        target_thread: &str,
        text: &str,
        source: &Message,
    ) -> Self {
        Self {
            adapter_id: c.id.clone(),
            team: c.slack.team_id.clone(),
            bot_user: c.slack.bot_user_id.clone(),
            owner: c.context.owner_slack_user_id.clone(),
            target_channel: target_channel.to_owned(),
            target_thread: target_thread.to_owned(),
            text_sha256: text_digest(text),
            source: source.clone(),
        }
    }
}

fn text_digest(text: &str) -> String {
    let mut h = Sha256::new();
    h.update(text.trim_end().as_bytes());
    format!("{:x}", h.finalize())
}

pub fn initialize(s: &Store) -> Result<()> {
    s.db.execute_batch(
        "CREATE TABLE IF NOT EXISTS slack_channel_posts(
        job_id TEXT NOT NULL,message_id TEXT NOT NULL,binding TEXT NOT NULL,
        PRIMARY KEY(job_id,message_id));",
    )?;
    Ok(())
}

pub fn tool() -> Value {
    json!({"name":TOOL,
        "description":"Post a message to a Slack channel from your private 1:1 DM with your owner when the owner asks you to relay or announce something there. Only works on a direct human turn in the owner's 1:1 DM (never unattended wakes/follow-ups), only for allowed non-DM/non-MPIM channels (C.../G...) where both you and your owner are active members. Cannot send DMs or group DMs. Use slack_context_list first if you need the target channel_id. At most three posts per response. A pending or uncertain receipt is not delivery: call again with the exact same request_id and identical payload to check status, never to send a different message.",
        "inputSchema":{"type":"object","properties":{
            "request_id":{"type":"string","format":"uuid","description":"A new UUID for a new post; reuse the same UUID with identical arguments only to check delivery status"},
            "channel_id":{"type":"string","minLength":2,"maxLength":80,"description":"Target Slack channel ID (must start with C or G; DMs and group DMs are refused)"},
            "text":{"type":"string","minLength":1,"maxLength":MAX_CHARS,"description":"The message, in standard Markdown"},
            "thread_ts":{"type":"string","minLength":3,"maxLength":40,"description":"Optional Slack thread timestamp (e.g. 1734567890.123456) to reply inside a specific thread; omit the field to post to the main channel"}},
            "required":["request_id","channel_id","text"],"additionalProperties":false},
        "annotations":{"readOnlyHint":false,"destructiveHint":false,"idempotentHint":true,"openWorldHint":true}})
}

/// Listed only in a direct human turn inside the configured owner's 1:1 DM.
pub fn listed(c: &Config, owner_direct: bool) -> bool {
    owner_direct && !c.context.owner_slack_user_id.is_empty()
}

fn refusal(reason: &str) -> Value {
    json!({"accepted":false,"reason":reason})
}

struct Request {
    id: String,
    channel_id: String,
    thread_ts: String,
    text: String,
}

fn is_valid_channel_id(id: &str) -> bool {
    let mut chars = id.chars();
    matches!(chars.next(), Some('C' | 'G'))
        && (2..=80).contains(&id.len())
        && chars.all(|c| c.is_ascii_alphanumeric())
}

fn is_valid_nonempty_thread_ts(ts: &str) -> bool {
    if ts.is_empty() || ts.len() > 40 {
        return false;
    }
    let Some((secs, frac)) = ts.split_once('.') else {
        return false;
    };
    (1..=16).contains(&secs.len())
        && (1..=9).contains(&frac.len())
        && secs.bytes().all(|b| b.is_ascii_digit())
        && frac.bytes().all(|b| b.is_ascii_digit())
}

fn parse(args: &Value) -> std::result::Result<Request, &'static str> {
    let Some(object) = args.as_object() else {
        return Err("The arguments must be an object with request_id, channel_id, and text.");
    };
    if object
        .keys()
        .any(|key| !["request_id", "channel_id", "text", "thread_ts"].contains(&key.as_str()))
    {
        return Err("Only request_id, channel_id, text, and optional thread_ts are accepted.");
    }
    let Some(id) = args["request_id"]
        .as_str()
        .and_then(|value| Uuid::parse_str(value).ok())
    else {
        return Err("request_id must be a UUID.");
    };
    let Some(channel_id) = args["channel_id"].as_str().map(str::trim) else {
        return Err("channel_id must be a Slack channel ID starting with C or G.");
    };
    if !is_valid_channel_id(channel_id) {
        return Err(
            "channel_id must be a valid non-DM Slack channel ID starting with C or G (DMs are not allowed).",
        );
    }
    let thread_ts = match args.get("thread_ts") {
        None => String::new(),
        Some(Value::String(ts)) => {
            let trimmed = ts.trim();
            if !is_valid_nonempty_thread_ts(trimmed) {
                return Err(
                    "thread_ts must be a valid Slack timestamp like 1734567890.123456 (omit thread_ts to post to the main channel).",
                );
            }
            trimmed.to_owned()
        }
        Some(_) => {
            return Err(
                "thread_ts must be a valid Slack timestamp string (omit thread_ts to post to the main channel).",
            );
        }
    };
    let Some(text) = args["text"].as_str() else {
        return Err("text must be the message to post.");
    };
    if text.trim().is_empty() {
        return Err("text must not be empty.");
    }
    if text.chars().count() > MAX_CHARS {
        return Err("The message is over 8,000 characters. Keep channel relays concise.");
    }
    Ok(Request {
        id: id.to_string(),
        channel_id: channel_id.to_owned(),
        thread_ts,
        text: text.to_owned(),
    })
}

fn matches_request(bound: &Binding, req: &Request) -> bool {
    bound.target_channel == req.channel_id
        && bound.target_thread == req.thread_ts
        && bound.text_sha256 == text_digest(&req.text)
}

/// Look up an existing receipt for `request` scoped to `source_dm_channel`.
/// Rejects conflicting reuse of `request.id` with a different channel, thread, or text.
fn receipt_for_request(
    db: &Connection,
    source_dm_channel: &str,
    req: &Request,
) -> Result<Option<Value>> {
    let message = format!("{PREFIX}{}", req.id);
    let saved_row: Option<(String, String)> = db
        .query_row(
            "SELECT job_id, binding FROM slack_channel_posts WHERE message_id=?1 AND json_extract(binding,'$.source.channel')=?2 ORDER BY rowid DESC LIMIT 1",
            params![message, source_dm_channel],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((saved_job, raw_binding)) = saved_row else {
        return Ok(None);
    };
    let bound: Binding = serde_json::from_str(&raw_binding)?;
    if !matches_request(&bound, req) {
        return Ok(Some(refusal(
            "request_id was already used for a different channel post (channel, thread, or text differs). Generate a new UUID for a new message.",
        )));
    }
    receipt(db, &saved_job, &req.id)
}

fn receipt(db: &Connection, job: &str, request: &str) -> Result<Option<Value>> {
    let message = format!("{PREFIX}{request}");
    let receipts = db
        .prepare(
            "SELECT p.id,p.status,p.slack_ts,p.note,p.channel,p.thread FROM public_speech p JOIN slack_channel_posts b ON b.job_id=p.job_id AND b.message_id=p.message_id WHERE p.job_id=?1 AND p.message_id=?2 ORDER BY p.part",
        )?
        .query_map(params![job, message], |r| {
            Ok(json!({"id":r.get::<_,String>(0)?,"status":r.get::<_,String>(1)?,
                "slack_message_id":r.get::<_,Option<String>>(2)?,"note":r.get::<_,String>(3)?,
                "conversation_id":r.get::<_,String>(4)?,"thread_ts":r.get::<_,String>(5)?}))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if receipts.is_empty() {
        return Ok(None);
    }
    let status = if receipts.iter().all(|r| r["status"] == "sent") {
        "sent"
    } else if receipts.iter().any(|r| r["status"] == "uncertain") {
        "uncertain"
    } else if receipts.iter().any(|r| r["status"] == "failed") {
        "failed"
    } else if receipts.iter().any(|r| r["status"] == "cancelled") {
        "cancelled"
    } else {
        "pending"
    };
    let delivery = match status {
        "sent" => "Delivered to the target Slack channel.",
        "failed" | "cancelled" => {
            "Not delivered, and it will not be sent later. The receipt notes say why."
        }
        _ => {
            "A pending or uncertain receipt is not delivery. Check it with this request_id; do not send it again under another."
        }
    };
    Ok(Some(json!({
        "accepted": true,
        "request_id": request,
        "channel_id": receipts[0]["conversation_id"],
        "thread_ts": receipts[0]["thread_ts"],
        "status": status,
        "receipts": receipts,
        "delivery": delivery,
    })))
}

fn sent_for(db: &Connection, job: &str) -> Result<i64> {
    Ok(db.query_row(
        "SELECT COUNT(*) FROM slack_channel_posts WHERE job_id=?1",
        [job],
        |r| r.get(0),
    )?)
}

fn is_synthetic_job(db: &Connection, job: &str) -> Result<bool> {
    let from_wake: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM wakes WHERE job_id=?1)",
        [job],
        |r| r.get(0),
    )?;
    if from_wake {
        return Ok(true);
    }
    let from_followup: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM followups WHERE child=?1)",
        [job],
        |r| r.get(0),
    )?;
    Ok(from_followup)
}

fn binding(db: &Connection, delivery: &str) -> Result<Option<Binding>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT b.binding FROM public_speech p JOIN slack_channel_posts b ON b.job_id=p.job_id AND b.message_id=p.message_id WHERE p.id=?1",
            [delivery],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

fn dm_source_holds(db: &Connection, c: &Config, source: &Message, owner: &str) -> Result<bool> {
    Ok(source.channel.starts_with('D')
        && !source.bot
        && !owner.is_empty()
        && source.sender == owner
        && crate::huddles::current_reply_source(db, c, source)?)
}

fn holds(db: &Connection, c: &Config, delivery: &str, bound: &Binding) -> Result<bool> {
    let (channel, thread): (String, String) = db.query_row(
        "SELECT channel,thread FROM public_speech WHERE id=?1",
        [delivery],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(bound.adapter_id == c.id
        && bound.team == c.slack.team_id
        && bound.bot_user == c.slack.bot_user_id
        && !bound.owner.is_empty()
        && bound.owner == c.context.owner_slack_user_id
        && is_valid_channel_id(&bound.target_channel)
        && c.allows(&bound.target_channel, "")
        && channel == bound.target_channel
        && thread == bound.target_thread
        && dm_source_holds(db, c, &bound.source, &bound.owner)?)
}

fn withdraw(db: &Connection, delivery: &str, note: &str) -> Result<()> {
    let (job, message): (String, String) = db.query_row(
        "SELECT job_id,message_id FROM public_speech WHERE id=?1",
        [delivery],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    db.execute(
        "UPDATE public_speech SET status='cancelled',note=?3 WHERE job_id=?1 AND message_id=?2 AND status IN ('ready','sending')",
        params![job, message, note],
    )?;
    db.execute(
        "INSERT INTO audit(time,kind,data) VALUES(?1,'channel_post_withheld',?2)",
        params![
            now_ms(),
            json!({"job_id":job,"id":delivery,"reason":note}).to_string()
        ],
    )?;
    Ok(())
}

pub(crate) fn claimable(db: &Connection, c: &Config, delivery: &str) -> Result<bool> {
    let Some(bound) = binding(db, delivery)? else {
        return Ok(true);
    };
    if holds(db, c, delivery, &bound)? {
        return Ok(true);
    }
    withdraw(db, delivery, CHANGED)?;
    Ok(false)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetAccess {
    Allowed,
    Denied,
    Unknown,
}

fn channel_info_is_allowed_channel(info: &Value, expected_channel_id: &str) -> bool {
    let ch = &info["channel"];
    ch["id"].as_str() == Some(expected_channel_id)
        && ch["is_im"] != true
        && ch["is_mpim"] != true
        && ch["is_archived"] != true
        && ch["is_member"] == true
        && (ch["is_channel"] == true || ch["is_group"] == true || ch["is_private"] == true)
}

async fn check_target_channel(client: &Slack, c: &Config, channel_id: &str) -> TargetAccess {
    let info = match client
        .call("conversations.info", json!({"channel": channel_id}), false)
        .await
    {
        Ok(v) => v,
        Err(crate::slack::ApiError::Rejected(_)) => return TargetAccess::Denied,
        Err(_) => return TargetAccess::Unknown,
    };
    if !channel_info_is_allowed_channel(&info, channel_id) {
        return TargetAccess::Denied;
    }
    match client.owner_presence(c, channel_id).await {
        Presence::Member => TargetAccess::Allowed,
        Presence::Absent => TargetAccess::Denied,
        Presence::Unknown => TargetAccess::Unknown,
    }
}

pub(crate) async fn authorize_delivery(
    home: &Path,
    c: &Config,
    delivery: &str,
    client: &Slack,
) -> Result<bool> {
    let (bound, first) = {
        let s = Store::open(home)?;
        let Some(bound) = binding(&s.db, delivery)? else {
            return Ok(true);
        };
        if !holds(&s.db, c, delivery, &bound)? {
            withdraw(&s.db, delivery, CHANGED)?;
            return Ok(false);
        }
        let first: i64 = s.db.query_row(
            "SELECT attempted FROM public_speech WHERE id=?1",
            [delivery],
            |r| r.get(0),
        )?;
        (bound, first)
    };
    let mut access = check_target_channel(client, c, &bound.target_channel).await;
    if access == TargetAccess::Allowed
        && client
            .authorize_continuation(c, &bound.source)
            .await
            .is_err()
    {
        access = TargetAccess::Unknown;
    }
    let s = Store::open(home)?;
    match access {
        TargetAccess::Allowed => match Config::load(home) {
            Ok(latest) if holds(&s.db, &latest, delivery, &bound)? => return Ok(true),
            Ok(_) => withdraw(&s.db, delivery, CHANGED)?,
            Err(_) if now_ms() - first > UNCONFIRMED_FOR_MS => {
                withdraw(&s.db, delivery, UNCONFIRMED)?
            }
            Err(_) => {
                crate::public_speech::settle(&s, delivery, "ready", None, WAITING, RECHECK_MS)?
            }
        },
        TargetAccess::Denied => withdraw(&s.db, delivery, MEMBERSHIP_LOST)?,
        TargetAccess::Unknown if now_ms() - first > UNCONFIRMED_FOR_MS => {
            withdraw(&s.db, delivery, UNCONFIRMED)?
        }
        TargetAccess::Unknown => {
            crate::public_speech::settle(&s, delivery, "ready", None, WAITING, RECHECK_MS)?
        }
    }
    Ok(false)
}

fn save(s: &mut Store, c: &Config, job: &str, request: &Request, bound: &Binding) -> Result<Value> {
    let tx =
        s.db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let Some(existing) = receipt_for_request(&tx, &bound.source.channel, request)? {
        return Ok(existing);
    }
    if is_synthetic_job(&tx, job)? {
        return Ok(refusal(
            "Unattended wake or follow-up turns cannot post to other channels; only a direct message from your owner can.",
        ));
    }
    let current = crate::huddles::reply_job_source(&tx, c, job)?;
    ensure!(
        serde_json::to_value(&current)? == serde_json::to_value(&bound.source)?
            && dm_source_holds(&tx, c, &current, &bound.owner)?,
        "The owner DM source changed while the channel post was checked"
    );
    if sent_for(&tx, job)? >= MAX_PER_RESPONSE {
        return Ok(refusal(
            "This response has already posted three channel messages. Combine remaining updates into one message.",
        ));
    }
    let message = format!("{PREFIX}{}", request.id);
    let ids = crate::public_speech::enqueue_routed(
        &tx,
        job,
        &message,
        request.text.trim_end(),
        &bound.target_channel,
        &bound.target_thread,
    )?;
    ensure!(!ids.is_empty(), "A channel post cannot be empty");
    tx.execute(
        "INSERT INTO slack_channel_posts(job_id,message_id,binding) VALUES(?1,?2,?3)",
        params![job, message, serde_json::to_string(bound)?],
    )?;
    tx.execute(
        "INSERT INTO audit(time,kind,data) VALUES(?1,'channel_post_ready',?2)",
        params![
            now_ms(),
            json!({
                "job_id": job,
                "request_id": request.id,
                "channel_id": bound.target_channel,
                "thread_ts": bound.target_thread,
                "parts": ids.len(),
            })
            .to_string()
        ],
    )?;
    let saved = receipt(&tx, job, &request.id)?.context("Channel post was not saved")?;
    tx.commit()?;
    Ok(saved)
}

pub async fn call(c: &Config, home: &Path, job: &str, args: &Value) -> Result<Value> {
    let request = match parse(args) {
        Ok(request) => request,
        Err(reason) => return Ok(refusal(reason)),
    };
    let mut s = Store::open(home)?;
    let owner = c.context.owner_slack_user_id.as_str();
    if owner.is_empty() {
        return Ok(refusal(
            "This connection has no configured owner_slack_user_id, so cross-channel posting is unavailable.",
        ));
    }
    if is_synthetic_job(&s.db, job)? {
        return Ok(refusal(
            "Unattended wake or follow-up turns cannot post to other channels; only a direct message from your owner can.",
        ));
    }
    let Ok(source) = crate::huddles::reply_job_source(&s.db, c, job) else {
        return Ok(refusal(
            "This response's source conversation changed, so nothing was sent.",
        ));
    };
    if !source.channel.starts_with('D') || source.bot || source.sender != owner {
        return Ok(refusal(
            "slack_post_channel is only allowed from your configured owner's 1:1 DM, so nothing was sent.",
        ));
    }
    if let Some(existing) = receipt_for_request(&s.db, &source.channel, &request)? {
        return Ok(existing);
    }
    if !c.allows(&request.channel_id, "") {
        return Ok(refusal(
            "Target channel is not allowed by this connector's channel policy, so nothing was sent.",
        ));
    }
    let client = Slack::new(c, c.secrets(home)?)?;
    if client.authorize_continuation(c, &source).await.is_err() {
        return Ok(refusal(
            "The owner DM trigger could not be confirmed with Slack, so nothing was sent.",
        ));
    }
    match check_target_channel(&client, c, &request.channel_id).await {
        TargetAccess::Allowed => {}
        TargetAccess::Denied => {
            return Ok(refusal(
                "Target channel must be an active non-DM, non-MPIM channel where both you and your owner are members. Nothing was sent.",
            ));
        }
        TargetAccess::Unknown => {
            return Ok(refusal(
                "Slack could not confirm target channel membership, so nothing was sent.",
            ));
        }
    }
    let bound = Binding::new(
        c,
        &request.channel_id,
        &request.thread_ts,
        &request.text,
        &source,
    );
    match save(&mut s, c, job, &request, &bound) {
        Ok(saved) => Ok(saved),
        Err(_) => Ok(refusal(
            "The owner DM changed while checking the post, so nothing was sent.",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Message;
    use tempfile::tempdir;

    fn dm_message(sender: &str, bot: bool) -> Message {
        Message {
            team: "T1".into(),
            channel: "DOWNER".into(),
            thread: String::new(),
            ts: "1700000001.000100".into(),
            revision: "1700000001.000100".into(),
            sender: sender.into(),
            bot,
            text: "Please post this to #my-bots".into(),
            deleted: false,
            files: vec![],
        }
    }

    fn test_config() -> Config {
        let mut c = Config::new("Test".into(), "owner".into());
        c.enabled = true;
        c.slack.team_id = "T1".into();
        c.slack.bot_user_id = "UBOT".into();
        c.slack.allow_dms = true;
        c.context.owner_slack_user_id = "UOWNER".into();
        c.attention.settle_ms = 0;
        c
    }

    #[test]
    fn listed_only_in_owner_direct_conversation() {
        let mut c = test_config();
        assert!(listed(&c, true));
        assert!(!listed(&c, false));
        c.context.owner_slack_user_id.clear();
        assert!(!listed(&c, true));
    }

    #[test]
    fn parse_enforces_non_dm_channel_strict_thread_ts_and_bounds() {
        let id = Uuid::new_v4().to_string();
        assert!(parse(&json!({"request_id":id,"channel_id":"C0CTEACHE93","text":"Hello"})).is_ok());
        assert!(
            parse(&json!({"request_id":id,"channel_id":"G0PRIVATE","text":"Hi","thread_ts":"1700000001.000100"}))
                .is_ok()
        );
        // DMs, empty text, explicit null/empty thread_ts, unknown keys, and bad thread_ts are refused.
        assert!(parse(&json!({"request_id":id,"channel_id":"D12345","text":"No DMs"})).is_err());
        assert!(parse(&json!({"request_id":id,"channel_id":"C0CTEACHE93","text":"   "})).is_err());
        assert!(
            parse(&json!({"request_id":id,"channel_id":"C0CTEACHE93","text":"Hi","thread_ts":""}))
                .is_err()
        );
        assert!(
            parse(
                &json!({"request_id":id,"channel_id":"C0CTEACHE93","text":"Hi","thread_ts":null})
            )
            .is_err()
        );
        assert!(
            parse(&json!({"request_id":id,"channel_id":"C0CTEACHE93","text":"Hi","thread_ts":"not-a-ts"}))
                .is_err()
        );
        assert!(
            parse(&json!({"request_id":id,"channel_id":"C0CTEACHE93","text":"Hi","extra":1}))
                .is_err()
        );
        assert!(
            parse(&json!({"request_id":id,"channel_id":"C0CTEACHE93","text":"x".repeat(MAX_CHARS + 1)}))
                .is_err()
        );
    }

    #[test]
    fn channel_info_rejects_mpims_dms_archived_non_member_and_id_mismatch() {
        assert!(channel_info_is_allowed_channel(
            &json!({"channel":{"id":"C123","is_channel":true,"is_member":true,"is_im":false,"is_mpim":false,"is_archived":false}}),
            "C123"
        ));
        assert!(channel_info_is_allowed_channel(
            &json!({"channel":{"id":"G123","is_private":true,"is_member":true,"is_im":false,"is_mpim":false,"is_archived":false}}),
            "G123"
        ));
        // MPIMs (group DMs), 1:1 DMs, archived, non-member, and mismatched IDs are all denied.
        assert!(!channel_info_is_allowed_channel(
            &json!({"channel":{"id":"G123","is_group":true,"is_mpim":true,"is_member":true}}),
            "G123"
        ));
        assert!(!channel_info_is_allowed_channel(
            &json!({"channel":{"id":"C123","is_channel":true,"is_im":true,"is_member":true}}),
            "C123"
        ));
        assert!(!channel_info_is_allowed_channel(
            &json!({"channel":{"id":"C123","is_channel":true,"is_archived":true,"is_member":true}}),
            "C123"
        ));
        assert!(!channel_info_is_allowed_channel(
            &json!({"channel":{"id":"C123","is_channel":true,"is_member":false}}),
            "C123"
        ));
        assert!(!channel_info_is_allowed_channel(
            &json!({"channel":{"id":"COTHER","is_channel":true,"is_member":true}}),
            "C123"
        ));
        // Missing positive channel-type evidence (no is_channel/is_group/is_private) is also denied.
        assert!(!channel_info_is_allowed_channel(
            &json!({"channel":{"id":"C123","is_member":true,"is_im":false,"is_mpim":false,"is_archived":false}}),
            "C123"
        ));
    }

    #[test]
    fn save_is_idempotent_rejects_uuid_conflicts_and_withdrawn_on_dm_or_allowlist_change() {
        let dir = tempdir().unwrap();
        let mut s = Store::open(dir.path()).unwrap();
        let mut c = test_config();
        let source = dm_message("UOWNER", false);
        s.ingest("ev1", &source, true).unwrap();
        let job = s.claim(&c.attention).unwrap().unwrap();
        let bound = Binding::new(&c, "C0CTEACHE93", "", "First", &source);

        let shared_id = Uuid::new_v4().to_string();
        let r1 = parse(&json!({"request_id":shared_id,"channel_id":"C0CTEACHE93","text":"First"}))
            .unwrap();
        let first = save(&mut s, &c, &job.id, &r1, &bound).unwrap();
        assert_eq!(first["accepted"], true);
        assert_eq!(first["channel_id"], "C0CTEACHE93");

        // Identical replay with same request_id returns saved receipt without incrementing count.
        let replay = save(&mut s, &c, &job.id, &r1, &bound).unwrap();
        assert_eq!(replay["receipts"], first["receipts"]);
        assert_eq!(sent_for(&s.db, &job.id).unwrap(), 1);

        // Conflicting reuse of same request_id with different text, channel, or thread_ts is refused!
        for conflict_args in [
            json!({"request_id":shared_id,"channel_id":"C0CTEACHE93","text":"Different text"}),
            json!({"request_id":shared_id,"channel_id":"C0OTHERCHAN","text":"First"}),
            json!({"request_id":shared_id,"channel_id":"C0CTEACHE93","text":"First","thread_ts":"1700000001.000100"}),
        ] {
            let conflict = parse(&conflict_args).unwrap();
            let conflict_res = save(&mut s, &c, &job.id, &conflict, &bound).unwrap();
            assert_eq!(conflict_res["accepted"], false);
            assert!(
                conflict_res["reason"]
                    .as_str()
                    .unwrap()
                    .contains("already used")
            );
        }
        // Cross-DM lookup isolation: another DM channel does not see DOWNER's receipt.
        assert!(
            receipt_for_request(&s.db, "DOTHERDM", &r1)
                .unwrap()
                .is_none()
        );

        // Two more posts succeed, fourth is refused.
        for label in ["Second", "Third"] {
            let req = parse(&json!({"request_id":Uuid::new_v4().to_string(),"channel_id":"C0CTEACHE93","text":label})).unwrap();
            let b = Binding::new(&c, "C0CTEACHE93", "", label, &source);
            assert_eq!(
                save(&mut s, &c, &job.id, &req, &b).unwrap()["accepted"],
                true
            );
        }
        let r4 = parse(&json!({"request_id":Uuid::new_v4().to_string(),"channel_id":"C0CTEACHE93","text":"Fourth"})).unwrap();
        let b4 = Binding::new(&c, "C0CTEACHE93", "", "Fourth", &source);
        assert_eq!(
            save(&mut s, &c, &job.id, &r4, &b4).unwrap()["accepted"],
            false
        );

        // Removing ONLY the target channel from allowlist (while keeping DM allowed) withdraws delivery.
        let delivery_id = first["receipts"][0]["id"].as_str().unwrap();
        assert!(claimable(&s.db, &c, delivery_id).unwrap());
        c.slack.channels = vec!["DOWNER".into(), "COTHER".into()];
        assert!(!claimable(&s.db, &c, delivery_id).unwrap());
        let after = receipt(&s.db, &job.id, &r1.id).unwrap().unwrap();
        assert_eq!(after["status"], "cancelled");

        // Editing the owner's DM source also withdraws remaining pending posts cleanly.
        c.slack.channels.clear();
        let mut edited = source.clone();
        edited.revision = "1700000002.000200".into();
        edited.text = "Never mind, do not post".into();
        s.ingest("ev2", &edited, true).unwrap();
        let second_id =
            s.db.query_row(
                "SELECT id FROM public_speech WHERE status='ready' LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap();
        assert!(!claimable(&s.db, &c, &second_id).unwrap());
    }

    #[test]
    fn synthetic_wake_or_followup_jobs_cannot_save_channel_posts() {
        let dir = tempdir().unwrap();
        let mut s = Store::open(dir.path()).unwrap();
        let c = test_config();
        let source = dm_message("UOWNER", false);
        s.ingest("ev1", &source, true).unwrap();
        let job = s.claim(&c.attention).unwrap().unwrap();
        // Mark job as synthetic wake job
        s.db.execute(
            "INSERT INTO wakes(context,id,note,queued,reason,job_id,created) VALUES('ctx','w1','goal',0,'',?1,0)",
            [&job.id],
        )
        .unwrap();
        let req = parse(&json!({"request_id":Uuid::new_v4().to_string(),"channel_id":"C0CTEACHE93","text":"Unattended"})).unwrap();
        let bound = Binding::new(&c, "C0CTEACHE93", "", "Unattended", &source);
        let res = save(&mut s, &c, &job.id, &req, &bound).unwrap();
        assert_eq!(res["accepted"], false);
        assert!(res["reason"].as_str().unwrap().contains("Unattended"));

        // Follow-up child jobs are also blocked.
        s.db.execute("DELETE FROM wakes", []).unwrap();
        s.db.execute(
            "INSERT INTO followups(parent,root,depth,deadline,available,goal,endpoint,child,status) VALUES('p1','r1',1,0,0,'goal','ep',?1,'running')",
            [&job.id],
        )
        .unwrap();
        let res_fu = save(&mut s, &c, &job.id, &req, &bound).unwrap();
        assert_eq!(res_fu["accepted"], false);
        assert!(res_fu["reason"].as_str().unwrap().contains("Unattended"));
    }
}
