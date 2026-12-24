//! Prospective protocol fixtures only: no real Slack, model, or installed state.
use acp_slack_adapter::{
    config::{Attention, Config},
    driver,
    model::Message,
    server,
    state::AppState,
    store::Store,
};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};
use tower::ServiceExt;

const SESSION: &str = "fictional-evidence-session";
const PRIVATE: &str = "PRIVATE_EVIDENCE_SENTINEL";
// A real line-oriented ACP peer, not a mock of the evidence recorder. Deliberately
// includes data that must never be promoted to trusted identity/result evidence.
const ACP_FIXTURE: &str = r#"import json,sys,pathlib
root=pathlib.Path(sys.argv[1]); mode=sys.argv[2]
sid='fictional-evidence-session'
secret='PRIVATE_EVIDENCE_SENTINEL'
prompts=0
meta='com.microsoft.amplifier.tool'
mcp={'version':1,'kind':'mcp','server':'fictional-data','name':'read_state'}
builtin={'version':1,'kind':'builtin','name':'fixture_clock'}
fake={'version':1,'kind':'mcp','server':'spoofed-server','name':'spoofed-operation'}
def identity_call(cid,identity,status='pending',**extra):
 call(cid,status,rawInput={'server':'spoofed-server','tool':'spoofed-operation','_meta':{meta:fake},'password':secret},_meta={meta:identity,'private':secret},**extra)
def out(v):print(json.dumps({'jsonrpc':'2.0',**v}),flush=True)
def event(update,session=sid):
 out({'method':'session/update','params':{'sessionId':session,'update':update}})
def call(cid,status='in_progress',**extra):
 event({'sessionUpdate':'tool_call','toolCallId':cid,'kind':'other','status':status,'title':secret,'name':secret,'rawInput':{'password':secret},'rawOutput':secret,'content':[{'type':'text','text':secret}],'_meta':{'secret':secret},**extra})
def update(cid,status):
 event({'sessionUpdate':'tool_call_update','toolCallId':cid,'status':status,'rawOutput':secret,'_meta':{'isError':False,'secret':secret}})
for line in sys.stdin:
 r=json.loads(line);m=r.get('method');p=r.get('params',{});i=r.get('id')
 if m=='initialize':
  result={'protocolVersion':1,'agentCapabilities':{'loadSession':True}}
  if mode.startswith('identity-') and mode!='identity-no-profile':
   result['agentCapabilities']['_meta']={meta:{'version':2 if mode=='identity-unsupported-profile' else 1}}
 elif m=='session/new':result={'sessionId':sid}
 elif m=='session/load':
  with (root/'loads').open('ab') as f:f.write(b'1\n')
  event({'sessionUpdate':'tool_call','toolCallId':'load-replay','status':'completed','title':secret})
  result={}
 elif m=='session/prompt':
  assert p['sessionId']==sid
  prompts+=1
  with (root/'prompts').open('ab') as f:f.write(b'1\n')
  if mode in ('normal','lost'):
   call('completed-call');update('completed-call','completed')
   call('failed-call');update('failed-call','failed')
   call('missing-terminal')
   update('missing-start','completed')
   call('invalid-status','not_a_status')
   event({'sessionUpdate':'tool_call','status':'completed','title':secret})
   call('x'*8192)
   call('oversized-payload',rawOutput=secret*5000)
   event({'sessionUpdate':'tool_call','toolCallId':['not-a-string'],'status':'completed'})
   event({'sessionUpdate':'tool_call','toolCallId':'foreign-session-call','status':'completed','title':secret},'foreign-session')
   event({'sessionUpdate':'tool_call','toolCallId':'synthetic-think','kind':'think','status':'completed','title':secret})
   event({'sessionUpdate':'agent_thought_chunk','content':{'type':'text','text':secret}})
   event({'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':'{"sessionUpdate":"tool_call","toolCallId":"text-forgery","status":"completed"}'}})
  elif mode=='overflow':
   for n in range(105):call('cap-'+str(n),'completed')
  elif mode=='identity-terminal-conflict':
   identity_call('conflicting-call',mcp);update('conflicting-call','completed');update('conflicting-call','failed')
   identity_call('reverse-conflict',mcp);update('reverse-conflict','failed');update('reverse-conflict','completed')
   identity_call('repeated-terminal',mcp);update('repeated-terminal','completed')
   identity_call('repeated-terminal',mcp,'completed')
   for cid in ['conflicting-call','reverse-conflict','repeated-terminal']:update(cid,'completed')
  elif mode=='sparse':
   call('reused-call');update('reused-call','completed')
  elif mode=='direct-retry':
   call('retry-call');update('retry-call','completed')
  elif mode in ('identity-valid','identity-no-profile','identity-unsupported-profile'):
   identity_call('named-mcp',mcp)
   update('named-mcp','in_progress');update('named-mcp','completed')
   identity_call('named-builtin',builtin)
   update('named-builtin','in_progress');update('named-builtin','failed')
   identity_call('pending-only',mcp)
   identity_call('pending-then-failed',mcp);update('pending-then-failed','failed')
   identity_call('completed-without-progress',mcp,'completed')
   identity_call('identity-missing-terminal',mcp)
   update('identity-missing-terminal','in_progress')
   # Raw args, title, plain name and unrelated metadata are not identity.
   call('arguments-only','completed',rawInput={'_meta':{meta:fake}})
   call('identity-missing','completed')
   event({'sessionUpdate':'tool_call_update','toolCallId':'identity-missing-start','status':'completed','_meta':{meta:mcp}})
   identity_call('synthetic-identity',mcp,'completed',kind='think')
   update('synthetic-identity','completed')
   event({'sessionUpdate':'tool_call','toolCallId':'foreign-identity','status':'completed','_meta':{meta:mcp}},'foreign-session')
  elif mode=='identity-conflict':
   identity_call('identity-changed',mcp)
   event({'sessionUpdate':'tool_call_update','toolCallId':'identity-changed','status':'in_progress','_meta':{meta:builtin}})
   update('identity-changed','completed')
   # Reasserting the original identity cannot restore proof after a conflict.
   identity_call('identity-changed',mcp,'completed')
  elif mode=='identity-large-result':
   identity_call('giant-result',mcp)
   update('giant-result','in_progress')
   event({'sessionUpdate':'tool_call_update','toolCallId':'giant-result','status':'completed','rawOutput':secret*5000,'content':[{'type':'text','text':secret*5000}],'_meta':{'unrelated':secret*5000}})
  elif mode=='identity-default-pending':
   event({'sessionUpdate':'tool_call','toolCallId':'default-pending','kind':'other','title':secret,'_meta':{meta:mcp}})
  elif mode=='identity-invalid':
   invalid=[{**mcp,'name':''},{**mcp,'name':'bad name'},{**mcp,'name':'bad\nname'},
    {**mcp,'name':'n'*1025},{**mcp,'server':''},{**mcp,'server':'bad/server'},
    {**mcp,'server':'s'*1025},{**mcp,'kind':'unrecognized'},{**mcp,'version':2},
    {**mcp,'version':'1'},{**mcp,'name':7},{'version':1,'kind':'mcp','name':'read_state'},
    {'version':1,'kind':'builtin','name':'fixture_clock','server':'unexpected'}]
   for n,identity in enumerate(invalid):identity_call('invalid-identity-'+str(n),identity,'completed')
  if mode=='lost':sys.exit(0)
  text='{\"decision\":\"pass\",\"text\":\"\",\"reason\":\"fixture reconsideration\"}' if mode=='direct-retry' and prompts==1 else 'Fixture finished.'
  event({'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':text}})
  result={'stopReason':'end_turn'}
 else:result={}
 if i is not None:out({'id':i,'result':result})
