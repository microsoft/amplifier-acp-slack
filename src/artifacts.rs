//! Immutable, source-bound publications. Preview tokens are read-only bearer
//! capabilities, not management credentials. Never retry an uncertain Canvas send.
use crate::{config::Config, file_reply, slack::Slack, state::AppState, store::Store};
use anyhow::{Context, Result, ensure};
use axum::{
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use rand::RngCore;
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::Path as FsPath, sync::Arc};
use uuid::Uuid;

pub const TOOL: &str = "slack_publish_artifact";
pub const MAX_BYTES: usize = 2 * 1024 * 1024;
pub const RETAIN: usize = 200;
pub const INTERACTIVE_CSP: &str = "sandbox allow-scripts; default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data: blob:; font-src data:; connect-src 'none'; form-action 'none'; frame-ancestors 'none'; base-uri 'none'";
pub const STATIC_CSP: &str = "sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

pub fn initialize(store: &Store) -> Result<()> {
    store.db.execute_batch(
        "CREATE TABLE IF NOT EXISTS published_artifacts(
        id TEXT PRIMARY KEY, token TEXT NOT NULL UNIQUE, job_id TEXT NOT NULL,
        request_id TEXT NOT NULL, channel TEXT NOT NULL, thread TEXT NOT NULL,
        kind TEXT NOT NULL, title TEXT NOT NULL, content_type TEXT NOT NULL,
        body BLOB NOT NULL, sha256 TEXT NOT NULL, summary TEXT,
        slack_canvas_id TEXT, slack_canvas_url TEXT, created_ms INTEGER NOT NULL,
        UNIQUE(job_id,request_id));
        CREATE INDEX IF NOT EXISTS published_artifacts_age ON published_artifacts(created_ms);
        CREATE TABLE IF NOT EXISTS artifact_publications(
        job_id TEXT NOT NULL, request_id TEXT NOT NULL, payload_sha256 TEXT NOT NULL,
        receipt TEXT NOT NULL, PRIMARY KEY(job_id,request_id));",
    )?;
    Ok(())
}

pub fn tool() -> Value {
    json!({"name":TOOL,"description":"Publish supplied Markdown, HTML prototypes, Mermaid source or SVG for review here. Preview links are bearer capabilities: anyone holding one can read it until retention expires (newest 200 artifacts). Do not publish secrets. Markdown may use a native Slack Canvas when granted; Canvas creation does not confirm audience access. Return the saved link in your ordinary reply; this tool does not post a message. If no shareable link is available, supported files are staged for that reply. Reuse request_id only for the identical publication, never retry an uncertain Canvas with a new ID. Mermaid is a safe source view, not an executed renderer.","inputSchema":{"type":"object","properties":{
        "request_id":{"type":"string","format":"uuid"},
        "title":{"type":"string","minLength":1,"maxLength":200},
        "kind":{"type":"string","enum":["markdown","html","mermaid","svg","prototype"]},
        "content":{"type":"string","minLength":1,"maxLength":MAX_BYTES,"description":"UTF-8 content, at most 2 MiB in bytes"},
        "summary":{"type":"string","maxLength":1000},
        "target":{"type":"string","enum":["auto","canvas","preview"],"default":"auto"}},
        "required":["request_id","title","kind","content"],"additionalProperties":false},
        "annotations":{"readOnlyHint":false,"destructiveHint":false,"idempotentHint":true,"openWorldHint":true}})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    request_id: Uuid,
    title: String,
    kind: String,
    content: String,
    summary: Option<String>,
    #[serde(default = "auto")]
    target: String,
}
fn auto() -> String {
    "auto".into()
}
impl Document {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.title.trim().is_empty() && self.title.chars().count() <= 200,
            "Title must contain 1 to 200 characters"
        );
        ensure!(
            !self.content.is_empty() && self.content.len() <= MAX_BYTES,
            "Content must contain 1 byte to 2 MiB of UTF-8"
        );
        ensure!(
            self.summary
                .as_ref()
                .is_none_or(|s| s.chars().count() <= 1000),
            "Summary exceeds 1000 characters"
        );
        ensure!(
            ["markdown", "html", "mermaid", "svg", "prototype"].contains(&self.kind.as_str()),
            "Unsupported artifact kind"
        );
        ensure!(
            ["auto", "canvas", "preview"].contains(&self.target.as_str()),
            "Unsupported publication target"
        );
        Ok(())
    }
    fn mime(&self) -> &'static str {
        match self.kind.as_str() {
            "markdown" => "text/markdown",
            "svg" => "image/svg+xml",
            "html" | "prototype" => "text/html",
            _ => "text/plain",
        }
    }
}

