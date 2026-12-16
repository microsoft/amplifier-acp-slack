//! Deterministic connector/HTTP evidence only: no live Slack or model calls.
use acp_slack_adapter::{
    artifacts::{self, MAX_BYTES, RETAIN},
    client_tools,
    config::{Attention, Config, Secrets},
    file_reply,
    model::Message,
    server,
    slack::{self, Slack},
    state::AppState,
    store::Store,
};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Path, State},
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const INTERACTIVE: &str = "sandbox allow-scripts; default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data: blob:; font-src data:; connect-src 'none'; form-action 'none'; frame-ancestors 'none'; base-uri 'none'";
const STATIC: &str = "sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

struct Fixture {
    home: tempfile::TempDir,
    config: Config,
    job: String,
    slack: Slack,
}
impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let mut config = Config::new("Artifact fixture".into(), "tester".into());
        config.enabled = true;
        config.participation = "ambient".into();
        config.slack.team_id = "TTEST".into();
        config.slack.bot_user_id = "UBOT".into();
        config.slack.bot_id = "BBOT".into();
        config.slack.channels = vec!["CROOM".into()];
        config.server.public_url = Some("https://review.example.test".into());
        let message = Message {
            team: "TTEST".into(),
            channel: "CROOM".into(),
            thread: "1.0".into(),
            ts: "1.1".into(),
            revision: "1.1".into(),
            sender: "UHUMAN".into(),
            bot: false,
            text: "Make a prototype".into(),
            deleted: false,
            files: vec![],
        };
        let mut store = Store::open(home.path()).unwrap();
        store.ingest("fixture", &message, true).unwrap();
        let job = store
            .claim(&Attention {
                settle_ms: 0,
                ..Default::default()
            })
            .unwrap()
            .unwrap()
            .id;
        let slack = Slack::new(&config, secrets()).unwrap();
        Self {
            home,
            config,
            job,
            slack,
        }
    }
    async fn publish(&self, args: &Value) -> anyhow::Result<Value> {
        artifacts::publish(
            self.home.path(),
            &self.config,
            &self.job,
            ("CROOM", "1.0"),
            &self.slack,
            args,
        )
        .await
    }
    fn store(&self) -> Store {
        Store::open(self.home.path()).unwrap()
    }
    fn app(&self) -> Router {
        self.config.save(self.home.path()).unwrap();
        server::router(Arc::new(
            AppState::open(self.home.path().to_path_buf()).unwrap(),
        ))
    }
    async fn fetch(&self, token: &str) -> Response {
        self.app()
            .oneshot(
                Request::builder()
                    .uri(format!("/artifacts/{token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }
}
fn secrets() -> Secrets {
    Secrets {
        app_token: "fixture-app".into(),
        bot_token: "fixture-bot".into(),
    }
}
fn document(kind: &str) -> Value {
    json!({"request_id":Uuid::new_v4().to_string(),"title":"Review <prototype>","kind":kind,"content":"<script>fetch('/api/v1/config')</script>\n# Hello & goodbye","target":"preview"})
}
async fn text(response: Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), 16 * MAX_BYTES)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}
async fn check_view(kind: &str) {
    let f = Fixture::new();
    let args = document(kind);
    let receipt = f.publish(&args).await.unwrap();
    let token = receipt["token"].as_str().unwrap();
    assert_eq!(token.len(), 32);
    assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(
        receipt["preview_url"],
        format!("https://review.example.test/artifacts/{token}")
    );
    // No cookie or Authorization header is supplied to the real connector router.
    let response = f.fetch(token).await;
    assert_eq!(response.status(), StatusCode::OK);
    let h = response.headers();
    assert_eq!(h["content-type"], "text/html; charset=utf-8");
    assert_eq!(
        h["content-security-policy"],
        if matches!(kind, "html" | "prototype") {
            INTERACTIVE
        } else {
            STATIC
        }
    );
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert_eq!(h["referrer-policy"], "no-referrer");
    assert_eq!(h["cache-control"], "private, max-age=3600");
    assert!(!h.contains_key("set-cookie"));
    let body = text(response).await;
    match kind {
        "html" | "prototype" => assert_eq!(body, args["content"].as_str().unwrap()),
        "svg" => {
            assert!(body.contains("src=\"data:image/svg+xml;base64,"));
            assert!(!body.contains("<script>"));
            assert!(!body.contains("<svg"));
        }
        _ => {
            assert!(body.contains("&lt;script&gt;"));
            assert!(body.contains("Hello &amp; goodbye"));
            assert!(!body.contains("<script>"));
        }
    }
    let denied = f
        .app()
        .oneshot(
            Request::builder()
                .uri("/api/v1/config")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
}
#[tokio::test]
async fn html_view_is_sandboxed() {
    check_view("html").await;
}
#[tokio::test]
async fn prototype_view_is_sandboxed() {
    check_view("prototype").await;
}
#[tokio::test]
async fn markdown_view_is_inert_and_escaped() {
    check_view("markdown").await;
}
#[tokio::test]
async fn mermaid_view_is_inert_and_escaped() {
    check_view("mermaid").await;
}
#[tokio::test]
async fn svg_view_uses_inert_image_mode() {
    check_view("svg").await;
}

#[tokio::test]
async fn unknown_and_malformed_tokens_are_not_found() {
    let f = Fixture::new();
    for token in [
        "unknown",
        "abc",
        "00000000000000000000000000000000",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "ggggggggggggggggggggggggggggggggg",
        "%3Cscript%3E",
        "%FF",
        "%00",
        "a%27%20OR%201%3D1",
    ] {
        assert_eq!(
            f.fetch(token).await.status(),
            StatusCode::NOT_FOUND,
            "{token}"
        );
    }
}
#[tokio::test]
async fn replay_returns_saved_receipt_and_conflicts_are_refused() {
    let f = Fixture::new();
    let args = document("html");
    let first = f.publish(&args).await.unwrap();
    assert_eq!(first, f.publish(&args).await.unwrap());
    for (field, value) in [
        ("content", "different"),
        ("title", "New title"),
        ("kind", "prototype"),
        ("target", "auto"),
    ] {
        let mut changed = args.clone();
        changed[field] = value.into();
        assert!(
            f.publish(&changed)
                .await
                .unwrap_err()
                .to_string()
                .contains("request_id")
        );
    }
    let mut summary = args.clone();
    summary["summary"] = "Different optional summary".into();
    assert_eq!(first, f.publish(&summary).await.unwrap());
    assert_eq!(
        f.store()
            .db
            .query_row("SELECT count(*) FROM published_artifacts", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
}
#[tokio::test]
async fn request_ids_are_scoped_to_job_not_global() {
    let f = Fixture::new();
    let args = document("markdown");
    let first = f.publish(&args).await.unwrap();
    let s = f.store();
    s.db.execute("INSERT INTO jobs SELECT 'second-job',context,trigger,status,created,updated,version,note,available,source_delivery FROM jobs WHERE id=?1",[&f.job]).unwrap();
    let second = artifacts::publish(
        f.home.path(),
        &f.config,
        "second-job",
        ("CROOM", "1.0"),
        &f.slack,
        &args,
    )
    .await
    .unwrap();
    assert_ne!(first["artifact_id"], second["artifact_id"]);
    assert_ne!(first["token"], second["token"]);
}
#[tokio::test]
async fn byte_cap_is_inclusive_and_multibyte_content_counts_bytes() {
    let f = Fixture::new();
    let mut args = document("html");
    args["content"] = "x".repeat(MAX_BYTES).into();
    assert_eq!(f.publish(&args).await.unwrap()["bytes"], MAX_BYTES);
    args["request_id"] = Uuid::new_v4().to_string().into();
    args["content"] = "x".repeat(MAX_BYTES + 1).into();
    assert!(f.publish(&args).await.is_err());
    args["content"] = "é".repeat(MAX_BYTES / 2 + 1).into();
    assert!(f.publish(&args).await.is_err());
    assert_eq!(
        f.store()
            .db
            .query_row("SELECT count(*) FROM published_artifacts", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
}
#[tokio::test]
async fn strict_arguments_are_validated_before_storage() {
    let f = Fixture::new();
    for (field, value) in [
        ("content", json!("")),
        ("request_id", json!("not-a-uuid")),
        ("title", json!("x".repeat(201))),
        ("title", json!("  ")),
        ("kind", json!("pdf")),
        ("target", json!("external")),
        ("summary", json!("x".repeat(1001))),
        ("unknown", json!(true)),
    ] {
        let mut args = document("markdown");
        args[field] = value;
        assert!(f.publish(&args).await.is_err(), "{field}");
    }
    assert_eq!(
        f.store()
            .db
            .query_row("SELECT count(*) FROM published_artifacts", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}
#[tokio::test]
async fn retention_removes_oldest_bodies_but_preserves_idempotency() {
    let f = Fixture::new();
    let first_args = document("html");
    let first = f.publish(&first_args).await.unwrap();
    for _ in 0..RETAIN {
        f.publish(&document("html")).await.unwrap();
    }
    assert_eq!(
        f.store()
            .db
            .query_row("SELECT count(*) FROM published_artifacts", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        RETAIN as i64
    );
    assert_eq!(
        f.fetch(first["token"].as_str().unwrap()).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(first, f.publish(&first_args).await.unwrap());
    assert_eq!(
        f.store()
            .db
            .query_row("SELECT count(*) FROM published_artifacts", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        RETAIN as i64
    );
}
#[tokio::test]
async fn no_guessed_or_loopback_preview_urls_and_honest_attachment_fallback() {
    let mut f = Fixture::new();
    for origin in [
        None,
        Some("https://localhost:9443"),
        Some("https://127.0.0.1:9443"),
        Some("https://[::1]:9443"),
        Some("https://0.0.0.0:9443"),
        Some("https://review.example.test/other"),
        Some("javascript:alert(1)"),
    ] {
        f.config.server.public_url = origin.map(str::to_owned);
        let mut args = document("markdown");
        args["title"] = "../../.bad\u{202e}name".into();
        // Attachment quota is connection-owned, not publication-owned.
        f.store().db.execute("DELETE FROM reply_files", []).unwrap();
        let receipt = f.publish(&args).await.unwrap();
        assert!(receipt["preview_url"].is_null());
        assert_eq!(receipt["attached_fallback"], true);
        let files = file_reply::for_reply(&f.store(), &f.job).unwrap();
        assert_eq!(files.len(), 1);
        assert!(files[0].name.ends_with(".md"));
        assert!(!files[0].name.contains('/') && !files[0].name.contains('\u{202e}'));
    }
    for kind in ["html", "prototype", "svg"] {
        let receipt = f.publish(&document(kind)).await.unwrap();
        assert_eq!(receipt["attached_fallback"], false);
        assert!(receipt["notes"].to_string().contains("not staged"));
    }
    f.config.media.outgoing = false;
    let receipt = f.publish(&document("markdown")).await.unwrap();
    assert_eq!(receipt["attached_fallback"], false);
    assert!(receipt["notes"].to_string().contains("disabled"));
}
#[tokio::test]
async fn stale_inactive_and_cross_conversation_jobs_cannot_publish() {
    let f = Fixture::new();
    assert!(
        artifacts::publish(
            f.home.path(),
            &f.config,
            &f.job,
            ("CELSE", "1.0"),
            &f.slack,
            &document("html")
        )
        .await
        .is_err()
    );
    f.store()
        .db
        .execute("UPDATE jobs SET status='cancelled' WHERE id=?1", [&f.job])
        .unwrap();
    assert!(f.publish(&document("html")).await.is_err());
    assert_eq!(
        f.store()
            .db
            .query_row("SELECT count(*) FROM published_artifacts", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[derive(Default)]
struct Mock {
    scopes: String,
    error: Option<String>,
    canvas_calls: Vec<Value>,
}
async fn context_api(Path(method): Path<String>) -> Json<Value> {
    Json(match method.as_str() {
        "conversations.info" => {
            json!({"ok":true,"channel":{"id":"CROOM","is_im":false,"name":"review"}})
        }
        "conversations.members" => json!({"ok":true,"members":["UBOT","UHUMAN"]}),
        _ => panic!("Unexpected context method {method}"),
    })
}
async fn api(
    State(mock): State<Arc<Mutex<Mock>>>,
    Path(method): Path<String>,
    Json(args): Json<Value>,
) -> Response {
    let mut mock = mock.lock().unwrap();
    let value = match method.as_str() {
        "auth.test" => {
            json!({"ok":true,"team_id":"TTEST","user_id":"UBOT","bot_id":"BBOT","url":"https://fixture.slack.com/"})
        }
        "canvases.create" => {
            mock.canvas_calls.push(args);
            match mock.error.as_deref() {
                Some(error) => json!({"ok":false,"error":error}),
                None => json!({"ok":true,"canvas":{"id":"FARTIFACT"}}),
            }
        }
        _ => panic!("Unexpected Slack method {method}"),
    };
    ([("x-oauth-scopes", mock.scopes.clone())], Json(value)).into_response()
}
struct CanvasFixture {
    f: Fixture,
    mock: Arc<Mutex<Mock>>,
    server: tokio::task::JoinHandle<()>,
}
impl Drop for CanvasFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}
impl CanvasFixture {
    async fn new(scopes: &str, error: Option<&str>) -> Self {
        let mut f = Fixture::new();
        let mock = Arc::new(Mutex::new(Mock {
            scopes: scopes.into(),
            error: error.map(str::to_owned),
            ..Default::default()
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        f.config.slack.loopback_test = true;
        f.config.slack.api_base = format!("http://{}/", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/{method}", post(api).get(context_api))
            .with_state(mock.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        f.slack = Slack::new(&f.config, secrets()).unwrap();
        f.slack.verify(&f.config).await.unwrap();
        Self { f, mock, server }
    }
}
#[tokio::test]
async fn native_canvas_happy_path_creates_once_and_saves_receipt() {
    let cf = CanvasFixture::new("chat:write,canvases:write", None).await;
    let mut args = document("markdown");
    args["target"] = "auto".into();
    let receipt = cf.f.publish(&args).await.unwrap();
    assert_eq!(receipt["slack_canvas_id"], "FARTIFACT");
    assert_eq!(
        receipt["slack_canvas_url"],
        "https://fixture.slack.com/docs/TTEST/FARTIFACT"
    );
    assert_eq!(receipt["attached_fallback"], false);
    assert_eq!(receipt, cf.f.publish(&args).await.unwrap());
    let mock = cf.mock.lock().unwrap();
    assert_eq!(mock.canvas_calls.len(), 1);
    assert_eq!(
        mock.canvas_calls[0],
        json!({"title":args["title"],"document_content":{"type":"markdown","markdown":args["content"]}})
    );
    let saved: (String, String) =
        cf.f.store()
            .db
            .query_row(
                "SELECT slack_canvas_id,slack_canvas_url FROM published_artifacts",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
    assert_eq!(saved.0, "FARTIFACT");
}
#[tokio::test]
async fn missing_scope_and_uncertain_canvas_create_fall_back_without_retries() {
    for error in ["missing_scope", "internal_error"] {
        let cf = CanvasFixture::new("canvases:write", Some(error)).await;
        let mut args = document("markdown");
        args["target"] = "canvas".into();
        let receipt = cf.f.publish(&args).await.unwrap();
        assert!(receipt["slack_canvas_url"].is_null());
        assert!(receipt["preview_url"].is_string());
        assert!(
            receipt["notes"]
                .to_string()
                .contains(if error == "missing_scope" {
                    "missing_scope"
                } else {
                    "Uncertain"
                })
        );
        assert_eq!(receipt, cf.f.publish(&args).await.unwrap());
        assert_eq!(cf.mock.lock().unwrap().canvas_calls.len(), 1);
    }
}
#[tokio::test]
async fn concurrent_replay_cannot_repeat_canvas_and_preview_target_skips_it() {
    let cf = CanvasFixture::new("canvases:write", None).await;
    let mut args = document("markdown");
    args["target"] = "auto".into();
    let (a, b) = tokio::join!(cf.f.publish(&args), cf.f.publish(&args));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a["artifact_id"], b["artifact_id"]);
    assert_eq!(a["token"], b["token"]);
    assert_eq!(cf.mock.lock().unwrap().canvas_calls.len(), 1);
    cf.f.publish(&document("markdown")).await.unwrap();
    let mut html = document("html");
    html["target"] = "canvas".into();
    cf.f.publish(&html).await.unwrap();
    assert_eq!(cf.mock.lock().unwrap().canvas_calls.len(), 1);
}
#[tokio::test]
async fn unverified_or_ungranted_canvas_scope_never_calls_create() {
    let cf = CanvasFixture::new("files:write", None).await;
    assert!(!cf.f.slack.has_scope("canvases:write"));
    let mut args = document("markdown");
    args["target"] = "auto".into();
    assert!(cf.f.publish(&args).await.unwrap()["slack_canvas_url"].is_null());
    assert!(cf.mock.lock().unwrap().canvas_calls.is_empty());
}
#[test]
fn readiness_and_advertisement_use_actual_optional_scope_not_manifest() {
    let mut c = Config::new("test".into(), "tester".into());
    assert_eq!(
        slack::media_readiness(&c, None)["canvases"]["permitted"],
        false
    );
    let scopes = vec!["files:write".into(), "files:read".into()];
    let ready = slack::media_readiness(&c, Some(&scopes));
    assert_eq!(ready["ready"], true);
    assert_eq!(ready["canvases"]["permitted"], false);
    let scopes = vec!["canvases:write".into()];
    let ready = slack::media_readiness(&c, Some(&scopes));
    assert_eq!(ready["canvases"]["permitted"], true);
    assert_eq!(ready["canvases"]["optional"], true);
    assert_eq!(ready["ready"], false);
    let tools = client_tools::reply_tools(&c);
    assert_eq!(tools.len(), 2);
    let tool = tools.iter().find(|t| t["name"] == artifacts::TOOL).unwrap();
    assert_eq!(tool["inputSchema"]["additionalProperties"], false);
    c.media.outgoing = false;
    assert_eq!(client_tools::reply_tools(&c).len(), 1);
    assert_eq!(client_tools::reply_tools(&c)[0]["name"], artifacts::TOOL);
}

#[tokio::test]
async fn mcp_advertises_only_on_job_grants_and_accepts_full_escaped_two_mib() {
    let mut cf = CanvasFixture::new("files:write", None).await;
    cf.f.config.context.enabled = true;
    cf.f.config.media.outgoing = false;
    cf.f.config.save(cf.f.home.path()).unwrap();
    acp_slack_adapter::config::private_write(
        &cf.f.home.path().join("secrets/slack.json"),
        br#"{"app_token":"test-app","bot_token":"test-bot"}"#,
    )
    .unwrap();
    let input = json!({"job_id":cf.f.job,"conversation":{"channel":"CROOM","thread":"1.0"},"trigger":{"sender":"UHUMAN","bot":false}});
    let token =
        acp_slack_adapter::context::issue_grant(&cf.f.config, cf.f.home.path(), &input).unwrap();
    async fn call(app: Router, token: &str, rpc: Value) -> Value {
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/context/mcp")
                    .header("host", "review.example.test")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(rpc.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        serde_json::from_str(&text(response).await).unwrap()
    }
    let listed = call(
        cf.f.app(),
        &token,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    )
    .await;
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == artifacts::TOOL));
    assert!(!tools.iter().any(|t| t["name"] == file_reply::TOOL));
    let mut no_job = input.clone();
    no_job.as_object_mut().unwrap().remove("job_id");
    let readonly =
        acp_slack_adapter::context::issue_grant(&cf.f.config, cf.f.home.path(), &no_job).unwrap();
    let listed = call(
        cf.f.app(),
        &readonly,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    )
    .await;
    assert!(
        !listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == artifacts::TOOL)
    );
    let mut args = document("prototype");
    // Every byte becomes a six-byte JSON Unicode escape, exercising the route
    // override rather than just the in-process publication function's limit.
    args["content"] = "\u{0001}".repeat(MAX_BYTES).into();
    let result = call(cf.f.app(),&token,json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":artifacts::TOOL,"arguments":args}})).await;
    assert_ne!(result["result"]["isError"], true, "{result}");
    assert_eq!(result["result"]["structuredContent"]["bytes"], MAX_BYTES);
    assert!(cf.mock.lock().unwrap().canvas_calls.is_empty());
}