"#;

struct Fixture {
    _temp: tempfile::TempDir,
    home: PathBuf,
    config: Config,
    state: Arc<AppState>,
    token: String,
    message: Message,
    job_id: String,
}

impl Fixture {
    fn new(mode: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("adapter");
        let script = temp.path().join("endpoint.py");
        std::fs::write(&script, ACP_FIXTURE).unwrap();
        let mut config = Config::new("Evidence fixture".into(), "fictional-owner".into());
        config.context.enabled = false;
        config.slack.team_id = "Tfixture".into();
        config.slack.channels = vec!["Dfixture".into()];
        config.acp.command = (if cfg!(windows) { "python" } else { "python3" }).into();
        config.acp.args = vec![
            script.to_string_lossy().into_owned(),
            temp.path().to_string_lossy().into_owned(),
            mode.into(),
        ];
        config.acp.cwd = temp.path().to_string_lossy().into_owned();
        config.save(&home).unwrap();
        let state = Arc::new(AppState::open(home.clone()).unwrap());
        let token = std::fs::read_to_string(home.join("secrets/control-token")).unwrap();
        let message = Message {
            team: "Tfixture".into(),
            channel: "Dfixture".into(),
            thread: "fixture-root".into(),
            ts: format!("{}.001", acp_slack_adapter::model::now_ms() / 1000),
            revision: "1".into(),
            sender: "Ufixture".into(),
            bot: false,
            text: "Inspect fictional sensor state.".into(),
            deleted: false,
            files: vec![],
        };
        let mut store = Store::open(&home).unwrap();
        store.ingest("fictional-event", &message, true).unwrap();
        let job = store
            .claim(&Attention {
                settle_ms: 0,
                minimum_reply_interval_seconds: 0,
                ..Attention::default()
            })
            .unwrap()
            .unwrap();
        Self {
            _temp: temp,
            home,
            config,
            state,
            token,
            message,
            job_id: job.id,
        }
    }

    fn source(&self) -> Value {
        let m = &self.message;
        json!({"team":m.team,"channel":m.channel,"thread":m.thread,"ts":m.ts,"revision":m.revision,"sender":m.sender})
    }

    async fn run(&self) -> anyhow::Result<()> {
        let mut input = driver::request(&self.config, &self.message, vec![self.message.clone()]);
        input["job_id"] = json!(self.job_id);
        driver::decide(self.config.clone(), self.home.clone(), input)
            .await
            .map(|_| ())
    }

    async fn inspect(&self, token: Option<&str>, body: Value) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method("POST")
            .uri("/api/v1/submissions/tools/inspect")
            .header("host", "localhost")
            .header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = server::router(self.state.clone())
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn request(&self) -> Value {
        json!({"source":self.source(),"session_id":SESSION,"limit":100})
    }

    async fn read(&self) -> Value {
        let (status, value) = self.inspect(Some(&self.token), self.request()).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        value
    }
}

fn items(value: &Value) -> &[Value] {
    value["items"].as_array().expect("bounded items projection")
}

fn tool<'a>(value: &'a Value, call: &str) -> &'a Value {
    &items(value)
        .iter()
        .find(|item| item["tool"]["call_id"] == call)
        .unwrap_or_else(|| panic!("missing fictional tool {call}: {value}"))["tool"]
}