/// Only an explicitly configured, non-loopback origin is advertised. A bind
/// address (especially 0.0.0.0) is not evidence of a usable public address.
fn preview_url(config: &Config, token: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(config.server.public_url.as_deref()?).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return None;
    }
    let host = url
        .host_str()?
        .trim_matches(['[', ']'])
        .trim_end_matches('.');
    if host.eq_ignore_ascii_case("localhost") || host.to_ascii_lowercase().ends_with(".localhost") {
        return None;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if ip.is_loopback() || ip.is_unspecified() {
            return None;
        }
        if let std::net::IpAddr::V6(ip) = ip
            && ip
                .to_ipv4_mapped()
                .is_some_and(|ip| ip.is_loopback() || ip.is_unspecified())
        {
            return None;
        }
    }
    url.set_path(&format!("/artifacts/{token}"));
    Some(url.to_string())
}

/// Journal before external effects, using the same current-source checks as
/// attachments. A concurrent call or crash sees the reserved receipt and cannot
/// repeat canvases.create. Small receipts survive body retention for idempotency.
pub async fn publish(
    home: &FsPath,
    config: &Config,
    job: &str,
    conversation: (&str, &str),
    slack: &Slack,
    args: &Value,
) -> Result<Value> {
    let doc: Document =
        serde_json::from_value(args.clone()).context("Invalid artifact arguments")?;
    doc.validate()?;
    let request = doc.request_id.to_string();
    let payload = serde_json::to_vec(&(&doc.kind, &doc.title, &doc.content, &doc.target))?;
    let payload_sha = format!("{:x}", Sha256::digest(payload));
    let sha = format!("{:x}", Sha256::digest(doc.content.as_bytes()));
    let id = Uuid::new_v4().to_string();
    // UUID simple form has fixed version bits; OsRng supplies all 128 token bits.
    let mut random = [0u8; 16];
    rand::rngs::OsRng
        .try_fill_bytes(&mut random)
        .context("Artifact token entropy unavailable")?;
    let token = format!("{:032x}", u128::from_be_bytes(random));
    let mut receipt = json!({"artifact_id":id,"token":token,"request_id":request,
        "kind":doc.kind,"title":doc.title,"sha256":sha,"bytes":doc.content.len(),
        "preview_url":preview_url(config,&token),"slack_canvas_id":null,"slack_canvas_url":null,
        "attached_fallback":false,"status":"publication_in_progress_or_uncertain","slack_canvas_status":"not_attempted_or_uncertain",
        "notes":["Publication was reserved. If interrupted, do not repeat Canvas creation; inspect this saved receipt."]});
    {
        let mut store = Store::open(home)?;
        let tx = store
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let source = crate::huddles::reply_job_source(&tx, config, job)?;
        ensure!(
            (source.channel.as_str(), source.thread.as_str()) == conversation,
            "Artifact grant differs from the current reply destination"
        );
        let prior: Option<(String,String)> = tx.query_row("SELECT payload_sha256,receipt FROM artifact_publications WHERE job_id=?1 AND request_id=?2",params![job,request],|r| Ok((r.get(0)?,r.get(1)?))).optional()?;
        if let Some((hash, saved)) = prior {
            ensure!(
                hash == payload_sha,
                "A saved request_id cannot change kind, title, content or target"
            );
            return Ok(serde_json::from_str(&saved)?);
        }
        tx.execute("INSERT INTO published_artifacts(id,token,job_id,request_id,channel,thread,kind,title,content_type,body,sha256,summary,created_ms) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",params![id,token,job,request,conversation.0,conversation.1,doc.kind,doc.title,doc.mime(),doc.content.as_bytes(),sha,doc.summary,crate::model::now_ms()])?;
        tx.execute("INSERT INTO artifact_publications(job_id,request_id,payload_sha256,receipt) VALUES(?1,?2,?3,?4)",params![job,request,payload_sha,receipt.to_string()])?;
        tx.execute("DELETE FROM published_artifacts WHERE id IN (SELECT id FROM published_artifacts ORDER BY created_ms DESC,rowid DESC LIMIT -1 OFFSET ?1)",[RETAIN as i64])?;
        tx.commit()?;
    }
    let mut notes = Vec::<String>::new();
    receipt["slack_canvas_status"] = "not_attempted".into();
    if doc.target != "preview" {
        if doc.kind != "markdown" {
            notes.push(
                "Native Canvas accepts Markdown only; using preview or attachment fallback.".into(),
            );
        } else if !slack.has_scope("canvases:write") {
            notes.push(
                "Native Canvas unavailable: canvases:write has not been verified as granted."
                    .into(),
            );
        } else {
            match slack
                .create_canvas(&doc.title, &doc.content, &config.slack.team_id)
                .await
            {
                Ok((canvas_id, url)) => {
                    receipt["slack_canvas_status"] = "created".into();
                    receipt["slack_canvas_id"] = canvas_id.into();
                    receipt["slack_canvas_url"] = url.into();
                    notes.push("Canvas created; audience access and posting its link are not established by creation.".into());
                }
                Err(error) => {
                    receipt["slack_canvas_status"] =
                        if matches!(error, crate::slack::ApiError::Uncertain) {
                            "uncertain"
                        } else {
                            "rejected"
                        }
                        .into();
                    notes.push(format!("Native Canvas unavailable ({error:?}); using fallback. An uncertain create is never retried."));
                }
            }
        }
    }
    if receipt["slack_canvas_url"].is_null() && receipt["preview_url"].is_null() {
        if config.media.outgoing {
            let extension = match doc.kind.as_str() {
                "markdown" | "mermaid" => "md",
                "svg" => "svg",
                _ => "html",
            };
            let stem: String = doc
                .title
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                .take(80)
                .collect();
            let name = format!(
                "{}-{}.{}",
                if stem.is_empty() { "artifact" } else { &stem },
                &id[..8],
                extension
            );
            match file_reply::stage(
                home,
                config,
                job,
                conversation,
                &json!({"filename":name,"mime_type":doc.mime(),"text":doc.content,"sha256":sha}),
            ) {
                Ok(_) => {
                    receipt["attached_fallback"] = true.into();
                    receipt["attachment_filename"] = name.into();
                }
                Err(error) => notes.push(format!("Attachment was not staged: {error}")),
            }
        } else {
            notes.push("No shareable link; outgoing attachments are disabled.".into());
        }
    }
    receipt["notes"] = json!(notes);
    receipt["status"] = "stored".into();
    let mut store = Store::open(home)?;
    // One transaction saves the final receipt and the optional Canvas evidence
    // atomically; a process loss before this point retains the uncertain receipt.
    let tx = store
        .db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE published_artifacts SET slack_canvas_id=?2,slack_canvas_url=?3 WHERE id=?1",
        params![
            id,
            receipt["slack_canvas_id"].as_str(),
            receipt["slack_canvas_url"].as_str()
        ],
    )?;
    tx.execute(
        "UPDATE artifact_publications SET receipt=?3 WHERE job_id=?1 AND request_id=?2",
        params![job, request, receipt.to_string()],
    )?;
    tx.commit()?;
    Ok(receipt)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
