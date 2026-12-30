use acp_slack_adapter::{
    attention,
    config::{Attention, Config, private_write},
    context, driver,
    model::{Decision, Message},
    state::AppState,
    store::Store,
    wake,
};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Path, Query, State},
    http::{Request, StatusCode},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tower::ServiceExt;

fn seed_dm(store: &mut Store, team: &str, channel: &str, sender: &str) -> String {
    let m = Message {
        team: team.into(),
        channel: channel.into(),
        thread: String::new(),
        ts: "1000.000001".into(),
        revision: "1000.000001".into(),
        sender: sender.into(),
        bot: false,
        text: "Hello".into(),
        deleted: false,
        files: vec![],
    };
    store.ingest(&format!("msg-{channel}"), &m, true).unwrap();
    let job = store
        .claim(&Attention {
            settle_ms: 0,
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    store
        .finish(
            &job,
            Ok(Decision {
                decision: "speak".into(),
                text: "Hi!".into(),
                reason: "direct".into(),
                media: vec![],
            }),
            &Attention::default(),
        )
        .unwrap();
    job.id
}

#[test]
fn wake_queues_turn_is_idempotent_and_reconciles_undelivered_terminal_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Config::new("Wake fixture".into(), "tester".into());
    c.enabled = true;
    c.context.enabled = true;
    c.slack.team_id = "TTEST".into();
    c.slack.allow_dms = true;
    let mut store = Store::open(dir.path()).unwrap();
    let prior_job = seed_dm(&mut store, "TTEST", "DOWNER", "UOWNER");

    let first = wake::request(
        dir.path(),
        &c,
        "DOWNER",
        "",
        &prior_job,
        "vigil-001",
        "Briefing due",
    )
    .unwrap();
    assert_eq!(first, json!({"queued": true, "id": "vigil-001"}));

    // Repeating the same ID returns the exact same answer and queues no second job.
    let second = wake::request(
        dir.path(),
        &c,
        "DOWNER",
        "",
        &prior_job,
        "vigil-001",
        "Briefing due",
    )
    .unwrap();
    assert_eq!(second, json!({"queued": true, "id": "vigil-001"}));

    let pending: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM jobs WHERE status='pending'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pending, 1);

    // If a wake job fails before any prompt attempt ran, replay reconciles to queued:false.
    store
        .db
        .execute("UPDATE jobs SET status='failed' WHERE status='pending'", [])
        .unwrap();
    let reconciled = wake::request(
        dir.path(),
        &c,
        "DOWNER",
        "",
        &prior_job,
        "vigil-001",
        "Briefing due",
    )
    .unwrap();
    assert_eq!(reconciled["queued"], false);
    assert_eq!(reconciled["id"], "vigil-001");

    // A fresh ID can now queue cleanly and carry the agent_wake projection payload.
    let fresh = wake::request(
        dir.path(),
        &c,
        "DOWNER",
        "",
        &prior_job,
        "vigil-002",
        "Retry briefing",
    )
    .unwrap();
    assert_eq!(fresh, json!({"queued": true, "id": "vigil-002"}));
    let job = store
        .claim(&Attention {
            settle_ms: 0,
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    let job = store.prepare(job).unwrap();
    let payload = wake::input(dir.path(), &job.id).unwrap().unwrap();
    assert_eq!(payload["source"], "agent_wake");
    assert_eq!(payload["id"], "vigil-002");
    assert_eq!(payload["note"], "Retry briefing");
}

#[test]
fn human_message_supersedes_pending_wake_instead_of_folding_into_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Config::new("Wake fixture".into(), "tester".into());
    c.enabled = true;
    c.context.enabled = true;
    c.slack.team_id = "TTEST".into();
    c.slack.allow_dms = true;
    let mut store = Store::open(dir.path()).unwrap();
    let prior_job = seed_dm(&mut store, "TTEST", "DOWNER", "UOWNER");

    let queued =
        wake::request(dir.path(), &c, "DOWNER", "", &prior_job, "vigil-w1", "due").unwrap();
    assert_eq!(queued["queued"], true);

    // A new human message arrives before the wake is claimed.
    let human = Message {
        team: "TTEST".into(),
        channel: "DOWNER".into(),
        thread: String::new(),
        ts: "1000.000099".into(),
        revision: "1000.000099".into(),
        sender: "UOWNER".into(),
        bot: false,
        text: "New human question".into(),
        deleted: false,
        files: vec![],
    };
    store.ingest("msg-human-2", &human, true).unwrap();

    // The claimed job MUST be the human message, NOT an agent_wake.
    let job = store
        .claim(&Attention {
            settle_ms: 0,
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    let job = store.prepare(job).unwrap();
    assert_eq!(job.trigger.text, "New human question");
    assert!(wake::input(dir.path(), &job.id).unwrap().is_none());

    // Replaying the superseded wake ID now returns queued:false.
    let replay =
        wake::request(dir.path(), &c, "DOWNER", "", &prior_job, "vigil-w1", "due").unwrap();
    assert_eq!(replay["queued"], false);
}

#[test]
fn wake_enforces_scope_running_grant_pending_cap_and_per_conversation_ids() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Config::new("Wake fixture".into(), "tester".into());
    c.enabled = true;
    c.context.enabled = true;
    c.slack.team_id = "TTEST".into();
    c.slack.allow_dms = true;
    let mut store = Store::open(dir.path()).unwrap();
    let job_owner = seed_dm(&mut store, "TTEST", "DOWNER", "UOWNER");
    let job_other = seed_dm(&mut store, "TTEST", "DOTHER", "UOTHER");

    // Unknown conversation refuses and preserves refusal on replay.
    let unknown =
        wake::request(dir.path(), &c, "DMISSING", "", "", "vigil-missing", "due").unwrap();
    assert_eq!(unknown["queued"], false);
    let unknown_repeat =
        wake::request(dir.path(), &c, "DMISSING", "", "", "vigil-missing", "due").unwrap();
    assert_eq!(unknown_repeat, unknown);

    // IDs are scoped per conversation: two distinct conversations do not collide or leak.
    let ok_a = wake::request(dir.path(), &c, "DOWNER", "", &job_owner, "vigil-id", "due").unwrap();
    let ok_b = wake::request(dir.path(), &c, "DOTHER", "", &job_other, "vigil-id", "due").unwrap();
    assert_eq!(ok_a["queued"], true);
    assert_eq!(ok_b["queued"], true);

    // A second pending wake in the same conversation is refused until the first runs.
    let second = wake::request(dir.path(), &c, "DOWNER", "", &job_owner, "vigil-2", "due").unwrap();
    assert_eq!(second["queued"], false);

    // Refuses while the granting turn is still running.
    let running_msg = Message {
        team: "TTEST".into(),
        channel: "DRUN".into(),
        thread: String::new(),
        ts: "1000.000001".into(),
        revision: "1000.000001".into(),
        sender: "UOWNER".into(),
        bot: false,
        text: "Still working".into(),
        deleted: false,
        files: vec![],
    };
    store.ingest("msg-run", &running_msg, true).unwrap();
    let running_job = store
        .claim(&Attention {
            settle_ms: 0,
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    let mid_turn = wake::request(
        dir.path(),
        &c,
        "DRUN",
        "",
        &running_job.id,
        "vigil-mid",
        "self wake",
    )
    .unwrap();
    assert_eq!(mid_turn["queued"], false);

    // Ambient channel wake bypasses optional_participation & host attention gates.
    let mut ambient_cfg = c.clone();
    ambient_cfg.participation = "ambient".into();
    let ambient_wake = json!({
        "conversation": {"channel": "CROOM", "thread": ""},
        "trigger": {"text": "old message"},
        "agent_wake": {"source": "agent_wake", "id": "vigil-room", "note": "due"}
    });
    assert!(!driver::optional_participation(&ambient_cfg, &ambient_wake));
    assert!(!attention::applies(&ambient_cfg, &ambient_wake));

    // Disabled context refuses.
    c.context.enabled = false;
    let disabled =
        wake::request(dir.path(), &c, "DOTHER", "", &job_other, "vigil-off", "due").unwrap();
    assert_eq!(disabled["queued"], false);
}

#[derive(Default)]
struct FakeSlack {
    info: HashMap<String, Value>,
    members: HashMap<String, Vec<String>>,
}

async fn fake_slack_api(
    State(fake): State<Arc<Mutex<FakeSlack>>>,
    Path(method): Path<String>,
    Query(args): Query<HashMap<String, String>>,
) -> Json<Value> {
    let channel = args.get("channel").cloned().unwrap_or_default();
    let fake = fake.lock().unwrap();
    let value = match method.as_str() {
        "conversations.info" => match fake.info.get(&channel) {
            Some(info) => json!({"ok": true, "channel": info}),
            None => json!({"ok": false, "error": "channel_not_found"}),
        },
        "conversations.members" => {
            let members = fake.members.get(&channel).cloned().unwrap_or_default();
            json!({"ok": true, "members": members, "response_metadata": {"next_cursor": ""}})
        }
        _ => json!({"ok": false, "error": "unknown_method"}),
    };
    Json(value)
}

async fn mcp_call(state: &Arc<AppState>, token: &str, body: Value) -> (StatusCode, Value) {
    let router = Router::new()
        .route("/context/mcp", post(context::mcp))
        .with_state(state.clone());
    let req = Request::builder()
        .method("POST")
        .uri("/context/mcp")
        .header("content-type", "application/json")
        .header("host", "localhost")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1_000_000).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn mcp_wake_survives_turn_grant_expiry_is_scoped_and_revokes_prior_windows() {
    let home = tempfile::tempdir().unwrap();
    let fake = Arc::new(Mutex::new(FakeSlack::default()));
    {
        let mut f = fake.lock().unwrap();
        f.info.insert(
            "DOWNER".into(),
            json!({"id": "DOWNER", "is_im": true, "user": "UOWNER"}),
        );
        f.members
            .insert("DOWNER".into(), vec!["UOWNER".into(), "UBOT".into()]);
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let app = Router::new()
            .route("/api/{method}", get(fake_slack_api))
            .with_state(fake);
        axum::serve(listener, app).await.unwrap();
    });

    let mut config = Config::new("Wake MCP test".into(), "tester".into());
    config.enabled = true;
    config.context.enabled = true;
    config.context.owner_slack_user_id = "UOWNER".into();
    config.server.public_url = Some("https://localhost:18444".into());
    config.slack.team_id = "TTEST".into();
    config.slack.bot_user_id = "UBOT".into();
    config.slack.allow_dms = true;
    config.slack.loopback_test = true;
    config.slack.api_base = format!("http://{addr}/api/");
    config.save(home.path()).unwrap();
    private_write(
        &home.path().join("secrets/slack.json"),
        br#"{"app_token":"test-app","bot_token":"test-bot"}"#,
    )
    .unwrap();

    let mut store = Store::open(home.path()).unwrap();
    let job_id = seed_dm(&mut store, "TTEST", "DOWNER", "UOWNER");
    let state = Arc::new(AppState::open(home.path().to_path_buf()).unwrap());

    let older_grant = context::issue_grant(
        &state.instance_config(),
        home.path(),
        &json!({
            "job_id": job_id,
            "conversation": {"channel": "DOWNER", "thread": ""},
            "trigger": {"sender": "UOWNER", "bot": false}
        }),
    )
    .unwrap();
    let _initial_grant = context::issue_grant(
        &state.instance_config(),
        home.path(),
        &json!({
            "job_id": job_id,
            "conversation": {"channel": "DOWNER", "thread": ""},
            "trigger": {"sender": "UOWNER", "bot": false}
        }),
    )
    .unwrap();
    let thread_grant = context::issue_grant(
        &state.instance_config(),
        home.path(),
        &json!({
            "job_id": job_id,
            "conversation": {"channel": "DOWNER", "thread": "1000.000001"},
            "trigger": {"sender": "UOWNER", "bot": false}
        }),
    )
    .unwrap();

    // Older top-level grant lost its wake capability immediately, even while its 30-min turn grant is active.
    let (status, _) = mcp_call(
        &state,
        &older_grant,
        json!({"jsonrpc": "2.0", "id": 100, "method": "tools/call", "params": {"name": "wake", "arguments": {"id": "vigil-revoked-early"}}}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Synthetic wake turn inherits at most the remaining wake window and never extends it.
    let shorter_deadline = acp_slack_adapter::model::now_ms() + 60_000;
    store
        .db
        .execute(
            "UPDATE context_grants SET wake_expires_at=?1 WHERE wake_expires_at>0",
            [shorter_deadline],
        )
        .unwrap();
    let grant = context::issue_grant(
        &state.instance_config(),
        home.path(),
        &json!({
            "job_id": job_id,
            "agent_wake": {"source": "agent_wake", "id": "vigil-synthetic", "note": "check"},
            "conversation": {"channel": "DOWNER", "thread": ""},
            "trigger": {"sender": "UOWNER", "bot": false}
        }),
    )
    .unwrap();
    let inherited_deadline: i64 = store
        .db
        .query_row("SELECT MAX(wake_expires_at) FROM context_grants", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(inherited_deadline, shorter_deadline);

    // During active 30-min grant window, top-level grant exposes both slack_follow_up and wake.
    let (status, listed) = mcp_call(
        &state,
        &grant,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"wake"));
    assert!(names.contains(&"slack_follow_up"));

    // Thread grant does NOT get wake.
    let (status, thread_listed) = mcp_call(
        &state,
        &thread_grant,
        json!({"jsonrpc": "2.0", "id": 10, "method": "tools/list", "params": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let thread_names: Vec<&str> = thread_listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(!thread_names.contains(&"wake"));

    // Expire the 30-minute turn TTL on all grants; only the latest top-level grant retains wake_expires_at.
    store
        .db
        .execute("UPDATE context_grants SET expires_at=1", [])
        .unwrap();

    // Older top-level grant's wake window was revoked when the newer grant was issued.
    let (status, _) = mcp_call(
        &state,
        &older_grant,
        json!({"jsonrpc": "2.0", "id": 11, "method": "tools/list", "params": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Thread grant expires completely after 30 minutes.
    let (status, _) = mcp_call(
        &state,
        &thread_grant,
        json!({"jsonrpc": "2.0", "id": 12, "method": "tools/list", "params": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Latest top-level grant exposes ONLY wake after 30 minutes.
    let (status, wake_only_list) = mcp_call(
        &state,
        &grant,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let expired_names: Vec<&str> = wake_only_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(expired_names, vec!["wake"]);

    // Turn-scoped tools remain strictly unauthorized after 30-minute expiry.
    let (status, _) = mcp_call(
        &state,
        &grant,
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "slack_follow_up", "arguments": {"after_seconds": 60}}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = mcp_call(
        &state,
        &grant,
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "slack_context_list", "arguments": {}}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Out-of-band wake succeeds cleanly and queues a turn!
    let (status, woken) = mcp_call(
        &state,
        &grant,
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "wake", "arguments": {"id": "vigil-after-idle", "note": "6am briefing due"}}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(woken["result"]["isError"], false);
    assert_eq!(
        woken["result"]["structuredContent"],
        json!({"queued": true, "id": "vigil-after-idle"})
    );

    // Config revision bump invalidates even the wake window.
    state.config.write().unwrap().revision += 1;
    let (status, _) = mcp_call(
        &state,
        &grant,
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "wake", "arguments": {"id": "vigil-after-rev"}}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    server.abort();
}

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

struct OwnerDm {
    home: tempfile::TempDir,
    state: Arc<AppState>,
    store: Store,
    job_id: String,
    slack: tokio::task::JoinHandle<()>,
}

impl Drop for OwnerDm {
    fn drop(&mut self) {
        self.slack.abort();
    }
}

impl OwnerDm {
    async fn new(wake_ttl_days: Option<u32>) -> Self {
        let home = tempfile::tempdir().unwrap();
        let fake = Arc::new(Mutex::new(FakeSlack::default()));
        {
            let mut f = fake.lock().unwrap();
            f.info.insert(
                "DOWNER".into(),
                json!({"id": "DOWNER", "is_im": true, "user": "UOWNER"}),
            );
            f.members
                .insert("DOWNER".into(), vec!["UOWNER".into(), "UBOT".into()]);
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let slack = tokio::spawn(async move {
            let app = Router::new()
                .route("/api/{method}", get(fake_slack_api))
                .with_state(fake);
            axum::serve(listener, app).await.unwrap();
        });

        let mut config = Config::new("Wake TTL test".into(), "tester".into());
        config.enabled = true;
        config.context.enabled = true;
        config.context.owner_slack_user_id = "UOWNER".into();
        config.context.wake_ttl_days = wake_ttl_days;
        config.server.public_url = Some("https://localhost:18444".into());
        config.slack.team_id = "TTEST".into();
        config.slack.bot_user_id = "UBOT".into();
        config.slack.allow_dms = true;
        config.slack.loopback_test = true;
        config.slack.api_base = format!("http://{addr}/api/");
        config.save(home.path()).unwrap();
        private_write(
            &home.path().join("secrets/slack.json"),
            br#"{"app_token":"test-app","bot_token":"test-bot"}"#,
        )
        .unwrap();

        let mut store = Store::open(home.path()).unwrap();
        let job_id = seed_dm(&mut store, "TTEST", "DOWNER", "UOWNER");
        let state = Arc::new(AppState::open(home.path().to_path_buf()).unwrap());
        Self {
            home,
            state,
            store,
            job_id,
            slack,
        }
    }

    fn grant(&self, channel: &str, synthetic: bool) -> String {
        let mut input = json!({
            "job_id": self.job_id,
            "conversation": {"channel": channel, "thread": ""},
            "trigger": {"sender": "UOWNER", "bot": false}
        });
        if synthetic {
            input["agent_wake"] = json!({"source": "agent_wake", "id": "w", "note": "check"});
        }
        context::issue_grant(&self.state.instance_config(), self.home.path(), &input).unwrap()
    }

    fn newest_wake_deadline(&self) -> i64 {
        self.store
            .db
            .query_row(
                "SELECT wake_expires_at FROM context_grants ORDER BY rowid DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn grant_count(&self) -> i64 {
        self.store
            .db
            .query_row("SELECT COUNT(*) FROM context_grants", [], |r| r.get(0))
            .unwrap()
    }

    /// Stand in for elapsed time by moving every stored deadline into the past.
    fn age(&self, days: i64) {
        self.store
            .db
            .execute(
                "UPDATE context_grants SET expires_at=expires_at-?1, wake_expires_at=CASE WHEN wake_expires_at>0 THEN wake_expires_at-?1 ELSE 0 END",
                [days * DAY_MS],
            )
            .unwrap();
    }

    async fn call(&self, token: &str, method: &str, params: Value) -> (StatusCode, Value) {
        mcp_call(
            &self.state,
            token,
            json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
        )
        .await
    }

    async fn list(&self, token: &str) -> (StatusCode, Value) {
        self.call(token, "tools/list", json!({})).await
    }
}

fn assert_expired((status, body): (StatusCode, Value)) {
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["detail"]["code"], "grant_expired");
}

fn assert_rejected_without_code((status, body): (StatusCode, Value)) {
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["detail"], Value::Null);
}

fn assert_wake_only((status, body): (StatusCode, Value)) {
    assert_eq!(status, StatusCode::OK);
    let tools = body["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "wake");
}

#[tokio::test]
async fn wake_window_defaults_to_seven_days_and_can_be_lengthened_or_made_durable() {
    for (ttl, days) in [(None, 7), (Some(30), 30)] {
        let dm = OwnerDm::new(ttl).await;
        let before = acp_slack_adapter::model::now_ms();
        let token = dm.grant("DOWNER", false);
        let after = acp_slack_adapter::model::now_ms();
        let deadline = dm.newest_wake_deadline();
        assert!((before + days * DAY_MS..=after + days * DAY_MS).contains(&deadline));

        dm.age(days - 1);
        assert_wake_only(dm.list(&token).await);
        dm.age(2);
        assert_expired(dm.list(&token).await);
    }

    let dm = OwnerDm::new(Some(0)).await;
    let token = dm.grant("DOWNER", false);
    assert_eq!(dm.newest_wake_deadline(), i64::MAX);
    dm.age(3650);
    assert_wake_only(dm.list(&token).await);
    // Durability covers only wake; turn tools still end with the turn grant.
    assert_expired(
        dm.call(
            &token,
            "tools/call",
            json!({"name": "slack_context_list", "arguments": {}}),
        )
        .await,
    );
    let (status, woken) = dm
        .call(
            &token,
            "tools/call",
            json!({"name": "wake", "arguments": {"id": "after-ten-years"}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(woken["result"]["structuredContent"]["queued"], true);

    // A wake turn carries the durable window forward to its own grant.
    let inherited = dm.grant("DOWNER", true);
    dm.age(3650);
    assert_wake_only(dm.list(&inherited).await);
}

#[tokio::test]
async fn lapsed_wake_grant_is_reported_as_expired_and_stays_lapsed() {
    let dm = OwnerDm::new(None).await;
    let token = dm.grant("DOWNER", false);
    dm.age(8);

    // Issuing elsewhere runs cleanup, and a wake turn cannot reopen the window.
    dm.grant("DOTHER", false);
    dm.grant("DOWNER", true);
    assert_eq!(dm.newest_wake_deadline(), 0);
    assert_expired(dm.list(&token).await);
    assert_rejected_without_code(dm.list(&"0".repeat(64)).await);

    // The next human turn replaces the lapsed window, which is then cleaned up.
    let fresh = dm.grant("DOWNER", false);
    dm.grant("DOTHER", false);
    assert_rejected_without_code(dm.list(&token).await);

    // A grant invalidated by a configuration change is not called expired.
    dm.age(8);
    dm.state.config.write().unwrap().revision += 1;
    assert_rejected_without_code(dm.list(&fresh).await);
}

#[tokio::test]
async fn configuration_change_cannot_be_undone_by_a_wake_turn() {
    // A revision bump, and a hand edit that changes identity without one.
    let changes: [fn(&mut Config); 2] = [
        |c| c.revision += 1,
        |c| c.slack.bot_user_id = "UOTHERBOT".into(),
    ];
    for change in changes {
        let dm = OwnerDm::new(Some(0)).await;
        let before = dm.grant("DOWNER", false);
        change(&mut dm.state.config.write().unwrap());

        let woken = dm.grant("DOWNER", true);
        assert_eq!(dm.newest_wake_deadline(), 0);
        dm.age(1);
        assert_expired(dm.list(&woken).await);
        assert_rejected_without_code(dm.list(&before).await);
    }
}

#[tokio::test]
async fn cleanup_drops_grants_from_older_revisions_only() {
    let dm = OwnerDm::new(Some(0)).await;
    let old_config = dm.state.instance_config();
    dm.grant("DOWNER", false);
    dm.state.config.write().unwrap().revision += 1;
    dm.grant("DOTHER", false);
    assert_eq!(dm.grant_count(), 1);

    // A turn still holding the previous configuration leaves newer grants alone.
    let stale = json!({
        "job_id": dm.job_id,
        "conversation": {"channel": "DOWNER", "thread": ""},
        "trigger": {"sender": "UOWNER", "bot": false}
    });
    context::issue_grant(&old_config, dm.home.path(), &stale).unwrap();
    assert_eq!(dm.grant_count(), 2);
}

#[test]
fn wake_ttl_is_written_only_when_set() {
    let mut config = Config::new("Wake TTL".into(), "tester".into());
    let saved = serde_json::to_value(&config).unwrap();
    assert!(saved["context"].get("wake_ttl_days").is_none());
    assert_eq!(
        serde_json::from_value::<Config>(saved)
            .unwrap()
            .context
            .wake_ttl_days,
        None
    );
    config.context.wake_ttl_days = Some(0);
    let saved = serde_json::to_value(&config).unwrap();
    assert_eq!(saved["context"]["wake_ttl_days"], 0);
}
