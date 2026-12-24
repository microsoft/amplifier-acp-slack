//! Prospective, non-authoritative ACP endpoint observations, never tool payloads.
//! Management observe authority is NOT an ACP conversation/audience grant.
use crate::{config::Config, model::now_ms, store::Store, submissions::Source};
use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const MAX_CALLS: i64 = 100;
pub const MAX_ATTEMPTS: i64 = 1000;
pub const IDENTITY_META: &str = "com.microsoft.amplifier.tool";

/// The selected endpoint advertises this optional profile. Advertisement alone
/// is not independent proof that an arbitrary peer is trustworthy.
pub fn identity_profile(init: &Value) -> bool {
    let profile = &init["agentCapabilities"]["_meta"][IDENTITY_META];
    profile.as_object().is_some_and(|p| p.len() == 1) && profile["version"].as_u64() == Some(1)
}

fn identity(update: &Value) -> Option<String> {
    // Inspect only selected bounded fields, never stringify/clone arbitrary
    // namespace values, content, raw input/output or the whole update.
    let value = update["_meta"][IDENTITY_META].as_object()?;
    if value.get("version")?.as_u64()? != 1 {
        return None;
    }
    let name = value.get("name")?.as_str().filter(|s| token(s))?;
    let projected = match value.get("kind")?.as_str()? {
        "builtin" if value.len() == 3 => json!({"version":1,"kind":"builtin","name":name}),
        "mcp" if value.len() == 4 => {
            let server = value.get("server")?.as_str().filter(|s| token(s))?;
            json!({"version":1,"kind":"mcp","server":server,"name":name})
        }
        _ => return None,
    };
    serde_json::to_string(&projected).ok()
}

/// Origin is connector control flow, never a conclusion drawn from old source
/// text. Continuations/wakes can carry a copied human trigger.
#[derive(Clone, Copy, Default)]
pub enum PromptOrigin {
    #[default]
    Unknown,
    SourcePrompt,
    DirectRetry,
    Continuation,
    AgentWake,
}
impl PromptOrigin {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::SourcePrompt => "source_prompt",
            Self::DirectRetry => "direct_retry",
            Self::Continuation => "continuation",
            Self::AgentWake => "agent_wake",
        }
    }
}
pub struct CaptureContext<'a> {
    pub init: &'a Value,
    pub origin: PromptOrigin,
    pub ambient: bool,
}
impl<'a> CaptureContext<'a> {
    pub fn from_input(init: &'a Value, input: &Value, ambient: bool, direct_retry: bool) -> Self {
        Self {
            init,
            ambient,
            origin: if input.get("accepted_work_continuation").is_some() {
                PromptOrigin::Continuation
            } else if input.get("agent_wake").is_some() {
                PromptOrigin::AgentWake
            } else if direct_retry {
                PromptOrigin::DirectRetry
            } else {
                PromptOrigin::SourcePrompt
            },
        }
    }
}

#[derive(Debug)]
pub struct InvalidSelectors;
impl std::fmt::Display for InvalidSelectors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Invalid selectors or expired cursor")
    }
}
impl std::error::Error for InvalidSelectors {}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Inspect {
    pub source: Source,
    pub session_id: String,
    #[schemars(range(min = 1, max = 100))]
    pub limit: u32,
    /// Last record ID from this exact source/session page. Zero starts a read.
    #[serde(default)]
    #[schemars(range(min = 0))]
    pub cursor: i64,
}
impl Inspect {
    pub fn validate(&self) -> Result<()> {
        if self.source.valid()
            && !self.session_id.is_empty()
            && self.session_id.len() <= 1024
            && (1..=100).contains(&self.limit)
            && self.cursor >= 0
        {
            Ok(())
        } else {
            Err(InvalidSelectors.into())
        }
    }
}

