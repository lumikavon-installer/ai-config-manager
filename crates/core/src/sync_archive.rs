use super::*;
use std::io::{Cursor, Read, Write};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

pub struct ArchiveExport {
    pub archive: Vec<u8>,
    pub result: ArchiveResult,
}

#[derive(Debug, Default, Serialize)]
pub struct ArchiveResult {
    pub item_count: usize,
    pub skipped_count: usize,
    pub ai_config_updated: bool,
    pub issues: Vec<DeferredItem>,
}

pub const MAX_ARCHIVE_BYTES: usize = 32 * 1024 * 1024;

fn validate_password(password: &str) -> Result<()> {
    if password.len() > 1024 || password.chars().count() < 8 {
        return Err(err("SYNC_PASSWORD"));
    }
    Ok(())
}

impl SyncStore {
    pub fn export_archive(&self, password: &str) -> Result<ArchiveExport> {
        validate_password(password)?;
        let _operation = self.lock_operation()?;
        self.check_blocked()?;
        let items: Vec<_> = self
            .lock_state()?
            .items
            .iter()
            .filter(|item| item.enabled)
            .cloned()
            .collect();
        let mut result = ArchiveResult::default();
        let mut available = Vec::new();
        let mut total = 0u64;
        for item in &items {
            match self.capture_item(item) {
                Ok(snapshot) => match snapshot.data {
                    Some(mut data) => {
                        total += data.content.len() as u64;
                        if total > MAX_BUNDLE_BYTES {
                            return Err(err("SYNC_FILE_TOO_LARGE"));
                        }
                        data.path = None;
                        available.push(data);
                    }
                    None => result.skipped_count += 1,
                },
                Err(error) => result.issues.push(item_issue(item, error.code)),
            }
        }
        result.item_count = available.len();
        let encrypted = bundle::encode_bundle(password, available)?;
        let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
        archive
            .start_file(
                SYNC_REMOTE_PATH,
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .map_err(|_| err("SYNC_ARCHIVE"))?;
        archive
            .write_all(encrypted.as_bytes())
            .map_err(|_| err("SYNC_ARCHIVE"))?;
        let archive = archive
            .finish()
            .map_err(|_| err("SYNC_ARCHIVE"))?
            .into_inner();
        if archive.len() > MAX_ARCHIVE_BYTES {
            return Err(err("SYNC_FILE_TOO_LARGE"));
        }
        Ok(ArchiveExport { archive, result })
    }

    pub fn import_archive(&self, bytes: &[u8], password: &str) -> Result<ArchiveResult> {
        if bytes.len() > MAX_ARCHIVE_BYTES {
            return Err(err("SYNC_FILE_TOO_LARGE"));
        }
        validate_password(password)?;
        let encrypted = archive_bundle(bytes)?;
        let incoming = bundle::decode_bundle(password, &encrypted)?;
        let _operation = self.lock_operation()?;
        self.check_blocked()?;
        let items: Vec<_> = self
            .lock_state()?
            .items
            .iter()
            .filter(|item| item.enabled)
            .cloned()
            .collect();
        let mut matches = Vec::new();
        let mut matched_ids = std::collections::HashSet::new();
        for item in &items {
            if let Some(selected) = incoming.get(&item.id) {
                if selected.kind != item.kind {
                    return Err(err("SYNC_BUNDLE"));
                }
                matches.push((item, selected));
                matched_ids.insert(selected.id.as_str());
            } else if item.kind == SyncKind::File {
                if items
                    .iter()
                    .filter(|local| local.kind == SyncKind::File && local.label == item.label)
                    .count()
                    != 1
                {
                    continue;
                }
                let mut candidates = incoming.values().filter(|selected| {
                    selected.kind == SyncKind::File
                        && selected.label == item.label
                        && !matched_ids.contains(selected.id.as_str())
                });
                if let Some(selected) = candidates.next() {
                    if candidates.next().is_none() {
                        matches.push((item, selected));
                        matched_ids.insert(selected.id.as_str());
                    }
                }
            }
        }
        let mut result = ArchiveResult {
            skipped_count: incoming.len() - matches.len(),
            ..Default::default()
        };
        for (item, selected) in matches {
            let apply: Result<bool> = (|| {
                let snapshot = self.capture_item(item)?;
                if let Some(local) = &snapshot.data {
                    if local.content == selected.content {
                        return Ok(false);
                    }
                    if bundle::timestamp(&local.updated_at)?
                        >= bundle::timestamp(&selected.updated_at)?
                    {
                        return Ok(false);
                    }
                }
                self.apply_remote(&snapshot, selected)?;
                Ok(true)
            })();
            match apply {
                Ok(true) => {
                    result.item_count += 1;
                    result.ai_config_updated |= item.kind == SyncKind::AiConfig;
                }
                Ok(false) => result.skipped_count += 1,
                Err(error) => result.issues.push(item_issue(item, error.code)),
            }
        }
        Ok(result)
    }
}

fn archive_bundle(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(|_| err("SYNC_ARCHIVE"))?;
    if archive.len() == 0 || archive.len() > 10_000 {
        return Err(err("SYNC_ARCHIVE"));
    }
    let mut selected = None;
    let mut total = 0u64;
    for index in 0..archive.len() {
        let entry = archive
            .by_index_raw(index)
            .map_err(|_| err("SYNC_ARCHIVE"))?;
        total = total.saturating_add(entry.size());
        if total > MAX_ARCHIVE_BYTES as u64 {
            return Err(err("SYNC_FILE_TOO_LARGE"));
        }
        if entry.is_dir() {
            continue;
        }
        let name = entry.name();
        let nested = name.strip_suffix(SYNC_REMOTE_PATH).is_some_and(|prefix| {
            if prefix.is_empty() {
                return true;
            }
            if !prefix.ends_with('/') {
                return false;
            }
            let root = prefix.trim_end_matches('/');
            !root.is_empty()
                && root.split('/').count() == 1
                && !root.starts_with('.')
                && !root.contains([':', '\\'])
                && !root.chars().any(char::is_control)
        });
        if name == SYNC_REMOTE_PATH || nested {
            if selected.replace(index).is_some()
                || !entry.is_file()
                || entry
                    .unix_mode()
                    .is_some_and(|mode| !matches!(mode & 0o170000, 0 | 0o100000))
            {
                return Err(err("SYNC_ARCHIVE"));
            }
            if entry.size() > MAX_BUNDLE_BYTES * 2 {
                return Err(err("SYNC_FILE_TOO_LARGE"));
            }
        }
    }
    let selected = selected.ok_or_else(|| err("SYNC_ARCHIVE"))?;
    let entry = archive
        .by_index(selected)
        .map_err(|_| err("SYNC_ARCHIVE"))?;
    let mut content = Vec::with_capacity(entry.size() as usize);
    entry
        .take(MAX_BUNDLE_BYTES * 2 + 1)
        .read_to_end(&mut content)
        .map_err(|_| err("SYNC_ARCHIVE"))?;
    if content.len() as u64 > MAX_BUNDLE_BYTES * 2 {
        return Err(err("SYNC_FILE_TOO_LARGE"));
    }
    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SaveRequest;
    use std::sync::Arc;

    const LOCAL_UPDATED_AT: &str = "2026-01-01T00:00:00+00:00";
    const ARCHIVE_UPDATED_AT: &str = "2026-01-02T00:00:00+00:00";

    struct Secrets;
    impl SyncSecrets for Secrets {
        fn get(&self, _: &str) -> Result<Option<String>> {
            Ok(None)
        }
        fn set(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
    }
    struct Vault;
    impl crate::Vault for Vault {
        fn get_key(&self) -> Result<Option<crate::SecretKey>> {
            Ok(None)
        }
        fn create_key(&self) -> Result<crate::SecretKey> {
            panic!("archive test must not create a vault key")
        }
    }

    fn setup() -> (tempfile::TempDir, SyncStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::Store::new(
            dir.path().join("ai.yml"),
            Arc::new(Vault),
        ));
        store
            .save(SaveRequest {
                base_url: "https://example.com/v1".into(),
                model: "test".into(),
                api_key: Some("synthetic-key".into()),
                encrypt: false,
                expected_revision: "missing".into(),
            })
            .unwrap();
        set_modified(
            &store.path,
            bundle::timestamp(LOCAL_UPDATED_AT).unwrap().into(),
        )
        .unwrap();
        let sync = SyncStore::new(dir.path().join("sync.json"), store, Arc::new(Secrets));
        (dir, sync)
    }

    fn github_zip(sync: &SyncStore, extra: Vec<bundle::BundleItem>, nested: bool) -> Vec<u8> {
        let mut items = Vec::new();
        for local in sync.view().items.iter().filter(|item| item.enabled) {
            let Some(mut snapshot) = sync.capture_item(local).unwrap().data else {
                continue;
            };
            snapshot.path = None;
            snapshot.updated_at = ARCHIVE_UPDATED_AT.into();
            let decoded = STANDARD.decode(snapshot.content.as_bytes()).unwrap();
            let content = match snapshot.kind {
                SyncKind::AiConfig => String::from_utf8(decoded)
                    .unwrap()
                    .replace("model: test", "model: imported")
                    .into_bytes(),
                SyncKind::File => String::from_utf8(decoded)
                    .unwrap()
                    .replace("local", "remote")
                    .into_bytes(),
                SyncKind::Application => decoded,
            };
            snapshot.content = Zeroizing::new(STANDARD.encode(content));
            items.push(snapshot);
        }
        items.extend(extra);
        let encrypted = bundle::encode_bundle("test-password", items).unwrap();
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let sync_path = if nested {
            "config-main/.ai-config-manager/sync.enc"
        } else {
            SYNC_REMOTE_PATH
        };
        writer
            .start_file(sync_path, SimpleFileOptions::default())
            .unwrap();
        writer.write_all(encrypted.as_bytes()).unwrap();
        writer
            .start_file("config-main/README.md", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"ordinary repository file").unwrap();
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn zip_export_is_encrypted_and_imports_github_repository_layout_without_paths() {
        let (_dir, sync) = setup();
        let exported = sync.export_archive("test-password").unwrap();
        assert_eq!(exported.result.item_count, 1);
        let mut archive = ZipArchive::new(Cursor::new(&exported.archive)).unwrap();
        assert_eq!(archive.by_index(0).unwrap().name(), SYNC_REMOTE_PATH);
        let mut encrypted = String::new();
        archive
            .by_index(0)
            .unwrap()
            .read_to_string(&mut encrypted)
            .unwrap();
        assert!(!encrypted.contains("synthetic-key"));
        let zip = github_zip(&sync, vec![], true);
        let result = sync.import_archive(&zip, "test-password").unwrap();
        assert_eq!(result.item_count, 1);
        assert_eq!(result.skipped_count, 0);
        assert_eq!(sync.store.load().unwrap().model, "imported");
        assert_eq!(
            sync.capture_item(&sync.view().items[0])
                .unwrap()
                .data
                .unwrap()
                .updated_at,
            ARCHIVE_UPDATED_AT
        );
    }

    #[test]
    fn zip_import_accepts_repository_root_and_skips_unregistered_and_disabled_items() {
        let (dir, sync) = setup();
        let file = dir.path().join("preferences.json");
        fs::write(&file, b"local").unwrap();
        set_modified(&file, bundle::timestamp(LOCAL_UPDATED_AT).unwrap().into()).unwrap();
        sync.add_item(
            Some("Portable preferences".into()),
            file.to_str().unwrap(),
            true,
        )
        .unwrap();
        sync.register_application(ApplicationRegistration {
            app_id: "disabled".into(),
            app_name: "Disabled app".into(),
            config_id: "settings".into(),
            label: "Disabled settings".into(),
            enabled: true,
            sync_interface: SyncInterface {
                socket_path: sync
                    .path
                    .with_file_name("offline.sock")
                    .to_string_lossy()
                    .into_owned(),
                path: "/config".into(),
            },
        })
        .unwrap();
        sync.set_item_enabled("app:disabled:settings", false)
            .unwrap();
        let extra = ["unregistered", "disabled"]
            .map(|app| bundle::BundleItem {
                id: format!("app:{app}:settings"),
                label: format!("{app} settings"),
                kind: SyncKind::Application,
                path: None,
                updated_at: ARCHIVE_UPDATED_AT.into(),
                content: Zeroizing::new(STANDARD.encode("{}")),
            })
            .to_vec();
        let bytes = github_zip(&sync, extra, false);
        let result = sync.import_archive(&bytes, "test-password").unwrap();
        assert_eq!(result.item_count, 2);
        assert_eq!(result.skipped_count, 2);
        assert_eq!(fs::read(file).unwrap(), b"remote");
    }

    #[test]
    fn invalid_password_duplicate_snapshot_and_traversal_are_rejected_without_changes() {
        let (_dir, sync) = setup();
        let before = sync.store.load().unwrap().revision;
        let zip = github_zip(&sync, vec![], true);
        assert_eq!(
            sync.import_archive(&zip, "bad-password").unwrap_err().code,
            "SYNC_DECRYPT"
        );
        let mut traversal = ZipWriter::new(Cursor::new(Vec::new()));
        traversal
            .start_file(
                "../escape/.ai-config-manager/sync.enc",
                SimpleFileOptions::default(),
            )
            .unwrap();
        traversal.write_all(b"x").unwrap();
        assert_eq!(
            archive_bundle(&traversal.finish().unwrap().into_inner())
                .unwrap_err()
                .code,
            "SYNC_ARCHIVE"
        );
        let mut duplicate = ZipWriter::new(Cursor::new(Vec::new()));
        duplicate
            .start_file(SYNC_REMOTE_PATH, SimpleFileOptions::default())
            .unwrap();
        duplicate.write_all(b"first").unwrap();
        duplicate
            .start_file(
                "config/.ai-config-manager/sync.enc",
                SimpleFileOptions::default(),
            )
            .unwrap();
        duplicate.write_all(b"second").unwrap();
        assert_eq!(
            archive_bundle(&duplicate.finish().unwrap().into_inner())
                .unwrap_err()
                .code,
            "SYNC_ARCHIVE"
        );
        assert_eq!(sync.store.load().unwrap().revision, before);
    }
}
