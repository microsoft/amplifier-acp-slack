use acp_slack_adapter::{
    auth,
    config::{AuthMode, Config, WebTransport},
    server,
    state::AppState,
};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;
fn fixture() -> (tempfile::TempDir, Arc<AppState>) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::new("Native connector".into(), "local-owner".into());
    config.server.auth_mode = AuthMode::LocalPassword;
    config.server.web_transport = WebTransport::LocalHttp;
    config.server.port = 21873;
    config.server.public_url = Some("http://127.0.0.1:21873".into());
    config.save(dir.path()).unwrap();
    amplifier_native_platform::private_write(
        &dir.path().join("secrets/first-account"),
        &serde_json::to_vec(
            &json!({"token":"a".repeat(64),"expires_at":acp_slack_adapter::model::now_ms()+60000}),
        )
        .unwrap(),
    )
    .unwrap();
    let state = Arc::new(AppState::open(dir.path().to_owned()).unwrap());
    (dir, state)
}
async fn call(
    state: &Arc<AppState>,
    method: &str,
    path: &str,
    body: Value,
    cookie: Option<&str>,
    csrf: Option<&str>,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let mut r = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "127.0.0.1:21873")
        .header("origin", "http://127.0.0.1:21873")
        .header("content-type", "application/json");
    if let Some(cookie) = cookie {
        r = r.header("cookie", cookie);
    }
    if let Some(csrf) = csrf {
        r = r.header("x-csrf-token", csrf);
    }
    let response = server::router(state.clone())
        .oneshot(r.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    (status, headers, serde_json::from_slice(&bytes).unwrap())
}
#[test]
fn legacy_defaults_and_loopback_constraints() {
    let c = Config::new("Existing".into(), "owner".into());
    let mut v = serde_json::to_value(c).unwrap();
    v["server"].as_object_mut().unwrap().remove("auth_mode");
    v["server"].as_object_mut().unwrap().remove("web_transport");
    let mut c: Config = serde_json::from_value(v).unwrap();
    assert_eq!(c.server.auth_mode, AuthMode::Pam);
    assert_eq!(c.server.web_transport, WebTransport::Https);
    c.server.web_transport = WebTransport::LocalHttp;
    assert!(c.validate().is_err());
    c.server.auth_mode = AuthMode::LocalPassword;
    assert!(c.validate().is_ok());
    c.server.bind = "0.0.0.0".into();
    assert!(c.validate().is_err());
    c.server.bind = "127.0.0.1".into();
    c.server.public_url = Some("http://example.org".into());
    assert!(c.validate().is_err());
}
#[tokio::test]
async fn first_account_requires_private_link_and_never_overwrites_password() {
    let (dir, state) = fixture();
    let before = state.instance_config();
    let (_, _, session) = call(&state, "GET", "/api/v1/auth/session", json!({}), None, None).await;
    assert_eq!(session["first_account_needed"], true);
    for input in [
        json!({"setup_token":"b".repeat(64),"password":"correct long password"}),
        json!({"setup_token":"a".repeat(64),"password":"short"}),
    ] {
        let (status, _, _) = call(
            &state,
            "POST",
            "/api/v1/auth/first-account",
            input,
            None,
            None,
        )
        .await;
        assert!(status.is_client_error());
    }
    let (status, headers, body) = call(
        &state,
        "POST",
        "/api/v1/auth/first-account",
        json!({"setup_token":"a".repeat(64),"password":"correct long password"}),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["authenticated"], true);
    let cookie = headers["set-cookie"].to_str().unwrap();
    assert!(cookie.contains("HttpOnly"));
    assert!(!cookie.contains("Secure;"));
    let encoded = std::fs::read(dir.path().join("secrets/local-password")).unwrap();
    assert!(String::from_utf8_lossy(&encoded).starts_with("$argon2id$"));
    assert!(!String::from_utf8_lossy(&encoded).contains("correct long"));
    let (repeat, _, _) = call(
        &state,
        "POST",
        "/api/v1/auth/first-account",
        json!({"setup_token":"a".repeat(64),"password":"different password"}),
        None,
        None,
    )
    .await;
    assert!(repeat.is_client_error());
    assert_eq!(
        encoded,
        std::fs::read(dir.path().join("secrets/local-password")).unwrap()
    );
    let (_, _, session) = call(
        &state,
        "GET",
        "/api/v1/auth/session",
        json!({}),
        Some(cookie),
        None,
    )
    .await;
    assert_eq!(session["first_account_needed"], false);
    assert_eq!(session["authenticated"], true);
    let (forbidden, _, _) = call(
        &state,
        "POST",
        "/api/v1/auth/logout",
        json!({}),
        Some(cookie),
        None,
    )
    .await;
    assert_eq!(forbidden, StatusCode::FORBIDDEN);
    let (logout, _, _) = call(
        &state,
        "POST",
        "/api/v1/auth/logout",
        json!({}),
        Some(cookie),
        body["csrf"].as_str(),
    )
    .await;
    assert_eq!(logout, StatusCode::OK);
    let (login, _, _) = call(
        &state,
        "POST",
        "/api/v1/auth/login",
        json!({"username":"local-owner","password":"correct long password"}),
        None,
        None,
    )
    .await;
    assert_eq!(login, StatusCode::OK);
    let after = state.instance_config();
    assert_eq!(
        serde_json::to_value(before).unwrap(),
        serde_json::to_value(after.clone()).unwrap()
    );
    assert!(!after.enabled);
    assert!(after.acp.command.is_empty());
    assert!(!after.setup_complete);
}
#[tokio::test]
async fn local_listener_rejects_dns_rebinding_and_cross_origin_requests() {
    let (_, state) = fixture();
    for (host, origin) in [
        ("evil.example:21873", "http://evil.example:21873"),
        ("127.0.0.1:21873", "https://elsewhere.example"),
    ] {
        let request = Request::builder()
            .uri("/api/v1/auth/session")
            .header("host", host)
            .header("origin", origin)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            server::router(state.clone())
                .oneshot(request)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }
}
#[tokio::test]
async fn proof_is_correlated_and_auth_modes_cannot_be_switched_by_config() {
    let (dir, state) = fixture();
    let nonce = "b".repeat(64);
    let (status, _, proof) = call(
        &state,
        "GET",
        &format!("/api/v1/local-proof?nonce={nonce}"),
        json!({}),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let secret = std::fs::read_to_string(dir.path().join("secrets/control-token")).unwrap();
    let config = state.instance_config();
    assert!(auth::verify_local_proof(
        &config,
        &nonce,
        secret.trim(),
        &proof
    ));
    assert!(!auth::verify_local_proof(
        &config,
        &"c".repeat(64),
        secret.trim(),
        &proof
    ));
    let mut replacement = config.clone();
    replacement.server.auth_mode = AuthMode::Pam;
    replacement.server.web_transport = WebTransport::Https;
    replacement.server.public_url = None;
    assert!(server::replace_config(&state, config.revision, replacement, "owner").is_err());
}
#[tokio::test]
async fn spoofed_local_http_listener_never_receives_control_credential() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (dir, state) = fixture();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut c = state.instance_config();
    c.server.port = port;
    c.server.public_url = Some(format!("http://127.0.0.1:{port}"));
    c.save(dir.path()).unwrap();
    let fake = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = [0u8; 8192];
        let n = stream.read(&mut buffer).await.unwrap();
        let request = String::from_utf8_lossy(&buffer[..n]).into_owned();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .await
            .unwrap();
        request
    });
    assert!(
        acp_slack_adapter::desktop::local_api(dir.path(), "GET", "status", None)
            .await
            .is_err()
    );
    let request = fake.await.unwrap();
    assert!(request.starts_with("GET /api/v1/local-proof?nonce="));
    assert!(!request.to_lowercase().contains("authorization"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_api_waits_for_the_proved_connection_before_get_and_put() {
    local_api_connection_sequence(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_api_never_reconnects_after_the_proved_connection_closes() {
    local_api_connection_sequence(true).await;
}

async fn local_api_connection_sequence(close_after_proof: bool) {
    use axum::{extract::ConnectInfo, middleware};
    use std::{net::SocketAddr, sync::Mutex, time::Duration};
    let (dir, state) = fixture();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut config = state.instance_config();
    config.server.port = port;
    config.server.public_url = Some(format!("http://127.0.0.1:{port}"));
    config.save(dir.path()).unwrap();
    *state.config.write().unwrap() = config.clone();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let recorded = observed.clone();
    let app = server::router(state.clone()).layer(middleware::from_fn(
        move |ConnectInfo(peer): ConnectInfo<SocketAddr>,
              request: Request<Body>,
              next: middleware::Next| {
            let recorded = recorded.clone();
            async move {
                let path = request.uri().path().to_owned();
                recorded.lock().unwrap().push((
                    peer,
                    request.method().clone(),
                    path.clone(),
                    request.headers().contains_key("authorization"),
                ));
                let mut response = next.run(request).await;
                if close_after_proof && path == "/api/v1/local-proof" {
                    response
                        .headers_mut()
                        .insert("connection", "close".parse().unwrap());
                }
                response
            }
        },
    ));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = stopped.await;
        })
        .await
    });
    let get = tokio::time::timeout(
        Duration::from_secs(5),
        acp_slack_adapter::desktop::local_api(dir.path(), "GET", "config", None),
    )
    .await;
    config.label = "Changed through the proved connection".into();
    let put = if !close_after_proof {
        Some(
            tokio::time::timeout(
                Duration::from_secs(5),
                acp_slack_adapter::desktop::local_api(
                    dir.path(),
                    "PUT",
                    "config",
                    Some(json!({"expected_revision":config.revision,"config":config})),
                ),
            )
            .await,
        )
    } else {
        None
    };
    let _ = stop.send(());
    let joined = serving.await;
    assert!(joined.unwrap().is_ok());
    let rows = observed.lock().unwrap();
    if close_after_proof {
        assert!(get.unwrap().is_err());
        assert_eq!(
            rows.len(),
            1,
            "No reconnect or authenticated request after proof socket closes"
        );
        assert_eq!(rows[0].2, "/api/v1/local-proof");
        assert!(!rows[0].3);
        assert_eq!(state.instance_config().revision, config.revision);
    } else {
        assert_eq!(get.unwrap().unwrap()["id"], config.id);
        assert!(put.unwrap().unwrap().is_ok());
        assert_eq!(
            rows.len(),
            4,
            "Each operation has one proof and one request, with no replay"
        );
        for (pair, method) in rows.as_chunks::<2>().0.iter().zip(["GET", "PUT"]) {
            assert_eq!(
                pair[0].0, pair[1].0,
                "Credential must stay on the proved TCP connection"
            );
            assert_eq!(pair[0].1, "GET");
            assert_eq!(pair[0].2, "/api/v1/local-proof");
            assert!(!pair[0].3);
            assert_eq!(pair[1].1, method);
            assert_eq!(pair[1].2, "/api/v1/config");
            assert!(pair[1].3);
        }
        assert_eq!(state.instance_config().label, config.label);
        assert_eq!(state.instance_config().revision, config.revision + 1);
        assert_eq!(
            Config::load(dir.path()).unwrap().revision,
            config.revision + 1
        );
    }
}