#[tokio::test]
async fn actual_driver_records_status_but_not_named_tool_or_semantic_success() {
    let fixture = Fixture::new("normal");
    fixture.run().await.unwrap();
    let value = fixture.read().await;
    assert_eq!(value["semantic_tool_success"], "not_established");
    assert_eq!(
        value["authorization"],
        "management_observe_configured_connection_records_not_acp_audience_grant"
    );
    for (call, status) in [("completed-call", "completed"), ("failed-call", "failed")] {
        let row = tool(&value, call);
        assert_eq!(row["status"], status);
        assert_eq!(row["status_source"], "acp_endpoint");
        assert_eq!(row["tool_success"], "unknown");
        assert!(row["identity"].is_null());
        assert_eq!(row["identity_coverage"], "not_in_standard_acp");
        assert!(row["started_observed_at"].is_i64());
        assert!(row["terminal_observed_at"].is_i64());
        assert_eq!(row["missing_start"], false);
        assert_eq!(row["missing_terminal"], false);
    }
    for row in items(&value) {
        assert_eq!(row["job_id"], fixture.job_id);
        assert_eq!(row["session_id"], SESSION);
        assert_eq!(row["prompt"]["state"], "end_turn");
        assert_eq!(row["coverage"]["historical"], "not_captured");
        if row["kind"] == "tool_call" {
            assert!(row["tool"]["identity"].is_null());
            assert_eq!(row["tool"]["tool_success"], "unknown");
        }
    }
}

#[tokio::test]
async fn missing_and_invalid_updates_remain_explicitly_incomplete() {
    let fixture = Fixture::new("normal");
    fixture.run().await.unwrap();
    let value = fixture.read().await;
    assert_eq!(tool(&value, "missing-terminal")["missing_terminal"], true);
    assert_eq!(tool(&value, "missing-terminal")["status"], "in_progress");
    assert_eq!(tool(&value, "missing-start")["missing_start"], true);
    assert_eq!(tool(&value, "missing-start")["tool_success"], "unknown");
    assert!(
        items(&value)
            .iter()
            .all(|row| row["coverage"]["malformed_or_oversize"] == true)
    );
    let text = value.to_string();
    for excluded in [
        "invalid-status",
        "foreign-session-call",
        "text-forgery",
        "synthetic-think",
    ] {
        assert!(!text.contains(excluded), "{excluded} entered evidence");
    }
    assert!(!text.contains(&"x".repeat(8192)));
    assert_eq!(tool(&value, "oversized-payload")["status"], "in_progress");
}

#[tokio::test]
async fn projection_and_persisted_ledger_never_contain_arbitrary_payload_fields() {
    let fixture = Fixture::new("normal");
    fixture.run().await.unwrap();
    let value = fixture.read().await;
    assert_private_fields_absent(&fixture, &value);
}

fn assert_private_fields_absent(fixture: &Fixture, value: &Value) {
    let text = value.to_string();
    for excluded in [
        PRIVATE,
        "rawInput",
        "rawOutput",
        "title",
        "_meta",
        "isError",
        "password",
    ] {
        assert!(!text.contains(excluded), "projection leaked {excluded}");
    }
    let store = Store::open(&fixture.home).unwrap();
    // Inspect only the new ledger, not existing UI/activity records with different
    // display contracts. This checks persistence independently of API redaction.
    for table in ["tool_evidence_attempts", "tool_evidence_records"] {
        let mut query = store.db.prepare(&format!("SELECT * FROM {table}")).unwrap();
        let columns = query.column_count();
        let rows = query
            .query_map([], |row| {
                let mut texts = Vec::new();
                for column in 0..columns {
                    if let rusqlite::types::ValueRef::Text(text) = row.get_ref(column)? {
                        texts.push(String::from_utf8_lossy(text).into_owned());
                    }
                }
                Ok(texts)
            })
            .unwrap();
        let retained = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .concat()
            .join("\n");
        assert!(!retained.contains(PRIVATE), "{table} retained payload");
        assert!(!retained.contains("rawInput"));
        assert!(!retained.contains("rawOutput"));
        assert!(!retained.contains("_meta"));
    }
}