fn render(kind: &str, title: &str, body: Vec<u8>) -> (String, &'static str) {
    let text = String::from_utf8_lossy(&body);
    if matches!(kind, "html" | "prototype") {
        return (text.into_owned(), INTERACTIVE_CSP);
    }
    // SVG is an image, never inline markup: SVG image mode disables scripts,
    // links and foreign document access. No untrusted attributes enter the HTML.
    let content = if kind == "svg" {
        format!(
            "<img alt=\"{}\" src=\"data:image/svg+xml;base64,{}\">",
            escape(title),
            STANDARD.encode(body)
        )
    } else {
        format!("<pre>{}</pre>", escape(&text))
    };
    (
        format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>{}</title><style>body{{font:16px system-ui;margin:2rem auto;padding:0 1rem;max-width:72rem;color:#17252a;background:#fafcfc}}pre{{white-space:pre-wrap;overflow-wrap:anywhere;padding:1.5rem;background:#eef3f4;border-radius:.5rem}}img{{max-width:100%}}</style></head><body><h1>{}</h1>{content}</body></html>",
            escape(title),
            escape(title)
        ),
        STATIC_CSP,
    )
}

/// No cookies or management auth: the unguessable token selects one artifact.
pub async fn get(
    State(state): State<Arc<AppState>>,
    token: Result<Path<String>, axum::extract::rejection::PathRejection>,
) -> Response {
    let Ok(Path(token)) = token else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if token.len() != 32
        || !token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let row = state
        .db
        .lock()
        .unwrap()
        .query_row(
            "SELECT kind,title,body FROM published_artifacts WHERE token=?1",
            [token],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            },
        )
        .optional();
    let (kind, title, body) = match row {
        Ok(Some(row)) => row,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let (html, csp) = render(&kind, &title, body);
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CONTENT_SECURITY_POLICY, csp),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CACHE_CONTROL, "private, max-age=3600"),
        ],
        html,
    )
        .into_response()
}
