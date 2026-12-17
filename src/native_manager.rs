//! Fixed, installation-owned native service. No caller-selected service, command,
//! or URL is accepted. A lost response is reconciled from the same request; it is
//! never permission to repeat registration or start.
use crate::{
    config::{AuthMode, Config, WebTransport},
    desktop, native_update,
};
use amplifier_native_platform::{
    self as platform,
    installation::{self, ActionOutcome, Service, ServiceAction, ServiceManager},
    locking::InstallationLock,
    registration::{self, Registration, RegistrationOutcome, RetirementOutcome},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

pub const OWNER: &str = "slack-native-manager/1";
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateLaunch {
    pub plan: String,
    pub nonce: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Binding {
    id: String,
    home: PathBuf,
    service: Service,
    profile: Registration,
    binary_sha256: String,
    update: Option<UpdateLaunch>,
}
fn read(path: &Path) -> Result<Value> {
    let m = fs::symlink_metadata(path)?;
    ensure!(
        m.is_file() && !m.file_type().is_symlink() && m.len() <= 4 * 1024 * 1024,
        "Invalid native manager record"
    );
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}
fn optional(path: &Path) -> Result<Option<Value>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
        Ok(_) => read(path).map(Some),
    }
}
fn write(path: &Path, value: &Value) -> Result<()> {
    platform::private_write_data(path, &serde_json::to_vec_pretty(value)?)
}
pub fn is_managed(home: &Path) -> Result<bool> {
    Ok(optional(&home.join("native-installation.json"))?
        .is_some_and(|v| v["manager_owner"] == OWNER))
}
/// Configured autostart policy for this managed installation: preserves an existing
/// enrollment's recorded setting so in-place upgrades and rollbacks remain compatible,
/// and defaults fresh enrollments to `(autostart: true, restart_on_failure: true)`.
fn desired_startup_policy(home: &Path) -> Result<(bool, bool)> {
    match optional(&home.join("native-manager/enrollment.json"))? {
        Some(enrolled) => {
            let autostart = enrolled["profile"]["autostart"]
                .as_bool()
                .context("Invalid native manager enrollment autostart")?;
            let restart_on_failure = match enrolled["profile"].get("restart_on_failure") {
                None => false,
                Some(v) => v
                    .as_bool()
                    .context("Invalid native manager enrollment restart_on_failure")?,
            };
            Ok((autostart, restart_on_failure))
        }
        None => Ok((true, true)),
    }
}
pub fn autostart_configured(home: &Path) -> Result<bool> {
    Ok(desired_startup_policy(home)?.0)
}
fn binding(home: &Path, update: Option<UpdateLaunch>) -> Result<Binding> {
    let home = home.canonicalize()?;
    platform::validate_private_directory(&home)?;
    let c = Config::load(&home)?;
    let marker = read(&home.join("native-installation.json"))?;
    ensure!(
        marker["id"] == c.id
            && marker["update_owner"] == "installation"
            && marker["manager_owner"] == OWNER
            && c.server.auth_mode == AuthMode::LocalPassword
            && c.server.web_transport == WebTransport::LocalHttp,
        "This home was not created for the native manager; existing installation preserved"
    );
    ensure!(
        !home.join("saved-connections.json").exists()
            && !home.join("updates/registered-service.json").exists(),
        "Existing host enrollment owns this installation"
    );
    let id = Uuid::parse_str(&c.id)?;
    let label = format!("acp-slack-adapter-{id}");
    let user = platform::user_home()?;
    #[cfg(target_os = "linux")]
    let service = Service {
        manager: ServiceManager::SystemdUser,
        name: format!("{label}.service"),
        definition_path: Some(
            user.join(".config/systemd/user")
                .join(format!("{label}.service")),
        ),
    };
    #[cfg(target_os = "macos")]
    let service = Service {
        manager: ServiceManager::LaunchAgent,
        name: label.clone(),
        definition_path: Some(
            user.join("Library/LaunchAgents")
                .join(format!("{label}.plist")),
        ),
    };
    #[cfg(windows)]
    let service = {
        let _ = user;
        Service {
            manager: ServiceManager::ScheduledTask,
            name: label,
            definition_path: Some(home.join("native-manager/service.xml")),
        }
    };
    let executable = platform::installed_binary(&desktop::APPLICATION, &home);
    let m = fs::symlink_metadata(&executable)?;
    ensure!(
        m.is_file() && !m.file_type().is_symlink(),
        "Installed executable changed"
    );
    let binary_sha256 = format!("{:x}", Sha256::digest(fs::read(&executable)?));
    let (autostart, restart_on_failure) = desired_startup_policy(&home)?;
    let profile = Registration {
        executable,
        args: vec![
            "--home".into(),
            home.to_str().context("Invalid native home")?.into(),
            "native-serve".into(),
        ],
        cwd: home.clone(),
        description: "Constellation Slack Connector".into(),
        autostart,
        restart_on_failure,
    };
    Ok(Binding {
        id: c.id,
        home,
        service,
        profile,
        binary_sha256,
        update,
    })
}
trait Manager {
    fn exists(&self, b: &Binding) -> Result<bool>;
    fn register(&self, b: &Binding) -> Result<RegistrationOutcome>;
    fn snapshot(&self, b: &Binding) -> Result<Value>;
    fn matches(&self, b: &Binding, s: &Value) -> Result<bool>;
    fn start(&self, b: &Binding, s: &Value) -> Result<ActionOutcome>;
    fn stop(&self, b: &Binding, s: &Value, update_stop: Option<&Value>) -> Result<ActionOutcome>;
    fn process_matches(&self, process: &Value) -> Result<bool>;
    fn process_relationship(
        &self,
        b: &Binding,
        s: &Value,
        process: &Value,
    ) -> Result<Option<Value>>;
    fn retire(&self, b: &Binding, s: &Value) -> Result<RetirementOutcome>;
    fn retired(&self, b: &Binding) -> Result<bool>;
    async fn api_status(&self, b: &Binding) -> Result<Value>;
}
struct Native;
const LIMIT: Duration = Duration::from_secs(60);
// The accepted shared implementation bounds a Windows COM call at 8 seconds;
// Unix command calls take 3 seconds plus at most 1 second of child cleanup.
// Reserve each whole shared boundary (including its internal observations), not
// an optimistic budget for a multi-call status loop. Filesystem/OS stalls are
// still reported as unknown by the supervising CLI client, never safe retries.
#[derive(Clone, Copy)]
enum Boundary {
    Exists,
    Register,
    Snapshot,
    Action,
    Retire,
    Api,
}
fn reserve(boundary: Boundary) -> Duration {
    let secs = match boundary {
        Boundary::Exists => 9,
        Boundary::Register | Boundary::Snapshot => {
            if cfg!(target_os = "macos") {
                25
            } else {
                17
            }
        }
        Boundary::Action => {
            if cfg!(target_os = "macos") {
                33
            } else {
                25
            }
        }
        Boundary::Retire => {
            if cfg!(target_os = "macos") {
                45
            } else {
                37
            }
        }
        Boundary::Api => 6,
    };
    Duration::from_secs(secs)
}
struct TimedNative {
    end: std::time::Instant,
}
impl TimedNative {
    fn check(&self, boundary: Boundary) -> Result<()> {
        ensure!(
            self.end
                .saturating_duration_since(std::time::Instant::now())
                >= reserve(boundary),
            "Native operation budget exhausted before next boundary; inspect the original request"
        );
        Ok(())
    }
}
/// Same fixed owner budget for one-shot worker manager boundaries.
pub(crate) struct NativeBudget(TimedNative);
impl NativeBudget {
    pub(crate) fn new() -> Self {
        Self(TimedNative {
            end: std::time::Instant::now() + LIMIT,
        })
    }
    pub(crate) fn exists(&self) -> Result<()> {
        self.0.check(Boundary::Exists)
    }
    pub(crate) fn register(&self) -> Result<()> {
        self.0.check(Boundary::Register)
    }
    pub(crate) fn snapshot(&self) -> Result<()> {
        self.0.check(Boundary::Snapshot)
    }
    pub(crate) fn action(&self) -> Result<()> {
        self.0.check(Boundary::Action)
    }
    pub(crate) fn retire(&self) -> Result<()> {
        self.0.check(Boundary::Retire)
    }
}
impl Manager for TimedNative {
    fn exists(&self, b: &Binding) -> Result<bool> {
        self.check(Boundary::Exists)?;
        Native.exists(b)
    }
    fn register(&self, b: &Binding) -> Result<RegistrationOutcome> {
        self.check(Boundary::Register)?;
        Native.register(b)
    }
    fn snapshot(&self, b: &Binding) -> Result<Value> {
        self.check(Boundary::Snapshot)?;
        Native.snapshot(b)
    }
    fn matches(&self, b: &Binding, s: &Value) -> Result<bool> {
        Native.matches(b, s)
    }
    fn start(&self, b: &Binding, s: &Value) -> Result<ActionOutcome> {
        self.check(Boundary::Action)?;
        Native.start(b, s)
    }
    fn stop(&self, b: &Binding, s: &Value, update_stop: Option<&Value>) -> Result<ActionOutcome> {
        self.check(Boundary::Action)?;
        Native.stop(b, s, update_stop)
    }
    fn process_matches(&self, process: &Value) -> Result<bool> {
        Native.process_matches(process)
    }
    fn process_relationship(
        &self,
        b: &Binding,
        s: &Value,
        process: &Value,
    ) -> Result<Option<Value>> {
        Native.process_relationship(b, s, process)
    }
    fn retire(&self, b: &Binding, s: &Value) -> Result<RetirementOutcome> {
        self.check(Boundary::Retire)?;
        Native.retire(b, s)
    }
    fn retired(&self, b: &Binding) -> Result<bool> {
        self.check(Boundary::Exists)?;
        Native.retired(b)
    }
    async fn api_status(&self, b: &Binding) -> Result<Value> {
        self.check(Boundary::Api)?;
        Native.api_status(b).await
    }
}