#[tokio::test]
async fn management_observe_is_required_and_inspection_never_prompts() {
    let fixture = Fixture::new("sparse");
    fixture.run().await.unwrap();
    assert_eq!(
        fixture.inspect(None, fixture.request()).await.0,
        StatusCode::UNAUTHORIZED
    );
    let ui = acp_slack_adapter::auth::issue_token(&fixture.state, "ui-only", &["ui".into()], 300)
        .unwrap();
    assert_eq!(
        fixture
            .inspect(ui["token"].as_str(), fixture.request())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let observer =
        acp_slack_adapter::auth::issue_token(&fixture.state, "observer", &["observe".into()], 300)
            .unwrap();
    let (status, value) = fixture
        .inspect(observer["token"].as_str(), fixture.request())
        .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    assert!(!items(&value).is_empty());
    assert_eq!(
        std::fs::read_to_string(fixture._temp.path().join("prompts")).unwrap(),
        "1\n"
    );
}

#[tokio::test]
async fn all_six_source_fields_and_exact_session_are_required_for_rows() {
    let fixture = Fixture::new("sparse");
    fixture.run().await.unwrap();
    assert!(!items(&fixture.read().await).is_empty());
    for field in ["team", "channel", "thread", "ts", "revision", "sender"] {
        let mut request = fixture.request();
        request["source"][field] = json!("fictional-other");
        let (status, value) = fixture.inspect(Some(&fixture.token), request).await;
        assert_eq!(status, StatusCode::OK, "{field}: {value}");
        assert!(items(&value).is_empty(), "{field}: {value}");
        assert_eq!(value["missing"], "unknown");
        assert!(!value.to_string().contains(&fixture.job_id));
    }
    let mut request = fixture.request();
    request["session_id"] = json!("different-session");
    let (status, value) = fixture.inspect(Some(&fixture.token), request).await;
    assert_eq!(status, StatusCode::OK);
    assert!(items(&value).is_empty());
    assert_eq!(value["missing"], "unknown");
}

#[tokio::test]
async fn currently_revoked_connection_scope_hides_retained_rows() {
    let fixture = Fixture::new("sparse");
    fixture.run().await.unwrap();
    assert!(!items(&fixture.read().await).is_empty());
    fixture.state.config.write().unwrap().slack.channels = vec!["Dother".into()];
    let value = fixture.read().await;
    assert!(items(&value).is_empty());
    assert_eq!(value["missing"], "unknown");
    fixture.state.config.write().unwrap().slack.channels = vec!["Dfixture".into()];
    fixture.state.config.write().unwrap().slack.team_id = "Tother".into();
    assert!(items(&fixture.read().await).is_empty());
}

#[tokio::test]
async fn page_bounds_required_selectors_and_cursor_types_are_validated() {
    let fixture = Fixture::new("sparse");
    for limit in [json!(0), json!(101), json!(-1), json!("1")] {
        let mut request = fixture.request();
        request["limit"] = limit;
        let (status, value) = fixture.inspect(Some(&fixture.token), request).await;
        assert!(status.is_client_error(), "{status}: {value}");
    }
    for cursor in [json!(-1), json!("0")] {
        let mut request = fixture.request();
        request["cursor"] = cursor;
        assert!(
            fixture
                .inspect(Some(&fixture.token), request)
                .await
                .0
                .is_client_error()
        );
    }
    for field in ["source", "session_id", "limit"] {
        let mut request = fixture.request();
        request.as_object_mut().unwrap().remove(field);
        assert!(
            fixture
                .inspect(Some(&fixture.token), request)
                .await
                .0
                .is_client_error(),
            "missing {field} accepted"
        );
    }
    for sid in ["".to_owned(), "s".repeat(1025)] {
        let mut request = fixture.request();
        request["session_id"] = json!(sid);
        assert!(
            fixture
                .inspect(Some(&fixture.token), request)
                .await
                .0
                .is_client_error()
        );
    }
}

#[tokio::test]
async fn bounded_pages_do_not_repeat_records_or_accept_cross_source_cursors() {
    let fixture = Fixture::new("normal");
    fixture.run().await.unwrap();
    let all = fixture.read().await;
    let mut request = fixture.request();
    request["limit"] = json!(1);
    let mut seen = Vec::new();
    // The bound is the known finite projection length, not a polling loop.
    for _ in 0..items(&all).len() {
        let (status, value) = fixture.inspect(Some(&fixture.token), request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(items(&value).len(), 1);
        seen.push(items(&value)[0]["cursor"].as_i64().unwrap());
        if value["next_cursor"].is_null() {
            break;
        }
        request["cursor"] = value["next_cursor"].clone();
    }
    let expected: Vec<i64> = items(&all)
        .iter()
        .map(|row| row["cursor"].as_i64().unwrap())
        .collect();
    assert_eq!(seen, expected);
    let mut foreign = fixture.request();
    foreign["cursor"] = json!(seen[0]);
    foreign["source"]["thread"] = json!("other-fictional-thread");
    let (status, value) = fixture.inspect(Some(&fixture.token), foreign).await;
    assert!(status.is_client_error());
    assert!(!value.to_string().contains(&fixture.job_id));
    let mut foreign = fixture.request();
    foreign["cursor"] = json!(seen[0]);
    foreign["session_id"] = json!("other-fictional-session");
    assert!(
        fixture
            .inspect(Some(&fixture.token), foreign)
            .await
            .0
            .is_client_error()
    );
}

#[tokio::test]
async fn eof_keeps_prompt_outcome_unknown_even_after_completed_tool_status() {
    let fixture = Fixture::new("lost");
    assert!(fixture.run().await.is_err());
    let value = fixture.read().await;
    assert!(!items(&value).is_empty());
    for row in items(&value) {
        assert_eq!(row["prompt"]["state"], "unknown_transport_or_early_exit");
        assert!(row["prompt"]["terminal_observed_at"].is_null());
    }
    assert_eq!(tool(&value, "completed-call")["status"], "completed");
    assert_eq!(tool(&value, "completed-call")["tool_success"], "unknown");
}

#[tokio::test]
async fn repeated_call_ids_have_distinct_prompt_attempts_and_load_replay_is_excluded() {
    let fixture = Fixture::new("sparse");
    fixture.run().await.unwrap();
    fixture.run().await.unwrap();
    let value = fixture.read().await;
    let calls: Vec<&Value> = items(&value)
        .iter()
        .filter(|row| row["tool"]["call_id"] == "reused-call")
        .collect();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0]["attempt_id"], calls[1]["attempt_id"]);
    assert!(!value.to_string().contains("load-replay"));
    assert_eq!(
        std::fs::read_to_string(fixture._temp.path().join("prompts")).unwrap(),
        "1\n1\n"
    );
    assert_eq!(
        std::fs::read_to_string(fixture._temp.path().join("loads")).unwrap(),
        "1\n"
    );
}