#[test]
fn native_loopback_allows_offline_context_and_pam_requires_public_url() {
    // 1. Default native LocalHttp permits enabling Conversation Context offline before first bind.
    let dir_http = tempfile::tempdir().unwrap();
    let mut cfg_http = Config::new("Native HTTP".into(), "owner".into());
    cfg_http.server.auth_mode = AuthMode::LocalPassword;
    cfg_http.server.web_transport = WebTransport::LocalHttp;
    cfg_http.server.port = 0;
    cfg_http.server.public_url = None;
    cfg_http.context.enabled = true;
    cfg_http.save(dir_http.path()).unwrap();
    assert!(Config::load(dir_http.path()).unwrap().context.enabled);

    // 2. Native loopback HTTPS (native-setup --tls) also permits Conversation Context before first bind.
    let dir_tls = tempfile::tempdir().unwrap();
    let mut cfg_tls = Config::new("Native TLS".into(), "owner".into());
    cfg_tls.server.auth_mode = AuthMode::LocalPassword;
    cfg_tls.server.web_transport = WebTransport::Https;
    cfg_tls.server.bind = "127.0.0.1".into();
    cfg_tls.server.port = 0;
    cfg_tls.server.public_url = None;
    assert!(cfg_tls.server.is_native_loopback());
    cfg_tls.context.enabled = true;
    cfg_tls.save(dir_tls.path()).unwrap();
    assert!(Config::load(dir_tls.path()).unwrap().context.enabled);

    // 2b. Native loopback HTTPS rejects non-loopback public_url so Host and origin stay consistent.
    cfg_tls.server.port = 8443;
    cfg_tls.server.public_url = Some("https://elsewhere.example/".into());
    assert!(cfg_tls.validate().is_err());
    cfg_tls.server.public_url = Some("https://127.0.0.1:8443".into());
    assert!(cfg_tls.validate().is_ok());

    // 3. Non-native (PAM) HTTPS still strictly requires an explicit public_url for Conversation Context.
    let mut cfg_pam = Config::new("Remote".into(), "owner".into());
    cfg_pam.context.enabled = true;
    assert!(cfg_pam.validate().is_err());
}

