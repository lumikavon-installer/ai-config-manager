# Application registration, scheduling and sync records

## Repository backends and permission test

Sync settings and `SyncView` add `provider: "github" | "git"` (default `github`) and `git_branch` (default `main`). Existing GitHub settings and clients remain compatible. GitHub `repo` remains `owner/repository`; custom Git accepts HTTPS, SSH, SCP-style SSH or an absolute local repository path. Custom Git uses the installed Git client with the current user's credential helper / SSH agent, with interactive prompts disabled. Repository URLs must not contain embedded passwords, HTTP usernames, query strings or fragments. Only the encrypted `.ai-config-manager/sync.enc` snapshot is written; the selected branch's other files are preserved. Encryption and per-item merge rules are shared with GitHub. Push races refetch and merge, at most three attempts.

JSON `sync_save_settings { request }` and REST `POST /sync/settings` accept optional `provider` and `git_branch` alongside existing `repo`, `github_token`, `encryption_secret`. Tauri `sync_save_settings` adds optional `provider` and `gitBranch` arguments. Omitted fields use the defaults above. Custom Git does not require a GitHub token.

JSON `sync_test_repository { request }`, REST `POST /sync/test`, and Tauri `sync_test_repository { request }` test the supplied draft target without saving settings. The request is `{ "provider": "git", "repo": "ssh://git@example.com/team/configs.git", "git_branch": "main", "github_token": null }`; provider and branch have the same defaults. GitHub uses the supplied token or, when null, the saved token. No encryption secret is needed and no local configuration is read. Both backends require installed Git for this explicit test. A real read/list/fetch is followed by creating and deleting a unique temporary branch under `ai-config-manager-probe/`. The test never changes the selected sync branch. This verifies general repository write permission; protected-branch rules can still prevent sync on the selected branch.

Tauri `sync_create_repository { request }` creates a repository from the same draft without saving settings. The request is `{ "repo": "owner/name", "github_token": null }`; a bare `name` creates it under the authenticated account, `owner/name` uses `POST /orgs/{owner}/repos`, and a null token reuses the saved one. Repositories are always created private. The result is `{ "repo": "owner/name", "url": "https://github.com/owner/name", "private": true }`. This desktop convenience has no REST/JSON agent equivalent and never persists the repository or token.

The result is `{ "ok": true, "readable": true, "writable": true, "cleanup_ok": true, "code": "OK", "latency_ms": 123, "probe_ref": null }`. A failed network/permission test returns those same fields with a fixed code and `ok: false`; invalid inputs and unavailable saved credentials may return protocol errors. If probe cleanup fails, `cleanup_ok` and `ok` are false and `probe_ref` identifies the branch requiring removal. Tests never return command output or credentials. Custom Git errors use `GIT_UNAVAILABLE`, `GIT_REPO`, `GIT_BRANCH`, `GIT_READ`, `GIT_WRITE`, `GIT_CONFLICT`, `GIT_TIMEOUT`, `GIT_CLEANUP`, `GIT_FAILED`.

The sidebar contains Sync list, Applications, and Sync records. Repository configuration and Automation remain settings tabs. Sync list displays only registered application configuration items, their enabled count, status and manual execution; AI/file items and the file registration form are not shown. Applications owns registration and callbacks, opening the registration form in a modal only on request. File registration remains available through the socket/SDK protocol.

The manager accepts authenticated JSON and REST on its existing AF_UNIX socket. A third-party application registers a stable application ID, application name, configuration ID and a local Unix socket callback. IDs identify the same configuration across devices; socket paths are local to each device and never restored from a remote bundle.

## Directory backups

`SyncStore::save_backup_targets(targets, encryption_secret)` replaces the list of one-way destinations. The desktop calls `sync_save_backup_targets` with `targets` and `encryptionSecret`. The authenticated REST endpoint `POST /sync/backup-targets` and the JSON operation `sync_save_backup_targets` use `targets` and `encryption_secret` in the request. This desktop example reuses the saved sync encryption secret.

```json
{
  "targets": [
    { "kind": "local", "location": "D:\\@aiconfig" },
    { "kind": "ssh", "location": "ssh://backup@example.com:2222/srv/ai-config" }
  ],
  "encryptionSecret": null
}
```

An empty list disables directory backups. Existing installations start with no directories. On Windows, a deliberately added local target with a blank location uses `D:\@aiconfig`. Other local destinations require an absolute directory. The configured encryption secret is shared with the primary repository and stored in the OS vault. Supply 8 or more characters, at most 1024 UTF-8 bytes, or reuse the existing secret. Replacing the secret does not re-encrypt previous snapshots or the repository.