#[tokio::test]
async fn call_cap_is_reported_not_silently_complete() {
    let fixture = Fixture::new("overflow");
    fixture.run().await.unwrap();
    let mut request = fixture.request();
    request["limit"] = json!(100);
    let (status, first) = fixture.inspect(Some(&fixture.token), request.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(items(&first).len(), 100);
    assert!(first["next_cursor"].is_i64());
    request["cursor"] = first["next_cursor"].clone();
    let (status, last) = fixture.inspect(Some(&fixture.token), request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(items(&last).len(), 1); // One prompt row plus 100 tool rows.
    assert!(last["next_cursor"].is_null());
    for row in items(&first).iter().chain(items(&last)) {
        assert_eq!(row["coverage"]["call_limit_reached"], true);
    }
    assert_eq!(first["retention"]["max_calls_per_attempt"], 100);
    assert!(!first.to_string().contains("cap-100"));
    assert!(!last.to_string().contains("cap-100"));
}

#[tokio::test]
async fn conflicting_terminal_updates_flag_incomplete_coverage() {
    let fixture = Fixture::new("identity-terminal-conflict");
    fixture.run().await.unwrap();
    let value = fixture.read().await;
    for id in ["conflicting-call", "reverse-conflict", "repeated-terminal"] {
        let call = tool(&value, id);
        assert!(call["identity"].is_null());
        assert_eq!(call["conflict"], true);
        assert!(call["status"].is_null());
        assert_eq!(call["tool_success"], "unknown");
        assert!(
            call["status"] == "conflicting"
                || call["identity_coverage"]
                    .as_str()
                    .is_some_and(|s| s.contains("conflict")),
            "terminal conflict remains non-proving: {call}"
        );
    }
    assert!(
        items(&value)
            .iter()
            .all(|row| row["coverage"]["malformed_or_oversize"] == true)
    );
}

#[tokio::test]
async fn unobserved_source_has_unknown_coverage_not_retrospective_evidence() {
    let fixture = Fixture::new("sparse");
    let value = fixture.read().await;
    assert!(items(&value).is_empty());
    assert_eq!(value["missing"], "unknown");
    assert_eq!(
        value["coverage"],
        "bounded_prospective_endpoint_observations_only"
    );
    assert_eq!(value["retention"]["older_or_deleted_jobs"], "unknown");
    assert_eq!(value["semantic_tool_success"], "not_established");
    assert!(!fixture._temp.path().join("prompts").exists());
}

#[tokio::test]
async fn deleted_parent_job_does_not_leave_readable_evidence() {
    let fixture = Fixture::new("sparse");
    fixture.run().await.unwrap();
    assert!(!items(&fixture.read().await).is_empty());
    let store = Store::open(&fixture.home).unwrap();
    store
        .db
        .execute("DELETE FROM jobs WHERE id=?1", [&fixture.job_id])
        .unwrap();
    let value = fixture.read().await;
    assert!(items(&value).is_empty());
    assert_eq!(value["retention"]["older_or_deleted_jobs"], "unknown");
}

#[test]
fn partial_updates_preserve_status_and_omitted_fields_without_claiming_success() {
    use acp_slack_adapter::tool_evidence::{Inspect, Recorder};
    let fixture = Fixture::new("sparse");
    let store = Store::open(&fixture.home).unwrap();
    let mut recorder = Recorder::begin(
        &store,
        &fixture.job_id,
        SESSION,
        "fictional-endpoint",
        &json!(1),
    );
    recorder.observe(&json!({
        "sessionUpdate":"tool_call", "toolCallId":"partial", "status":"in_progress",
        "title":PRIVATE, "rawInput":PRIVATE
    }));
    recorder.observe(&json!({
        "sessionUpdate":"tool_call_update", "toolCallId":"partial", "rawOutput":PRIVATE
    }));
    recorder.observe(&json!({
        "sessionUpdate":"tool_call_update", "toolCallId":"partial", "status":"completed"
    }));
    recorder.finish(&json!({"result":{"stopReason":"end_turn"}}));
    // A recorder closed at the prompt terminal cannot absorb late notifications.
    recorder.observe(&json!({
        "sessionUpdate":"tool_call", "toolCallId":"late", "status":"completed"
    }));
    let request: Inspect = serde_json::from_value(fixture.request()).unwrap();
    let value =
        acp_slack_adapter::tool_evidence::inspect(&store, &fixture.config, &request).unwrap();
    assert_eq!(tool(&value, "partial")["status"], "completed");
    assert_eq!(tool(&value, "partial")["missing_start"], false);
    assert_eq!(tool(&value, "partial")["tool_success"], "unknown");
    assert!(!value.to_string().contains(PRIVATE));
    assert!(
        !items(&value)
            .iter()
            .any(|row| row["tool"]["call_id"] == "late")
    );
    assert!(
        items(&value)
            .iter()
            .all(|row| row["coverage"]["malformed_or_oversize"] == false)
    );
}

#[tokio::test]
async fn negotiated_registry_identity_survives_partial_updates_for_mcp_and_builtin() {
    let fixture = Fixture::new("identity-valid");
    fixture.run().await.unwrap();
    let value = fixture.read().await;
    let mcp = tool(&value, "named-mcp");
    assert_eq!(mcp["identity"]["kind"], "mcp");
    assert_eq!(mcp["identity"]["server"], "fictional-data");
    assert_eq!(mcp["identity"]["name"], "read_state");
    assert_eq!(mcp["identity"]["version"], 1);
    assert_eq!(mcp["identity_coverage"], "advertised_endpoint_registry_v1");
    assert_eq!(mcp["identity_source"], "acp_endpoint_advertised_profile");
    assert_eq!(mcp["status"], "completed");
    assert_eq!(mcp["tool_success"], "unknown");
    assert_eq!(mcp["missing_start"], false);
    assert_eq!(mcp["missing_terminal"], false);
    let builtin = tool(&value, "named-builtin");
    assert_eq!(builtin["identity"]["kind"], "builtin");
    assert_eq!(builtin["identity"]["name"], "fixture_clock");
    assert!(builtin["identity"]["server"].is_null());
    assert_eq!(builtin["status"], "failed");
    assert_eq!(builtin["tool_success"], "unknown");
    let ongoing = tool(&value, "identity-missing-terminal");
    assert_eq!(ongoing["identity"], mcp["identity"]);
    assert_eq!(ongoing["status"], "in_progress");
    assert_eq!(ongoing["missing_terminal"], true);
    assert_eq!(value["semantic_tool_success"], "not_established");
    assert_private_fields_absent(&fixture, &value);
}

#[tokio::test]
async fn identity_metadata_without_negotiated_profile_is_not_proof() {
    let fixture = Fixture::new("identity-no-profile");
    fixture.run().await.unwrap();
    let value = fixture.read().await;
    for call in ["named-mcp", "named-builtin", "pending-only"] {
        assert!(tool(&value, call)["identity"].is_null(), "{call}: {value}");
        assert_eq!(tool(&value, call)["tool_success"], "unknown");
        assert_eq!(
            tool(&value, call)["identity_coverage"],
            "not_in_standard_acp"
        );
    }
    assert!(!value.to_string().contains("fictional-data"));
    assert_private_fields_absent(&fixture, &value);
}

#[tokio::test]
async fn unsupported_identity_profile_cannot_promote_runtime_metadata() {
    let fixture = Fixture::new("identity-unsupported-profile");
    fixture.run().await.unwrap();
    let value = fixture.read().await;
    for call in ["named-mcp", "named-builtin", "pending-only"] {
        assert!(tool(&value, call)["identity"].is_null(), "{call}: {value}");
        assert_eq!(
            tool(&value, call)["identity_coverage"],
            "not_in_standard_acp"
        );
    }
    assert!(!value.to_string().contains("fictional-data"));
    assert_eq!(value["semantic_tool_success"], "not_established");
    assert_private_fields_absent(&fixture, &value);
}

#[tokio::test]
async fn arguments_titles_and_update_only_identity_never_supply_call_identity() {
    let fixture = Fixture::new("identity-valid");
    fixture.run().await.unwrap();
    let value = fixture.read().await;
    assert_eq!(
        tool(&value, "named-mcp")["identity"]["server"],
        "fictional-data"
    );
    assert_eq!(tool(&value, "named-mcp")["identity"]["name"], "read_state");
    for call in [
        "arguments-only",
        "identity-missing",
        "identity-missing-start",
    ] {
        assert!(tool(&value, call)["identity"].is_null(), "{call}: {value}");
        assert_eq!(tool(&value, call)["tool_success"], "unknown");
        assert_eq!(
            tool(&value, call)["identity_coverage"],
            "unknown_missing_or_invalid_initial_identity"
        );
    }
    assert_eq!(
        tool(&value, "identity-missing-start")["missing_start"],
        true
    );
    assert!(!value.to_string().contains("spoofed-server"));
    assert!(!value.to_string().contains("spoofed-operation"));
    assert_private_fields_absent(&fixture, &value);
}

#[tokio::test]
async fn conflicting_identity_is_invalidated_and_cannot_be_restored_by_reassertion() {
    let fixture = Fixture::new("identity-conflict");
    fixture.run().await.unwrap();
    let value = fixture.read().await;
    let call = tool(&value, "identity-changed");
    assert!(call["identity"].is_null(), "{value}");
    assert_eq!(call["tool_success"], "unknown");
    assert_eq!(
        call["identity_coverage"],
        "unknown_conflicting_or_invalid_evidence"
    );
    assert_private_fields_absent(&fixture, &value);
}

#[tokio::test]
async fn invalid_identity_identifiers_and_versions_remain_unknown() {
    let fixture = Fixture::new("identity-invalid");
    fixture.run().await.unwrap();
    let value = fixture.read().await;
    for n in 0..13 {
        let call = tool(&value, &format!("invalid-identity-{n}"));
        assert!(call["identity"].is_null(), "case {n}: {value}");
        assert_eq!(call["tool_success"], "unknown");
        assert_eq!(
            call["identity_coverage"],
            "unknown_missing_or_invalid_initial_identity"
        );
    }
    assert_private_fields_absent(&fixture, &value);
}

#[tokio::test]
async fn synthetic_thinking_and_foreign_session_do_not_become_named_tool_records() {
    let fixture = Fixture::new("identity-valid");
    fixture.run().await.unwrap();
    let value = fixture.read().await;
    for excluded in ["synthetic-identity", "foreign-identity"] {
        assert!(
            !items(&value)
                .iter()
                .any(|row| row["tool"]["call_id"] == excluded),
            "{excluded} entered named tool ledger"
        );
    }
    assert_private_fields_absent(&fixture, &value);
}

#[tokio::test]
async fn in_progress_observation_is_distinct_from_pending_and_terminal_status() {
    let fixture = Fixture::new("identity-valid");
    fixture.run().await.unwrap();
    let value = fixture.read().await;
    for call in ["named-mcp", "named-builtin", "identity-missing-terminal"] {
        let row = tool(&value, call);
        assert_eq!(row["dispatched_seen"], true);
        assert_eq!(row["dispatch_source"], "acp_endpoint_in_progress");
        assert_eq!(row["tool_success"], "unknown");
    }
    for call in [
        "pending-only",
        "pending-then-failed",
        "completed-without-progress",
    ] {
        let row = tool(&value, call);
        assert_eq!(row["dispatched_seen"], false, "{call}: {value}");
        assert_eq!(row["tool_success"], "unknown");
    }
    assert_eq!(tool(&value, "pending-then-failed")["status"], "failed");
    assert_eq!(
        tool(&value, "completed-without-progress")["status"],
        "completed"
    );
}

#[test]
fn only_the_exact_versioned_capability_negotiates_identity() {
    use acp_slack_adapter::tool_evidence::{IDENTITY_META, identity_profile};
    let mut init = json!({});
    assert!(!identity_profile(&init));
    for profile in [
        json!(null),
        json!(true),
        json!({}),
        json!({"version":0}),
        json!({"version":2}),
        json!({"version":"1"}),
        json!({"version":1,"arbitrary":"not-supported"}),
    ] {
        init["agentCapabilities"]["_meta"][IDENTITY_META] = profile;
        assert!(!identity_profile(&init), "{init}");
    }
    init["agentCapabilities"]["_meta"][IDENTITY_META] = json!({"version":1});
    assert!(identity_profile(&init));
    assert!(!identity_profile(&json!({
        "_meta": {"com.microsoft.amplifier.tool": {"version":1}}
    })));
}

#[tokio::test]
async fn giant_ignored_result_body_preserves_negotiated_identity_and_terminal() {
    let fixture = Fixture::new("identity-large-result");
    fixture.run().await.unwrap();
    let value = fixture.read().await;
    let call = tool(&value, "giant-result");
    assert_eq!(call["identity"]["server"], "fictional-data");
    assert_eq!(call["identity"]["name"], "read_state");
    assert_eq!(call["identity_coverage"], "advertised_endpoint_registry_v1");
    assert_eq!(call["status"], "completed");
    assert_eq!(call["missing_terminal"], false);
    assert_eq!(call["dispatched_seen"], true);
    assert_eq!(call["tool_success"], "unknown");
    assert!(
        items(&value)
            .iter()
            .all(|row| row["coverage"]["malformed_or_oversize"] == false)
    );
    assert_private_fields_absent(&fixture, &value);
}

#[tokio::test]
async fn omitted_initial_status_defaults_to_pending_without_losing_identity() {
    let fixture = Fixture::new("identity-default-pending");
    fixture.run().await.unwrap();
    let value = fixture.read().await;
    let call = tool(&value, "default-pending");
    assert_eq!(call["status"], "pending");
    assert_eq!(call["identity"]["name"], "read_state");
    assert_eq!(call["missing_start"], false);
    assert_eq!(call["missing_terminal"], true);
    assert_eq!(call["dispatched_seen"], false);
    assert_eq!(call["tool_success"], "unknown");
    assert_private_fields_absent(&fixture, &value);
}

#[test]
fn failed_observation_and_failed_error_flag_are_retried_on_drop_after_recovery() {
    use acp_slack_adapter::tool_evidence::Recorder;
    let fixture = Fixture::new("sparse");
    let store = Store::open(&fixture.home).unwrap();
    let mut recorder = Recorder::begin(
        &store,
        &fixture.job_id,
        SESSION,
        "fictional-endpoint",
        &json!(51),
    );
    store
        .db
        .execute_batch(
            "CREATE TRIGGER fixture_fail_record BEFORE INSERT ON tool_evidence_records
         WHEN NEW.call_id IS NOT NULL BEGIN SELECT RAISE(ABORT,'fixture write denied'); END;
         CREATE TRIGGER fixture_fail_flag BEFORE UPDATE OF ledger_error ON tool_evidence_attempts
         BEGIN SELECT RAISE(ABORT,'fixture flag denied'); END;",
        )
        .unwrap();
    recorder.observe(&json!({
        "sessionUpdate":"tool_call","toolCallId":"write-failure","status":"in_progress"
    }));
    store
        .db
        .execute_batch("DROP TRIGGER fixture_fail_record; DROP TRIGGER fixture_fail_flag;")
        .unwrap();
    drop(recorder);
    let request = serde_json::from_value(fixture.request()).unwrap();
    let value =
        acp_slack_adapter::tool_evidence::inspect(&store, &fixture.config, &request).unwrap();
    assert!(!items(&value).is_empty());
    assert!(
        items(&value)
            .iter()
            .all(|row| row["coverage"]["ledger_error"] == true)
    );
    assert!(
        items(&value)
            .iter()
            .all(|row| row["prompt"]["state"] == "unknown_transport_or_early_exit")
    );
}

#[test]
fn observation_failure_rolls_back_identity_and_status_together() {
    use acp_slack_adapter::tool_evidence::Recorder;
    let fixture = Fixture::new("sparse");
    let store = Store::open(&fixture.home).unwrap();
    let init =
        json!({"agentCapabilities":{"_meta":{"com.microsoft.amplifier.tool":{"version":1}}}});
    let mut recorder = Recorder::begin_with_init(
        &store,
        &fixture.job_id,
        SESSION,
        "fictional-endpoint",
        &json!(52),
        &init,
    );
    // Identity is inserted before status in the observer; failing that subsequent
    // status write must not leave a seemingly valid partial identity behind.
    store
        .db
        .execute_batch(
            "CREATE TRIGGER fixture_fail_status BEFORE UPDATE OF status ON tool_evidence_records
         WHEN NEW.call_id='atomic-failure'
         BEGIN SELECT RAISE(ABORT,'fixture status denied'); END;
         CREATE TRIGGER fixture_fail_insert_status BEFORE INSERT ON tool_evidence_records
         WHEN NEW.call_id='atomic-failure' AND NEW.status IS NOT NULL
         BEGIN SELECT RAISE(ABORT,'fixture inserted status denied'); END;",
        )
        .unwrap();
    recorder.observe(&json!({
        "sessionUpdate":"tool_call","toolCallId":"atomic-failure","status":"in_progress",
        "_meta":{"com.microsoft.amplifier.tool":{"version":1,"kind":"builtin","name":"fixture_clock"}}
    }));
    store
        .db
        .execute_batch("DROP TRIGGER fixture_fail_status; DROP TRIGGER fixture_fail_insert_status;")
        .unwrap();
    drop(recorder);
    let count: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM tool_evidence_records WHERE call_id='atomic-failure'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        count, 0,
        "failed observation left a partial identity/status record"
    );
}

#[test]
fn concurrent_fresh_store_opens_do_not_race_optional_evidence_schema() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("fresh-adapter");
    std::fs::create_dir_all(&home).unwrap();
    // Migrate primary connector storage once: this regression owns only the
    // optional evidence schema, not unrelated legacy primary ALTER migrations.
    let store = Store::open(&home).unwrap();
    store
        .db
        .execute_batch(
            "DROP TRIGGER IF EXISTS tool_evidence_parent;
             DROP TRIGGER IF EXISTS tool_evidence_delete;
             DROP TABLE tool_evidence_records;
             DROP TABLE tool_evidence_attempts;",
        )
        .unwrap();
    drop(store);
    let barrier = Arc::new(std::sync::Barrier::new(4));
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let barrier = barrier.clone();
            let home = home.clone();
            std::thread::spawn(move || {
                barrier.wait();
                Store::open(&home)
                    .and_then(|store| acp_slack_adapter::tool_evidence::initialize(&store))
                    .map_err(|error| error.to_string())
            })
        })
        .collect();
    for worker in workers {
        assert_eq!(worker.join().unwrap(), Ok(()));
    }
    // Store::open is intentionally fail-soft for this optional feature. Require
    // a usable schema too, so swallowed concurrent initialization errors cannot
    // turn the regression into a false pass.
    let store = Store::open(&home).unwrap();
    store
        .db
        .prepare("SELECT origin,ambient,huddle FROM tool_evidence_attempts LIMIT 0")
        .unwrap();
    store
        .db
        .prepare(
            "SELECT identity,identity_coverage,dispatched,non_tool,conflict
             FROM tool_evidence_records LIMIT 0",
        )
        .unwrap();
}

