//! Synchronize an application's portable JSON preferences with AI Config Manager.
//! See the crate README for lifecycle, adapter locking, and status semantics.

mod platform;
mod state;
mod transport;

use serde::{ser::SerializeMap, ser::SerializeSeq, Serialize, Serializer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex, TryLockError},
    thread,
    time::{Duration, SystemTime},
};
use zeroize::{Zeroize, Zeroizing};

pub type Result<T> = std::result::Result<T, String>;

/// Export only portable preferences. `apply` must compare the current digest
/// with `expected_sha256` under the same mutation lock as ordinary user saves.
pub trait ConfigAdapter: Send + Sync + 'static {
    fn read(&self) -> Result<Value>;
    fn apply(&self, value: Value, expected_sha256: &str) -> Result<()>;

    /// Supply the saved modification time on startup and when this export changes.
    /// Return `None` for defaults or when no reliable edit time can be identified.
    fn initial_modified_at(&self, _value: &Value) -> Result<Option<SystemTime>> {
        Ok(None)
    }

    /// Override when the value and its modification time share a transaction.
    fn read_versioned(&self) -> Result<(Value, Option<SystemTime>)> {
        let mut value = Sensitive(self.read()?);
        let modified_at = self.initial_modified_at(&value.0)?;
        Ok((std::mem::take(&mut value.0), modified_at))
    }

    /// If known, return the digest that `read` will export for this exact import.
    /// This lets the bridge distinguish a subsequent local edit during recovery.
    fn imported_digest(&self, _value: &Value) -> Result<Option<String>> {
        Ok(None)
    }
}

pub struct SyncOptions {
    pub app_id: String,
    pub app_name: String,
    pub config_id: String,
    pub label: String,
    pub state_dir: PathBuf,
}

/// Cloneable process-lifetime owner. Dropping the last handle cancels workers.
#[derive(Clone)]
pub struct SyncHandle(Arc<Owner>);

struct Owner {
    shared: Arc<Shared>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.shared.control.stop();
        // No join on application code or a potentially long manager operation.
        // Socket I/O is cancelled, and idle workers wake immediately.
    }
}

struct Shared {
    options: SyncOptions,
    adapter: Arc<dyn ConfigAdapter>,
    state: Mutex<state::State>,
    status: Mutex<Status>,
    refresh: Mutex<()>,
    operation: Mutex<()>,
    socket: PathBuf,
    manager: Option<transport::ManagerPaths>,
    control: Arc<transport::Control>,
    _lease: File,
}

struct Status {
    view: Value,
    confirmation: Option<SyncConfirmation>,
}

enum SyncConfirmation {
    Version(String),
    LegacySuccess(chrono::DateTime<chrono::Utc>),
}

const MAX_CONTENT: usize = 1024 * 1024;
const OBSERVE_INTERVAL: Duration = Duration::from_secs(5);

/// Start the private callback and retry worker. Manager availability is nonfatal.
pub fn start(options: SyncOptions, adapter: Arc<dyn ConfigAdapter>) -> Result<SyncHandle> {
    start_at(
        options,
        adapter,
        transport::manager_paths().ok(),
        OBSERVE_INTERVAL,
    )
}

fn instance_directory(options: &SyncOptions) -> PathBuf {
    let key = hash(format!("{}:{}", options.app_id, options.config_id).as_bytes());
    options
        .state_dir
        .join(format!("ai-config-sync-{}", &key[..16]))
}