SSH accepts `ssh://[user@]host[:port]/absolute/path`. Use a known host, noninteractive public-key authentication and a server with Python 3 and atomic no-replace directory rename support. OpenSSH runs with `-F none` and strict host verification. Keep credentials out of locations. The writer sends the path and encrypted files through standard input. The manager requires both a successful exit and the exact snapshot receipt. A missing receipt or timeout leaves publication unconfirmed. Check for an existing snapshot before deleting any copies.

`SyncView.backup_targets` contains one `{kind, location, last_synced_at, error_code}` per destination. Both result fields start as `null`. Saving destinations preserves the results for unchanged pairs. Directory backups work with an empty `repo` and require no GitHub token.

To disconnect the primary, first save at least one directory. The desktop should confirm the disconnect, then call `sync_save_settings` with the saved provider and branch and these explicit values.

```json
{ "provider": "github", "gitBranch": "main", "repo": "", "githubToken": null, "encryptionSecret": null }
```

REST and JSON use `git_branch`, `github_token` and `encryption_secret`. The core rejects a whitespace-only address, supplied credentials or an empty directory list for this operation. Disconnecting clears the primary's merge baseline, remote status and retry deadline. The remote repository, vault entries, directory results and scheduled directory checks remain intact. Change the backup secret separately through `sync_save_backup_targets`.

An optional GitHub or Git primary remains bidirectional. After a successful merge, directories receive the selected local winners, including applied downloads. A failed primary still permits independent local capture. Remote-only entries never enter a directory snapshot. The manager encrypts each group once and sends identical encrypted files to up to four destinations concurrently. A failed write leaves the previous success time intact and cannot roll back a successful sibling or primary. Inspect the view after errors. A run record covers the attempted destinations. The overall status retains unresolved errors on other destinations.

Each publication creates a new `backup-<milliseconds>-<random>` directory. Its files use the repository's existing authenticated v1 JSON envelope. The filenames below use lowercase hexadecimal SHA-256 of the exact UTF-8 identifier. Case-sensitive application IDs stay distinct on Windows.

| Filename | Encrypted contents |
| --- | --- |
| `app-<hash of app_id>.json` | All selected configurations of one application |
| `ai-config.json` | The portable AI configuration, including its keys |
| `file-<hash of item id>.json` | One registered file |

Paths and callback interfaces are excluded. An unavailable member causes the manager to omit its application group, retain previous snapshots, report the issue and still write other available groups. An incomplete snapshot does not advance the destination's success time. A run with no publishable files cannot succeed. Global manual runs include all enabled items. Application manual runs restrict every destination to that application and preserve global retry deadlines. Scheduled captures require `enabled && auto_sync`.

On a regular scheduled run, the manager can reuse a complete local snapshot. It saves a SHA-256 digest of the ordered filenames and ciphertext hashes in each local target's private state. The manager reads the newest local snapshot candidate and checks every expected file against that digest. It authenticates each distinct publication with the current vault secret and compares the captured IDs, kinds, labels, timestamps and contents. A verified destination keeps its previous `last_synced_at`. A directory-only check with no writes records zero uploads. A missing, damaged or unverifiable copy causes a fresh publication attempt. SSH has no read-back operation, so scheduled runs continue to write SSH snapshots.

New destinations, manual and application runs, pending retries and incomplete captures bypass reuse. Application-only and incomplete publications cannot serve as a complete snapshot. A changed secret requires a new publication. The manager never deletes old snapshots, including damaged copies. Sync record retention applies only to records.

The global automation policy also controls retries. The primary and each retryable directory failure retain independent retry counts and deadlines across restarts. The retry delay doubles from one minute to eight minutes, capped by the policy interval. `next_sync_at` shows the earliest deadline. An early retry only processes due destinations and preserves the regular deadline. A pending edit, regular run or manual action can include those destinations earlier. Interrupted runs and SSH transport failures can produce another snapshot on retry.

`BACKUP_COMMIT_UNCERTAIN` means publication completed but parent directory durability or the final acknowledgement could not be confirmed. The destination reports an error and retains its previous success time. A global attempt clears that destination's short retry deadline. Other targets retain their own schedules. Check the published snapshot before requesting a manual run. The next regular global run can publish again.