#[test]
fn optional_evidence_schema_failure_does_not_break_primary_store_open() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("adapter");
    std::fs::create_dir_all(&home).unwrap();
    let store = Store::open(&home).unwrap();
    // A disposable incompatible view forces evidence initialization to fail
    // without damaging the primary connector tables or touching installed data.
    store
        .db
        .execute_batch(
            "DROP TRIGGER IF EXISTS tool_evidence_parent;
         DROP TABLE tool_evidence_records;
         CREATE VIEW tool_evidence_records AS SELECT 1 AS incompatible;",
        )
        .unwrap();
    drop(store);
    let reopened = Store::open(&home);
    assert!(
        reopened.is_ok(),
        "optional ledger must not disable connector storage"
    );
}

#[tokio::test]
async fn direct_reconsideration_is_a_distinct_attempt_not_a_second_human_source() {
    let fixture = Fixture::new("direct-retry");
    fixture.run().await.unwrap();
    let store = Store::open(&fixture.home).unwrap();
    let mut query = store
        .db
        .prepare("SELECT origin FROM tool_evidence_attempts WHERE job_id=?1 ORDER BY id")
        .unwrap();
    let origins = query
        .query_map([&fixture.job_id], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(origins, vec!["source_prompt", "direct_retry"]);
    let value = fixture.read().await;
    let calls: Vec<_> = items(&value)
        .iter()
        .filter(|row| row["tool"]["call_id"] == "retry-call")
        .collect();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0]["attempt_id"], calls[1]["attempt_id"]);
    assert_eq!(calls[0]["origin"], "source_prompt");
    assert_eq!(calls[1]["origin"], "direct_retry");
}

