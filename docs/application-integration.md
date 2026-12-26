# First-party application integration

Applications own their portable preferences. AI Config Manager owns registration,
encrypted remote bundles, scheduling, and synchronization records. A manager run
and an application's Sync now action use the same registered callback and merge
algorithm. No database, live config file, or remote-provided path is copied over
an application's storage.

## Shared Rust bridge contract

`integrations/rust` is a standalone Rust crate named `ai-config-sync`, imported
by sibling applications using a relative Cargo path. It has no Tauri dependency.
Its public API is:

```rust
pub type Result<T> = std::result::Result<T, String>;
pub trait ConfigAdapter: Send + Sync + 'static {
    fn read(&self) -> Result<serde_json::Value>;
    fn apply(&self, value: serde_json::Value, expected_sha256: &str) -> Result<()>;
    fn initial_modified_at(&self, value: &serde_json::Value) -> Result<Option<std::time::SystemTime>>;
    fn read_versioned(&self) -> Result<(serde_json::Value, Option<std::time::SystemTime>)>;
    fn imported_digest(&self, value: &serde_json::Value) -> Result<Option<String>>;
}
pub struct SyncOptions {
    pub app_id: String,
    pub app_name: String,
    pub config_id: String,
    pub label: String,
    pub state_dir: std::path::PathBuf,
}
pub struct SyncHandle { /* Clone; retain for the process lifetime */ }
pub fn start(options: SyncOptions, adapter: std::sync::Arc<dyn ConfigAdapter>) -> Result<SyncHandle>;
pub fn digest(value: &serde_json::Value) -> Result<String>;
impl SyncHandle {
    pub fn status(&self) -> Result<serde_json::Value>;
    pub fn cached_status(&self) -> Result<serde_json::Value>;
    pub fn sync_now(&self) -> Result<serde_json::Value>;
    pub fn set_enabled(&self, enabled: bool) -> Result<serde_json::Value>;
    pub fn set_auto_sync(&self, enabled: bool) -> Result<serde_json::Value>;
    pub fn local_changed(&self) -> Result<()>;
}
```

Errors are fixed codes (including `SYNC_LOCAL_CHANGED`, `SYNC_CONFIG`,
`AGENT_UNAVAILABLE`, `SYNC_BUSY`); never configuration bodies or OS errors.
`digest` hashes compact canonical JSON with recursively sorted object keys.
Adapters export an explicit allowlist, validate incoming types and values, merge
into the current settings, and compare `digest(read())` with `expected_sha256`
under the same mutation lock as ordinary saves. An adapter commits through the
application's existing settings transaction and refreshes native/runtime/UI state.
The callback is private AF_UNIX HTTP GET/PUT `/config`, with the existing manager
base64/timestamp/digest envelope and 1 MiB decoded limit.

The bridge persists digest, timestamp and notification metadata. On first use,
defaults use the Unix epoch. Adapters can provide the saved edit time through
`initial_modified_at` for first use and for live or offline changes. Return a time
only for the exact exported value. A recovered offline edit advances the last
known version by at least one nanosecond. Without a reliable source time it
advances by just that amount. A live edit without a source time uses the time
of observation, subject to the same minimum advance.
`initial_modified_at` and `imported_digest` default to `Ok(None)`. By default,
`read_versioned` calls `read` and then `initial_modified_at`. Override it to
read the value and its timestamp in one transaction during concurrent saves.
Supply `imported_digest` when the adapter can predict the digest of the
committed portable export. This lets the
journal recover the exact incoming timestamp and assign a new timestamp to a
subsequent edit. Call `local_changed` after a successful user save. The bridge
also observes changes periodically.

During a quick restart the desktop agent retries four times with 375 ms of
total delay for the previous listener to release its lease. It accepts up to 32
active clients and allows 20 seconds to read a complete request.
Startup registration retries while the manager is unavailable. Re-registration
preserves manager-owned enabled/automatic choices. A restarted manager or
replacement callback checks for remote edits after a healthy sync. Matching
registrations keep the existing deadline.

The bridge retries a failed connection or interrupted `sync_read` after 40 ms
and 120 ms. Each attempt reads the current token. An explicit `UNAUTHORIZED`
response permits a retry only if the token changed. The manager checks the
token before dispatch. A `SYNC_BUSY` registration waits 50, 150, then 350 ms,
checking the current registration before each attempt. The observer continues
checking every five seconds. A busy manager can be `connected` while the
current callback is still unregistered. `repository_configured` also counts
configured backup targets. Status omits their locations.

The bridge accepts up to four concurrent callbacks and reserves a separate
connection for manager requests. It closes excess connections immediately.
It serializes adapter access and keeps the digest check inside the mutation
lock. The manager allows one second to connect within a ten-second callback
deadline. An absent socket, empty disconnect or timeout reports
`SYNC_APPLICATION_OFFLINE`. A malformed HTTP response reports `SYNC_CALLBACK`.
The transport never replays a write after a lost response. Check manager
status before repeating a manual operation. The next sync reads the application
again before deciding whether to send another `PUT`.

Stopping the last handle stops background work and removes only its own socket.
A missing manager is a visible, nonfatal state.

The authenticated JSON protocol supports these operations.

- `sync_run_application { app_id }` manually syncs enabled items belonging to this
  application and retains unrelated remote entries.
- `sync_set_application_auto_sync { app_id, enabled }` sets automatic participation
  for the application's registered items. Manual synchronization stays available.
- `sync_application_changed { app_id, config_id, updated_at }` asks the manager
  to schedule a saved version. Send it only when the manager advertises
  `application_change_notifications`. Acknowledgement means the manager queued
  or already confirmed that version. Use `application_results` to check completion.

`SyncItem.auto_sync` defaults to true for existing registrations. Global automatic
policy still controls the scheduler. Scheduled runs select `enabled && auto_sync`;
manual runs select enabled items. Applications display their registration state,
automatic participation, manager availability, last result, and a manual button.
Manager-side controls expose the same per-application operations.

## Application boundaries

The actual directory names are `quietkey` and `vs-workspace`;
`project-io-manager` and `prompt-workbench` are separate applications. Existing
VS Workspace callback behavior is retained, with its missing controls added.
The other adapters synchronize portable preferences, not business records,
credentials, local paths, OS launch registration, or permission grants.
Project IO Workbench (项目输入输出管理工具) keeps `project-io-manager` and
`preferences` as its registration IDs. The portable fields are `locale`,
`silent_start` and `close_to_tray`. The SQLite transaction verifies the current
digest before applying all three. Window geometry, view state, installation
paths, project roots and OS autostart registration remain device-local.
ConfigCenter synchronizes its theme and close-to-tray preference through the
same SQLite write queue as ordinary saves; autostart remains a local OS
registration and is never imported.

Web services must run under the manager's local OS account to reach its socket.
Browser code never receives the token or local filesystem paths. Multi-user
services require an explicit administrator-owned application preferences scope;
sync-control endpoints retain existing authentication, authorization and CSRF
checks. Web defaults must be consumed by actual application UI, with active
drafts preserved when defaults change.

Verification uses temporary app settings, synthetic configurations and a local
test Git repository. It must cover callback application, stale digest rejection,
registration retry, timestamp stability, scoped manual sync, automatic selection,
and retained local-only fields. Native vault, installer and full GUI acceptance
are reported separately from unit/build checks.