Directory errors include `BACKUP_KIND`, `BACKUP_LOCATION`, `BACKUP_UNSAFE_PATH`, `BACKUP_FILES`, `BACKUP_IO`, `BACKUP_COMMIT_UNCERTAIN`, `BACKUP_SSH` and `BACKUP_SSH_TIMEOUT`. A capture failure uses the affected item's error code. A failure to persist the final run state returns an error and adds a `SYNC_STATUS_SAVE` warning. The next startup treats a remaining active record as interrupted.

To restore one group, select the encrypted `.json` file in the desktop import dialog or call `SyncStore::import_backup(&bytes, &secret)` with its encrypted bytes. The same dialog accepts existing ZIP archives with `.ai-config-manager/sync.enc`. Both routes validate the envelope, match enabled local registrations and retain newer or equal local versions. Check `ArchiveResult.item_count`, `skipped_count` and `issues`. An existing registered file is required for a file restore. No backup controls the destination path or callback.

## Registration

`POST /sync/applications` or JSON `sync_register_application` with a `request`:

```json
{
  "app_id": "my-editor",
  "app_name": "My Editor",
  "config_id": "preferences",
  "label": "Editor preferences",
  "sync_interface": { "socket_path": "/home/alice/.config/my-editor/sync.sock", "path": "/config" },
  "enabled": true
}
```

Registration is an upsert by `app_id` + `config_id`, each 1–80 ASCII letters, digits, `-`, `_` or `.`. Registered configurations appear in `SyncView.items` with `kind: "application"`, `path: null`, `auto_sync: true`, and `application: { app_id, app_name, config_id, sync_interface }`. Re-registration updates the name, label and local callback while preserving the manager's existing `enabled` and `auto_sync` choices. The request's `enabled` value is used only for a new registration. Existing AI/file items remain compatible and have `application: null`; missing `auto_sync` defaults to true when loading older state. Removing or toggling an application configuration uses the existing item routes.

The executable Python AF_UNIX client in [register_application.py](../examples/register_application.py) registers an already running application callback without printing its local bearer token. For example: `python examples/register_application.py my-editor "My Editor" /home/alice/.config/my-editor/sync.sock --config-id preferences --label "Editor preferences"`. Registration itself does not perform a network sync.

When automatic sync is enabled and a repository or directory is configured, a new participating application advances the next deadline to at most two seconds from now. Replacing a deferred callback has the same effect. Saving the first repository target also schedules the first check for applications that registered before configuration. After a successful run with no retry backoff, manager startup or a new application callback schedules one early check for remote edits. Repeated polls and display-name changes keep the existing deadline. An acknowledged edit keeps its early deadline across policy saves and restarts, including an interrupted upload.

The manager calls the registered socket with HTTP `GET <path>`. A successful response is JSON `{ "content": "<base64 bytes>", "updated_at": "<RFC3339 timestamp>" }`. Configuration size is limited to 1 MiB. To apply a newer remote configuration, the manager sends `PUT <path>` with the same object and an additional `expected_sha256` for the previously read bytes; the application must compare that digest and reject a concurrent edit with HTTP 409. The callback replies with 200 or 204 after committing. It must preserve the supplied update timestamp. No manager or GitHub token is forwarded to the callback.

## Application manual and automatic synchronization

These operations use the same local bearer-token authentication and shared `SyncStore` as the existing global operations. REST replies use `{ "ok": true, "data": <SyncView> }`; JSON operations sit inside the version-1 request's `op` object and return the same envelope. Responses include `Cache-Control: no-store` on REST.

| Operation | JSON `op` object | REST |
| --- | --- | --- |
| Sync an application now | `{ "op": "sync_run_application", "app_id": "my-editor" }` | `POST /sync/applications/my-editor/run` |
| Set automatic participation | `{ "op": "sync_set_application_auto_sync", "app_id": "my-editor", "enabled": false }` | `PATCH /sync/applications/my-editor/automation` with `{ "enabled": false }` |

An application manual run selects only that application's enabled registered items, regardless of `auto_sync`. It uses the existing bidirectional merge and callback apply flow, preserves unrelated remote entries, and leaves the global scheduled deadline unchanged on success or failure. The existing JSON `sync_run` / `POST /sync/run` continues to sync all enabled items. Calls from the socket use record trigger `agent`; a desktop manual action uses `manual`.