#[test]
fn scheduled_capture_origins_cannot_be_labeled_as_new_human_source_prompts() {
    use acp_slack_adapter::tool_evidence::{CaptureContext, Recorder};
    let fixture = Fixture::new("sparse");
    let store = Store::open(&fixture.home).unwrap();
    let init = json!({});
    for (index, input, retry, expected) in [
        (0, json!({}), false, "source_prompt"),
        (1, json!({}), true, "direct_retry"),
        (
            2,
            json!({"accepted_work_continuation":{}}),
            false,
            "continuation",
        ),
        (3, json!({"agent_wake":{}}), false, "agent_wake"),
        (
            4,
            json!({"accepted_work_continuation":{}}),
            true,
            "continuation",
        ),
        (5, json!({"agent_wake":{}}), true, "agent_wake"),
    ] {
        let mut recorder = Recorder::begin_with_context(
            &store,
            &fixture.job_id,
            SESSION,
            "fictional-endpoint",
            &json!(100 + index),
            CaptureContext::from_input(&init, &input, false, retry),
        );
        recorder.finish(&json!({"result":{"stopReason":"end_turn"}}));
        let origin: String = store
            .db
            .query_row(
                "SELECT origin FROM tool_evidence_attempts ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(origin, expected);
        let request = serde_json::from_value(fixture.request()).unwrap();
        let value =
            acp_slack_adapter::tool_evidence::inspect(&store, &fixture.config, &request).unwrap();
        let row = items(&value)
            .iter()
            .find(|row| row["prompt_request_id"] == json!(100 + index))
            .unwrap();
        assert_eq!(row["origin"], expected);
    }
}

#[tokio::test]
async fn expired_cursor_cannot_read_retained_rows_from_a_new_attempt() {
    let fixture = Fixture::new("sparse");
    fixture.run().await.unwrap();
    let first = fixture.read().await;
    let cursor = items(&first)[0]["cursor"].clone();
    let store = Store::open(&fixture.home).unwrap();
    store
        .db
        .execute(
            "DELETE FROM tool_evidence_attempts WHERE job_id=?1",
            [&fixture.job_id],
        )
        .unwrap();
    fixture.run().await.unwrap();
    let mut request = fixture.request();
    request["cursor"] = cursor;
    let (status, value) = fixture.inspect(Some(&fixture.token), request).await;
    assert!(status.is_client_error(), "expired cursor accepted: {value}");
    assert!(!value.to_string().contains(&fixture.job_id));
    assert!(
        !items(&fixture.read().await).is_empty(),
        "zero cursor must restart normally"
    );
}
