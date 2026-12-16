use crate::{
    config::Config,
    model::{Message, context_id, now_ms},
    store::Store,
};
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::path::Path;

const MAX_ID_CHARS: usize = 128;
const MAX_NOTE_CHARS: usize = 2000;
const WAKE_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;

pub fn initialize(store: &Store) -> Result<()> {
    store.db.execute_batch(
        "CREATE TABLE IF NOT EXISTS wakes(
            context TEXT NOT NULL,
            id TEXT NOT NULL,
            note TEXT NOT NULL,
            queued INTEGER NOT NULL,
            reason TEXT NOT NULL DEFAULT '',
            job_id TEXT,
            created INTEGER NOT NULL,
            PRIMARY KEY(context, id)
        );
        CREATE INDEX IF NOT EXISTS wakes_created ON wakes(created);
        CREATE INDEX IF NOT EXISTS wakes_job ON wakes(job_id);",
    )?;
    Ok(())
}

pub fn tool() -> Value {
    json!({
        "name": "wake",
        "description": "Queue one turn for this Slack conversation when work held for it is due. Idempotent by id within the conversation: repeating an id returns the same answer without queuing a second turn. Grants no new authority.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "id": {"type": "string", "minLength": 1, "maxLength": MAX_ID_CHARS},
                "note": {"type": "string", "maxLength": MAX_NOTE_CHARS}
            },
            "required": ["id"],
            "additionalProperties": false
        },
        "annotations": {
            "readOnlyHint": false,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false
        }
    })
}

fn record_refusal(
    tx: &rusqlite::Transaction<'_>,
    context: &str,
    id: &str,
    note: &str,
    reason: &str,
    now: i64,
) -> Result<Value> {
    tx.execute(
        "INSERT INTO wakes(context,id,note,queued,reason,job_id,created) VALUES(?1,?2,?3,0,?4,NULL,?5)",
        params![context, id, note, reason, now],
    )?;
    Ok(json!({"queued": false, "id": id, "reason": reason}))
}