pub fn initialize(store: &Store) -> Result<()> {
    store.db.execute_batch(
        "CREATE TABLE IF NOT EXISTS tool_evidence_attempts(
            id INTEGER PRIMARY KEY AUTOINCREMENT, job_id TEXT NOT NULL,
            context TEXT NOT NULL, source TEXT NOT NULL, session_id TEXT NOT NULL,
            endpoint_digest TEXT NOT NULL, request_id TEXT NOT NULL,
            started INTEGER NOT NULL, terminal INTEGER, prompt_state TEXT NOT NULL,
            malformed INTEGER NOT NULL DEFAULT 0, truncated INTEGER NOT NULL DEFAULT 0,
            ledger_error INTEGER NOT NULL DEFAULT 0,
            origin TEXT NOT NULL DEFAULT 'unknown',
            ambient INTEGER NOT NULL DEFAULT 0, huddle INTEGER);
         CREATE TABLE IF NOT EXISTS tool_evidence_records(
            seq INTEGER PRIMARY KEY AUTOINCREMENT, attempt_id INTEGER NOT NULL,
            call_id TEXT, status TEXT, started INTEGER, terminal INTEGER,
            identity TEXT,
            identity_coverage TEXT NOT NULL DEFAULT 'not_in_standard_acp',
            dispatched INTEGER NOT NULL DEFAULT 0,
            non_tool INTEGER NOT NULL DEFAULT 0,
            conflict INTEGER NOT NULL DEFAULT 0,
            UNIQUE(attempt_id,call_id));
         CREATE INDEX IF NOT EXISTS tool_evidence_records_attempt
            ON tool_evidence_records(attempt_id,seq);
         CREATE INDEX IF NOT EXISTS tool_evidence_session
            ON tool_evidence_attempts(session_id,id);
         CREATE TRIGGER IF NOT EXISTS tool_evidence_delete
            AFTER DELETE ON tool_evidence_attempts BEGIN
            DELETE FROM tool_evidence_records WHERE attempt_id=OLD.id; END;
         CREATE TRIGGER IF NOT EXISTS tool_evidence_parent
            BEFORE INSERT ON tool_evidence_records
            WHEN NOT EXISTS(SELECT 1 FROM tool_evidence_attempts WHERE id=NEW.attempt_id)
            BEGIN SELECT RAISE(ABORT,'Expired evidence attempt'); END;",
    )?;
    // Unreleased schema: no check-then-ALTER migration races. An incompatible
    // experimental store is unavailable, never silently treated as full coverage.
    store
        .db
        .prepare("SELECT origin,ambient,huddle FROM tool_evidence_attempts LIMIT 0")?;
    store.db.prepare(
        "SELECT identity,identity_coverage,dispatched,non_tool,conflict
                      FROM tool_evidence_records LIMIT 0",
    )?;
    Ok(())
}

fn token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
}

/// Owns no transport and makes no decisions. Construct ONLY after a real
/// response prompt was sent, not during a session/load request. Delayed
/// same-session updates have no independent prompt correlation.
/// Persisted "open" after a crash means unknown, never completed.
pub struct Recorder {
    // Own the SQLite handle: retaining &Store across async transport waits
    // would require rusqlite::Connection to be Sync (it intentionally is not).
    store: Option<Store>,
    attempt: Option<i64>,
    closed: bool,
    failed_write: bool,
    identity_supported: bool,
}

#[derive(Default)]
struct CallState {
    status: Option<String>,
    terminal: Option<i64>,
    identity: Option<String>,
    identity_coverage: String,
    dispatched: bool,
    non_tool: bool,
    conflict: bool,
    started: Option<i64>,
}

impl Recorder {
    /// Same capture boundary as `begin`, with the actual initialize result from
    /// this selected transport. Never accept profile claims from a tool payload.
    pub fn begin_with_init(
        store: &Store,
        job: &str,
        sid: &str,
        endpoint: &str,
        request_id: &Value,
        init: &Value,
    ) -> Self {
        Self::begin_with_context(
            store,
            job,
            sid,
            endpoint,
            request_id,
            CaptureContext {
                init,
                origin: PromptOrigin::Unknown,
                ambient: false,
            },
        )
    }

    /// Plain ACP compatibility: no optional identity profile is assumed.
    pub fn begin(store: &Store, job: &str, sid: &str, endpoint: &str, request_id: &Value) -> Self {
        Self::begin_with_init(store, job, sid, endpoint, request_id, &Value::Null)
    }