fn start_at(
    mut options: SyncOptions,
    adapter: Arc<dyn ConfigAdapter>,
    manager: Option<transport::ManagerPaths>,
    observe_interval: Duration,
) -> Result<SyncHandle> {
    fn id(value: &str) -> bool {
        !value.is_empty()
            && value.len() <= 80
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    }
    fn label(value: &str) -> bool {
        !value.trim().is_empty() && value.len() <= 200 && !value.chars().any(char::is_control)
    }
    if !id(&options.app_id)
        || !id(&options.config_id)
        || !label(&options.app_name)
        || !label(&options.label)
        || !options.state_dir.is_absolute()
    {
        return Err(err("SYNC_CONFIG"));
    }
    options.app_name = options.app_name.trim().into();
    options.label = options.label.trim().into();
    let directory = instance_directory(&options);
    platform::private_dir(&directory)?;
    let lease = platform::open_private(&directory.join("instance.lock"))?;
    fs2::FileExt::try_lock_exclusive(&lease).map_err(|_| err("SYNC_BUSY"))?;
    let state = state::State::load(&directory.join("version.json"), adapter.as_ref())?;
    let (listener, socket_guard) = transport::bind(&directory)?;
    let shared = Arc::new(Shared {
        options,
        adapter,
        state: Mutex::new(state),
        status: Mutex::new(Status {
            view: json!({
                "connected": false, "registered": false, "enabled": false, "auto_sync": false,
                "manager_auto_sync": false, "last_synced_at": null,
                "error_code": "AGENT_UNAVAILABLE", "running": false, "application_running": false,
            }),
            confirmation: None,
        }),
        refresh: Mutex::new(()),
        operation: Mutex::new(()),
        socket: socket_guard.path.clone(),
        manager,
        control: Arc::new(transport::Control::default()),
        _lease: lease,
    });
    let owner = Arc::new(Owner {
        shared: shared.clone(),
    });
    let server = shared.clone();
    thread::Builder::new()
        .name("ai-config-callback".into())
        .spawn(move || transport::serve(listener, socket_guard, server))
        .map_err(|_| err("SYNC_CONFIG"))?;
    thread::Builder::new()
        .name("ai-config-observer".into())
        .spawn(move || {
            while !shared.control.stopped() {
                if let Err(code) = shared.observe() {
                    shared.set_error(&code);
                } else {
                    let _ = shared.register(true);
                }
                shared.control.wait_for_edit(observe_interval);
            }
        })
        .map_err(|_| err("SYNC_CONFIG"))?;
    Ok(SyncHandle(owner))
}

impl SyncHandle {
    /// Return the state last observed by the background worker without socket I/O.
    pub fn cached_status(&self) -> Result<Value> {
        self.0.shared.cached_status()
    }

    /// Refresh registration and return a sanitized view; offline is an error_code.
    pub fn status(&self) -> Result<Value> {
        let shared = &self.0.shared;
        let _ = shared.register(false);
        shared.cached_status()
    }

    pub fn sync_now(&self) -> Result<Value> {
        self.0.shared.observe()?;
        self.0.shared.operation(json!({
            "op": "sync_run_application", "app_id": self.0.shared.options.app_id,
        }))
    }

    pub fn set_enabled(&self, enabled: bool) -> Result<Value> {
        let options = &self.0.shared.options;
        self.0.shared.operation(json!({
            "op": "sync_set_item_enabled",
            "id": format!("app:{}:{}", options.app_id, options.config_id),
            "enabled": enabled,
        }))
    }

    pub fn set_auto_sync(&self, enabled: bool) -> Result<Value> {
        self.0.shared.operation(json!({
            "op": "sync_set_application_auto_sync",
            "app_id": self.0.shared.options.app_id, "enabled": enabled,
        }))
    }

    /// Call after releasing the application's ordinary settings mutation lock.
    pub fn local_changed(&self) -> Result<()> {
        let shared = &self.0.shared;
        match shared.observe() {
            Ok(changed) => {
                if changed {
                    shared.control.signal_edit();
                }
                Ok(())
            }
            Err(code) => {
                shared.set_error(&code);
                Err(code)
            }
        }
    }
}

impl Shared {
    fn observe(&self) -> Result<bool> {
        let mut state = self.state.lock().map_err(|_| err("SYNC_CONFIG"))?;
        let previous = state.updated_at().to_owned();
        state.snapshot(self.adapter.as_ref())?;
        Ok(state.unreported_edit() && state.updated_at() != previous)
    }

    fn cached_status(&self) -> Result<Value> {
        self.status
            .lock()
            .map(|status| self.status_view(&status))
            .map_err(|_| err("SYNC_CONFIG"))
    }

