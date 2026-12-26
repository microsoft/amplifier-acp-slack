//! Explicit same-instance credential-reference rotation, without endpoint rebinding.
use crate::{
    auth,
    config::{self, Config},
    driver,
    error::{ApiError, ApiResult},
    state::AppState,
};
use anyhow::{Result, ensure};
use axum::{Json, extract::State, http::HeaderMap};
use fs2::FileExt;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::{File, OpenOptions},
    path::Path,
    sync::Arc,
};

pub(crate) enum AttachmentUse {
    ConversationMode,
    Rotation,
}

impl AttachmentUse {
    /// Runtime and connection checks already have their own gates. Mode
    /// requests can open ACP even while paused, so they must share this gate
    /// with rotation, without serializing different conversations.
    pub(crate) fn guard(self, home: &Path) -> ApiResult<File> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(home.join("acp-attachment.lock"))?;
        let locked = match self {
            Self::ConversationMode => FileExt::try_lock_shared(&file),
            Self::Rotation => FileExt::try_lock_exclusive(&file),
        };
        match locked {
            Ok(()) => Ok(file),
            Err(error) if crate::process::lock_busy(&error) => Err(ApiError::conflict(
                json!({"error":"connection_or_installation_busy"}),
            )),
            Err(error) => Err(error.into()),
        }
    }
}

/// Deliberately narrow: an existing local Instance attachment, never a new target
/// or arbitrary command/argument edit. References are absolute private files.
pub(crate) fn validate_reference(c: &Config, reference: &str) -> Result<()> {
    let args = &c.acp.args;
    ensure!(
        Path::new(&c.acp.command)
            .file_stem()
            .and_then(|p| p.to_str())
            == Some("agent-instance")
            && args.len() == 3
            && args[0] == "acp"
            && args[1] == "--home"
            && Path::new(&args[2]).is_absolute(),
        "Credential rotation requires an unambiguous local Instance attachment"
    );
    let path = Path::new(reference);
    ensure!(
        path.is_absolute() && !reference.contains("${"),
        "Use an absolute credential file"
    );
    let metadata = std::fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "Use a regular credential file"
    );
    ensure!(
        cfg!(unix),
        "Credential-reference rotation privacy validation is supported on Unix only"
    );
    amplifier_native_platform::validate_private_directory(
        path.parent()
            .ok_or_else(|| anyhow::anyhow!("Missing credential directory"))?,
    )?;
    ensure!(
        std::fs::canonicalize(path)? == path,
        "Use a canonical credential path without links"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = unsafe { libc::geteuid() };
        ensure!(
            metadata.uid() == uid,
            "Credential must belong to the installation user"
        );
        for parent in path.ancestors().skip(1) {
            let meta = std::fs::symlink_metadata(parent)?;
            ensure!(
                meta.is_dir()
                    && !meta.file_type().is_symlink()
                    && (meta.uid() == uid || meta.uid() == 0)
                    && (meta.mode() & 0o022 == 0 || (meta.uid() == 0 && meta.mode() & 0o1000 != 0)),
                "Credential ancestors must be owner controlled"
            );
        }
    }
    config::check_private(path)?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rotation {
    expected_revision: u64,
    expected_instance_id: String,
    // Explicit null is an owner-requested return to the existing implicit
    // credential, e.g. before downgrading to a pre-reference binary. Omission
    // must not silently request that authentication-policy change.
    #[serde(deserialize_with = "explicit_reference")]
    credential_file: Option<String>,
}

fn explicit_reference<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)
}

fn lock(home: &Path, name: &str) -> ApiResult<std::fs::File> {
    let path = home.join(name);
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                config::private_dir(parent)?;
            }
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path)?
        }
        Err(error) => return Err(error.into()),
    };
    file.try_lock_exclusive()
        .map_err(|_| ApiError::conflict(json!({"error":"connection_or_installation_busy"})))?;
    Ok(file)
}