    pub fn begin_with_context(
        store: &Store,
        job: &str,
        sid: &str,
        endpoint: &str,
        request_id: &Value,
        capture: CaptureContext<'_>,
    ) -> Self {
        let mut recorder = Self {
            store: None,
            attempt: None,
            closed: false,
            failed_write: false,
            identity_supported: identity_profile(capture.init),
        };
        let result = (|| -> Result<()> {
            let path = store.db.path().unwrap_or("");
            ensure!(!path.is_empty(), "Evidence needs a file-backed store");
            let db = rusqlite::Connection::open(path)?;
            db.busy_timeout(std::time::Duration::from_millis(100))?;
            ensure!(!sid.is_empty() && sid.len() <= 1024, "Invalid session");
            ensure!(
                request_id.as_i64().is_some()
                    || request_id.as_u64().is_some()
                    || request_id.as_str().is_some_and(token),
                "Invalid prompt ID"
            );
            // Snapshot only the exact source identifiers, not the job's body.
            let (context, raw): (String, String) =
                store
                    .db
                    .query_row("SELECT context,trigger FROM jobs WHERE id=?1", [job], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?;
            let trigger: Value = serde_json::from_str(&raw)?;
            let source = Source {
                team: trigger["team"].as_str().unwrap_or("").into(),
                channel: trigger["channel"].as_str().unwrap_or("").into(),
                thread: trigger["thread"].as_str().unwrap_or("").into(),
                ts: trigger["ts"].as_str().unwrap_or("").into(),
                revision: trigger["revision"].as_str().unwrap_or("").into(),
                sender: trigger["sender"].as_str().unwrap_or("").into(),
            };
            ensure!(source.valid(), "Invalid source");
            ensure!(
                context == crate::model::context_id(&source.team, &source.channel, &source.thread),
                "Source context mismatch"
            );
            let huddle: Option<bool> = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM slack_huddles h
                 JOIN public_speech p ON p.id=h.root_delivery
                 WHERE h.channel=?1 AND p.slack_ts=?2 AND ?2!=''
                 AND json_extract(h.binding,'$.team')=?3)",
                    params![source.channel, source.thread, source.team],
                    |r| r.get(0),
                )
                .ok();
            let tx = db.unchecked_transaction()?;
            // Global bound, including many prompts for one job. No backfill.
            // Active evictions are explicitly unknown to readers (missing
            // never means no tools). Parent triggers prevent orphan growth.
            tx.execute(
                "DELETE FROM tool_evidence_attempts WHERE id IN
                 (SELECT id FROM tool_evidence_attempts ORDER BY id DESC LIMIT -1 OFFSET ?1)",
                [MAX_ATTEMPTS - 1],
            )?;
            tx.execute(
                "DELETE FROM tool_evidence_records WHERE attempt_id NOT IN
                 (SELECT id FROM tool_evidence_attempts)",
                [],
            )?;
            tx.execute(
                "INSERT INTO tool_evidence_attempts
                 (job_id,context,source,session_id,endpoint_digest,request_id,started,
                  prompt_state,origin,ambient,huddle)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,'open',?8,?9,?10)",
                params![
                    job,
                    context,
                    serde_json::to_string(&source)?,
                    sid,
                    format!("{:x}", Sha256::digest(endpoint.as_bytes())),
                    request_id.to_string(),
                    now_ms(),
                    capture.origin.as_str(),
                    capture.ambient,
                    huddle
                ],
            )?;
            let attempt = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO tool_evidence_records(attempt_id) VALUES(?1)",
                [attempt],
            )?;
            tx.commit()?;
            recorder.store = Some(Store { db });
            recorder.attempt = Some(attempt);
            Ok(())
        })();
        if result.is_err() {
            // Do not include raw database/endpoint errors in evidence or logs.
            // Absence is explicitly unknown at the read boundary.
            eprintln!("ACP tool evidence unavailable for a prompt; coverage unknown");
        }
        recorder
    }

    fn failed(&mut self) {
        self.failed_write = true;
        if let (Some(store), Some(id)) = (&self.store, self.attempt) {
            let _ = store.db.execute(
                "UPDATE tool_evidence_attempts SET ledger_error=1 WHERE id=?1",
                [id],
            );
        }
        eprintln!("ACP tool evidence write failed; coverage unknown");
    }

    /// Accept only a live exact-session update from the transport loop. A caller
    /// must not feed model text, permission callbacks or loaded history here.
    pub fn observe(&mut self, update: &Value) {
        let Some(attempt) = self.attempt.filter(|_| !self.closed) else {
            return;
        };
        let Some(store) = &self.store else { return };
        if !matches!(
            update["sessionUpdate"].as_str(),
            Some("tool_call" | "tool_call_update")
        ) {
            return;
        }
        let result = (|| -> Result<()> {
            let tx = rusqlite::Transaction::new_unchecked(
                &store.db,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            if self.failed_write {
                tx.execute(
                    "UPDATE tool_evidence_attempts SET ledger_error=1 WHERE id=?1",
                    [attempt],
                )?;
            }
            // Only retained fields are validated. Discarded content can be
            // arbitrarily large without erasing valid status/identity evidence.
            let valid = update["toolCallId"].as_str().is_some_and(token)
                && (update.get("status").is_none()
                    || update["status"].is_null()
                    || matches!(
                        update["status"].as_str(),
                        Some("pending" | "in_progress" | "completed" | "failed")
                    ))
                && (update.get("kind").is_none()
                    || update["kind"].is_null()
                    || matches!(
                        update["kind"].as_str(),
                        Some(
                            "read"
                                | "edit"
                                | "delete"
                                | "move"
                                | "search"
                                | "execute"
                                | "think"
                                | "fetch"
                                | "switch_mode"
                                | "other"
                        )
                    ));
            if !valid {
                tx.execute(
                    "UPDATE tool_evidence_attempts SET malformed=1 WHERE id=?1",
                    [attempt],
                )?;
                if let Some(call) = update["toolCallId"].as_str().filter(|s| token(s)) {
                    tx.execute(
                        "UPDATE tool_evidence_records SET identity=NULL,status=NULL,conflict=1,
                         identity_coverage='unknown_invalid_update'
                         WHERE attempt_id=?1 AND call_id=?2",
                        params![attempt, call],
                    )?;
                    // Remember invalid first sightings without ever retaining
                    // invalid payload. A later valid announcement cannot
                    // silently convert the same ID into verified identity.
                    tx.execute(
                        "INSERT INTO tool_evidence_records
                         (attempt_id,call_id,identity_coverage,conflict)
                         SELECT ?1,?2,'unknown_invalid_update',1
                         WHERE (SELECT COUNT(*) FROM tool_evidence_records
                                WHERE attempt_id=?1 AND call_id IS NOT NULL) < ?3
                         ON CONFLICT(attempt_id,call_id) DO NOTHING",
                        params![attempt, call, MAX_CALLS],
                    )?;
                }
                tx.commit()?;
                return Ok(());
            }
            let call = update["toolCallId"].as_str().unwrap();
            let previous: Option<CallState> = tx
                .query_row(
                    "SELECT status,terminal,identity,identity_coverage,dispatched,non_tool,
                 conflict,started FROM tool_evidence_records WHERE attempt_id=?1 AND call_id=?2",
                    params![attempt, call],
                    |r| {
                        Ok(CallState {
                            status: r.get(0)?,
                            terminal: r.get(1)?,
                            identity: r.get(2)?,
                            identity_coverage: r.get(3)?,
                            dispatched: r.get(4)?,
                            non_tool: r.get(5)?,
                            conflict: r.get(6)?,
                            started: r.get(7)?,
                        })
                    },
                )
                .optional()?;
            if previous.is_none() {
                let count: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM tool_evidence_records WHERE attempt_id=?1 AND call_id IS NOT NULL",
                    [attempt], |r|r.get(0),
                )?;
                if count >= MAX_CALLS {
                    tx.execute(
                        "UPDATE tool_evidence_attempts SET truncated=1 WHERE id=?1",
                        [attempt],
                    )?;
                    tx.commit()?;
                    return Ok(());
                }
            }
            let initial = update["sessionUpdate"] == "tool_call";
            // ACP defaults an omitted initial status to pending.
            let status = update["status"].as_str().or(initial.then_some("pending"));
            let terminal_conflict = previous.as_ref().is_some_and(|p| {
                p.terminal.is_some()
                    && (initial || status.is_some_and(|s| p.status.as_deref() != Some(s)))
            });
            let identity_supplied = update["_meta"].get(IDENTITY_META).is_some();
            let candidate = (self.identity_supported && initial && previous.is_none())
                .then(|| identity(update))
                .flatten();
            let mut state = previous.unwrap_or_else(|| CallState {
                identity_coverage: if candidate.is_some() {
                    "advertised_endpoint_registry_v1"
                } else if self.identity_supported {
                    "unknown_missing_or_invalid_initial_identity"
                } else {
                    "not_in_standard_acp"
                }
                .into(),
                identity: candidate,
                ..CallState::default()
            });
            let identity_conflict = self.identity_supported
                && state.started.is_some()
                && (initial || identity_supplied)
                && (state.identity.is_none() || identity(update) != state.identity);
            state.non_tool |= update["kind"] == "think";
            state.conflict |= terminal_conflict || identity_conflict;
            if state.conflict {
                state.identity = None;
                state.status = None;
                state.identity_coverage = "unknown_conflicting_or_invalid_evidence".into();
                tx.execute(
                    "UPDATE tool_evidence_attempts SET malformed=1 WHERE id=?1",
                    [attempt],
                )?;
            } else {
                if let Some(status) = status {
                    state.status = Some(status.into());
                }
            }
            state.dispatched |= status == Some("in_progress");
            let now = now_ms();
            state.started = state.started.or(initial.then_some(now));
            state.terminal = state
                .terminal
                .or(matches!(status, Some("completed" | "failed")).then_some(now));
            if state.non_tool {
                state.identity = None;
                state.identity_coverage = "not_tool".into();
                state.dispatched = false;
            }
            tx.execute(
                "INSERT INTO tool_evidence_records
                 (attempt_id,call_id,status,started,terminal,identity,identity_coverage,
                  dispatched,non_tool,conflict) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
                 ON CONFLICT(attempt_id,call_id) DO UPDATE SET status=excluded.status,
                 started=excluded.started,terminal=excluded.terminal,identity=excluded.identity,
                 identity_coverage=excluded.identity_coverage,dispatched=excluded.dispatched,
                 non_tool=excluded.non_tool,conflict=excluded.conflict",
                params![
                    attempt,
                    call,
                    state.status,
                    state.started,
                    state.terminal,
                    state.identity,
                    state.identity_coverage,
                    state.dispatched,
                    state.non_tool,
                    state.conflict
                ],
            )?;
            tx.commit()?;
            Ok(())
        })();
        if result.is_err() {
            self.failed();
        }
    }

    /// Prompt transport terminal is independent of every tool's status.
    pub fn finish(&mut self, response: &Value) {
        let Some(attempt) = self.attempt.filter(|_| !self.closed) else {
            return;
        };
        let Some(store) = &self.store else { return };
        let state = if response.get("error").is_some() {
            "rpc_error"
        } else if response["result"]["stopReason"] == "end_turn" {
            "end_turn"
        } else if response["result"]["stopReason"] == "cancelled" {
            "cancelled"
        } else {
            "other_terminal"
        };
        if store
            .db
            .execute(
                "UPDATE tool_evidence_attempts SET terminal=?1,prompt_state=?2,
             ledger_error=MAX(ledger_error,?4) WHERE id=?3",
                params![now_ms(), state, attempt, self.failed_write],
            )
            .is_err()
        {
            self.failed();
        }
        self.closed = true;
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if (!self.closed || self.failed_write)
            && let (Some(store), Some(attempt)) = (&self.store, self.attempt)
        {
            // Includes EOF, timeout, cancellation and local early exit. Do not
            // claim which one occurred, nor manufacture a prompt terminal.
            if store
                .db
                .execute(
                    "UPDATE tool_evidence_attempts SET
                 prompt_state=CASE WHEN ?2 THEN prompt_state
                    ELSE 'unknown_transport_or_early_exit' END,
                 ledger_error=MAX(ledger_error,?3) WHERE id=?1",
                    params![attempt, self.closed, self.failed_write],
                )
                .is_err()
            {
                self.failed();
            }
        }
    }
}