    fn status_view(&self, status: &Status) -> Value {
        let mut view = status.view.clone();
        let pending = self.state.try_lock().map_or(true, |state| {
            let updated_at = state.updated_at();
            match &status.confirmation {
                Some(SyncConfirmation::Version(version)) => version != updated_at,
                Some(SyncConfirmation::LegacySuccess(sync_cutoff)) => {
                    state::instant(updated_at).map_or(true, |time| time > *sync_cutoff)
                }
                None => updated_at != state::EPOCH,
            }
        });
        view["pending"] = pending.into();
        view
    }

    fn set_error(&self, code: &str) {
        if let Ok(mut status) = self.status.lock() {
            let status = &mut status.view;
            status["error_code"] = Value::String(fixed_error(code));
            status["running"] = Value::Bool(false);
            status["application_running"] = Value::Bool(false);
            if matches!(
                code,
                "AGENT_UNAVAILABLE" | "AGENT_TOKEN" | "UNAUTHORIZED" | "AGENT_PROTOCOL"
            ) {
                status["connected"] = Value::Bool(false);
            }
        }
    }

    fn item<'a>(&self, view: &'a Value) -> Option<&'a Value> {
        view.get("items")?.as_array()?.iter().find(|item| {
            item["kind"] == "application"
                && item["application"]["app_id"] == self.options.app_id
                && item["application"]["config_id"] == self.options.config_id
        })
    }

    fn accept_view(&self, view: &Value) -> Result<Value> {
        if !view["items"].is_array() || !view["policy"].is_object() {
            return Err(err("AGENT_PROTOCOL"));
        }
        let item = self.item(view);
        let id = item.and_then(|item| item["id"].as_str());
        let (last_synced, code, confirmation) =
            if let Some(results) = view["application_results"].as_object() {
                let result = id.and_then(|id| results.get(id)).unwrap_or(&Value::Null);
                let version = result["updated_at"]
                    .as_str()
                    .filter(|version| state::valid_time(version))
                    .map(|version| SyncConfirmation::Version(version.into()));
                (
                    result["last_synced_at"].as_str(),
                    result["error_code"].as_str(),
                    version,
                )
            } else {
                // Older managers record a scope only for application-initiated runs.
                // A manager-wide record cannot prove that this item participated.
                let mut records = view["records"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|record| item.is_some() && record["app_id"] == self.options.app_id);
                let latest = records.next();
                let success = latest
                    .into_iter()
                    .chain(records)
                    .find(|record| record["state"] == "success");
                let last_synced = success.and_then(|record| record["completed_at"].as_str());
                let code = view["deferred"]
                    .as_array()
                    .and_then(|deferred| {
                        deferred
                            .iter()
                            .find(|entry| entry["id"].as_str() == id && id.is_some())
                    })
                    .and_then(|entry| entry["reason"].as_str())
                    .or_else(|| {
                        latest
                            .filter(|record| record["state"] == "error")
                            .map(|record| record["error_code"].as_str().unwrap_or("SYNC_FAILED"))
                    });
                // The run's start keeps edits made during it pending where the record has both times.
                let confirmation = success
                    .and_then(|record| record["started_at"].as_str())
                    .or(last_synced)
                    .and_then(|time| state::instant(time).ok())
                    .map(SyncConfirmation::LegacySuccess);
                (last_synced, code, confirmation)
            };
        let running = view["running"].as_bool().unwrap_or(false);
        let application_running = running
            && view["active_application_ids"].as_array().is_none_or(|ids| {
                id.is_some_and(|id| ids.iter().any(|entry| entry.as_str() == Some(id)))
            });
        let view = json!({
            "connected": true,
            "registered": item.is_some_and(|item| {
                let interface = &item["application"]["sync_interface"];
                interface["socket_path"].as_str() == self.socket.to_str() && interface["path"] == "/config"
            }),
            "enabled": item.and_then(|item| item["enabled"].as_bool()).unwrap_or(false),
            "auto_sync": item.map(|item| item["auto_sync"].as_bool().unwrap_or(true)).unwrap_or(false),
            "manager_auto_sync": view["policy"]["auto_sync_enabled"].as_bool().unwrap_or(false),
            "repository_configured": if view["backup_targets"].as_array().is_some_and(|targets| !targets.is_empty()) {
                Some(true)
            } else {
                view["repo"].as_str().map(|repo| !repo.is_empty())
            },
            "last_synced_at": last_synced.filter(|value| state::valid_time(value)),
            "error_code": code.map(fixed_error),
            "running": running,
            "application_running": application_running,
        });
        let mut status = self.status.lock().map_err(|_| err("SYNC_CONFIG"))?;
        *status = Status { view, confirmation };
        Ok(self.status_view(&status))
    }

    fn request(&self, op: Value) -> Result<Sensitive> {
        transport::manager_request(
            self.manager
                .as_ref()
                .ok_or_else(|| err("AGENT_UNAVAILABLE"))?,
            &op,
            &self.control,
        )
    }

    fn register(&self, report_edits: bool) -> Result<()> {
        // A foreground status read must not silently lose a refresh to the
        // observer. Only explicit controls (including a long manual run) can
        // return the cached view while the operation is in progress.
        let _refresh = self.refresh.lock().map_err(|_| err("SYNC_CONFIG"))?;
        let _guard = match self.operation.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return Ok(()),
            Err(TryLockError::Poisoned(_)) => return Err(err("SYNC_CONFIG")),
        };
        let result = self.register_locked(report_edits);
        if let Err(code) = &result {
            self.set_error(code);
        }
        result
    }

    fn register_locked(&self, report_edits: bool) -> Result<()> {
        // Other apps can hold the manager's operation lock while registering at
        // login. A busy registration was rejected before committing anything.
        let mut delays = [50, 150, 350].into_iter();
        let view = loop {
            match self.registration_view() {
                Err(code) if code == "SYNC_BUSY" => {
                    let Some(delay) = delays.next() else {
                        return Err(code);
                    };
                    self.control.wait(Duration::from_millis(delay));
                }
                result => break result?,
            }
        };
        let status = self.accept_view(&view.0)?;
        if report_edits
            && view.0["application_change_notifications"] == true
            && status["enabled"] == true
            && status["auto_sync"] == true
            && status["manager_auto_sync"] == true
            && status["repository_configured"] == true
        {
            self.report_edit(&view.0)?;
        }
        Ok(())
    }

    fn registration_view(&self) -> Result<Sensitive> {
        let view = self.request(json!({"op": "sync_read"}))?;
        if !view.0["items"].is_array() || !view.0["policy"].is_object() {
            return Err(err("AGENT_PROTOCOL"));
        }
        let existing = self.item(&view.0);
        let interface = json!({"socket_path": self.socket, "path": "/config"});
        let matches = existing.is_some_and(|item| {
            item["label"] == self.options.label
                && item["application"]["app_name"] == self.options.app_name
                && item["application"]["sync_interface"] == interface
        });
        if matches {
            return Ok(view);
        }
        // auto_sync is manager-owned and retained by registration; omitting
        // it also preserves the original ApplicationRegistration wire API.
        let registration = self.request(json!({
            "op": "sync_register_application",
            "request": {
                "app_id": self.options.app_id, "app_name": self.options.app_name,
                "config_id": self.options.config_id, "label": self.options.label,
                "sync_interface": interface,
                "enabled": existing.and_then(|item| item["enabled"].as_bool()).unwrap_or(true),
            },
        }));
        if matches!(&registration, Err(code) if code == "SYNC_BUSY") {
            // The agent is reachable but a previous process's callback is stale.
            self.accept_view(&view.0)?;
        }
        registration
    }

    fn report_edit(&self, view: &Value) -> Result<()> {
        let version = {
            let mut state = self.state.lock().map_err(|_| err("SYNC_CONFIG"))?;
            if !state.unreported_edit() {
                return Ok(());
            }
            let id = self
                .item(view)
                .and_then(|item| item["id"].as_str())
                .ok_or("AGENT_PROTOCOL")?;
            if view["application_results"][id]["updated_at"] == state.updated_at() {
                return state.acknowledge();
            }
            state.updated_at().to_owned()
        };
        // Leave callbacks free to read or apply while the manager acknowledges.
        let reply = self.request(json!({
            "op": "sync_application_changed", "app_id": self.options.app_id,
            "config_id": self.options.config_id, "updated_at": version,
        }))?;
        let mut state = self.state.lock().map_err(|_| err("SYNC_CONFIG"))?;
        if reply.0 == true && state.updated_at() == version {
            state.acknowledge()?;
        }
        Ok(())
    }

    fn operation(&self, op: Value) -> Result<Value> {
        let _guard = self.operation.lock().map_err(|_| err("SYNC_CONFIG"))?;
        let result = (|| {
            self.register_locked(false)?;
            if op["op"] == "sync_run_application" {
                let mut status = self.status.lock().map_err(|_| err("SYNC_CONFIG"))?;
                status.view["running"] = true.into();
                status.view["application_running"] = true.into();
                status.view["error_code"] = Value::Null;
            }
            let view = self.request(op)?;
            self.accept_view(&view.0)
        })();
        if let Err(code) = &result {
            self.set_error(code);
        }
        result
    }
}