#[tokio::test]
async fn native_loopback_tls_serves_https_and_auto_populates_public_url() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_owned();
    let mut cfg = Config::new("Native TLS Live".into(), "local-owner".into());
    cfg.server.auth_mode = AuthMode::LocalPassword;
    cfg.server.web_transport = WebTransport::Https;
    cfg.server.bind = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.public_url = None;
    cfg.context.enabled = true;
    cfg.save(&home).unwrap();
    drop(AppState::open(home.clone()).unwrap());
    let token = "b".repeat(64);
    acp_slack_adapter::config::private_write(
        &home.join("secrets/first-account"),
        serde_json::json!({
            "token": token,
            "expires_at": acp_slack_adapter::model::now_ms() + 600_000
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();

    let serve_home = home.clone();
    let handle = tokio::spawn(async move { server::serve(serve_home).await });
    let mut endpoints = None;
    for _ in 0..80 {
        if let Ok(bytes) = std::fs::read(home.join("endpoints.json"))
            && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
        {
            endpoints = Some(v);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let endpoints = endpoints.expect("endpoints.json must be written on serve");
    let base = endpoints["base_url"].as_str().unwrap().to_owned();
    assert!(
        base.starts_with("https://127.0.0.1:"),
        "expected loopback https, got {base}"
    );
    assert!(home.join("tls/root-ca.crt").is_file());
    assert!(home.join("tls/cert.pem").is_file());
    let reloaded = Config::load(&home).unwrap();
    assert_eq!(reloaded.server.public_url.as_deref(), Some(base.as_str()));
    assert!(reloaded.context.enabled);

    // local_api authenticates over HTTPS pinned exclusively to tls/root-ca.crt.
    let status = acp_slack_adapter::desktop::local_api(&home, "GET", "status", None)
        .await
        .expect("local_api over local TLS should succeed");
    assert_eq!(status["id"], reloaded.id);

    // Headless readiness URL must stay free of setup credentials, while browser launch
    // carries the one-time /#setup=<token> handoff and passes loopback browser validation.
    let headless_url = acp_slack_adapter::desktop::ready_url(&home, &reloaded, false).unwrap();
    assert_eq!(headless_url, base);
    assert!(!headless_url.contains("#setup="));

    let browser_url = acp_slack_adapter::desktop::ready_url(&home, &reloaded, true).unwrap();
    assert!(browser_url.starts_with(&format!("{base}/#setup=")));
    amplifier_native_platform::validate_local_url(&browser_url)
        .expect("loopback HTTPS first-account URL must pass local browser validation");
    let setup_token = browser_url
        .split_once("/#setup=")
        .expect("setup fragment")
        .1
        .to_owned();

    // Complete browser first-account password creation over pinned HTTPS using that token.
    let pinned_client = reqwest::Client::builder()
        .tls_built_in_root_certs(false)
        .add_root_certificate(
            reqwest::Certificate::from_pem(&std::fs::read(home.join("tls/root-ca.crt")).unwrap())
                .unwrap(),
        )
        .build()
        .unwrap();
    let first_acct = pinned_client
        .post(format!("{base}/api/v1/auth/first-account"))
        .header("Origin", &base)
        .json(&serde_json::json!({
            "setup_token": setup_token,
            "password": "very-strong-local-password-123"
        }))
        .send()
        .await
        .expect("first-account POST over pinned HTTPS");
    assert_eq!(first_acct.status(), StatusCode::OK);
    assert!(home.join("secrets/local-password").is_file());

    // A client without the installation CA must fail TLS verification.
    let untrusted = reqwest::Client::new()
        .get(format!("{base}/api/v1/status"))
        .send()
        .await;
    assert!(
        untrusted.is_err(),
        "default trust store must reject private installation CA"
    );

    handle.abort();
}
