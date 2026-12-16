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