impl Manager for Native {
    fn exists(&self, b: &Binding) -> Result<bool> {
        installation::manager_registration_exists(&b.service)
    }
    fn register(&self, b: &Binding) -> Result<RegistrationOutcome> {
        registration::register(&b.service, &b.profile)
    }
    fn snapshot(&self, b: &Binding) -> Result<Value> {
        installation::snapshot(&b.service)
    }
    fn matches(&self, b: &Binding, s: &Value) -> Result<bool> {
        registration::profile_matches(&b.service, &b.profile, s)
    }
    fn start(&self, b: &Binding, s: &Value) -> Result<ActionOutcome> {
        installation::request_state_checked(&b.service, ServiceAction::Start, s, |_| {
            if binding(&b.home, b.update.clone())? != *b {
                return Ok(Some(ActionOutcome::Refused {
                    code: "installation_changed".into(),
                    message: "Installation changed before start".into(),
                }));
            }
            validate_update(&b.home, b.update.as_ref())?;
            Ok(None)
        })
    }
    fn stop(&self, b: &Binding, s: &Value, update_stop: Option<&Value>) -> Result<ActionOutcome> {
        installation::request_state_checked(&b.service, ServiceAction::Stop, s, |current| {
            if binding(&b.home, None)? != *b || !self.matches(b, current)? {
                return Ok(Some(ActionOutcome::Refused {
                    code: "installation_changed".into(),
                    message: "Installation changed before stop".into(),
                }));
            }
            if let Some(job) = update_stop {
                let current = native_update::validate_stop_intent(
                    &b.home,
                    job["id"].as_str().context("Missing update plan")?,
                    job["manager_stop"]["request_id"]
                        .as_str()
                        .context("Missing stop UUID")?,
                )?;
                ensure!(
                    current == *job
                        && active_request(&b.home)?.is_some_and(
                            |r| r["request_id"] == job["manager_stop"]["start_request_id"]
                        ),
                    "Update stop intent changed before dispatch"
                );
            }
            Ok(None)
        })
    }
    fn process_matches(&self, process: &Value) -> Result<bool> {
        owned_process_matches(process)
    }
    fn process_relationship(
        &self,
        b: &Binding,
        s: &Value,
        process: &Value,
    ) -> Result<Option<Value>> {
        process_relationship(
            &b.service.manager,
            s,
            process,
            platform::process::parent_identity,
        )
    }
    fn retire(&self, b: &Binding, s: &Value) -> Result<RetirementOutcome> {
        registration::retire(&b.service, &b.profile, s)
    }
    fn retired(&self, b: &Binding) -> Result<bool> {
        registration::is_retired(&b.service)
    }
    async fn api_status(&self, b: &Binding) -> Result<Value> {
        tokio::time::timeout(
            Duration::from_secs(5),
            desktop::local_api(&b.home, "GET", "status", None),
        )
        .await?
    }
}
fn validate_update(home: &Path, update: Option<&UpdateLaunch>) -> Result<()> {
    if let Some(u) = update {
        ensure!(
            Uuid::parse_str(&u.plan)?.to_string() == u.plan
                && Uuid::parse_str(&u.nonce)?.to_string() == u.nonce,
            "Invalid update launch identity"
        );
        native_update::validate_launch_intent(home, Some(&u.plan), Some(&u.nonce))?;
    }
    Ok(())
}
fn request_path(home: &Path, id: &str) -> Result<PathBuf> {
    ensure!(
        Uuid::parse_str(id)?.to_string() == id,
        "Invalid native start request"
    );
    Ok(home
        .join("native-manager/requests")
        .join(format!("{id}.json")))
}
fn active_request(home: &Path) -> Result<Option<Value>> {
    let Some(p) = optional(&home.join("native-manager/active.json"))? else {
        return Ok(None);
    };
    let id = p["request_id"]
        .as_str()
        .context("Invalid native manager pointer")?;
    let r = read(&request_path(home, id)?)?;
    ensure!(r["request_id"] == id, "Native manager request changed");
    Ok(Some(r))
}
fn save_request(home: &Path, r: &Value) -> Result<()> {
    write(
        &request_path(home, r["request_id"].as_str().context("Missing request")?)?,
        r,
    )
}
fn finished(r: &Value) -> bool {
    matches!(
        r["phase"].as_str(),
        Some("ready" | "refused" | "registration_refused" | "registered")
    )
}
fn same_authority(old: &Value, b: &Binding) -> bool {
    old["binding"]["id"] == b.id
        && old["binding"]["home"] == json!(b.home)
        && old["binding"]["service"] == json!(b.service)
        && old["binding"]["profile"] == json!(b.profile)
}
/// The only mutating state machine. Intent is durable before each native call.
/// Re-entry returns existing evidence without calling register/start again.
fn admit(m: &impl Manager, b: &Binding, id: &str) -> Result<Value> {
    let path = request_path(&b.home, id)?;
    if let Some(r) = optional(&path)? {
        ensure!(
            r["binding"] == json!(b),
            "Request identity cannot be reused for another installation or launch"
        );
        let mut r = r;
        if (r["phase"] == "registering"
            || (r["phase"] == "unknown" && r["outcome"]["boundary"] == "registration"))
            && m.exists(b)?
        {
            let observed = m.snapshot(b)?;
            if m.matches(b, &observed)? && inactive(&observed) {
                r["phase"] = json!("registered");
                save_request(&b.home, &r)?;
            }
        }
        return Ok(r);
    }
    if let Some(control) = active_control(&b.home)? {
        ensure!(
            control["phase"] == "inactive" || control["phase"] == "refused",
            "Previous lifecycle control is unresolved or retired; inspect its original request"
        );
    }
    if let Some(old) = active_request(&b.home)? {
        ensure!(
            same_authority(&old, b),
            "Previous native start belongs to another profile"
        );
        let stopped = active_control(&b.home)?.is_some_and(|c| {
            c["phase"] == "inactive" && c["start_request_id"] == old["request_id"]
        });
        ensure!(
            finished(&old)
                || stopped
                || (b.update.is_some() && old["binding"]["update"] != json!(b.update)),
            "Previous native start is unresolved; reconcile its original request"
        );
        validate_update(&b.home, b.update.as_ref())?;
        let prior = m.snapshot(b)?;
        ensure!(
            m.matches(b, &prior)? && inactive(&prior),
            "Previous service is not confirmed inactive; no new start"
        );
        let _idle = InstallationLock::try_acquire(&b.home.join("service.lock"))?
            .context("Existing connector still owns the home")?;
    }
    let enrollment = b.home.join("native-manager/enrollment.json");
    let expected =
        json!({"schema":1,"id":b.id,"home":b.home,"service":b.service,"profile":b.profile});
    let registered = if let Some(existing) = optional(&enrollment)? {
        ensure!(existing == expected, "Native manager enrollment changed");
        let snapshot = m.snapshot(b)?;
        ensure!(
            m.matches(b, &snapshot)? && inactive(&snapshot),
            "Existing owned service is not inactive or its profile changed"
        );
        true
    } else {
        ensure!(
            !m.exists(b)?,
            "An existing service owns this name; it was preserved"
        );
        // Refuse adoption of a directly running connector, not just a manager unit.
        let _idle = InstallationLock::try_acquire(&b.home.join("service.lock"))?
            .context("An existing connector is already running")?;
        platform::private_create(&enrollment, &serde_json::to_vec_pretty(&expected)?)?;
        false
    };
    let mut r = json!({"schema":1,"request_id":id,"binding":b,"phase":if registered {"registered"}else{"registering"}});
    platform::private_create(&path, &serde_json::to_vec_pretty(&r)?)?;
    write(
        &b.home.join("native-manager/active.json"),
        &json!({"request_id":id}),
    )?;
    ensure!(
        binding(&b.home, b.update.clone())? == *b,
        "Installation changed before registration"
    );
    if !registered {
        match m.register(b) {
            Ok(RegistrationOutcome::Registered { .. }) => (),
            Ok(RegistrationOutcome::Refused { code, message }) => {
                r["phase"] = json!("registration_refused");
                r["outcome"] = json!({"code":code,"message":message});
                save_request(&b.home, &r)?;
                return Ok(r);
            }
            result => {
                r["phase"] = json!("unknown");
                r["outcome"] = json!({"boundary":"registration","detail":format!("{result:?}")});
                save_request(&b.home, &r)?;
                return Ok(r);
            }
        }
    }
    r["phase"] = json!("registered");
    save_request(&b.home, &r)?;
    let snapshot = m.snapshot(b)?;
    ensure!(
        m.matches(b, &snapshot)?,
        "Effective service profile changed"
    );
    if snapshot["active"] == true {
        r["phase"] = json!("observing_existing");
        save_request(&b.home, &r)?;
        return Ok(r);
    }
    ensure!(
        snapshot["active"] == false && snapshot["transitioning"] == false,
        "Service is not confirmed inactive"
    );
    // Confirm no unmanaged connector owns the home. Release before manager
    // dispatch: the server itself takes service.lock and refuses a raced peer.
    let _idle = InstallationLock::try_acquire(&b.home.join("service.lock"))?
        .context("Another connector already owns the home")?;
    r["phase"] = json!("start_intent");
    r["before"] = snapshot.clone();
    save_request(&b.home, &r)?;
    ensure!(
        binding(&b.home, b.update.clone())? == *b,
        "Installation changed before dispatch"
    );
    validate_update(&b.home, b.update.as_ref())?;
    drop(_idle);
    match m.start(b, &snapshot) {
        Ok(ActionOutcome::Accepted) => r["phase"] = json!("accepted"),
        Ok(ActionOutcome::Refused { code, message }) => {
            r["phase"] = json!("refused");
            r["outcome"] = json!({"code":code,"message":message});
        }
        result => {
            r["phase"] = json!("unknown");
            r["outcome"] = json!({"boundary":"start","detail":format!("{result:?}")});
        }
    }
    save_request(&b.home, &r)?;
    Ok(r)
}
fn inactive(snapshot: &Value) -> bool {
    snapshot["active"] == false
        && snapshot["transitioning"] == false
        && snapshot["processes"].as_array().is_some_and(Vec::is_empty)
}
fn enrollment_matches(b: &Binding) -> Result<bool> {
    Ok(
        optional(&b.home.join("native-manager/enrollment.json"))?.is_some_and(|v| {
            v == json!({"schema":1,"id":b.id,"home":b.home,"service":b.service,"profile":b.profile})
        }),
    )
}
fn witness_process(home: &Path, r: &Value) -> Result<Option<Value>> {
    let id = r["request_id"].as_str().context("Missing native request")?;
    let _ = request_path(home, id)?;
    let Some(witness) = optional(
        &home
            .join("native-manager/requests")
            .join(format!("{id}.launched.json")),
    )?
    else {
        return Ok(None);
    };
    ensure!(
        witness["request_id"] == id && witness["binding"] == r["binding"],
        "Native launch witness changed"
    );
    ensure!(
        witness["process"]["pid"].as_u64().is_some_and(|p| p > 0),
        "Invalid native launch generation"
    );
    Ok(Some(witness["process"].clone()))
}
// Task Scheduler exposes an engine PID, which need not be its Exec action.
// Only a complete live-generation ancestry chain to that exact engine can bind
// the service witness. Other platforms retain direct native process matching.
fn process_relationship(
    manager: &ServiceManager,
    snapshot: &Value,
    process: &Value,
    mut parent: impl FnMut(&Value) -> Result<Option<Value>>,
) -> Result<Option<Value>> {
    let rows = snapshot["processes"]
        .as_array()
        .context("Missing service processes")?;
    let mut current = process.clone();
    let mut chain = vec![current.clone()];
    for depth in 0..=16 {
        if rows.iter().any(|row| row["identity"] == current) {
            return Ok(Some(
                json!({"kind":if depth==0{"direct"}else{"task_engine_ancestor"},"manager_process":current,"application_process":process,"chain":chain}),
            ));
        }
        if *manager != ServiceManager::ScheduledTask || depth == 16 {
            return Ok(None);
        }
        let Some(next) = parent(&current)? else {
            return Ok(None);
        };
        ensure!(!chain.contains(&next), "Process ancestry contains a cycle");
        chain.push(next.clone());
        current = next;
    }
    Ok(None)
}
fn ready_generation(
    m: &impl Manager,
    b: &Binding,
    request: Option<&Value>,
    snapshot: &Value,
    api: &Value,
) -> Result<Option<Value>> {
    let Some(r) = request else { return Ok(None) };
    if !same_authority(r, b)
        || r["binding"]["binary_sha256"] != b.binary_sha256
        || api["id"] != b.id
        || snapshot["active"] != true
    {
        return Ok(None);
    }
    let Some(witness) = witness_process(&b.home, r)? else {
        return Ok(None);
    };
    if api["addresses"]["pid"] != witness["pid"] {
        return Ok(None);
    }
    if m.process_relationship(b, snapshot, &witness)?.is_some() && m.process_matches(&witness)? {
        Ok(Some(witness))
    } else {
        Ok(None)
    }
}
fn status_base(b: &Binding, request: Option<&Value>) -> Value {
    json!({"schema":"com.microsoft.amplifier.slack-native-status/1","id":b.id,"home":b.home,"state":"not_registered","launch_observed":false,"request_current":false,"executable":b.profile.executable,"profile_matches":false,"autostart":b.profile.autostart,"restart_on_failure":b.profile.restart_on_failure,"startup_change_supported":false,"request":request.map(|r|json!({"request_id":r["request_id"],"phase":r["phase"]})),"service":b.service})
}
async fn status_with(m: &impl Manager, b: &Binding) -> Result<Value> {
    let request = active_request(&b.home)?;
    let control = active_control(&b.home)?;
    let mut result = status_base(b, request.as_ref());
    if optional(&b.home.join("native-manager/enrollment.json"))?.is_some() {
        ensure!(enrollment_matches(b)?, "Native manager enrollment changed");
        if m.retired(b)? {
            result["state"] = json!("retired");
        } else {
            let snapshot = m.snapshot(b)?;
            ensure!(
                m.matches(b, &snapshot)?,
                "Native service definition changed"
            );
            result["profile_matches"] = json!(true);
            result["state"] = json!(if inactive(&snapshot) {
                "inactive"
            } else {
                "starting_or_unknown"
            });
            if snapshot["active"] == true
                && control.as_ref().is_none_or(|c| {
                    c["start_request_id"]
                        != request
                            .as_ref()
                            .map(|r| r["request_id"].clone())
                            .unwrap_or(Value::Null)
                        || c["phase"] == "refused"
                })
                && let Ok(api) = m.api_status(b).await
                && let Some(process) = ready_generation(m, b, request.as_ref(), &snapshot, &api)?
                && m.snapshot(b)? == snapshot
            {
                result["state"] = json!("ready");
                result["pid"] = process["pid"].clone();
                result["process_relationship"] = m
                    .process_relationship(b, &snapshot, &process)?
                    .context("Managed process relationship changed")?;
                result["process_identity"] = process;
                result["version"] = api["version"].clone();
                result["launch_observed"] = json!(true);
            }
        }
    }
    // Request, control and installation bracket all OS/API observations. Generic
    // readiness from a later start cannot settle the captured request.
    if active_request(&b.home)? != request
        || active_control(&b.home)? != control
        || binding(&b.home, b.update.clone())? != *b
    {
        result["state"] = json!("unknown");
        result["launch_observed"] = json!(false);
        result["profile_matches"] = json!(false);
        result.as_object_mut().unwrap().remove("process_identity");
        result
            .as_object_mut()
            .unwrap()
            .remove("process_relationship");
        result.as_object_mut().unwrap().remove("pid");
    } else {
        result["request_current"] = json!(true);
    }
    result["control"] = control
        .as_ref()
        .map(control_projection)
        .unwrap_or(Value::Null);
    Ok(result)
}
/// Read-only: no journal write, lock creation, registration or dispatch.
pub async fn status(home: &Path) -> Result<Value> {
    let timer = TimedNative {
        end: std::time::Instant::now() + LIMIT,
    };
    let b = binding(home, None)?;
    status_with(&timer, &b).await
}
pub async fn start(home: &Path, id: Uuid, update: Option<UpdateLaunch>) -> Result<Value> {
    let timer = TimedNative {
        end: std::time::Instant::now() + LIMIT,
    };
    let b = binding(home, update)?;
    ensure!(
        format!("{:x}", Sha256::digest(fs::read(std::env::current_exe()?)?)) == b.binary_sha256,
        "Start using this installation's recorded executable version"
    );
    platform::private_dir(&b.home.join("native-manager"))?;
    platform::private_dir(&b.home.join("native-manager/requests"))?;
    let _owner = InstallationLock::try_acquire(&b.home.join("native-manager/owner.lock"))?
        .context("Native lifecycle is already being reconciled")?;
    validate_update(&b.home, b.update.as_ref())?;
    let _update_owner = update_guard(&b)?;
    let mut r = admit(&timer, &b, &id.to_string())?;
    let mut last = status_base(&b, Some(&r));
    last["state"] = json!("unknown");
    loop {
        // Each observation boundary reserves its own full composed native cost.
        // A failed observation does not acknowledge or repeat the start.
        match status_with(&timer, &b).await {
            Ok(mut observed) => {
                if observed["state"] == "ready"
                    && observed["request_current"] == true
                    && observed["launch_observed"] == true
                    && observed["request"]["request_id"] == id.to_string()
                {
                    ensure!(
                        binding(&b.home, b.update.clone())? == b
                            && active_request(&b.home)?.as_ref() == Some(&r),
                        "Native start was superseded"
                    );
                    r["phase"] = json!("ready");
                    r["ready_process"] = observed["process_identity"].clone();
                    save_request(&b.home, &r)?;
                    observed["request"] = json!({"request_id":id,"phase":"ready"});
                    observed["dispatch_repeated"] = json!(false);
                    return Ok(observed);
                }
                last = observed;
            }
            Err(_) => break,
        }
        if finished(&r)
            || timer
                .end
                .saturating_duration_since(std::time::Instant::now())
                < reserve(Boundary::Snapshot) + Duration::from_secs(1)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    last["request"] = json!({"request_id":id,"phase":r["phase"]});
    last["dispatch_repeated"] = json!(false);
    Ok(last)
}
fn update_guard(b: &Binding) -> Result<Option<InstallationLock>> {
    if b.update.is_none() && b.home.join("native-updates").is_dir() {
        Ok(Some(
            InstallationLock::try_acquire(&b.home.join("native-updates/worker.lock"))?
                .context("Native update worker is active; no competing lifecycle action")?,
        ))
    } else {
        Ok(None)
    }
}
fn launch_request_is_current(initial: &Value, current: &Value) -> bool {
    if initial == current {
        return true;
    }
    // The child can enter while its parent's one Start is still returning.
    // That parent may publish only its accepted/unknown acknowledgement here;
    // it has not yet seen the child's create-only generation witness. Preserve
    // every identity, binding and pre-dispatch snapshot field exactly. A new
    // request, a control fence or any other phase change is not this handoff.
    if initial["phase"] != "start_intent"
        || initial.get("outcome").is_some()
        || initial.get("ready_process").is_some()
    {
        return false;
    }
    let mut expected = initial.clone();
    match current["phase"].as_str() {
        Some("accepted") => expected["phase"] = json!("accepted"),
        Some("unknown") => {
            let Some(outcome) = current["outcome"].as_object() else {
                return false;
            };
            if outcome.len() != 2
                || outcome.get("boundary") != Some(&json!("start"))
                || !outcome.get("detail").is_some_and(Value::is_string)
            {
                return false;
            }
            expected["phase"] = json!("unknown");
            expected["outcome"] = current["outcome"].clone();
        }
        _ => return false,
    }
    expected == *current
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchDisposition {
    Run {
        runtime_allowed: bool,
    },
    /// Deliberately fenced (explicit stop/retire or no active dispatched launch).
    /// Exit 0 so KeepAlive / Restart=on-failure does not respawn in a loop.
    FencedStop,
}

fn different_boot(prior: &Value, current: &Value) -> bool {
    if let (Some(a), Some(b)) = (
        prior.get("boot_id").and_then(Value::as_str),
        current.get("boot_id").and_then(Value::as_str),
    ) {
        return a != b;
    }
    if let (Some(a_sec), Some(a_usec), Some(b_sec), Some(b_usec)) = (
        prior.get("boot_seconds").and_then(Value::as_str),
        prior.get("boot_microseconds").and_then(Value::as_str),
        current.get("boot_seconds").and_then(Value::as_str),
        current.get("boot_microseconds").and_then(Value::as_str),
    ) {
        return a_sec != b_sec || a_usec != b_usec;
    }
    false
}

fn owned_process_matches(prior: &Value) -> Result<bool> {
    if let Some(current) = platform::process::identity(std::process::id())?
        && different_boot(prior, &current)
    {
        return Ok(false);
    }
    match platform::process::matches(prior) {
        Ok(alive) => Ok(alive),
        Err(error) => {
            #[cfg(unix)]
            if let Some(pid) = prior.get("pid").and_then(Value::as_u64)
                && let Ok(pid) = i32::try_from(pid)
                && pid > 0
                && unsafe { libc::kill(pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
            {
                return Ok(false);
            }
            #[cfg(windows)]
            if error.chain().any(|cause| {
                cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
                    io.kind() == std::io::ErrorKind::PermissionDenied
                        || io.raw_os_error() == Some(5)
                })
            }) {
                return Ok(false);
            }
            Err(error)
        }
    }
}

/// Called after the server acquires service.lock, before opening mutable state.
pub fn validate_launch(home: &Path) -> Result<LaunchDisposition> {
    let process =
        platform::process::identity(std::process::id())?.context("Service identity unavailable")?;
    validate_launch_for_process(
        home,
        &std::env::current_exe()?,
        &process,
        owned_process_matches,
    )
}

fn validate_launch_for_process(
    home: &Path,
    current_exe: &Path,
    process: &Value,
    prior_alive: impl FnOnce(&Value) -> Result<bool>,
) -> Result<LaunchDisposition> {
    let Some(r) = active_request(home)? else {
        return Ok(LaunchDisposition::FencedStop);
    };
    let dispatched = matches!(
        r["phase"].as_str(),
        Some("start_intent" | "accepted" | "ready")
    ) || (r["phase"] == "unknown" && r["outcome"]["boundary"] == "start");
    if !dispatched {
        return Ok(LaunchDisposition::FencedStop);
    }
    let control_before = active_control(home)?;
    if control_before
        .as_ref()
        .is_some_and(|c| c["start_request_id"] == r["request_id"] && c["phase"] != "refused")
    {
        return Ok(LaunchDisposition::FencedStop);
    }
    let expected: Binding = serde_json::from_value(r["binding"].clone())?;
    ensure!(
        binding(home, expected.update.clone())? == expected,
        "Native launch installation changed"
    );
    ensure!(
        current_exe.canonicalize()? == expected.profile.executable.canonicalize()?,
        "Native launch executable path changed"
    );
    let receipt = json!({"request_id":r["request_id"],"binding":expected,"process":process});
    let path = home.join("native-manager/requests").join(format!(
        "{}.launched.json",
        r["request_id"].as_str().context("Missing request")?
    ));
    let prior = optional(&path)?;
    let steady_state_recovery = prior.as_ref().is_some_and(|existing| *existing != receipt);
    let runtime_allowed = if steady_state_recovery {
        let prior = prior.as_ref().expect("checked above");
        ensure!(
            r["phase"] == "ready",
            "Unsettled native start cannot recover automatically"
        );
        ensure!(
            prior["request_id"] == r["request_id"] && prior["binding"] == json!(&expected),
            "Recorded native launch witness does not match current binding"
        );
        ensure!(
            different_boot(&prior["process"], process) || !prior_alive(&prior["process"])?,
            "Previous owned service generation is still alive"
        );
        // Preserve UI-only recovery mode when an interrupted update blocks the Slack runtime.
        native_update::validate_launch_intent(home, None, None)?
    } else if let Some(u) = &expected.update {
        native_update::validate_launch_intent(home, Some(&u.plan), Some(&u.nonce))?
    } else {
        native_update::validate_launch_intent(home, None, None)?
    };
    ensure!(
        active_request(home)?
            .as_ref()
            .is_some_and(|current| launch_request_is_current(&r, current))
            && active_control(home)? == control_before,
        "Native manager launch was superseded"
    );
    if steady_state_recovery {
        write(&path, &receipt)?;
    } else if prior.is_none() {
        platform::private_create(&path, &serde_json::to_vec_pretty(&receipt)?)?;
    }
    Ok(LaunchDisposition::Run { runtime_allowed })
}

#[cfg(test)]
mod launch_phase_tests {
    use super::*;

    fn intent() -> Value {
        json!({"schema":1,"request_id":"same-request","phase":"start_intent",
            "binding":{"id":"same-installation","home":"same-home","profile":{"args":["native-serve"]},"binary_sha256":"same-bytes","update":null},
            "before":{"active":false,"processes":[]}})
    }

    #[test]
    fn same_start_acceptance_during_child_validation_is_current() {
        let initial = intent();
        let mut accepted = initial.clone();
        accepted["phase"] = json!("accepted");
        assert!(launch_request_is_current(&initial, &accepted));
    }

    #[test]
    fn same_start_unknown_reply_during_child_validation_is_current() {
        let initial = intent();
        let mut unknown = initial.clone();
        unknown["phase"] = json!("unknown");
        unknown["outcome"] = json!({"boundary":"start","detail":"lost manager acknowledgement"});
        assert!(launch_request_is_current(&initial, &unknown));
    }

    #[test]
    fn changed_launch_authority_and_other_transitions_stay_refused() {
        let initial = intent();
        assert!(launch_request_is_current(&initial, &initial));
        let mut accepted = initial.clone();
        accepted["phase"] = json!("accepted");
        for field in ["request_id", "binding", "before", "schema"] {
            let mut changed = accepted.clone();
            changed[field] = json!("different");
            assert!(!launch_request_is_current(&initial, &changed), "{field}");
        }
        for phase in [
            "registering",
            "registration_refused",
            "registered",
            "refused",
            "ready",
            "observing_existing",
        ] {
            let mut changed = initial.clone();
            changed["phase"] = json!(phase);
            assert!(!launch_request_is_current(&initial, &changed), "{phase}");
        }
        let mut unknown = initial.clone();
        unknown["phase"] = json!("unknown");
        for outcome in [
            json!(null),
            json!({"boundary":"registration","detail":"unknown"}),
            json!({"boundary":"start","detail":null}),
            json!({"boundary":"start","detail":"unknown","extra":true}),
        ] {
            unknown["outcome"] = outcome;
            assert!(!launch_request_is_current(&initial, &unknown));
        }
        let mut extra = accepted.clone();
        extra["unexpected"] = json!(true);
        assert!(!launch_request_is_current(&initial, &extra));
        assert!(!launch_request_is_current(&accepted, &initial));
        assert!(!launch_request_is_current(&accepted, &unknown));
        assert!(launch_request_is_current(&accepted, &accepted));
    }
}

fn control_path(home: &Path, id: &str) -> Result<PathBuf> {
    ensure!(
        Uuid::parse_str(id)?.to_string() == id,
        "Invalid native control request"
    );
    Ok(home
        .join("native-manager/controls")
        .join(format!("{id}.json")))
}
fn active_control(home: &Path) -> Result<Option<Value>> {
    let Some(pointer) = optional(&home.join("native-manager/control.json"))? else {
        return Ok(None);
    };
    let id = pointer["request_id"]
        .as_str()
        .context("Invalid native control pointer")?;
    let r = read(&control_path(home, id)?)?;
    ensure!(r["request_id"] == id, "Native control changed");
    Ok(Some(r))
}
fn control_projection(r: &Value) -> Value {
    json!({"request_id":r["request_id"],"action":r["action"],"phase":r["phase"],"start_request_id":r["start_request_id"],"dispatch_outcome":r["dispatch_outcome"],"observation":r["observation"],"process_identity":r["process_identity"],"process_absent":r["process_absent"],"update_plan":r["update_plan"]})
}
fn save_control(b: &Binding, r: &Value) -> Result<()> {
    write(
        &control_path(
            &b.home,
            r["request_id"].as_str().context("Missing control ID")?,
        )?,
        r,
    )
}
fn control_result(b: &Binding, r: &Value) -> Value {
    let mut v = status_base(b, None);
    let current = active_control(&b.home).ok().flatten().as_ref() == Some(r)
        && active_request(&b.home)
            .ok()
            .flatten()
            .is_some_and(|start| start["request_id"] == r["start_request_id"]);
    v["state"] = if current {
        r["phase"].clone()
    } else {
        json!("superseded")
    };
    v["control_current"] = json!(current);
    v["control"] = control_projection(r);
    v["dispatch_repeated"] = json!(false);
    v
}
fn reconcile_control(m: &impl Manager, b: &Binding, r: &mut Value) -> Result<()> {
    if r["phase"] == "refused" || r["phase"] == "retired" || r["phase"] == "inactive" {
        return Ok(());
    }
    if r["action"] == "retire" && m.retired(b)? {
        let _idle = InstallationLock::try_acquire(&b.home.join("service.lock"))?
            .context("Connector still owns service lock")?;
        if !r["process_identity"].is_null() {
            ensure!(
                !m.process_matches(&r["process_identity"])?,
                "Owned service generation remains alive"
            );
        }
        r["process_absent"] = json!(true);
        r["phase"] = json!("retired");
        r["observation"] = json!("exact_registration_absent");
        save_control(b, r)?;
    } else if r["action"] == "stop" {
        let snapshot = m.snapshot(b)?;
        if m.matches(b, &snapshot)? && inactive(&snapshot) {
            if !r["process_identity"].is_null() {
                ensure!(
                    !m.process_matches(&r["process_identity"])?,
                    "Owned service generation remains alive"
                );
            }
            let _idle = InstallationLock::try_acquire(&b.home.join("service.lock"))?
                .context("Connector still owns service lock")?;
            // Re-read our durable fence: inactive observation never releases it.
            ensure!(
                active_control(&b.home)?.as_ref() == Some(r),
                "Control was superseded"
            );
            r["phase"] = json!("inactive");
            r["process_absent"] = json!(true);
            r["observation"] = json!("exact_profile_inactive_and_service_lock_available");
            save_control(b, r)?;
        }
    }
    Ok(())
}
#[cfg(test)]
fn control_with(m: &impl Manager, b: &Binding, id: Uuid, action: &str) -> Result<Value> {
    control_with_authority(m, b, id, action, None)
}
fn control_with_authority(
    m: &impl Manager,
    b: &Binding,
    id: Uuid,
    action: &str,
    update_stop: Option<&Value>,
) -> Result<Value> {
    ensure!(
        enrollment_matches(b)?,
        "This installation has no exact owned manager profile"
    );
    let path = control_path(&b.home, &id.to_string())?;
    if let Some(mut prior) = optional(&path)? {
        ensure!(
            prior["binding"] == json!(b)
                && prior["action"] == action
                && prior["update_plan"]
                    == update_stop.map(|j| j["id"].clone()).unwrap_or(Value::Null),
            "Control UUID belongs to another action/profile"
        );
        // Re-entry only reads exact postconditions; it never repeats a dispatch.
        if active_control(&b.home)?.as_ref() == Some(&prior) {
            let _ = reconcile_control(m, b, &mut prior);
        }
        return Ok(control_result(b, &prior));
    }
    if let Some(old) = active_control(&b.home)? {
        ensure!(
            old["phase"] == "inactive" || old["phase"] == "refused",
            "Previous control is unresolved or retired; retain its request"
        );
    }
    let request =
        active_request(&b.home)?.context("No original managed start owns this profile")?;
    ensure!(same_authority(&request, b), "Managed start profile changed");
    if let Some(job) = update_stop {
        ensure!(
            action == "stop"
                && job["manager_stop"]["request_id"] == id.to_string()
                && job["manager_stop"]["start_request_id"] == request["request_id"],
            "Update stop start identity changed"
        );
    } else {
        ensure!(
            request["binding"]["binary_sha256"] == b.binary_sha256,
            "Managed executable changed"
        );
    }
    let snapshot = m.snapshot(b)?;
    ensure!(
        request["binding"]["binary_sha256"] == b.binary_sha256 || inactive(&snapshot),
        "Active managed executable changed"
    );
    ensure!(
        m.matches(b, &snapshot)?,
        "Service profile changed; it was preserved"
    );
    let process = witness_process(&b.home, &request)?;
    if action == "retire" {
        if let Some(process) = &process {
            ensure!(
                !m.process_matches(process)?,
                "Owned service generation remains alive"
            );
        }
        ensure!(
            inactive(&snapshot),
            "Retirement requires a confirmed inactive profile"
        );
    }
    if !inactive(&snapshot) {
        let backoff_stop = action == "stop"
            && installation::is_restart_backoff(&snapshot)
            && snapshot["processes"].as_array().is_some_and(Vec::is_empty);
        if backoff_stop {
            if let Some(witness) = &process {
                ensure!(
                    !m.process_matches(witness)?,
                    "Owned service generation remains alive during restart backoff"
                );
            }
        } else {
            let witness = witness_process(&b.home, &request)?
                .context("No exact owned launch generation; no stop dispatched")?;
            ensure!(
                m.process_matches(&witness)?
                    && m.process_relationship(b, &snapshot, &witness)?.is_some(),
                "Current service generation is not the owned launch"
            );
        }
    }
    platform::private_dir(&b.home.join("native-manager/controls"))?;
    let mut r = json!({"schema":1,"request_id":id,"action":action,"binding":b,"start_request_id":request["request_id"],"phase":"intent","dispatch_outcome":"unconfirmed","before":snapshot,"process_identity":process,"process_absent":false,"update_plan":update_stop.map(|j|j["id"].clone())});
    platform::private_create(&path, &serde_json::to_vec_pretty(&r)?)?;
    write(
        &b.home.join("native-manager/control.json"),
        &json!({"request_id":id}),
    )?;
    ensure!(
        binding(&b.home, None)? == *b && active_request(&b.home)?.as_ref() == Some(&request),
        "Installation changed before control dispatch"
    );
    if action == "stop" {
        if inactive(&snapshot) {
            r["dispatch_outcome"] = json!("not_needed");
        } else {
            match m.stop(b, &snapshot, update_stop) {
                Ok(ActionOutcome::Accepted) => r["dispatch_outcome"] = json!("accepted"),
                Ok(ActionOutcome::Refused { code, .. }) => {
                    r["phase"] = json!("refused");
                    r["dispatch_outcome"] = json!("refused");
                    r["code"] = json!(code);
                }
                _ => r["dispatch_outcome"] = json!("unknown"),
            }
        }
    } else {
        let _idle = InstallationLock::try_acquire(&b.home.join("service.lock"))?
            .context("Connector still owns service lock")?;
        match m.retire(b, &snapshot) {
            Ok(RetirementOutcome::Retired { .. }) => {
                r["phase"] = json!("retired");
                r["process_absent"] = json!(true);
                r["dispatch_outcome"] = json!("accepted");
                r["observation"] = json!("exact_registration_absent");
            }
            Ok(RetirementOutcome::Refused { code, .. }) => {
                r["phase"] = json!("refused");
                r["dispatch_outcome"] = json!("refused");
                r["code"] = json!(code);
            }
            _ => r["dispatch_outcome"] = json!("unknown"),
        }
    }
    if r["phase"] == "intent" {
        r["phase"] = json!("unknown");
    }
    save_control(b, &r)?;
    let _ = reconcile_control(m, b, &mut r);
    Ok(control_result(b, &r))
}
async fn control(home: &Path, id: Uuid, action: &str) -> Result<Value> {
    control_authority(home, id, action, None).await
}
async fn control_authority(
    home: &Path,
    id: Uuid,
    action: &str,
    update_plan: Option<Uuid>,
) -> Result<Value> {
    let timer = TimedNative {
        end: std::time::Instant::now() + LIMIT,
    };
    let b = binding(home, None)?;
    ensure!(
        format!("{:x}", Sha256::digest(fs::read(std::env::current_exe()?)?)) == b.binary_sha256,
        "Use this installation's recorded executable version"
    );
    let _owner = InstallationLock::try_acquire(&b.home.join("native-manager/owner.lock"))?
        .context("Native lifecycle is already being reconciled")?;
    let update_stop = update_plan
        .map(|plan| {
            native_update::validate_stop_intent(&b.home, &plan.to_string(), &id.to_string())
        })
        .transpose()?;
    let _update = if update_stop.is_some() {
        ensure!(action == "stop", "Update authority is stop-only");
        let lock = b.home.join("native-updates/worker.lock");
        ensure!(lock.is_file(), "No update worker owns this stop");
        ensure!(
            InstallationLock::try_acquire(&lock)?.is_none(),
            "No update worker owns this stop"
        );
        None
    } else {
        update_guard(&b)?
    };
    let mut result = control_with_authority(&timer, &b, id, action, update_stop.as_ref())?;
    while result["state"] == "unknown"
        && timer
            .end
            .saturating_duration_since(std::time::Instant::now())
            >= reserve(Boundary::Snapshot) + Duration::from_secs(1)
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
        result = control_with_authority(&timer, &b, id, action, update_stop.as_ref())?;
    }
    Ok(result)
}
pub async fn stop(home: &Path, id: Uuid) -> Result<Value> {
    control(home, id, "stop").await
}
pub async fn stop_for_update(home: &Path, id: Uuid, plan: Uuid) -> Result<Value> {
    control_authority(home, id, "stop", Some(plan)).await
}
pub async fn retire(home: &Path, id: Uuid) -> Result<Value> {
    control(home, id, "retire").await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    struct Fake {
        present: Cell<bool>,
        snapshot: RefCell<Value>,
        registers: Cell<usize>,
        starts: Cell<usize>,
        stops: Cell<usize>,
        retires: Cell<usize>,
        drift: Cell<bool>,
        api: RefCell<Value>,
    }
    impl Fake {
        fn new() -> Self {
            Self {
                present: Cell::new(false),
                snapshot: RefCell::new(
                    json!({"active":false,"transitioning":false,"processes":[],"matches":true}),
                ),
                registers: Cell::new(0),
                starts: Cell::new(0),
                stops: Cell::new(0),
                retires: Cell::new(0),
                drift: Cell::new(false),
                api: RefCell::new(Value::Null),
            }
        }
    }
    impl Manager for Fake {
        fn exists(&self, _: &Binding) -> Result<bool> {
            Ok(self.present.get())
        }
        fn register(&self, _: &Binding) -> Result<RegistrationOutcome> {
            self.registers.set(self.registers.get() + 1);
            self.present.set(true);
            Ok(RegistrationOutcome::Registered { created: true })
        }
        fn snapshot(&self, _: &Binding) -> Result<Value> {
            Ok(self.snapshot.borrow().clone())
        }
        fn matches(&self, _: &Binding, s: &Value) -> Result<bool> {
            Ok(s["matches"] == true)
        }
        fn start(&self, _: &Binding, _: &Value) -> Result<ActionOutcome> {
            self.starts.set(self.starts.get() + 1);
            Ok(ActionOutcome::Accepted)
        }
        fn stop(&self, _: &Binding, _: &Value, _: Option<&Value>) -> Result<ActionOutcome> {
            self.stops.set(self.stops.get() + 1);
            *self.snapshot.borrow_mut() =
                json!({"active":false,"transitioning":false,"processes":[],"matches":true});
            Ok(ActionOutcome::Accepted)
        }
        fn process_matches(&self, process: &Value) -> Result<bool> {
            Ok(self.snapshot.borrow()["processes"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|r| r["identity"] == *process)))
        }
        fn process_relationship(
            &self,
            b: &Binding,
            s: &Value,
            process: &Value,
        ) -> Result<Option<Value>> {
            process_relationship(&b.service.manager, s, process, |_| Ok(None))
        }
        fn retire(&self, _: &Binding, _: &Value) -> Result<RetirementOutcome> {
            self.retires.set(self.retires.get() + 1);
            self.present.set(false);
            Ok(RetirementOutcome::Retired { removed: true })
        }
        fn retired(&self, _: &Binding) -> Result<bool> {
            Ok(!self.present.get())
        }
        async fn api_status(&self, b: &Binding) -> Result<Value> {
            if self.drift.get() {
                let mut r = active_request(&b.home)?.unwrap();
                r["phase"] = json!("changed-during-observation");
                save_request(&b.home, &r)?;
            }
            Ok(self.api.borrow().clone())
        }
    }
    fn fixture() -> (tempfile::TempDir, Binding, Fake) {
        let t = tempfile::tempdir().unwrap();
        // A TempDir may inherit an administrator-group owner on Windows.
        // Use it only as the cleanup envelope; create the installation with
        // the same explicit current-user owner as a fresh native artifact.
        let home = t.path().join("installation");
        platform::private_create_dir(&home).unwrap();
        for relative in ["bin", "native-manager", "native-manager/requests"] {
            platform::private_create_dir(&home.join(relative)).unwrap();
            platform::validate_private_directory(&home.join(relative)).unwrap();
        }
        platform::validate_private_directory(&home).unwrap();
        let mut c = Config::new("Fixture".into(), "fixture".into());
        c.server.auth_mode = AuthMode::LocalPassword;
        c.server.web_transport = WebTransport::LocalHttp;
        c.save(&home).unwrap();
        write(
            &home.join("native-installation.json"),
            &json!({"schema":1,"id":c.id,"update_owner":"installation","manager_owner":OWNER}),
        )
        .unwrap();
        let exe = platform::installed_binary(&desktop::APPLICATION, &home);
        platform::private_create(&exe, b"exact fixture executable").unwrap();
        let b = binding(&home, None).unwrap();
        (t, b, Fake::new())
    }
    fn started(b: &Binding, m: &Fake) -> Value {
        admit(m, b, &Uuid::new_v4().to_string()).unwrap()
    }
    fn ready(b: &Binding, m: &Fake, r: &mut Value) -> Value {
        let process = json!({"pid":123,"creation_time":456});
        r["phase"] = json!("ready");
        save_request(&b.home, r).unwrap();
        write(
            &b.home.join("native-manager/requests").join(format!(
                "{}.launched.json",
                r["request_id"].as_str().unwrap()
            )),
            &json!({"request_id":r["request_id"],"binding":r["binding"],"process":process}),
        )
        .unwrap();
        *m.snapshot.borrow_mut() = json!({"active":true,"transitioning":false,"matches":true,"processes":[{"identity":process}]});
        *m.api.borrow_mut() = json!({"id":b.id,"addresses":{"pid":123},"version":"fixture"});
        process
    }
    #[test]
    fn one_start_request_never_repeats_registration_or_dispatch() {
        let (_t, b, m) = fixture();
        let r = started(&b, &m);
        let same = admit(&m, &b, r["request_id"].as_str().unwrap()).unwrap();
        assert_eq!(r, same);
        assert_eq!(m.registers.get(), 1);
        assert_eq!(m.starts.get(), 1);
        assert!(admit(&m, &b, &Uuid::new_v4().to_string()).is_err());
        assert_eq!(m.starts.get(), 1);
    }
    #[tokio::test]
    async fn ready_binds_full_witness_generation_and_brackets_request() {
        let (_t, b, m) = fixture();
        let mut r = started(&b, &m);
        ready(&b, &m, &mut r);
        let yes = status_with(&m, &b).await.unwrap();
        assert_eq!(yes["state"], "ready");
        assert_eq!(yes["request_current"], true);
        assert_eq!(yes["launch_observed"], true);
        m.snapshot.borrow_mut()["processes"][0]["identity"]["creation_time"] = json!(789);
        assert_ne!(status_with(&m, &b).await.unwrap()["state"], "ready");
        m.snapshot.borrow_mut()["processes"][0]["identity"]["creation_time"] = json!(456);
        m.drift.set(true);
        let drift = status_with(&m, &b).await.unwrap();
        assert_eq!(drift["state"], "unknown");
        assert_eq!(drift["request_current"], false);
        assert_eq!(drift["launch_observed"], false);
        assert!(drift.get("process_identity").is_none());
    }
    #[test]
    fn explicit_new_start_after_terminal_inactive_reuses_profile_without_registration() {
        let (_t, b, m) = fixture();
        let mut r = started(&b, &m);
        r["phase"] = json!("ready");
        save_request(&b.home, &r).unwrap();
        let second = admit(&m, &b, &Uuid::new_v4().to_string()).unwrap();
        assert_ne!(second["request_id"], r["request_id"]);
        assert_eq!(m.registers.get(), 1);
        assert_eq!(m.starts.get(), 2);
    }
    #[test]
    fn active_or_changed_profile_cannot_gain_new_start() {
        let (_t, b, m) = fixture();
        let mut r = started(&b, &m);
        ready(&b, &m, &mut r);
        assert!(admit(&m, &b, &Uuid::new_v4().to_string()).is_err());
        m.snapshot.borrow_mut()["active"] = json!(false);
        m.snapshot.borrow_mut()["processes"] = json!([]);
        m.snapshot.borrow_mut()["matches"] = json!(false);
        assert!(admit(&m, &b, &Uuid::new_v4().to_string()).is_err());
        assert_eq!(m.starts.get(), 1);
    }
    #[test]
    fn checked_stop_and_retire_once_preserve_home_and_old_requests() {
        let (_t, b, m) = fixture();
        let mut r = started(&b, &m);
        ready(&b, &m, &mut r);
        write(
            &b.home.join("continuity.json"),
            &json!({"saved":"unchanged"}),
        )
        .unwrap();
        let start_before =
            fs::read(request_path(&b.home, r["request_id"].as_str().unwrap()).unwrap()).unwrap();
        let stop_id = Uuid::new_v4();
        let stop = control_with(&m, &b, stop_id, "stop").unwrap();
        assert_eq!(stop["state"], "inactive");
        assert_eq!(stop["control_current"], true);
        assert_eq!(m.stops.get(), 1);
        assert_eq!(
            control_with(&m, &b, stop_id, "stop").unwrap()["state"],
            "inactive"
        );
        assert_eq!(m.stops.get(), 1);
        let retire_id = Uuid::new_v4();
        assert_eq!(
            control_with(&m, &b, retire_id, "retire").unwrap()["state"],
            "retired"
        );
        assert_eq!(
            control_with(&m, &b, retire_id, "retire").unwrap()["state"],
            "retired"
        );
        assert_eq!(m.retires.get(), 1);
        assert_eq!(
            read(&b.home.join("continuity.json")).unwrap()["saved"],
            "unchanged"
        );
        assert_eq!(
            fs::read(request_path(&b.home, r["request_id"].as_str().unwrap()).unwrap()).unwrap(),
            start_before
        );
        assert!(admit(&m, &b, &Uuid::new_v4().to_string()).is_err());
    }
    #[test]
    fn stop_refuses_foreign_generation_and_active_retirement() {
        let (_t, b, m) = fixture();
        let mut r = started(&b, &m);
        ready(&b, &m, &mut r);
        assert!(control_with(&m, &b, Uuid::new_v4(), "retire").is_err());
        m.snapshot.borrow_mut()["processes"][0]["identity"]["creation_time"] = json!(999);
        assert!(control_with(&m, &b, Uuid::new_v4(), "stop").is_err());
        assert_eq!(m.stops.get(), 0);
        assert!(active_control(&b.home).unwrap().is_none());
    }
    #[test]
    fn same_profile_resume_does_not_replay_old_control_or_start() {
        let (_t, b, m) = fixture();
        let mut r = started(&b, &m);
        ready(&b, &m, &mut r);
        let stop_id = Uuid::new_v4();
        control_with(&m, &b, stop_id, "stop").unwrap();
        let next = admit(&m, &b, &Uuid::new_v4().to_string()).unwrap();
        assert_ne!(next["request_id"], r["request_id"]);
        assert_eq!(m.registers.get(), 1);
        assert_eq!(m.starts.get(), 2);
        assert_eq!(
            control_with(&m, &b, stop_id, "stop").unwrap()["state"],
            "superseded"
        );
        assert_eq!(m.stops.get(), 1);
    }
    #[test]
    fn budgets_cover_individual_composed_boundaries_and_refuse_before_call() {
        let (_t, b, _) = fixture();
        let timed = TimedNative {
            end: std::time::Instant::now() + Duration::from_millis(5),
        };
        assert!(timed.exists(&b).is_err());
        assert!(timed.register(&b).is_err());
        assert!(timed.snapshot(&b).is_err());
        assert!(timed.start(&b, &Value::Null).is_err());
        assert!(timed.stop(&b, &Value::Null, None).is_err());
        assert!(timed.retire(&b, &Value::Null).is_err());
        assert!(reserve(Boundary::Action) >= Duration::from_secs(25));
        assert!(reserve(Boundary::Retire) >= Duration::from_secs(37));
    }
    #[tokio::test]
    async fn unresolved_stop_is_fenced_and_never_redispatched() {
        let (_t, b, m) = fixture();
        let mut r = started(&b, &m);
        ready(&b, &m, &mut r);
        let id = Uuid::new_v4();
        platform::private_dir(&b.home.join("native-manager/controls")).unwrap();
        let control = json!({"schema":1,"request_id":id,"action":"stop","binding":b,"start_request_id":r["request_id"],"phase":"unknown","dispatch_outcome":"unknown"});
        save_control(&b, &control).unwrap();
        write(
            &b.home.join("native-manager/control.json"),
            &json!({"request_id":id}),
        )
        .unwrap();
        assert_ne!(status_with(&m, &b).await.unwrap()["state"], "ready");
        assert_eq!(
            control_with(&m, &b, id, "stop").unwrap()["state"],
            "unknown"
        );
        assert_eq!(m.stops.get(), 0);
        assert!(control_with(&m, &b, Uuid::new_v4(), "stop").is_err());
        assert!(admit(&m, &b, &Uuid::new_v4().to_string()).is_err());
    }
    #[test]
    fn updater_stop_binds_original_start_and_proves_generation_exit_without_health() {
        let (_t, b, m) = fixture();
        let mut r = started(&b, &m);
        let process = ready(&b, &m, &mut r);
        *m.api.borrow_mut() = Value::Null;
        let id = Uuid::new_v4();
        let mut job = json!({"id":Uuid::new_v4(),"manager_stop":{"request_id":id,"start_request_id":Uuid::new_v4(),"dispatch":"intent"}});
        assert!(control_with_authority(&m, &b, id, "stop", Some(&job)).is_err());
        assert_eq!(m.stops.get(), 0);
        job["manager_stop"]["start_request_id"] = r["request_id"].clone();
        let result = control_with_authority(&m, &b, id, "stop", Some(&job)).unwrap();
        assert_eq!(result["state"], "inactive");
        assert_eq!(result["control"]["process_identity"], process);
        assert_eq!(result["control"]["process_absent"], true);
        assert_eq!(result["control"]["update_plan"], job["id"]);
        assert_eq!(m.stops.get(), 1);
        control_with_authority(&m, &b, id, "stop", Some(&job)).unwrap();
        assert_eq!(m.stops.get(), 1);
        let mut wrong = job;
        wrong["id"] = json!(Uuid::new_v4());
        assert!(control_with_authority(&m, &b, id, "stop", Some(&wrong)).is_err());
    }
    #[test]
    fn windows_task_engine_ancestry_requires_exact_generations_and_bounded_chain() {
        let app = json!({"pid":1,"birth":11});
        let middle = json!({"pid":2,"birth":22});
        let engine = json!({"pid":3,"birth":33});
        let snapshot = json!({"processes":[{"identity":engine}]});
        let relation = process_relationship(&ServiceManager::ScheduledTask, &snapshot, &app, |p| {
            Ok(if *p == app {
                Some(middle.clone())
            } else if *p == middle {
                Some(engine.clone())
            } else {
                None
            })
        })
        .unwrap()
        .unwrap();
        assert_eq!(relation["kind"], "task_engine_ancestor");
        assert_eq!(relation["chain"], json!([app, middle, engine]));
        assert!(
            process_relationship(&ServiceManager::SystemdUser, &snapshot, &app, |_| panic!(
                "Non-Windows ancestor traversal"
            ))
            .unwrap()
            .is_none()
        );
        assert!(
            process_relationship(&ServiceManager::ScheduledTask, &snapshot, &app, |_| Ok(
                Some(json!({"pid":3,"birth":99}))
            ))
            .is_err()
        );
        let mut count = 0;
        assert!(
            process_relationship(&ServiceManager::ScheduledTask, &snapshot, &app, |_| {
                count += 1;
                Ok(Some(json!({"pid":100+count,"birth":count})))
            })
            .unwrap()
            .is_none()
        );
        assert_eq!(count, 16);
    }
    #[test]
    fn steady_state_recovery_refreshes_witness_only_when_ready_dead_and_unfenced() {
        let (_t, b, m) = fixture();
        assert!(b.profile.autostart);
        assert!(b.profile.restart_on_failure);
        assert!(autostart_configured(&b.home).unwrap());
        let status = status_base(&b, None);
        assert_eq!(status["autostart"], true);
        assert_eq!(status["restart_on_failure"], true);

        let mut r = started(&b, &m);
        let first = ready(&b, &m, &mut r);
        let second = json!({"pid": 9001, "creation_time": 9001});

        // If the prior process is still alive, steady-state recovery refuses.
        assert!(
            validate_launch_for_process(&b.home, &b.profile.executable, &second, |_| Ok(true))
                .is_err()
        );
        assert_eq!(witness_process(&b.home, &r).unwrap().unwrap(), first);

        // If the start request never reached ready, steady-state recovery refuses.
        r["phase"] = json!("accepted");
        save_request(&b.home, &r).unwrap();
        assert!(
            validate_launch_for_process(&b.home, &b.profile.executable, &second, |_| Ok(false))
                .is_err()
        );
        r["phase"] = json!("ready");
        save_request(&b.home, &r).unwrap();

        // When ready, unfenced, no blocking update, and prior is dead: recovery refreshes witness.
        assert_eq!(
            validate_launch_for_process(&b.home, &b.profile.executable, &second, |_| Ok(false))
                .unwrap(),
            LaunchDisposition::Run {
                runtime_allowed: true
            }
        );
        assert_eq!(witness_process(&b.home, &r).unwrap().unwrap(), second);

        // Post-settled-update launch (binding.update is Some) recovers with valid settled plan.json.
        let plan = Uuid::new_v4().to_string();
        let nonce = Uuid::new_v4().to_string();
        let updated_binding = binding(
            &b.home,
            Some(UpdateLaunch {
                plan: plan.clone(),
                nonce,
            }),
        )
        .unwrap();
        r["binding"] = json!(&updated_binding);
        save_request(&b.home, &r).unwrap();
        let updated_witness =
            json!({"request_id": r["request_id"], "binding": updated_binding, "process": second});
        write(
            &b.home.join("native-manager/requests").join(format!(
                "{}.launched.json",
                r["request_id"].as_str().unwrap()
            )),
            &updated_witness,
        )
        .unwrap();
        let update_dir = b.home.join("native-updates").join(&plan);
        platform::private_create_dir(&b.home.join("native-updates")).unwrap();
        platform::private_create_dir(&update_dir).unwrap();
        write(
            &b.home.join("native-updates/active.json"),
            &json!({"id": plan}),
        )
        .unwrap();
        // Blocking valid plan.json (verifying) keeps management/recovery UI reachable without Slack runtime.
        write(
            &update_dir.join("plan.json"),
            &json!({"schema": 1, "id": plan, "action": "apply", "state": "verifying"}),
        )
        .unwrap();
        assert!(native_update::blocks(&b.home));
        let third = json!({"pid": 9002, "creation_time": 9002});
        assert_eq!(
            validate_launch_for_process(&b.home, &b.profile.executable, &third, |_| Ok(false))
                .unwrap(),
            LaunchDisposition::Run {
                runtime_allowed: false
            }
        );
        assert_eq!(witness_process(&b.home, &r).unwrap().unwrap(), third);

        // Once the valid plan.json settles to succeeded, steady-state recovery resumes full runtime.
        write(
            &update_dir.join("plan.json"),
            &json!({"schema": 1, "id": plan, "action": "apply", "state": "succeeded"}),
        )
        .unwrap();
        assert!(!native_update::blocks(&b.home));
        let fourth = json!({"pid": 9003, "creation_time": 9003});
        assert_eq!(
            validate_launch_for_process(&b.home, &b.profile.executable, &fourth, |_| Ok(false))
                .unwrap(),
            LaunchDisposition::Run {
                runtime_allowed: true
            }
        );
        assert_eq!(witness_process(&b.home, &r).unwrap().unwrap(), fourth);

        // Explicit stop control fences recovery with FencedStop (exit 0) so KeepAlive never loops.
        let stop_id = Uuid::new_v4();
        platform::private_dir(&b.home.join("native-manager/controls")).unwrap();
        save_control(
            &b,
            &json!({"schema":1,"request_id":stop_id,"action":"stop","binding":b,"start_request_id":r["request_id"],"phase":"inactive"}),
        )
        .unwrap();
        write(
            &b.home.join("native-manager/control.json"),
            &json!({"request_id": stop_id}),
        )
        .unwrap();
        let fifth = json!({"pid": 9004, "creation_time": 9004});
        assert_eq!(
            validate_launch_for_process(&b.home, &b.profile.executable, &fifth, |_| Ok(false))
                .unwrap(),
            LaunchDisposition::FencedStop
        );
        assert_eq!(witness_process(&b.home, &r).unwrap().unwrap(), fourth);

        // An unknown registration outcome (never dispatched a start) returns FencedStop
        // and creates no launch witness.
        let reg_id = Uuid::new_v4().to_string();
        let reg_req = json!({
            "schema": 1,
            "request_id": reg_id,
            "binding": b,
            "phase": "unknown",
            "outcome": {"boundary": "registration", "detail": "unconfirmed"}
        });
        save_request(&b.home, &reg_req).unwrap();
        write(
            &b.home.join("native-manager/active.json"),
            &json!({"request_id": reg_id}),
        )
        .unwrap();
        assert_eq!(
            validate_launch_for_process(&b.home, &b.profile.executable, &fifth, |_| Ok(false))
                .unwrap(),
            LaunchDisposition::FencedStop
        );
        assert!(witness_process(&b.home, &reg_req).unwrap().is_none());
    }
    #[test]
    fn legacy_autostart_false_enrollment_is_preserved_across_upgrade_and_lifecycle() {
        let (_t, mut b, m) = fixture();
        b.profile.autostart = false;
        b.profile.restart_on_failure = false;
        // Write a legacy v0.18.4 enrollment.json without restart_on_failure.
        write(
            &b.home.join("native-manager/enrollment.json"),
            &json!({
                "schema": 1,
                "id": b.id,
                "home": b.home,
                "service": b.service,
                "profile": {
                    "executable": b.profile.executable,
                    "args": b.profile.args,
                    "cwd": b.profile.cwd,
                    "description": b.profile.description,
                    "autostart": false
                }
            }),
        )
        .unwrap();
        let loaded = binding(&b.home, None).unwrap();
        assert!(!loaded.profile.autostart);
        assert!(!loaded.profile.restart_on_failure);
        assert!(!autostart_configured(&b.home).unwrap());
        assert_eq!(loaded, b);
        assert!(enrollment_matches(&loaded).unwrap());
        m.present.set(true);
        let mut r = admit(&m, &loaded, &Uuid::new_v4().to_string()).unwrap();
        ready(&loaded, &m, &mut r);
        let stopped = control_with(&m, &loaded, Uuid::new_v4(), "stop").unwrap();
        assert_eq!(stopped["state"], "inactive");
        assert_eq!(stopped["autostart"], false);
        assert_eq!(stopped["restart_on_failure"], false);
        let retired = control_with(&m, &loaded, Uuid::new_v4(), "retire").unwrap();
        assert_eq!(retired["state"], "retired");
    }
    #[test]
    fn cross_boot_and_foreign_uid_witness_are_treated_as_dead() {
        assert!(different_boot(
            &json!({"boot_id": "boot-a"}),
            &json!({"boot_id": "boot-b"})
        ));
        assert!(!different_boot(
            &json!({"boot_id": "boot-a"}),
            &json!({"boot_id": "boot-a"})
        ));
        assert!(different_boot(
            &json!({"boot_seconds": "100", "boot_microseconds": "1"}),
            &json!({"boot_seconds": "200", "boot_microseconds": "1"})
        ));
        // A different boot witness recovers even if prior_alive would fail or say true.
        let (_t, b, m) = fixture();
        let mut r = started(&b, &m);
        ready(&b, &m, &mut r);
        let old_boot = json!({"pid": 1, "boot_seconds": "1", "boot_microseconds": "0"});
        write(
            &b.home.join("native-manager/requests").join(format!(
                "{}.launched.json",
                r["request_id"].as_str().unwrap()
            )),
            &json!({"request_id": r["request_id"], "binding": b, "process": old_boot}),
        )
        .unwrap();
        let new_boot = json!({"pid": 4242, "boot_seconds": "9999", "boot_microseconds": "0"});
        assert_eq!(
            validate_launch_for_process(&b.home, &b.profile.executable, &new_boot, |_| {
                anyhow::bail!("prior_alive should not be called across different boots")
            })
            .unwrap(),
            LaunchDisposition::Run {
                runtime_allowed: true
            }
        );
        #[cfg(target_os = "macos")]
        {
            // Real macOS PID 1 (launchd, owned by root) triggers EPERM in proc_pidinfo.
            let current = platform::process::identity(std::process::id())
                .unwrap()
                .unwrap();
            let mut stale_pid1 = current.clone();
            stale_pid1["pid"] = json!(1);
            assert!(!owned_process_matches(&stale_pid1).unwrap());
        }
    }
    #[test]
    fn stop_is_allowed_during_restart_backoff_when_no_owned_process_remains() {
        for backoff_native in [
            json!({"ActiveState": "activating", "SubState": "auto-restart"}),
            json!({"properties": {"state": "spawn scheduled"}}),
        ] {
            let (_t, b, m) = fixture();
            let mut r = started(&b, &m);
            let _process = ready(&b, &m, &mut r);
            *m.snapshot.borrow_mut() = json!({
                "active": null,
                "transitioning": true,
                "processes": [],
                "matches": true,
                "native": backoff_native
            });
            let result = control_with(&m, &b, Uuid::new_v4(), "stop").unwrap();
            assert_eq!(result["state"], "inactive");
            assert_eq!(m.stops.get(), 1);
        }
    }
}