pub async fn rotate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Rotation>,
) -> ApiResult<Json<Value>> {
    let principal = auth::check(&state, &headers, "admin", true)?;
    let owner = state.instance_config().server.owner;
    // An arbitrary admin delegation is not installation-owner authority.
    if principal.actor != owner && principal.actor != "token:local-control" {
        return Err(ApiError::forbidden());
    }
    let _check = state
        .check_gate
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::conflict(json!({"error":"connection_check_busy"})))?;
    let _setup = state
        .setup_gate
        .try_acquire()
        .map_err(|_| ApiError::conflict(json!({"error":"connection_setup_busy"})))?;
    let _admission = lock(&state.home, "updates/admission.lock")?;
    let _process = lock(&state.home, "process.lock")?;
    let _attachment = AttachmentUse::Rotation.guard(&state.home)?;
    let old = state.instance_config();
    if old.revision != body.expected_revision {
        return Err(ApiError::conflict(json!({"revision":old.revision})));
    }
    if old.enabled || state.get_record("connection_control", "pending")?.is_some() {
        return Err(ApiError::bad(
            "Pause and settle the saved connection before credential rotation",
        ));
    }
    let busy: i64 = state.db.lock().unwrap().query_row(
        "SELECT (SELECT COUNT(*) FROM jobs WHERE status IN ('pending','running'))+(SELECT COUNT(*) FROM outbox WHERE status IN ('ready','sending','uncertain'))+(SELECT COUNT(*) FROM public_speech WHERE status IN ('ready','sending','uncertain'))",
        [], |r| r.get(0))?;
    if busy != 0 {
        return Err(ApiError::conflict(
            json!({"error":"unsettled_work_or_delivery"}),
        ));
    }
    let expected_instance_id = uuid::Uuid::parse_str(&body.expected_instance_id)
        .map_err(|_| ApiError::bad("An expected instance UUID is required"))?;
    let reference = body
        .credential_file
        .as_deref()
        .or(old.acp.credential_file.as_deref())
        .ok_or_else(|| ApiError::bad("No explicit credential reference to clear"))?;
    validate_reference(&old, reference)
        .map_err(|_| ApiError::bad("Unsupported attachment or non-private credential reference"))?;
    let secrets = std::fs::canonicalize(state.home.join("secrets"))?;
    if Path::new(reference).starts_with(secrets) {
        return Err(ApiError::bad(
            "Use an owner-controlled credential outside the connector's API-managed secrets directory",
        ));
    }
    let mut candidate = old.clone();
    candidate.acp.credential_file = body.credential_file;
    candidate.revision = old
        .revision
        .checked_add(1)
        .ok_or_else(|| ApiError::bad("Configuration revision limit reached"))?;
    candidate
        .validate()
        .map_err(|_| ApiError::bad("Invalid candidate configuration"))?;
    for c in [&old, &candidate] {
        let identity = driver::credential_identity(c, &state.home)
            .await
            .map_err(|_| {
                ApiError::bad("ACP identity initialization failed; configuration unchanged")
            })?;
        if identity != expected_instance_id {
            return Err(ApiError::bad(
                "ACP instance identity mismatch; configuration unchanged",
            ));
        }
    }
    {
        let _connection = state.connection_lock.lock().unwrap();
        if state.get_record("connection_control", "pending")?.is_some() {
            return Err(ApiError::conflict(
                json!({"error":"connection_operation_pending"}),
            ));
        }
        let mut current = state.config.write().unwrap();
        if current.revision != old.revision {
            return Err(ApiError::conflict(json!({"revision":current.revision})));
        }
        candidate.save(&state.home)?;
        *current = candidate.clone();
    }
    state.changes.send_replace(candidate.revision);
    // No credential, path, argv, handshake response or arbitrary endpoint text.
    state.event(
        "acp_credential_rotated",
        json!({
            "revision":candidate.revision, "actor":principal.actor,
            "instance_id":expected_instance_id.to_string()
        }),
    )?;
    Ok(Json(json!({"ok":true,"revision":candidate.revision,
        "instance_id":expected_instance_id.to_string(),"enabled":false})))
}
