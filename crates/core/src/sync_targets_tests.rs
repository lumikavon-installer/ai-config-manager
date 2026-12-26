use super::{tests::setup_sync, *};
use chrono::Utc;
use std::io::{BufRead, BufReader};

const SECRET: &str = "synthetic-backup-secret";

fn local(path: &Path) -> BackupTarget {
    BackupTarget {
        kind: "local".into(),
        location: path.to_str().unwrap().into(),
    }
}

fn snapshots(path: &Path) -> Vec<PathBuf> {
    fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

fn due(sync: &SyncStore) -> chrono::DateTime<Utc> {
    bundle::timestamp(sync.view().next_sync_at.as_deref().unwrap())
        .unwrap()
        .with_timezone(&Utc)
}

#[test]
fn registration_releases_locks_before_checking_vault_presence() {
    struct CheckLocks(std::sync::Weak<SyncStore>);
    impl SyncSecrets for CheckLocks {
        fn get(&self, _: &str) -> Result<Option<String>> {
            let sync = self.0.upgrade().unwrap();
            assert!(sync.operation.try_lock().is_ok());
            assert!(sync.state.try_lock().is_ok());
            Ok(Some(SECRET.into()))
        }
        fn set(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
    }
    let (root, _store, sync) = setup_sync();
    sync.save_backup_targets(
        vec![local(&root.path().join("backup"))],
        Some(SECRET.into()),
    )
    .unwrap();
    let sync = Arc::new_cyclic(|weak| SyncStore {
        secrets: Arc::new(CheckLocks(weak.clone())),
        ..sync
    });
    let request = ApplicationRegistration {
        app_id: "editor".into(),
        app_name: "Editor".into(),
        config_id: "theme".into(),
        label: "Theme".into(),
        enabled: true,
        sync_interface: SyncInterface {
            socket_path: root.path().join("app.sock").to_str().unwrap().into(),
            path: "/config".into(),
        },
    };
    let first = sync.register_application(request.clone()).unwrap();
    assert!(first.encryption_secret_present);
    assert_eq!(
        sync.register_application(request).unwrap().items,
        first.items
    );
}

#[test]
fn disconnect_requires_an_explicit_empty_repo_and_no_credential_updates() {
    let (root, store, sync) = setup_sync();
    sync.save_settings(
        "example/configs",
        Some("test-token".into()),
        Some(SECRET.into()),
    )
    .unwrap();
    assert!(sync.save_settings("", None, None).is_err());
    let saved = sync
        .save_backup_targets(vec![local(&root.path().join("backup"))], None)
        .unwrap();
    assert!(sync.save_settings(" ", None, None).is_err());
    assert!(sync
        .save_settings("", Some("other-token".into()), None)
        .is_err());
    assert!(sync
        .save_settings("", None, Some("other-secret".into()))
        .is_err());
    assert_eq!(sync.view().repo, saved.repo);
    sync.save_settings("", None, None).unwrap();
    let restarted = SyncStore::new(sync.path.clone(), store, sync.secrets.clone());
    let view = restarted.view();
    assert!(view.repo.is_empty());
    assert_eq!(view.next_sync_at, saved.next_sync_at);
    assert_eq!(view.backup_targets, saved.backup_targets);
    assert_eq!(
        sync.secrets.get(GITHUB_TOKEN_ACCOUNT).unwrap().as_deref(),
        Some("test-token")
    );
    assert_eq!(
        sync.secrets.get(SYNC_PASSWORD_ACCOUNT).unwrap().as_deref(),
        Some(SECRET)
    );
}

#[test]
fn unconfirmed_publication_keeps_regular_schedule_and_sibling_retry() {
    let (root, store, sync) = setup_sync();
    let source = root.path().join("file");
    fs::write(&source, "settings").unwrap();
    sync.add_item(None, source.to_str().unwrap(), true).unwrap();
    let first = root.path().join("first");
    let second = root.path().join("second");
    sync.save_backup_targets(vec![local(&first), local(&second)], Some(SECRET.into()))
        .unwrap();
    let success = sync.run_sync().unwrap();
    let regular = due(&sync);
    {
        let mut state = sync.lock_state().unwrap();
        let now = Utc::now();
        state.record_backups(&[(0, Err(err("BACKUP_IO")))], None, None, false, now);
        state.record_backups(
            &[
                (0, Err(sync_error(BACKUP_COMMIT_UNCERTAIN))),
                (1, Err(err("BACKUP_IO"))),
            ],
            None,
            None,
            false,
            now,
        );
        state.record_backups(&[(0, Ok(()))], None, None, true, now);
        let uncertain = &mut state.backup_targets[0];
        assert_eq!(
            uncertain.view.error_code.as_deref(),
            Some(BACKUP_COMMIT_UNCERTAIN)
        );
        assert_eq!(
            uncertain.view.last_synced_at,
            success.backup_targets[0].last_synced_at
        );
        assert!(uncertain.retry_at.is_none() && uncertain.retry_attempts == 0);
        assert!(uncertain.snapshot_sha256.is_none());
        // Simulate the stale short deadline written by the previous version.
        uncertain.retry_at = Some(now.to_rfc3339());
        uncertain.retry_attempts = 1;
        sync.save_locked(&state).unwrap();
    }
    let sync = SyncStore::new(sync.path.clone(), store, sync.secrets.clone());
    let retry = due(&sync);
    assert!(retry < regular);
    let view = sync.run_due_sync(retry).unwrap().unwrap();
    assert_eq!(view.status.state, SyncState::Error);
    assert!(view.status.message.contains(BACKUP_COMMIT_UNCERTAIN));
    assert_eq!(view.status.last_synced_at, success.status.last_synced_at);
    assert_eq!(due(&sync), regular);
    assert_eq!(snapshots(&first).len(), 1);
    assert_eq!(snapshots(&second).len(), 2);
    assert_eq!(
        sync.run_due_sync(regular).unwrap().unwrap().status.state,
        SyncState::Success
    );
    assert_eq!(snapshots(&first).len(), 2);
    assert_eq!(snapshots(&second).len(), 2);
}

#[test]
fn scheduled_backups_verify_each_complete_snapshot_with_the_current_secret() {
    let (root, store, sync) = setup_sync();
    let source = root.path().join("file");
    fs::write(&source, "settings").unwrap();
    sync.add_item(None, source.to_str().unwrap(), true).unwrap();
    let primary = root.path().join("local");
    let sibling = root.path().join("sibling");
    let targets = vec![local(&primary), local(&sibling)];
    sync.save_backup_targets(targets.clone(), Some(SECRET.into()))
        .unwrap();
    let first = sync.run_due_sync(due(&sync)).unwrap().unwrap();
    let sync = SyncStore::new(sync.path.clone(), store, sync.secrets.clone());
    let scheduled = || sync.run_due_sync(due(&sync)).unwrap().unwrap();
    fs::write(primary.join("backup-notes"), "keep").unwrap();
    let verified = scheduled();
    assert_eq!(fs::read(primary.join("backup-notes")).unwrap(), b"keep");
    fs::remove_file(primary.join("backup-notes")).unwrap();
    assert_eq!(verified.backup_targets, first.backup_targets);
    assert_eq!(verified.records[0].uploaded_count, 0);
    assert_eq!(snapshots(&primary).len(), 1);
    assert_eq!(snapshots(&sibling).len(), 1);

    let damaged = snapshots(&snapshots(&sibling)[0]).pop().unwrap();
    let mut ciphertext = fs::read(&damaged).unwrap();
    ciphertext[0] ^= 1;
    fs::write(&damaged, &ciphertext).unwrap();
    scheduled();
    assert_eq!(snapshots(&primary).len(), 1);
    assert_eq!(snapshots(&sibling).len(), 2);
    assert_eq!(fs::read(damaged).unwrap(), ciphertext);
    fs::remove_dir_all(&primary).unwrap();
    scheduled();
    assert_eq!(snapshots(&primary).len(), 1);
    sync.run_sync().unwrap();
    assert_eq!(snapshots(&primary).len(), 2);
    assert_eq!(snapshots(&sibling).len(), 3);

    sync.save_backup_targets(vec![local(&primary)], None)
        .unwrap();
    sync.save_backup_targets(targets, None).unwrap();
    scheduled();
    assert_eq!(snapshots(&primary).len(), 2);
    assert_eq!(snapshots(&sibling).len(), 4);
    sync.secrets
        .set(SYNC_PASSWORD_ACCOUNT, "changed-secret")
        .unwrap();
    scheduled();
    assert_eq!(snapshots(&primary).len(), 3);
    let modified = fs::metadata(&source).unwrap().modified().unwrap();
    fs::write(&source, "changed!").unwrap();
    set_modified(&source, modified).unwrap();
    scheduled();
    assert_eq!(snapshots(&primary).len(), 4);
    assert_eq!(snapshots(&sibling).len(), 6);
}

#[test]
fn rest_saves_destinations_without_returning_the_secret() {
    let (_root, store, sync) = setup_sync();
    let target = json!({"kind":"ssh", "location":"ssh://backup@example.test:2222/var/lib/aic"});
    let response = crate::rest::handle_rest(
        &store,
        &sync,
        &crate::agent::RestRequest {
            method: "POST".into(),
            path: "/sync/backup-targets".into(),
            headers: Default::default(),
            body: serde_json::to_vec(&json!({"targets":[target], "encryption_secret": SECRET}))
                .unwrap(),
        },
    );
    assert_eq!(response.status, 200);
    assert!(!String::from_utf8_lossy(&response.body).contains(SECRET));
    let view = &serde_json::from_slice::<JsonValue>(&response.body).unwrap()["data"];
    assert_eq!(
        view["backup_targets"],
        serde_json::to_value(sync.view().backup_targets).unwrap()
    );
    assert_eq!(view["backup_targets"][0]["location"], target["location"]);
    assert_eq!(view["encryption_secret_present"], true);
}

#[test]
fn target_validation_precedes_secret_changes_and_never_enables_defaults() {
    let (root, store, sync) = setup_sync();
    let local = local(&root.path().join("backup"));
    let ssh = BackupTarget {
        kind: "ssh".into(),
        location: "ssh://backup@example.test:2222/var/lib/aic".into(),
    };
    assert_eq!(
        sync.save_backup_targets(vec![local.clone()], None)
            .unwrap_err()
            .code,
        "SYNC_PASSWORD"
    );
    assert_eq!(
        sync.save_backup_targets(vec![local.clone(), local.clone()], Some(SECRET.into()))
            .unwrap_err()
            .code,
        "SYNC_DUPLICATE"
    );
    assert!(sync.secrets.get(SYNC_PASSWORD_ACCOUNT).unwrap().is_none());
    assert!(sync.view().backup_targets.is_empty());
    let saved = sync
        .save_backup_targets(vec![local, ssh.clone()], Some(SECRET.into()))
        .unwrap();
    assert_eq!(
        serde_json::to_value(&saved.backup_targets[1]).unwrap(),
        json!({"kind":"ssh", "location":ssh.location, "last_synced_at":null,"error_code":null})
    );
    let invalid = BackupTarget {
        location: "ssh://host/../relative".into(),
        ..ssh
    };
    assert_eq!(
        sync.save_backup_targets(vec![invalid], Some("other-secret".into()))
            .unwrap_err()
            .code,
        "BACKUP_LOCATION"
    );
    assert_eq!(
        sync.secrets.get(SYNC_PASSWORD_ACCOUNT).unwrap().as_deref(),
        Some(SECRET)
    );
    let restored = SyncStore::new(sync.path.clone(), store, sync.secrets.clone());
    assert_eq!(restored.view().backup_targets, saved.backup_targets);
}

#[test]
fn repository_retry_preserves_healthy_directory_and_directory_retry_preserves_primary_error() {
    let (root, _store, sync) = setup_sync();
    let sync = sync.with_api_base("invalid".into());
    let backup = root.path().join("backup");
    let file = root.path().join("file");
    fs::write(&file, b"settings").unwrap();
    sync.add_item(None, file.to_str().unwrap(), true).unwrap();
    sync.save_settings(
        "example/configs",
        Some("synthetic-token".into()),
        Some(SECRET.into()),
    )
    .unwrap();
    sync.save_backup_targets(vec![local(&backup)], None)
        .unwrap();
    assert_eq!(sync.run_sync().unwrap_err().code, "GITHUB_NETWORK");
    let previous = sync.view().backup_targets;
    let retry = due(&sync);
    assert_eq!(sync.run_due_sync(retry).unwrap_err().code, "GITHUB_NETWORK");
    assert_eq!(sync.view().backup_targets, previous);
    assert_eq!(snapshots(&backup).len(), 1);

    let other = root.path().join("other");
    sync.save_backup_targets(vec![local(&other)], None).unwrap();
    fs::write(&other, b"unavailable").unwrap();
    assert_eq!(sync.run_sync().unwrap_err().code, "GITHUB_NETWORK");
    fs::remove_file(&other).unwrap();
    let recovered = sync.run_due_sync(due(&sync)).unwrap().unwrap();
    assert!(recovered.backup_targets[0].last_synced_at.is_some());
    assert!(recovered.backup_targets[0].error_code.is_none());
    assert_eq!(recovered.status.state, SyncState::Error);
    assert!(recovered.status.message.contains("GITHUB_NETWORK"));
    assert_eq!(sync.lock_state().unwrap().retry_attempts, 3);
    let cleared = sync.save_settings("", None, None).unwrap();
    assert!(cleared.repo.is_empty() && cleared.encryption_secret_present);
    assert_eq!(cleared.backup_targets, recovered.backup_targets);
    assert_eq!(sync.run_sync().unwrap().status.state, SyncState::Success);
}

#[test]
fn failed_final_status_write_cannot_report_a_completed_sync() {
    struct FailOnRead(PathBuf);
    impl SyncSecrets for FailOnRead {
        fn get(&self, account: &str) -> Result<Option<String>> {
            assert_eq!(account, SYNC_PASSWORD_ACCOUNT);
            FAIL_WRITE.with(|fail| *fail.borrow_mut() = Some((self.0.clone(), false)));
            Ok(Some(SECRET.into()))
        }
        fn set(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
    }
    let (root, store, mut sync) = setup_sync();
    let backup = root.path().join("backup");
    let file = root.path().join("file");
    fs::write(&file, "settings").unwrap();
    sync.add_item(None, file.to_str().unwrap(), true).unwrap();
    sync.save_backup_targets(vec![local(&backup)], Some(SECRET.into()))
        .unwrap();
    let secrets = sync.secrets.clone();
    sync.secrets = Arc::new(FailOnRead(sync.path.clone()));
    assert_eq!(sync.run_sync().unwrap_err().code, "IO");
    sync.secrets = secrets.clone();
    let view = sync.view();
    assert!(!view.running);
    assert_eq!(view.status.state, SyncState::Error);
    assert_eq!(view.status.last_synced_at, None);
    assert_eq!(view.records[0].state, SyncState::Error);
    assert_eq!(view.records[0].error_code.as_deref(), Some("IO"));
    assert!(view
        .warnings
        .iter()
        .any(|warning| warning.contains("SYNC_STATUS_SAVE")));
    let restarted = SyncStore::new(sync.path.clone(), store, secrets);
    assert_eq!(
        restarted.view().records[0].error_code.as_deref(),
        Some("SYNC_INTERRUPTED")
    );
    assert_eq!(
        restarted
            .run_due_sync(due(&restarted))
            .unwrap()
            .unwrap()
            .status
            .state,
        SyncState::Success
    );
    assert_eq!(snapshots(&backup).len(), 2);
}

#[test]
fn empty_and_offline_captures_preserve_the_previous_success() {
    let (root, _store, sync) = setup_sync();
    let backup = root.path().join("backup");
    let file = root.path().join("file");
    fs::write(&file, "settings").unwrap();
    let file_id = sync
        .add_item(None, file.to_str().unwrap(), true)
        .unwrap()
        .items[1]
        .id
        .clone();
    sync.save_backup_targets(vec![local(&backup)], Some(SECRET.into()))
        .unwrap();
    let success = sync.run_sync().unwrap();
    sync.set_item_enabled(&file_id, false).unwrap();
    assert_eq!(sync.run_sync().unwrap_err().code, "BACKUP_FILES");
    sync.register_application(ApplicationRegistration {
        app_id: "offline".into(),
        app_name: "Offline".into(),
        config_id: "theme".into(),
        label: "Theme".into(),
        enabled: true,
        sync_interface: SyncInterface {
            socket_path: root.path().join("absent.sock").to_str().unwrap().into(),
            path: "/config".into(),
        },
    })
    .unwrap();
    assert_eq!(
        sync.run_sync().unwrap_err().code,
        "SYNC_APPLICATION_OFFLINE"
    );
    let view = sync.view();
    assert_eq!(view.status.last_synced_at, success.status.last_synced_at);
    assert_eq!(
        view.backup_targets[0].last_synced_at,
        success.backup_targets[0].last_synced_at
    );
    assert_eq!(view.records[0].item_count, 0);
    assert_eq!(view.deferred[0].reason, "SYNC_APPLICATION_OFFLINE");
    assert_eq!(snapshots(&backup).len(), 1);
    sync.set_item_enabled(&file_id, true).unwrap();
    assert_eq!(
        sync.run_sync().unwrap_err().code,
        "SYNC_APPLICATION_OFFLINE"
    );
    assert_eq!(sync.view().records[0].uploaded_count, 1);
    assert_eq!(snapshots(&backup).len(), 2);
    assert!(sync.lock_state().unwrap().backup_targets[0]
        .snapshot_sha256
        .is_none());
    assert_eq!(
        sync.view().backup_targets[0].last_synced_at,
        success.backup_targets[0].last_synced_at
    );
}

#[test]
fn directory_only_retry_survives_restart_and_does_not_repeat_healthy_writes() {
    let (root, store, sync) = setup_sync();
    let healthy = root.path().join("healthy");
    let offline = root.path().join("offline");
    let source = root.path().join("settings.txt");
    fs::write(&source, "private settings").unwrap();
    sync.add_item(Some("Settings".into()), source.to_str().unwrap(), true)
        .unwrap();
    assert!(sync.view().backup_targets.is_empty());
    let saved = sync
        .save_backup_targets(vec![local(&healthy), local(&offline)], Some(SECRET.into()))
        .unwrap();
    assert!(saved.repo.is_empty() && saved.encryption_secret_present && !saved.token_present);
    assert!(!healthy.exists() && !offline.exists());
    fs::write(&offline, b"unavailable").unwrap();
    let due = bundle::timestamp(saved.next_sync_at.as_deref().unwrap())
        .unwrap()
        .with_timezone(&Utc);
    let error = sync.run_due_sync(due).unwrap_err();
    let failed = sync.view();
    assert_eq!(failed.status.state, SyncState::Error);
    assert_eq!(failed.records[0].state, SyncState::Error);
    assert!(failed.backup_targets[0].last_synced_at.is_some());
    assert_eq!(
        failed.backup_targets[1].error_code.as_deref(),
        Some(error.code.as_str())
    );
    assert_eq!(failed.backup_targets[1].last_synced_at, None);
    assert_eq!(fs::read(&offline).unwrap(), b"unavailable");
    let persisted = fs::read_to_string(&sync.path).unwrap();
    assert!(!persisted.contains(SECRET) && !persisted.contains("private settings"));
    let restarted = SyncStore::new(sync.path.clone(), store, sync.secrets.clone());
    assert_eq!(restarted.view().backup_targets, failed.backup_targets);
    let retry = bundle::timestamp(restarted.view().next_sync_at.as_deref().unwrap())
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        retry,
        bundle::timestamp(&failed.records[0].completed_at).unwrap() + chrono::Duration::minutes(1)
    );
    assert!(restarted
        .run_due_sync(retry - chrono::Duration::seconds(1))
        .unwrap()
        .is_none());
    fs::remove_file(&offline).unwrap();
    let done = restarted.run_due_sync(retry).unwrap().unwrap();
    assert_eq!(done.status.state, SyncState::Success);
    assert_eq!(done.backup_targets[0], failed.backup_targets[0]);
    assert_eq!(done.backup_targets[1].error_code, None);
    assert_eq!(snapshots(&healthy).len(), 1);
    assert_eq!(snapshots(&offline).len(), 1);
    let path = snapshots(&snapshots(&healthy)[0]).pop().unwrap();
    let encrypted = fs::read(&path).unwrap();
    assert!(path
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("file-"));
    assert_eq!(
        serde_json::from_slice::<JsonValue>(&encrypted).unwrap()["format"],
        "ai-config-manager-sync-v1"
    );
    let copy = bundle::decode_bundle(SECRET, &encrypted)
        .unwrap()
        .into_values()
        .next()
        .unwrap();
    assert!(copy.path.is_none());
    fs::write(&source, b"old").unwrap();
    set_modified(&source, std::time::UNIX_EPOCH).unwrap();
    assert_eq!(
        restarted
            .import_backup(&encrypted, "wrong-secret")
            .unwrap_err()
            .code,
        "SYNC_DECRYPT"
    );
    assert_eq!(fs::read(&source).unwrap(), b"old");
    assert_eq!(
        restarted
            .import_backup(&encrypted, SECRET)
            .unwrap()
            .item_count,
        1
    );
    assert_eq!(fs::read(&source).unwrap(), b"private settings");
    let cleared = restarted.save_backup_targets(vec![], None).unwrap();
    assert!(cleared.backup_targets.is_empty());
    assert!(!restarted.request_sync_after_config_change().unwrap());
}

#[test]
fn primary_failure_still_publishes_a_restorable_ai_backup() {
    let (root, store, sync) = setup_sync();
    let backup = root.path().join("backup");
    let save = |model: &str, revision: String| {
        store
            .save(SaveRequest {
                base_url: "https://example.com/v1".into(),
                model: model.into(),
                api_key: Some("synthetic-ai-key".into()),
                encrypt: false,
                expected_revision: revision,
            })
            .unwrap()
    };
    save("backed-up", "missing".into());
    sync.save_settings("example/repository", None, Some(SECRET.into()))
        .unwrap();
    sync.save_backup_targets(vec![local(&backup)], None)
        .unwrap();
    assert_eq!(sync.run_sync().unwrap_err().code, "SYNC_NOT_CONFIGURED");
    let view = sync.view();
    assert_eq!(view.status.state, SyncState::Error);
    assert!(view.backup_targets[0].last_synced_at.is_some());
    let encrypted = fs::read(snapshots(&backup)[0].join("ai-config.json")).unwrap();
    assert!(!std::str::from_utf8(&encrypted)
        .unwrap()
        .contains("synthetic-ai-key"));
    save("old", store.load().unwrap().revision);
    set_modified(&store.path, std::time::UNIX_EPOCH).unwrap();
    assert!(
        sync.import_backup(&encrypted, SECRET)
            .unwrap()
            .ai_config_updated
    );
    assert_eq!(store.load().unwrap().model, "backed-up");
}

#[test]
fn manual_and_scheduled_backups_group_by_case_sensitive_application_id() {
    let (root, _store, sync) = setup_sync();
    let backup = root.path().join("backup");
    sync.save_backup_targets(vec![local(&backup)], Some(SECRET.into()))
        .unwrap();
    let socket = root.path().join("apps.sock");
    let server = crate::agent::bind(&socket).unwrap();
    for (app, config) in [
        ("Editor", "theme"),
        ("Editor", "fonts"),
        ("editor", "theme"),
    ] {
        sync.register_application(ApplicationRegistration {
            app_id: app.into(),
            app_name: app.into(),
            config_id: config.into(),
            label: config.into(),
            enabled: true,
            sync_interface: SyncInterface {
                socket_path: socket.to_str().unwrap().into(),
                path: format!("/{app}/{config}"),
            },
        })
        .unwrap();
    }
    let callback = std::thread::spawn(move || {
        for index in 0..11 {
            let (mut stream, _) = server.accept().unwrap();
            let mut read = BufReader::new(&mut stream);
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                assert!(read.read_line(&mut request).unwrap() > 0);
            }
            let path = request.split_whitespace().nth(1).unwrap();
            let body = if !(4..8).contains(&index) {
                json!({"content": STANDARD.encode(path), "updated_at":"2026-01-01T00:00:00Z"})
                    .to_string()
            } else if request.starts_with("GET ") {
                json!({"content": STANDARD.encode("old"), "updated_at":"2025-01-01T00:00:00Z"})
                    .to_string()
            } else {
                assert!(request.starts_with("PUT /Editor/"));
                let length = request
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")?
                            .trim()
                            .parse::<usize>()
                            .ok()
                    })
                    .unwrap();
                let mut content = vec![0; length];
                read.read_exact(&mut content).unwrap();
                let put: JsonValue = serde_json::from_slice(&content).unwrap();
                assert_eq!(put["content"], STANDARD.encode(path));
                assert_eq!(put["expected_sha256"], hash(b"old"));
                String::new()
            };
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    assert!(sync
        .application_changed("Editor", "theme", "2026-01-01T00:00:00Z")
        .unwrap());
    let first = sync.run_due_sync(due(&sync)).unwrap().unwrap();
    assert_eq!(first.records[0].item_count, 3);
    let directory = snapshots(&backup).pop().unwrap();
    let files = snapshots(&directory);
    assert_eq!(files.len(), 2);
    for (app, count) in [("Editor", 2), ("editor", 1)] {
        let path = directory.join(format!("app-{}.json", hash(app.as_bytes())));
        let items = bundle::decode_bundle(SECRET, &fs::read(path).unwrap()).unwrap();
        assert_eq!(items.len(), count);
        assert!(items
            .values()
            .all(|item| item.id.starts_with(&format!("app:{app}:")) && item.path.is_none()));
    }
    sync.set_application_auto_sync("editor", false).unwrap();
    let scoped = sync.run_application("editor", SyncTrigger::Manual).unwrap();
    assert!(sync.lock_state().unwrap().backup_targets[0]
        .snapshot_sha256
        .is_none());
    assert_eq!(scoped.next_sync_at, first.next_sync_at);
    assert_eq!(
        scoped
            .records
            .iter()
            .find(|record| record.app_id.as_deref() == Some("editor"))
            .unwrap()
            .item_count,
        1
    );
    assert_eq!(snapshots(&backup).len(), 2);
    let encrypted = fs::read(directory.join(format!("app-{}.json", hash(b"Editor")))).unwrap();
    let restored = sync.import_backup(&encrypted, SECRET).unwrap();
    assert_eq!(restored.item_count, 2, "{restored:?}");
    assert!(restored.issues.is_empty());
    // A missing third member excludes both healthy members of the same group.
    sync.register_application(ApplicationRegistration {
        app_id: "Editor".into(),
        app_name: "Editor".into(),
        config_id: "offline".into(),
        label: "Offline".into(),
        enabled: true,
        sync_interface: SyncInterface {
            socket_path: root.path().join("offline.sock").to_str().unwrap().into(),
            path: "/config".into(),
        },
    })
    .unwrap();
    let before = snapshots(&backup);
    assert_eq!(
        sync.run_sync().unwrap_err().code,
        "SYNC_APPLICATION_OFFLINE"
    );
    let partial = sync.view();
    assert_eq!(
        partial.backup_targets[0].last_synced_at,
        scoped.backup_targets[0].last_synced_at
    );
    assert_eq!(partial.deferred[0].id, "app:Editor:offline");
    let added = snapshots(&backup)
        .into_iter()
        .find(|path| !before.contains(path))
        .unwrap();
    assert_eq!(
        snapshots(&added),
        vec![added.join(format!("app-{}.json", hash(b"editor")))]
    );
    callback.join().unwrap();
}
