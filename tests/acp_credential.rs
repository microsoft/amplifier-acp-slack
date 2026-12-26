//! Disposable management/ACP fixtures: no Slack, model, installed agent, or real credential.
#![cfg(unix)]

use acp_slack_adapter::{
    auth,
    config::{Config, private_dir, private_write},
    model::Message,
    server,
    state::{AppState, now_ms},
    store::Store,
};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use fs2::FileExt;
use rusqlite::params;
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tower::ServiceExt;

const INSTANCE: &str = "11111111-2222-4333-8444-555555555555";
const OTHER: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const CONVERSATION: &str = "12345678-1234-4234-8234-123456789abc";
const ROUTE: &str = "/api/v1/credentials/acp";
const SECRET: &str = "fictional-credential-never-in-audit";

// Log before responding. By default, only initialize is allowed; the
// conversation variant also serves one saved fictional session, never prompts.
// Neither variant reads the credential contents.
const AGENT: &str = r#"#!/usr/bin/env python3
import json, pathlib, sys, time
root = pathlib.Path(__file__).parent
candidate = '--token-file' in sys.argv
mode_file = root / ('candidate-mode' if candidate else 'old-mode')
mode = mode_file.read_text().strip() if mode_file.exists() else 'ok'
saved_mode = root / 'saved-conversation-mode'

def barrier(stage):
    if not (root / (stage + '.arm')).exists():
        return
    (root / (stage + '.entered')).touch()
    deadline = time.monotonic() + 25
    while not (root / (stage + '.release')).exists():
        if time.monotonic() >= deadline:
            raise RuntimeError('fixture barrier was not released: ' + stage)
        time.sleep(0.01)

for line in sys.stdin:
    request = json.loads(line)
    method = request.get('method')
    params = request.get('params', {})
    with (root / 'protocol.jsonl').open('a') as log:
        log.write(json.dumps({'argv': sys.argv[1:], 'request': request}) + '\n')
    if mode == 'conversation' and method == 'session/load':
        assert params['sessionId'] == 'retained-session'
        barrier('session-load')
        current = saved_mode.read_text() if saved_mode.exists() else 'ask'
        result = {'result': {'modes': {'currentModeId': current, 'availableModes': [
            {'id': 'ask', 'name': 'Ask'}, {'id': 'fixture-mode', 'name': 'Fixture mode'}]}}}
    elif mode == 'conversation' and method == 'session/set_mode':
        assert params == {'sessionId': 'retained-session', 'modeId': 'fixture-mode'}
        saved_mode.write_text(params['modeId'])
        result = {'result': {}}
    elif method != 'initialize':
        result = {'error': {'code': -32601, 'message': 'initialize only'}}
    elif mode == 'fail':
        result = {'error': {'code': -32000, 'message': 'fictional-credential-never-in-audit'}}
    else:
        if candidate and params.get('clientCapabilities') == {}:
            barrier('candidate-initialize')
        elif mode == 'conversation' and saved_mode.exists() and params.get('clientCapabilities'):
            barrier('verify-initialize')
        identity = 'aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee' if mode in ('wrong', 'uppercase', 'urn') else '11111111-2222-4333-8444-555555555555'
        if mode == 'uppercase':
            identity = identity.upper()
        if mode == 'urn':
            identity = 'urn:uuid:' + identity
        init = {'protocolVersion': 1, 'agentCapabilities': {}, 'agentInfo': {'name': 'fixture', 'version': '1'}, '_meta': {'io.github.bkrabach.agent-instance': {'instanceId': identity}}}
        if mode == 'conversation':
            init['agentCapabilities']['loadSession'] = True
        if mode == 'missing':
            init.pop('_meta')
        if mode == 'malformed':
            init['_meta']['io.github.bkrabach.agent-instance']['instanceId'] = 'not-a-uuid'
        if mode == 'version':
            init['protocolVersion'] = 99
        result = {'result': init}
    print(json.dumps({'jsonrpc': '2.0', 'id': request.get('id'), **result}), flush=True)