The automation operation updates `auto_sync` on all currently registered items for the application, including disabled items. It does not change `enabled`, the global policy, or the next deadline. Scheduled runs require both `enabled` and `auto_sync`; the global `policy.auto_sync_enabled` still controls whether the desktop scheduler runs. Manual actions remain available when automatic participation is off. Manager and application controls read and update this same persisted state.

Both operations validate the same application ID format as registration. Malformed IDs return `SYNC_APPLICATION` (REST 400); valid but unregistered IDs return `SYNC_ITEM_MISSING` (404). A manual run with all of the application's items disabled returns `SYNC_DISABLED` (400). Invalid automation bodies, including non-boolean `enabled`, return `INVALID_ARGUMENT` (400). Missing or incorrect bearer tokens return `UNAUTHORIZED` (401) before any mutation. Errors contain fixed messages and codes, never request payloads or credentials.

Python `AgentClient.sync_run_application(app_id, timeout=600)` and `sync_set_application_auto_sync(app_id, enabled)` expose the JSON operations. `sync_run()` retains its global behavior. The application manual run has its own timeout, like global sync; a timeout can leave a committed or still-running attempt, so clients must inspect state/history instead of blindly retrying. The shared Rust bridge and adapter lifecycle are specified in [application-integration.md](application-integration.md).

## Policy and records

`SyncView` adds:

```json
{
  "policy": { "auto_sync_enabled": true, "sync_interval_minutes": 10, "history_retention_days": 30 },
  "next_sync_at": null,
  "records": [],
  "deferred": []
}
```

`POST /sync/policy` / JSON `sync_save_policy { policy }` / Tauri `sync_save_policy { policy }` saves that policy. The interval is 1–1440 minutes; retention is 0–3650 days, with 0 disabling age-based deletion. The default policy enables automatic sync every 10 minutes. Scheduled attempts advance the deadline without recording a failure while no repository is saved, then run once a target exists. The newest 100 sync records are always retained at most. Each record has `id`, `started_at`, `completed_at`, `trigger` (`manual`, `agent`, `scheduled`), `state` (`success`, `error`), `repo`, `item_count`, `uploaded_count`, `downloaded_count`, `conflict_count`, `error_code` (nullable), `remote_sha` (nullable), and `app_id` (nullable). Application manual attempts record their `app_id`; global and scheduled attempts use null. Older records may omit `app_id`, which is read as null. No configuration contents or credentials are recorded. `GET /sync/history` / JSON `sync_history` / Tauri `sync_history` returns records, newest first.

`SyncView.active_application_ids` lists the application items in the active attempt. `application_results` maps item IDs to `updated_at` and `last_synced_at` from the last successful attempt, and `error_code` from the latest attempt. Items omitted from an attempt keep their previous result. Removing an item or changing the repository target clears the corresponding result. These fields extend the version-1 view.

When `SyncView.application_change_notifications` is true, a client can report a saved local version through authenticated JSON `sync_application_changed` with `app_id`, `config_id` and RFC3339 `updated_at`. The reply contains `data: true` when the manager queues or coalesces the change. Equal timestamps can represent different edits. It returns `data: false` if the target is missing or automation is disabled globally or for this item. An unknown registration returns `SYNC_ITEM_MISSING`. The manager coalesces edits on the same two-second deadline as AI saves, including a follow-up for changes during a run. It reads the actual content from the registered callback at sync time. Clients send each new edit once after acknowledgement and leave retry timing to the manager.

A successful AI configuration save writes a `.dirty` marker beside the live configuration. On its next sweep the desktop scheduler turns it into a two-second debounce request when automation is enabled, a repository or directory is saved, and the AI item participates automatically. Otherwise the marker remains for a later sweep. A request raised during an active sync is preserved as `pending_sync`, so a follow-up attempt starts soon after completion. The marker and pending flag contain no configuration or credential data.

Startup, periodic maintenance and completed syncs prune excess/expired records. The same age policy removes expired AI configuration history through the store's existing lock/recovery path; its existing ten-entry limit is preserved. `POST /sync/history/cleanup` / JSON `sync_cleanup` / Tauri `sync_cleanup` runs cleanup immediately and returns the updated `SyncView`.

Tauri adds `sync_register_application { request }`. The sidebar owns Sync list, Applications and Sync records. Settings tabs are General, Sync target, Automation and About. Drafts survive navigation within those management pages. Automatic sync runs only while the desktop process is running, including tray mode. A policy save recalculates the interval but preserves an earlier pending edit while automation stays enabled. A global manual or scheduled attempt consumes the pending flag at startup. Edits during the attempt stay pending until the next global attempt. Application manual attempts preserve the global deadline.