/// Local configured-connection records under management observe authorization.
/// Source knowledge and session knowledge are selectors, not audience grants.
pub fn inspect(store: &Store, c: &Config, request: &Inspect) -> Result<Value> {
    request.validate()?;
    let s = &request.source;
    let mut items = Vec::new();
    let mut next_cursor = None;
    if s.team == c.slack.team_id && c.allows(&s.channel, "") {
        // One snapshot for cursor admission and page read, even while another
        // transport prunes old attempts concurrently.
        let tx = store.db.unchecked_transaction()?;
        let source = serde_json::to_string(s)?;
        // Every row (and cursor admission) has the same source/session predicate.
        // A cursor from a different audience cannot select or skip into its rows.
        let predicate = "a.source=?1 AND a.session_id=?2 AND a.context=?3
            AND EXISTS(SELECT 1 FROM jobs j WHERE j.id=a.job_id AND j.context=a.context)";
        let context = crate::model::context_id(&s.team, &s.channel, &s.thread);
        if request.cursor != 0 {
            let admitted: bool = tx.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM tool_evidence_records r
                  JOIN tool_evidence_attempts a ON a.id=r.attempt_id
                  WHERE {predicate} AND r.seq=?4)"
                ),
                params![source, request.session_id, context, request.cursor],
                |r| r.get(0),
            )?;
            if !admitted {
                return Err(InvalidSelectors.into());
            }
        }
        let mut q = tx.prepare(&format!(
            "SELECT r.seq,a.id,a.job_id,a.context,a.endpoint_digest,a.request_id,
             a.started,a.terminal,a.prompt_state,a.malformed,a.truncated,a.ledger_error,
             r.call_id,r.status,r.started,r.terminal,r.identity,
             r.identity_coverage,r.dispatched,r.non_tool,r.conflict,
             a.origin,a.ambient,a.huddle
             FROM tool_evidence_records r JOIN tool_evidence_attempts a ON a.id=r.attempt_id
             WHERE {predicate} AND r.seq>?4 ORDER BY r.seq LIMIT ?5"
        ))?;
        let rows = q.query_map(params![source,request.session_id,context,request.cursor,
            i64::from(request.limit)+1], |r| {
            let call: Option<String> = r.get(12)?;
            let status: Option<String> = r.get(13)?;
            let started: Option<i64> = r.get(14)?;
            let terminal: Option<i64> = r.get(15)?;
            let non_tool: bool = r.get(19)?;
            let identity = r.get::<_,Option<String>>(16)?
                .and_then(|s|serde_json::from_str::<Value>(&s).ok());
            let identity_source = identity.as_ref().map(|_| "acp_endpoint_advertised_profile");
            let identity_coverage: String = r.get(17)?;
            let dispatched: bool = r.get(18)?;
            let conflict: bool = r.get(20)?;
            let invalid_only = identity_coverage == "unknown_invalid_update"
                && status.is_none() && started.is_none();
            Ok(json!({
                "cursor":r.get::<_,i64>(0)?,
                "attempt_id":r.get::<_,i64>(1)?,"job_id":r.get::<_,String>(2)?,
                "context":r.get::<_,String>(3)?,"endpoint_digest":r.get::<_,String>(4)?,
                "prompt_request_id":serde_json::from_str::<Value>(&r.get::<_,String>(5)?).unwrap_or(Value::Null),
                "session_id":request.session_id,
                "origin":r.get::<_,String>(21)?,
                "ambient":r.get::<_,bool>(22)?,
                "huddle":r.get::<_,Option<bool>>(23)?,
                "prompt":{"started_observed_at":r.get::<_,i64>(6)?,
                    "terminal_observed_at":r.get::<_,Option<i64>>(7)?,
                    "state":r.get::<_,String>(8)?},
                "coverage":{"malformed_or_oversize":r.get::<_,bool>(9)?,
                    "call_limit_reached":r.get::<_,bool>(10)?,
                    "ledger_error":r.get::<_,bool>(11)?,
                    "conflict":conflict,
                    "missing_updates":"unknown","historical":"not_captured"},
                "source_linkage":"originating_job_not_exclusive_after_steering",
                "call_prompt_correlation":"same_session_active_prompt_observation_window",
                "kind":if non_tool {"non_tool"} else if invalid_only {"invalid_update"}
                    else if call.is_some() {"tool_call"} else {"prompt"},
                "tool":call.filter(|_| !non_tool && !invalid_only).map(|id|json!({"call_id":id,"identity":identity,
                    "identity_coverage":identity_coverage,
                    "identity_source":identity_source,
                    "conflict":conflict,
                    "dispatched_seen":dispatched,
                    "dispatch_source":"acp_endpoint_in_progress",
                    "status":status,"status_source":"acp_endpoint",
                    "tool_success":"unknown","started_observed_at":started,
                    "terminal_observed_at":terminal,
                    "missing_start":started.is_none(),"missing_terminal":terminal.is_none()}))
            }))
        })?;
        items = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        if items.len() > request.limit as usize {
            items.truncate(request.limit as usize);
            next_cursor = items.last().and_then(|v| v["cursor"].as_i64());
        }
        drop(q);
        tx.commit()?;
    }
    Ok(
        json!({"version":1,"source":s,"session_id":request.session_id,"items":items,
        "next_cursor":next_cursor,"observed_at":now_ms(),
        "authorization":"management_observe_configured_connection_records_not_acp_audience_grant",
        "coverage":"bounded_prospective_endpoint_observations_only",
        "retention":{"max_attempts":MAX_ATTEMPTS,"max_calls_per_attempt":MAX_CALLS,
            "older_or_deleted_jobs":"unknown"},
        "pagination":"current_projection_not_snapshot_restart_to_refresh_updates",
        "missing":"unknown","semantic_tool_success":"not_established"}),
    )
}