/// Queue at most one wake turn per `(conversation, id)` for out-of-band callers
/// (such as Vigil's `WAKE_NOW` protocol). Repeating a seen `id` returns the exact
/// prior answer without queuing a second turn, unless the queued job failed or was
/// superseded before any prompt attempt ran (in which case it reconciles to
/// `queued: false` so the caller can issue a fresh id).
pub fn request(
    home: &Path,
    c: &Config,
    channel: &str,
    thread: &str,
    grant_job_id: &str,
    id: &str,
    note: &str,
) -> Result<Value> {
    let id = id.trim();
    let note = note.trim();
    if id.is_empty() || id.chars().count() > MAX_ID_CHARS {
        return Ok(json!({
            "queued": false,
            "id": id,
            "reason": "Wake id must be between 1 and 128 characters."
        }));
    }
    if note.chars().count() > MAX_NOTE_CHARS {
        return Ok(json!({
            "queued": false,
            "id": id,
            "reason": "Wake note must be 2000 characters or fewer."
        }));
    }
    let context = context_id(&c.slack.team_id, channel, thread);
    let now = now_ms();
    let mut store = Store::open(home)?;
    let tx = store
        .db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

    let existing: Option<(i64, String, Option<String>)> = tx
        .query_row(
            "SELECT queued,reason,job_id FROM wakes WHERE context=?1 AND id=?2",
            params![context, id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((queued, reason, job_id)) = existing {
        if queued != 0 {
            // Reconcile dead wakes that never reached a prompt attempt so callers
            // do not poll a permanently undeliverable id forever.
            let undelivered_terminal = match job_id.as_deref() {
                Some(jid) => tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM jobs j WHERE j.id=?1 AND j.status IN ('failed','interrupted','superseded') AND NOT EXISTS(SELECT 1 FROM prompt_attempts p WHERE p.job_id=j.id))",
                        [jid],
                        |r| r.get::<_, bool>(0),
                    )?,
                None => false,
            };
            if undelivered_terminal {
                let note_reason = "Prior wake turn could not be delivered.";
                tx.execute(
                    "UPDATE wakes SET queued=0,reason=?3 WHERE context=?1 AND id=?2",
                    params![context, id, note_reason],
                )?;
                tx.commit()?;
                return Ok(json!({"queued": false, "id": id, "reason": note_reason}));
            }
            tx.commit()?;
            return Ok(json!({"queued": true, "id": id}));
        }
        tx.commit()?;
        return Ok(json!({"queued": false, "id": id, "reason": reason}));
    }

    // Bound historical wakes table without touching active jobs.
    tx.execute(
        "DELETE FROM wakes WHERE created<=?1 AND (job_id IS NULL OR NOT EXISTS(SELECT 1 FROM jobs j WHERE j.id=wakes.job_id AND j.status IN ('pending','running')))",
        [now - WAKE_RETENTION_MS],
    )?;

    if !c.enabled || !c.context.enabled {
        let answer = record_refusal(
            &tx,
            &context,
            id,
            note,
            "This Slack connector is disabled or conversation context is not enabled.",
            now,
        )?;
        tx.commit()?;
        return Ok(answer);
    }
    if !grant_job_id.is_empty() {
        let grant_running: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE id=?1 AND status='running')",
            [grant_job_id],
            |r| r.get(0),
        )?;
        if grant_running {
            let answer = record_refusal(
                &tx,
                &context,
                id,
                note,
                "Cannot call out-of-band wake while the granting turn is still running.",
                now,
            )?;
            tx.commit()?;
            return Ok(answer);
        }
    }
    let human_version: Option<i64> = tx
        .query_row(
            "SELECT human_version FROM contexts WHERE id=?1",
            [&context],
            |r| r.get(0),
        )
        .optional()?;
    let Some(version) = human_version else {
        let answer = record_refusal(
            &tx,
            &context,
            id,
            note,
            "No prior conversation exists to wake.",
            now,
        )?;
        tx.commit()?;
        return Ok(answer);
    };
    let pending_non_wake: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM jobs WHERE context=?1 AND status='pending' AND id NOT IN (SELECT job_id FROM wakes WHERE job_id IS NOT NULL))",
        [&context],
        |r| r.get(0),
    )?;
    if pending_non_wake {
        let answer = record_refusal(
            &tx,
            &context,
            id,
            note,
            "A newer turn is already pending for this conversation.",
            now,
        )?;
        tx.commit()?;
        return Ok(answer);
    }
    let pending_wake: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM wakes w JOIN jobs j ON j.id=w.job_id WHERE w.context=?1 AND w.queued=1 AND j.status='pending')",
        [&context],
        |r| r.get(0),
    )?;
    if pending_wake {
        let answer = record_refusal(
            &tx,
            &context,
            id,
            note,
            "A wake turn is already queued for this conversation.",
            now,
        )?;
        tx.commit()?;
        return Ok(answer);
    }

    let triggers: Vec<String> = tx
        .prepare(
            "SELECT trigger FROM jobs WHERE context=?1 ORDER BY created DESC, rowid DESC LIMIT 10",
        )?
        .query_map([&context], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut source = None;
    for raw in triggers {
        let Ok(message) = serde_json::from_str::<Message>(&raw) else {
            continue;
        };
        if message.deleted || !c.should_wake(&message.channel, &message.text) {
            continue;
        }
        let deleted_now: bool = tx
            .query_row(
                "SELECT json_extract(body,'$.deleted')=1 FROM messages WHERE channel=?1 AND ts=?2",
                params![message.channel, message.ts],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false);
        if !deleted_now {
            source = Some(raw);
            break;
        }
    }
    let Some(trigger_raw) = source else {
        let answer = record_refusal(
            &tx,
            &context,
            id,
            note,
            "Conversation is outside the configured wake scope.",
            now,
        )?;
        tx.commit()?;
        return Ok(answer);
    };

    let job_id = uuid::Uuid::new_v4().to_string();
    tx.execute(
        "INSERT INTO jobs(id,context,trigger,status,created,updated,version,note,available) VALUES(?1,?2,?3,'pending',?4,?4,?5,'Agent-requested wake',?4)",
        params![job_id, context, trigger_raw, now, version],
    )?;
    tx.execute(
        "INSERT INTO wakes(context,id,note,queued,reason,job_id,created) VALUES(?1,?2,?3,1,'',?4,?5)",
        params![context, id, note, job_id, now],
    )?;
    tx.execute(
        "INSERT INTO audit(time,kind,data) VALUES(?1,'wake_queued',?2)",
        params![
            now,
            json!({"id": id, "context": context, "job": job_id}).to_string()
        ],
    )?;
    tx.commit()?;
    Ok(json!({"queued": true, "id": id}))
}

pub fn input(home: &Path, job_id: &str) -> Result<Option<Value>> {
    let store = Store::open(home)?;
    Ok(store
        .db
        .query_row(
            "SELECT id,note FROM wakes WHERE job_id=?1 AND queued=1",
            [job_id],
            |r| {
                Ok(json!({
                    "source": "agent_wake",
                    "id": r.get::<_, String>(0)?,
                    "note": r.get::<_, String>(1)?,
                    "instructions": "Agent-requested wake. Nobody newly spoke in Slack. Check what you are holding for this conversation. Reply directly if something needs the user's attention; otherwise finish quietly or return {\"decision\":\"pass\",\"reason\":\"nothing_to_report\"}. This wake grants no additional authority."
                }))
            },
        )
        .optional()?)
}