"#;

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    state: Arc<AppState>,
    token: String,
    credential: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        private_dir(&root).unwrap();
        let executable = root.join("agent-instance");
        private_write(&executable, AGENT.as_bytes()).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let credential = root.join("candidate-credential");
        private_write(&credential, SECRET.as_bytes()).unwrap();
        assert_eq!(fs::metadata(&root).unwrap().mode() & 0o777, 0o700);
        let mut config = Config::new("Fictional connection".into(), "fixture-owner".into());
        config.enabled = false;
        config.acp.command = executable.to_str().unwrap().into();
        config.acp.args = vec![
            "acp".into(),
            "--home".into(),
            root.join("fictional-instance").to_str().unwrap().into(),
        ];
        config.acp.cwd = root.to_str().unwrap().into();
        config.save(&root).unwrap();
        let state = Arc::new(AppState::open(root.clone()).unwrap());
        let token = fs::read_to_string(root.join("secrets/control-token")).unwrap();
        Self {
            _temp: temp,
            root,
            state,
            token,
            credential,
        }
    }

    fn body(&self) -> Value {
        json!({
            "expected_revision": self.state.instance_config().revision,
            "expected_instance_id": INSTANCE,
            "credential_file": self.credential,
        })
    }

    fn config_bytes(&self) -> Vec<u8> {
        fs::read(self.root.join("adapter.json")).unwrap()
    }

    fn mode(&self, which: &str, mode: &str) {
        private_write(&self.root.join(format!("{which}-mode")), mode.as_bytes()).unwrap();
    }

    fn signal(&self, stage: &str, marker: &str) {
        private_write(&self.root.join(format!("{stage}.{marker}")), b"").unwrap();
    }

    async fn await_barrier(&self, stage: &str) {
        let entered = self.root.join(format!("{stage}.entered"));
        tokio::time::timeout(Duration::from_secs(10), async {
            while !entered.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("ACP fixture did not reach {stage}: {:?}", self.protocol()));
    }

    fn protocol(&self) -> Vec<Value> {
        fs::read_to_string(self.root.join("protocol.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn assert_initialize_only(&self, count: usize) {
        let log = self.protocol();
        assert_eq!(log.len(), count, "{log:?}");
        for event in log {
            assert_eq!(event["request"]["method"], "initialize");
            assert_eq!(event["request"]["params"]["clientCapabilities"], json!({}));
            assert_eq!(event["request"]["params"]["protocolVersion"], 1);
            assert!(!event.to_string().contains(SECRET));
        }
    }

    fn seed_history(&self) {
        let c = self.state.instance_config();
        let store = Store::open(&self.root).unwrap();
        store.bind_identity(&c).unwrap();
        store
            .bind_session(
                "fixture-context",
                &endpoint(&c),
                "retained-session",
                true,
                &json!({"channel":"C_FIXTURE","thread":"1.0"}),
            )
            .unwrap();
        store
            .bind_session(
                CONVERSATION,
                &endpoint(&c),
                "retained-session",
                true,
                &json!({"channel":"C_FIXTURE","thread":"1.0"}),
            )
            .unwrap();
        store.db.execute_batch(
            "INSERT INTO events VALUES('retained-event',1);
             INSERT INTO contexts(id,version,last_human) VALUES('fixture-context',7,'retained-source');
             INSERT INTO messages VALUES('C_FIXTURE','1.0','fixture-context','source-revision','{\"text\":\"retained history\"}');
             INSERT INTO jobs(id,context,trigger,status,created,updated) VALUES('retained-job','fixture-context','{}','speak',1,2);
             INSERT INTO outbox(id,job_id,context,channel,thread,text,status,created,available,slack_ts) VALUES('retained-outbox','retained-job','fixture-context','C_FIXTURE','1.0','retained reply','sent',1,1,'2.0');
             INSERT INTO outbox_parts VALUES('retained-outbox',0,'retained-client-id','retained reply','sent','2.0');
             INSERT INTO public_speech(id,job_id,message_id,part,context,channel,thread,text,status,created,available,slack_ts) VALUES('retained-speech','retained-job','speech',0,'fixture-context','C_FIXTURE','1.0','retained speech','sent',1,1,'3.0');
             INSERT INTO prompt_attempts VALUES('retained-job',1);
             INSERT INTO turn_receipts VALUES('retained-job','{\"decision\":\"speak\",\"text\":\"retained reply\",\"reason\":\"fixture\"}',2);"
        ).unwrap();
        self.state
            .set_record("fixture", "retained", json!({"evidence":"keep"}))
            .unwrap();
        self.state
            .event("retained-audit", json!({"evidence":"keep"}))
            .unwrap();
    }

    fn seed_conversation(&self) {
        self.seed_history();
        self.mode("old", "conversation");
        self.mode("candidate", "conversation");
        let message = Message {
            team: "T_FIXTURE".into(),
            channel: "C_FIXTURE".into(),
            thread: "1.0".into(),
            ts: "1.1".into(),
            revision: "1.1".into(),
            sender: "U_FIXTURE".into(),
            bot: false,
            text: "Fictional saved conversation".into(),
            deleted: false,
            files: vec![],
        };
        self.state
            .db
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO messages VALUES(?1,?2,?3,?4,?5)",
                params![
                    message.channel,
                    message.ts,
                    CONVERSATION,
                    message.revision,
                    serde_json::to_string(&message).unwrap()
                ],
            )
            .unwrap();
    }

    fn audit(&self) -> Vec<(String, String)> {
        let db = self.state.db.lock().unwrap();
        let mut stmt = db
            .prepare("SELECT kind,data FROM audit ORDER BY seq")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    async fn rotate(&self, body: Value) -> (StatusCode, Value) {
        self.rotate_on(self.state.clone(), body).await
    }

    async fn rotate_on(&self, state: Arc<AppState>, body: Value) -> (StatusCode, Value) {
        request(state, "POST", ROUTE, Some(&self.token), None, body).await
    }

    async fn conversation_mode(&self, state: Arc<AppState>, method: &str) -> (StatusCode, Value) {
        let body = if method == "POST" {
            json!({"mode_id":"fixture-mode","expected_session_id":"retained-session"})
        } else {
            Value::Null
        };
        request(
            state,
            method,
            &format!("/api/v1/conversations/{CONVERSATION}/mode"),
            Some(&self.token),
            None,
            body,
        )
        .await
    }

    async fn assert_actual_endpoint_binding(&self) {
        // This route uses driver::endpoint_key, which is crate-private. A
        // deliberately stale session comparison stops before any ACP call or
        // mode effect, but proves the production key resolves the old binding.
        let (status, response) = request(
            self.state.clone(),
            "POST",
            "/api/v1/conversations/12345678-1234-4234-8234-123456789abc/mode",
            Some(&self.token),
            None,
            json!({"mode_id":"fixture-mode","expected_session_id":"deliberately-stale-session"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{response}");
        assert_eq!(response["detail"]["session_id"], "retained-session");
    }

    async fn rejected(&self, body: Value, status: StatusCode, probes: usize) -> Value {
        let config = self.config_bytes();
        let memory = serde_json::to_value(self.state.instance_config()).unwrap();
        let retained = history(&self.state);
        let audit = self.audit();
        let (actual, response) = self.rotate(body).await;
        assert_eq!(actual, status, "{response}");
        assert_eq!(self.config_bytes(), config);
        assert_eq!(
            serde_json::to_value(self.state.instance_config()).unwrap(),
            memory
        );
        assert_eq!(history(&self.state), retained);
        assert_eq!(self.audit(), audit);
        assert!(!response.to_string().contains(SECRET));
        self.assert_initialize_only(probes);
        response
    }
}

// Seed the documented endpoint identity fields; the mode comparison fixture
// independently exercises the production key after rotation.
fn endpoint(c: &Config) -> String {
    auth::digest(
        &json!({"command":c.acp.command,"args":c.acp.args,"cwd":c.acp.cwd,
        "env":c.acp.env,"secret_env":c.acp.secret_env})
        .to_string(),
    )
}

fn history(state: &AppState) -> Vec<Vec<Vec<String>>> {
    let db = state.db.lock().unwrap();
    [
        "events",
        "contexts",
        "messages",
        "jobs",
        "outbox",
        "outbox_parts",
        "public_speech",
        "prompt_attempts",
        "turn_receipts",
        "session_bindings",
        "settings",
        "records",
    ]
    .iter()
    .map(|table| {
        let mut stmt = db
            .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
            .unwrap();
        let columns = stmt.column_count();
        stmt.query_map([], |row| {
            (0..columns)
                .map(|i| Ok(format!("{:?}", row.get_ref(i)?)))
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    })
    .collect()
}

async fn request(
    state: Arc<AppState>,
    method: &str,
    path: &str,
    token: Option<&str>,
    browser: Option<(&str, &str)>,
    body: Value,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost")
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    if let Some((cookie, csrf)) = browser {
        builder = builder
            .header("cookie", cookie)
            .header("x-csrf-token", csrf)
            .header("origin", "https://localhost");
    }
    let response = server::router(state)
        .oneshot(builder.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn local_owner_rotation_preserves_history_endpoint_and_only_initializes() {
    let f = Fixture::new();
    f.seed_history();
    f.assert_actual_endpoint_binding().await;
    let old = f.state.instance_config();
    let retained = history(&f.state);
    let audit = f.audit();
    let (status, response) = f.rotate(f.body()).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(
        response,
        json!({"ok":true,"revision":old.revision+1,"instance_id":INSTANCE,"enabled":false})
    );
    let new = f.state.instance_config();
    let mut expected = serde_json::to_value(&old).unwrap();
    expected["revision"] = json!(old.revision + 1);
    expected["acp"]["credential_file"] = json!(f.credential);
    assert_eq!(serde_json::to_value(&new).unwrap(), expected);
    assert_eq!(
        serde_json::to_value(Config::load(&f.root).unwrap()).unwrap(),
        expected
    );
    assert_eq!(history(&f.state), retained);
    assert_eq!(endpoint(&old), endpoint(&new));
    let store = Store::open(&f.root).unwrap();
    f.assert_actual_endpoint_binding().await;
    assert_eq!(
        store
            .session("fixture-context", &endpoint(&new))
            .unwrap()
            .as_deref(),
        Some("retained-session")
    );
    assert!(!new.enabled);
    assert!(new.acp.client.approvals_required);
    assert!(!new.acp.client.terminal);
    assert!(!new.acp.client.read_text_file);
    assert!(!new.acp.client.write_text_file);
    f.assert_initialize_only(2);
    let log = f.protocol();
    assert_eq!(log[0]["argv"], json!(old.acp.args));
    let mut candidate_args = old.acp.args.clone();
    candidate_args.extend(["--token-file".into(), f.credential.to_str().unwrap().into()]);
    assert_eq!(log[1]["argv"], json!(candidate_args));
    let after = f.audit();
    assert_eq!(&after[..audit.len()], audit.as_slice());
    assert_eq!(after.len(), audit.len() + 1);
    assert_eq!(after.last().unwrap().0, "acp_credential_rotated");
    assert_eq!(
        serde_json::from_str::<Value>(&after.last().unwrap().1).unwrap(),
        json!({"revision":new.revision,"actor":"token:local-control","instance_id":INSTANCE})
    );
    let public = format!("{response} {after:?}");
    for private in [
        SECRET,
        f.credential.to_str().unwrap(),
        f.token.trim(),
        f.root.to_str().unwrap(),
    ] {
        assert!(
            !public.contains(private),
            "credential references and contents must not enter responses/audit"
        );
    }
    // A completed effect cannot be replayed using the old compare revision.
    let mut stale = f.body();
    stale["expected_revision"] = json!(old.revision);
    f.rejected(stale, StatusCode::CONFLICT, 2).await;
}

#[tokio::test]
async fn existing_credential_reference_can_be_rotated_again_without_rebinding() {
    let f = Fixture::new();
    let previous = f.root.join("previous-credential");
    private_write(&previous, b"fictional-prior-credential").unwrap();
    {
        let mut c = f.state.config.write().unwrap();
        c.acp.credential_file = Some(previous.to_str().unwrap().into());
        c.save(&f.root).unwrap();
    }
    f.seed_history();
    let before = history(&f.state);
    let (status, response) = f.rotate(f.body()).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(history(&f.state), before);
    f.assert_initialize_only(2);
    assert_eq!(f.protocol()[0]["argv"][4], json!(previous));
    assert_eq!(f.protocol()[1]["argv"][4], json!(f.credential));
}

#[tokio::test]
async fn owner_browser_requires_csrf_and_can_rotate() {
    let f = Fixture::new();
    let session = "fictional-browser-session";
    let csrf = "fictional-csrf";
    f.state
        .db
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO browser_sessions(hash,owner,csrf,expires_at) VALUES(?1,?2,?3,?4)",
            params![
                auth::digest(session),
                "fixture-owner",
                csrf,
                now_ms() + 60_000
            ],
        )
        .unwrap();
    let cookie = format!(
        "asa_{}={session}",
        f.state.instance_config().id.replace('-', "")
    );
    let before = f.config_bytes();
    let (status, _) = request(
        f.state.clone(),
        "POST",
        ROUTE,
        None,
        Some((&cookie, "wrong")),
        f.body(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(f.config_bytes(), before);
    f.assert_initialize_only(0);
    let (status, response) = request(
        f.state.clone(),
        "POST",
        ROUTE,
        None,
        Some((&cookie, csrf)),
        f.body(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    f.assert_initialize_only(2);
    assert_eq!(
        serde_json::from_str::<Value>(&f.audit().last().unwrap().1).unwrap()["actor"],
        "fixture-owner"
    );
}

#[tokio::test]
async fn unauthenticated_observer_and_arbitrary_admin_cannot_rotate() {
    let f = Fixture::new();
    let before = f.config_bytes();
    for scopes in [None, Some("observe"), Some("admin")] {
        let issued = scopes.map(|scope| {
            auth::issue_token(&f.state, "fixture delegate", &[scope.into()], 300).unwrap()
        });
        let token = issued.as_ref().and_then(|v| v["token"].as_str());
        let (status, _) = request(f.state.clone(), "POST", ROUTE, token, None, f.body()).await;
        assert_eq!(
            status,
            if scopes.is_none() {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::FORBIDDEN
            }
        );
        assert_eq!(f.config_bytes(), before);
        assert!(f.audit().is_empty());
        f.assert_initialize_only(0);
    }
}

#[tokio::test]
async fn stale_revision_is_rejected_without_starting_acp() {
    let f = Fixture::new();
    let mut body = f.body();
    body["expected_revision"] = json!(f.state.instance_config().revision + 1);
    f.rejected(body, StatusCode::CONFLICT, 0).await;
}

#[tokio::test]
async fn old_or_candidate_identity_mismatch_never_commits() {
    for (which, probes) in [("old", 1), ("candidate", 2)] {
        let f = Fixture::new();
        f.seed_history();
        f.mode(which, "wrong");
        f.rejected(f.body(), StatusCode::BAD_REQUEST, probes).await;
    }
    let f = Fixture::new();
    let mut body = f.body();
    body["expected_instance_id"] = json!(OTHER);
    f.rejected(body, StatusCode::BAD_REQUEST, 1).await;
}

#[tokio::test]
async fn failed_missing_malformed_or_wrong_version_handshake_never_commits() {
    for which in ["old", "candidate"] {
        for mode in ["fail", "missing", "malformed", "version"] {
            let f = Fixture::new();
            f.seed_history();
            f.mode(which, mode);
            f.rejected(
                f.body(),
                StatusCode::BAD_REQUEST,
                if which == "old" { 1 } else { 2 },
            )
            .await;
        }
    }
}

#[tokio::test]
async fn invalid_expected_uuid_is_rejected_before_probing() {
    let f = Fixture::new();
    let mut body = f.body();
    body["expected_instance_id"] = json!("not-a-uuid");
    f.rejected(body, StatusCode::BAD_REQUEST, 0).await;
}

#[tokio::test]
async fn equivalent_uuid_spellings_match_and_emit_the_canonical_identity() {
    for expected in [OTHER.to_ascii_uppercase(), format!("urn:uuid:{OTHER}")] {
        let f = Fixture::new();
        f.mode("old", "uppercase");
        f.mode("candidate", "urn");
        let mut body = f.body();
        body["expected_instance_id"] = json!(expected);
        let (status, response) = f.rotate(body).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["instance_id"], OTHER);
        let audit = f.audit();
        assert_eq!(audit[0].0, "acp_credential_rotated");
        assert_eq!(
            serde_json::from_str::<Value>(&audit[0].1).unwrap()["instance_id"],
            OTHER
        );
        f.assert_initialize_only(2);
    }
}

#[tokio::test]
async fn credential_reference_must_be_absolute_private_regular_file() {
    for kind in [
        "relative",
        "missing",
        "directory",
        "symlink",
        "public",
        "template",
    ] {
        let f = Fixture::new();
        let mut body = f.body();
        let path = f.root.join("invalid-reference");
        match kind {
            "relative" => body["credential_file"] = json!("relative-token"),
            "missing" => body["credential_file"] = json!(path),
            "directory" => {
                fs::create_dir(&path).unwrap();
                body["credential_file"] = json!(path);
            }
            "symlink" => {
                symlink(&f.credential, &path).unwrap();
                body["credential_file"] = json!(path);
            }
            "public" => {
                fs::set_permissions(&f.credential, fs::Permissions::from_mode(0o644)).unwrap();
            }
            "template" => body["credential_file"] = json!("/${ADAPTER_HOME}/token"),
            _ => unreachable!(),
        }
        f.rejected(body, StatusCode::BAD_REQUEST, 0).await;
    }
}

#[tokio::test]
async fn arbitrary_commands_or_ambiguous_attachment_arguments_cannot_rotate() {
    for kind in ["command", "extra", "target", "relative-home"] {
        let f = Fixture::new();
        {
            let mut c = f.state.config.write().unwrap();
            match kind {
                "command" => {
                    c.acp.command = f.root.join("not-agent-instance").to_str().unwrap().into()
                }
                "extra" => c.acp.args.push("--unexpected".into()),
                "target" => c.acp.args[0] = "other-command".into(),
                "relative-home" => c.acp.args[2] = "relative".into(),
                _ => unreachable!(),
            }
            c.save(&f.root).unwrap();
        }
        f.rejected(f.body(), StatusCode::BAD_REQUEST, 0).await;
    }
}

#[tokio::test]
async fn generic_config_put_cannot_change_credentials_command_or_args_with_history() {
    let f = Fixture::new();
    f.seed_history();
    let before = f.config_bytes();
    let retained = history(&f.state);
    for field in ["credential_file", "command", "args"] {
        let old = f.state.instance_config();
        let mut c = serde_json::to_value(&old).unwrap();
        match field {
            "credential_file" => c["acp"][field] = json!(f.credential),
            "command" => c["acp"][field] = json!("different-agent-instance"),
            "args" => c["acp"][field] = json!(["acp", "--home", f.root.join("different-instance")]),
            _ => unreachable!(),
        }
        let (status, response) = request(
            f.state.clone(),
            "PUT",
            "/api/v1/config",
            Some(&f.token),
            None,
            json!({"expected_revision":old.revision,"config":c}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {response}");
        assert_eq!(f.config_bytes(), before);
        assert_eq!(history(&f.state), retained);
        assert_eq!(f.state.instance_config().revision, old.revision);
    }
    f.assert_initialize_only(0);
}

#[tokio::test]
async fn rotation_before_setup_allows_slack_identity_but_freezes_acp_endpoint() {
    let f = Fixture::new();
    assert!(!f.state.observed().unwrap());
    let (status, response) = f.rotate(f.body()).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let rotated = f.state.instance_config();
    let mut configured = rotated.clone();
    configured.slack.team_id = "T0123456789".into();
    configured.slack.app_id = "A0123456789".into();
    configured.slack.bot_user_id = "U0123456789".into();
    configured.slack.bot_id = "B0123456789".into();
    assert!(!configured.enabled);
    let (status, response) = request(
        f.state.clone(),
        "PUT",
        "/api/v1/config",
        Some(&f.token),
        None,
        json!({"expected_revision":rotated.revision,"config":configured}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    configured.revision = rotated.revision + 1;
    assert_eq!(
        serde_json::to_value(f.state.instance_config()).unwrap(),
        serde_json::to_value(&configured).unwrap(),
    );
    let saved = f.config_bytes();
    for field in ["command", "target"] {
        let mut changed = configured.clone();
        if field == "command" {
            changed.acp.command = "different-agent-instance".into();
        } else {
            changed.acp.args[2] = f.root.join("different-instance").to_str().unwrap().into();
        }
        let (status, response) = request(
            f.state.clone(),
            "PUT",
            "/api/v1/config",
            Some(&f.token),
            None,
            json!({"expected_revision":configured.revision,"config":changed}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {response}");
        assert_eq!(f.config_bytes(), saved);
    }
    // Neither configuration save may make a Slack call or an extra ACP probe.
    assert!(!f.root.join("secrets/slack.json").exists());
    f.assert_initialize_only(2);
}

#[tokio::test]
async fn managed_secrets_are_not_rotation_references_even_for_the_owner() {
    let f = Fixture::new();
    let candidate = f.root.join("secrets/custom-token");
    private_write(&candidate, SECRET.as_bytes()).unwrap();
    let mut body = f.body();
    body["credential_file"] = json!(candidate);
    f.rejected(body.clone(), StatusCode::BAD_REQUEST, 0).await;
    assert_eq!(fs::read_to_string(&candidate).unwrap(), SECRET);
    let issued =
        auth::issue_token(&f.state, "fixture delegated admin", &["admin".into()], 300).unwrap();
    let token = issued["token"].as_str().unwrap();
    let before = f.config_bytes();
    let (status, response) = request(
        f.state.clone(),
        "PUT",
        "/api/v1/secrets/unrelated-fixture",
        Some(token),
        None,
        json!({"value":"fictional-unrelated-value"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(
        fs::read_to_string(f.root.join("secrets/unrelated-fixture")).unwrap(),
        "fictional-unrelated-value",
    );
    for attempted in [body, f.body()] {
        let (status, response) =
            request(f.state.clone(), "POST", ROUTE, Some(token), None, attempted).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{response}");
    }
    assert_eq!(f.config_bytes(), before);
    assert!(f.state.instance_config().acp.credential_file.is_none());
    f.assert_initialize_only(0);
}

#[tokio::test]
async fn generic_config_put_cannot_introduce_credential_reference_without_history() {
    let f = Fixture::new();
    let before = f.config_bytes();
    let mut c = serde_json::to_value(f.state.instance_config()).unwrap();
    c["acp"]["credential_file"] = json!(f.credential);
    let (status, response) = request(
        f.state.clone(),
        "PUT",
        "/api/v1/config",
        Some(&f.token),
        None,
        json!({"expected_revision":c["revision"],"config":c}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
    assert_eq!(f.config_bytes(), before);
    f.assert_initialize_only(0);
}

#[tokio::test]
async fn generic_config_put_cannot_replace_or_remove_an_existing_reference() {
    let f = Fixture::new();
    let (status, response) = f.rotate(f.body()).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let before = f.config_bytes();
    for replacement in [Value::Null, json!(f.root.join("different-reference"))] {
        let mut c = serde_json::to_value(f.state.instance_config()).unwrap();
        c["acp"]["credential_file"] = replacement;
        let (status, response) = request(
            f.state.clone(),
            "PUT",
            "/api/v1/config",
            Some(&f.token),
            None,
            json!({"expected_revision":c["revision"],"config":c}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        assert_eq!(f.config_bytes(), before);
    }
    f.assert_initialize_only(2);
}

#[tokio::test]
async fn rotation_schema_does_not_accept_endpoint_edits() {
    let f = Fixture::new();
    let before = f.config_bytes();
    for field in ["command", "args", "cwd", "enabled", "config"] {
        let mut body = f.body();
        body[field] = json!("not-an-authorized-edit");
        let (status, _) = f.rotate(body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}");
        assert_eq!(f.config_bytes(), before);
        assert!(f.audit().is_empty());
    }
    f.assert_initialize_only(0);
}

#[tokio::test]
async fn enabled_or_pending_connection_control_blocks_rotation() {
    for kind in ["enabled", "pending"] {
        let f = Fixture::new();
        if kind == "enabled" {
            let mut c = f.state.config.write().unwrap();
            c.enabled = true;
            c.save(&f.root).unwrap();
        } else {
            f.state
                .set_record(
                    "connection_control",
                    "pending",
                    json!({"action":"pause","outcome":"unknown"}),
                )
                .unwrap();
        }
        f.rejected(f.body(), StatusCode::BAD_REQUEST, 0).await;
    }
}

#[tokio::test]
async fn admission_process_and_connection_check_locks_refuse_rotation() {
    for name in ["updates/admission.lock", "process.lock"] {
        let f = Fixture::new();
        let path = f.root.join(name);
        private_dir(path.parent().unwrap()).unwrap();
        assert_eq!(fs::metadata(&f.root).unwrap().mode() & 0o777, 0o700);
        let guard = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        guard.try_lock_exclusive().unwrap();
        f.rejected(f.body(), StatusCode::CONFLICT, 0).await;
        assert_eq!(fs::metadata(&f.root).unwrap().mode() & 0o777, 0o700);
        drop(guard);
        let (status, response) = f.rotate(f.body()).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "lock must be released after refusal: {response}"
        );
    }
    let f = Fixture::new();
    let guard = f.state.check_gate.clone().acquire_owned().await.unwrap();
    f.rejected(f.body(), StatusCode::CONFLICT, 0).await;
    drop(guard);
    let (status, response) = f.rotate(f.body()).await;
    assert_eq!(status, StatusCode::OK, "{response}");
}

#[tokio::test]
async fn setup_gate_refuses_rotation_and_is_released_after_refusal() {
    let f = Fixture::new();
    let guard = f.state.setup_gate.acquire().await.unwrap();
    let response = f.rejected(f.body(), StatusCode::CONFLICT, 0).await;
    assert_eq!(response["detail"]["error"], "connection_setup_busy");
    drop(guard);
    let (status, response) = f.rotate(f.body()).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    f.assert_initialize_only(2);
}

#[tokio::test]
async fn writable_credential_parent_or_ancestor_is_rejected_without_permission_repair() {
    for immediate in [true, false] {
        for mode in [0o770, 0o777] {
            let f = Fixture::new();
            let ancestor = f.root.join("credential-tree");
            let parent = ancestor.join("private-parent");
            private_dir(&parent).unwrap();
            private_dir(&ancestor).unwrap();
            let credential = parent.join("credential");
            private_write(&credential, SECRET.as_bytes()).unwrap();
            let unsafe_dir = if immediate { &parent } else { &ancestor };
            // Change permissions after fixture creation: the operation must
            // reject the reference, not silently repair user-owned evidence.
            fs::set_permissions(unsafe_dir, fs::Permissions::from_mode(mode)).unwrap();
            let mut body = f.body();
            body["credential_file"] = json!(credential);
            let original_parent = fs::metadata(&parent).unwrap().mode();
            let original_ancestor = fs::metadata(&ancestor).unwrap().mode();
            f.rejected(body, StatusCode::BAD_REQUEST, 0).await;
            assert_eq!(fs::metadata(&parent).unwrap().mode(), original_parent);
            assert_eq!(fs::metadata(&ancestor).unwrap().mode(), original_ancestor);
            assert_eq!(fs::metadata(&credential).unwrap().mode() & 0o777, 0o600);
            assert_eq!(fs::read_to_string(&credential).unwrap(), SECRET);
        }
    }
}

#[tokio::test]
async fn symlink_credential_ancestor_is_rejected_without_rewriting_the_path() {
    let f = Fixture::new();
    let real = f.root.join("real-ancestor");
    let parent = real.join("private-parent");
    private_dir(&parent).unwrap();
    private_dir(&real).unwrap();
    let credential = parent.join("credential");
    private_write(&credential, SECRET.as_bytes()).unwrap();
    let alias = f.root.join("linked-ancestor");
    symlink(&real, &alias).unwrap();
    let mut body = f.body();
    body["credential_file"] = json!(alias.join("private-parent/credential"));
    f.rejected(body, StatusCode::BAD_REQUEST, 0).await;
    assert!(
        fs::symlink_metadata(&alias)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&alias).unwrap(), real);
    assert_eq!(fs::read_to_string(&credential).unwrap(), SECRET);
    assert_eq!(fs::metadata(&parent).unwrap().mode() & 0o777, 0o700);
}

#[tokio::test]
async fn read_only_admission_inode_is_reused_and_still_serializes_rotation() {
    let f = Fixture::new();
    let updates = f.root.join("updates");
    private_dir(&updates).unwrap();
    let path = updates.join("admission.lock");
    private_write(&path, b"retained-lock-inode").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
    // Read-only directory models the permission shape of an existing mounted
    // control directory. This is not a real read-only mount qualification.
    fs::set_permissions(&updates, fs::Permissions::from_mode(0o500)).unwrap();
    let before = fs::metadata(&path).unwrap();
    let guard = fs::File::open(&path).unwrap();
    guard.try_lock_exclusive().unwrap();
    f.rejected(f.body(), StatusCode::CONFLICT, 0).await;
    drop(guard);
    let (status, response) = f.rotate(f.body()).await;
    // Restore fixture cleanup authority before any assertion might panic.
    let after = fs::metadata(&path).unwrap();
    let parent_mode = fs::metadata(&updates).unwrap().mode() & 0o777;
    fs::set_permissions(&updates, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
    assert_eq!(after.mode() & 0o777, 0o400);
    assert_eq!(parent_mode, 0o500);
    assert_eq!(fs::read(&path).unwrap(), b"retained-lock-inode");
    f.assert_initialize_only(2);
}

#[tokio::test]
async fn pending_or_running_jobs_refuse_rotation_without_discarding_evidence() {
    for status in ["pending", "running"] {
        let f = Fixture::new();
        f.seed_history();
        f.state
            .db
            .lock()
            .unwrap()
            .execute("UPDATE jobs SET status=?1", [status])
            .unwrap();
        f.rejected(f.body(), StatusCode::CONFLICT, 0).await;
    }
}

#[tokio::test]
async fn speak_jobs_with_unsettled_delivery_refuse_rotation_and_preserve_receipts() {
    for table in ["outbox", "public_speech"] {
        for status in ["ready", "sending", "uncertain"] {
            let f = Fixture::new();
            f.seed_history();
            let job_status: String = f
                .state
                .db
                .lock()
                .unwrap()
                .query_row("SELECT status FROM jobs WHERE id='retained-job'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(job_status, "speak");
            f.state
                .db
                .lock()
                .unwrap()
                .execute(&format!("UPDATE {table} SET status=?1"), [status])
                .unwrap();
            let response = f.rejected(f.body(), StatusCode::CONFLICT, 0).await;
            assert!(response.to_string().contains("unsettled_work_or_delivery"));
        }
    }
}

#[tokio::test]
async fn explicit_null_clears_rotated_reference_preserving_settled_speak_history() {
    let f = Fixture::new();
    f.seed_history();
    let (status, response) = f.rotate(f.body()).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let old = f.state.instance_config();
    assert_eq!(old.acp.credential_file.as_deref(), f.credential.to_str());
    let retained = history(&f.state);
    f.assert_actual_endpoint_binding().await;
    let mut body = f.body();
    body["credential_file"] = Value::Null;
    let (status, response) = f.rotate(body).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["revision"], old.revision + 1);
    assert_eq!(response["instance_id"], INSTANCE);
    assert_eq!(response["enabled"], false);
    let new = f.state.instance_config();
    let mut expected = serde_json::to_value(&old).unwrap();
    expected["revision"] = json!(old.revision + 1);
    expected["acp"]
        .as_object_mut()
        .unwrap()
        .remove("credential_file");
    assert_eq!(serde_json::to_value(&new).unwrap(), expected);
    let persisted: Value = serde_json::from_slice(&f.config_bytes()).unwrap();
    assert_eq!(persisted, expected);
    assert!(persisted["acp"].get("credential_file").is_none());
    assert!(new.acp.credential_file.is_none());
    assert!(!new.enabled);
    assert_eq!(endpoint(&new), endpoint(&old));
    assert_eq!(history(&f.state), retained);
    f.assert_actual_endpoint_binding().await;
    f.assert_initialize_only(4);
    let log = f.protocol();
    let mut explicit_args = old.acp.args.clone();
    explicit_args.extend(["--token-file".into(), f.credential.to_str().unwrap().into()]);
    assert_eq!(log[2]["argv"], json!(explicit_args));
    assert_eq!(log[3]["argv"], json!(old.acp.args));
    assert_eq!(fs::read_to_string(&f.credential).unwrap(), SECRET);
}

#[tokio::test]
async fn clearing_reference_requires_explicit_key_and_current_revision() {
    let f = Fixture::new();
    f.seed_history();
    let (status, response) = f.rotate(f.body()).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let mut missing = f.body();
    missing.as_object_mut().unwrap().remove("credential_file");
    f.rejected(missing, StatusCode::UNPROCESSABLE_ENTITY, 2)
        .await;
    let mut stale = f.body();
    stale["credential_file"] = Value::Null;
    stale["expected_revision"] = json!(f.state.instance_config().revision - 1);
    f.rejected(stale, StatusCode::CONFLICT, 2).await;
    assert_eq!(
        f.state.instance_config().acp.credential_file.as_deref(),
        f.credential.to_str()
    );
}

#[tokio::test]
async fn clear_identity_or_handshake_failure_retains_previous_explicit_reference() {
    // Fixture names describe launch form: candidate-mode is explicit
    // --token-file; old-mode is implicit. Clearing reverses the probe order.
    for (which, probes) in [("candidate", 3), ("old", 4)] {
        for mode in ["wrong", "fail", "missing", "malformed", "version"] {
            let f = Fixture::new();
            f.seed_history();
            let (status, response) = f.rotate(f.body()).await;
            assert_eq!(status, StatusCode::OK, "{response}");
            f.mode(which, mode);
            let mut body = f.body();
            body["credential_file"] = Value::Null;
            f.rejected(body, StatusCode::BAD_REQUEST, probes).await;
            assert_eq!(
                f.state.instance_config().acp.credential_file.as_deref(),
                f.credential.to_str(),
            );
            assert_eq!(fs::read_to_string(&f.credential).unwrap(), SECRET);
        }
    }
}

#[tokio::test]
async fn revision_checked_race_has_exactly_one_winner_and_no_replayed_probe() {
    let f = Fixture::new();
    f.seed_history();
    let body = f.body();
    let (first, second) = tokio::join!(f.rotate(body.clone()), f.rotate(body));
    let statuses = [first.0, second.0];
    assert_eq!(
        statuses.iter().filter(|s| **s == StatusCode::OK).count(),
        1,
        "{first:?} {second:?}"
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|s| **s == StatusCode::CONFLICT)
            .count(),
        1
    );
    assert_eq!(
        f.audit()
            .iter()
            .filter(|(kind, _)| kind == "acp_credential_rotated")
            .count(),
        1
    );
    f.assert_initialize_only(2);
}

#[tokio::test]
async fn mode_get_and_set_verification_reconnect_refuse_rotation() {
    for (method, stage, expected_mode, expected_methods) in [
        (
            "GET",
            "session-load",
            "ask",
            &["initialize", "session/load"][..],
        ),
        (
            "POST",
            "verify-initialize",
            "fixture-mode",
            &[
                "initialize",
                "session/load",
                "session/set_mode",
                "initialize",
            ][..],
        ),
    ] {
        let f = Fixture::new();
        f.seed_conversation();
        // Different AppStates share the installation but not in-memory gates.
        let rotation_state = Arc::new(AppState::open(f.root.clone()).unwrap());
        let before = f.config_bytes();
        let body = f.body();
        f.signal(stage, "arm");
        let ((status, response), ()) =
            tokio::join!(f.conversation_mode(f.state.clone(), method), async {
                f.await_barrier(stage).await;
                let log = f.protocol();
                let methods: Vec<_> = log
                    .iter()
                    .map(|event| event["request"]["method"].as_str().unwrap())
                    .collect();
                assert_eq!(methods, expected_methods);
                let audit = f.audit();
                let (status, response) = f.rotate_on(rotation_state.clone(), body.clone()).await;
                assert_eq!(status, StatusCode::CONFLICT, "{response}");
                assert_eq!(
                    response["detail"]["error"],
                    "connection_or_installation_busy"
                );
                assert_eq!(f.protocol(), log);
                assert_eq!(f.config_bytes(), before);
                assert_eq!(f.audit(), audit);
                f.signal(stage, "release");
            });
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["current_mode_id"], expected_mode);
        let (status, response) = f.rotate_on(rotation_state, body).await;
        assert_eq!(status, StatusCode::OK, "{response}");
    }
}

#[tokio::test]
async fn rotation_candidate_probe_refuses_both_mode_get_and_set() {
    let f = Fixture::new();
    f.seed_conversation();
    let mode_state = Arc::new(AppState::open(f.root.clone()).unwrap());
    let before = f.config_bytes();
    let audit = f.audit();
    let stage = "candidate-initialize";
    f.signal(stage, "arm");
    let ((status, response), ()) = tokio::join!(f.rotate(f.body()), async {
        f.await_barrier(stage).await;
        f.assert_initialize_only(2);
        for method in ["GET", "POST"] {
            let (status, response) = f.conversation_mode(mode_state.clone(), method).await;
            assert_eq!(status, StatusCode::CONFLICT, "{method}: {response}");
            assert_eq!(
                response["detail"]["error"],
                "connection_or_installation_busy"
            );
        }
        assert_eq!(f.config_bytes(), before);
        assert_eq!(f.audit(), audit);
        assert!(!f.root.join("saved-conversation-mode").exists());
        f.assert_initialize_only(2);
        f.signal(stage, "release");
    });
    assert_eq!(status, StatusCode::OK, "{response}");
    let (status, response) = f.conversation_mode(f.state.clone(), "GET").await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["current_mode_id"], "ask");
    assert_eq!(f.protocol()[2]["argv"][4], json!(f.credential));
}

#[tokio::test]
async fn rotation_rechecks_pending_connection_operation_after_probing() {
    let f = Fixture::new();
    let before = f.config_bytes();
    let pending = json!({"action":"pause","outcome":"unknown"});
    let stage = "candidate-initialize";
    f.signal(stage, "arm");
    let ((status, response), ()) = tokio::join!(f.rotate(f.body()), async {
        f.await_barrier(stage).await;
        f.state
            .set_record("connection_control", "pending", pending.clone())
            .unwrap();
        f.signal(stage, "release");
    });
    assert_eq!(status, StatusCode::CONFLICT, "{response}");
    assert_eq!(response["detail"]["error"], "connection_operation_pending");
    assert_eq!(f.config_bytes(), before);
    assert!(f.state.instance_config().acp.credential_file.is_none());
    assert_eq!(
        f.state.get_record("connection_control", "pending").unwrap(),
        Some(pending)
    );
    assert!(f.audit().is_empty());
    f.assert_initialize_only(2);
}

#[tokio::test]
async fn rotation_rechecks_revision_after_probing_without_overwriting_newer_config() {
    let f = Fixture::new();
    let mut newer = f.state.instance_config();
    newer.revision += 1;
    let stage = "candidate-initialize";
    f.signal(stage, "arm");
    // Inject a newer snapshot after the initial check, without reentering the
    // setup gate. This exercises the commit guard independently of pending work.
    let ((status, response), persisted) = tokio::join!(f.rotate(f.body()), async {
        f.await_barrier(stage).await;
        {
            let mut current = f.state.config.write().unwrap();
            newer.save(&f.root).unwrap();
            *current = newer.clone();
        }
        let persisted = f.config_bytes();
        f.signal(stage, "release");
        persisted
    });
    assert_eq!(status, StatusCode::CONFLICT, "{response}");
    assert_eq!(response["detail"]["revision"], newer.revision);
    assert_eq!(f.config_bytes(), persisted);
    assert_eq!(
        serde_json::to_value(f.state.instance_config()).unwrap(),
        serde_json::to_value(newer).unwrap()
    );
    assert!(f.audit().is_empty());
    f.assert_initialize_only(2);
}