pub fn digest(value: &Value) -> Result<String> {
    Ok(hash(&canonical(value)?))
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

struct Canonical<'a>(&'a Value);
impl Serialize for Canonical<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self.0 {
            Value::Object(map) => {
                let mut keys: Vec<_> = map.keys().collect();
                keys.sort_unstable();
                let mut object = serializer.serialize_map(Some(keys.len()))?;
                for key in keys {
                    object.serialize_entry(key, &Canonical(&map[key]))?;
                }
                object.end()
            }
            Value::Array(values) => {
                let mut array = serializer.serialize_seq(Some(values.len()))?;
                for value in values {
                    array.serialize_element(&Canonical(value))?;
                }
                array.end()
            }
            value => value.serialize(serializer),
        }
    }
}

fn canonical(value: &Value) -> Result<Zeroizing<Vec<u8>>> {
    struct Bounded(Zeroizing<Vec<u8>>);
    impl Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.0.len() + bytes.len() > MAX_CONTENT {
                return Err(std::io::Error::other("limit"));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = Bounded(Zeroizing::new(Vec::new()));
    serde_json::to_writer(&mut writer, &Canonical(value))
        .map_err(|_| err("SYNC_FILE_TOO_LARGE"))?;
    Ok(writer.0)
}

pub(crate) struct Sensitive(Value);
impl Drop for Sensitive {
    fn drop(&mut self) {
        fn wipe(value: &mut Value) {
            match value {
                Value::String(text) => text.zeroize(),
                Value::Array(values) => values.iter_mut().for_each(wipe),
                Value::Object(map) => {
                    for (mut key, mut value) in std::mem::take(map) {
                        key.zeroize();
                        wipe(&mut value);
                    }
                }
                _ => {}
            }
        }
        wipe(&mut self.0);
    }
}

fn err(code: &str) -> String {
    code.into()
}

fn adapter_error(code: &str) -> String {
    match code {
        "SYNC_LOCAL_CHANGED" | "SYNC_BUSY" | "SYNC_FILE_TOO_LARGE" => err(code),
        _ => err("SYNC_CONFIG"),
    }
}

fn fixed_error(code: &str) -> String {
    match code {
        "SYNC_LOCAL_CHANGED"
        | "SYNC_CONFIG"
        | "AGENT_UNAVAILABLE"
        | "AGENT_PROTOCOL"
        | "SYNC_BUSY"
        | "SYNC_FILE_TOO_LARGE"
        | "SYNC_CALLBACK"
        | "SYNC_APPLICATION_OFFLINE"
        | "SYNC_FAILED"
        | "SYNC_VAULT"
        | "SYNC_SETTINGS"
        | "SYNC_DISABLED"
        | "SYNC_NOT_CONFIGURED"
        | "SYNC_ITEM_MISSING"
        | "SYNC_AUTH"
        | "SYNC_NETWORK"
        | "SYNC_CONFLICT"
        | "SYNC_DECRYPT"
        | "UNAUTHORIZED"
        | "AGENT_TOKEN"
        | "SYNC_APPLICATION"
        | "SYNC_INTERFACE"
        | "SYNC_REPOSITORY"
        | "SYNC_GIT" => err(code),
        _ => err("SYNC_FAILED"),
    }
}

#[cfg(test)]
mod tests;