## Offline applications and transient failures

A stopped application, a missing socket or a callback timeout produces `SYNC_APPLICATION_OFFLINE`. The manager skips that item and retains its remote copy. Automatic items appear in `SyncView.deferred` as `{ "id", "label", "kind", "reason" }`. The same applies when applying a newer remote configuration fails for an application (`SYNC_CALLBACK`, `SYNC_LOCAL_CHANGED`, `SYNC_APPLICATION_OFFLINE`). A global primary run can still complete other items. An entirely deferred run reports an error. An incomplete directory backup also reports an error. File and AI errors stop the primary attempt. A previous deferred item cannot trigger a short retry after `HISTORY_PENDING` or `COMMIT_UNCERTAIN`. Reload the AI configuration and read history to recover before another save.

After a global manual or scheduled attempt succeeds with deferred items, or encounters a transient backend failure (`GITHUB_NETWORK`, `GITHUB_TIMEOUT`, `GITHUB_SERVER`, `GIT_TIMEOUT`, `GIT_READ`, `GIT_WRITE`, `GIT_FAILED`, `SYNC_VAULT`), the next attempt is scheduled with a 1-minute backoff that doubles with each consecutive failure (1, 2, 4, 8 minutes) and is capped by `sync_interval_minutes`. An interrupted previous attempt also retries on the short deadline. Deferred entries clear when the item syncs, the user disables or removes it, or a new callback replaces the old one. Renaming an application preserves its deferred status. Turning off an application's automatic participation also clears its deferred entries. A permanently rejected target (`GITHUB_AUTH`, `SYNC_REPO`, `SYNC_PASSWORD`, `SYNC_NOT_CONFIGURED`) keeps the configured interval. Application manual attempts do not change that scheduling state.

An application with automatic participation off is never added to `deferred`. If its selected item fails during an application-scoped manual run, that attempt record carries `state: "error"` and the fixed code, so the application can report the failure without any automatic retry being scheduled. Global runs do not attribute such a failure to unrelated applications.

## Conflict resolution

The desktop also exports enabled configurations (including its AI
configuration) as an encrypted ZIP containing `.ai-config-manager/sync.enc`.
The archive password uses the same Argon2id/AES-GCM envelope as repository sync.
Import accepts that file at the ZIP root or under one top-level GitHub repository
folder. Git metadata and all other repository files are ignored. Items are
matched by stable ID; where a file's installation-local ID differs, one unique
enabled local file with the same label may match. Only registered, enabled local
targets are considered. Application IDs and kinds must match. Local callback
paths and file paths are never restored from the archive. File targets must
already exist. Import keeps local content on equal/newer timestamps and reports
unavailable callbacks per item without blocking other eligible items. Unknown
and disabled entries are skipped. Credentials, tokens, repository settings,
history, callbacks, and device paths are excluded from export.

Both backends decrypt the current remote bundle and merge each configuration by stable ID. The configuration with the later `updated_at` wins. File/AI timestamps come from the file modification time and application timestamps come from the callback. For equal timestamps, the manager compares the two content digests to the last agreed digest saved locally for that item and primary. If only one side changed, that edit wins. First contact or two edits use the greater SHA-256 of the base64 content as a deterministic tie-breaker. When both application timestamps are the Unix epoch, the existing remote copy wins. Applications also adopt the winning remote timestamp when the configuration bytes already match. Remote-only entries are preserved, and disabled configurations are never applied locally. Older v1 entries without per-item timestamps inherit the bundle creation time.

After publication the manager applies remote winners only to selected local registrations. AI imports retain encrypted local storage and use revision checks and the history journal. File updates stage bytes and modification time together, then recheck the local revision and timestamp immediately before replacement. External programs should coordinate file writes or use the application callback for atomic compare-and-set.

GitHub 409/422 write races, ambiguous upload responses, Git branch lease conflicts and detected local races trigger fresh capture and merge, with at most three attempts. Git verifies the published branch head. A concurrent local edit stays untouched when a retry would overwrite it. A scoped application PUT conflict returns the item error to the caller for reconciliation. Exhausted conflicts use the short retry schedule on global attempts. A global repository run may complete other items while an offline callback remains deferred. When no selected item completes, the record and status report an error and retain the previous success time. An invalid envelope, wrong secret or malformed remote data fails the primary. Device clocks must be accurate for timestamp ordering.
