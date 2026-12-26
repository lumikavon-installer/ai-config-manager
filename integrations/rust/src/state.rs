use crate::{canonical, err, platform, ConfigAdapter, Result, Sensitive};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

pub(crate) const EPOCH: &str = "1970-01-01T00:00:00Z";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stamp {
    sha256: String,
    updated_at: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata {
    current: Stamp,
    pending: Option<Stamp>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    exact_import: bool,
    // Only a local edit needs notification. A non-epoch stamp can equally
    // represent an import or an edit the manager already has on its schedule.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unreported_edit: bool,
}

pub(crate) struct State {
    path: PathBuf,
    metadata: Metadata,
    dirty: bool,
}

fn export(adapter: &dyn ConfigAdapter) -> Result<(Sensitive, Option<DateTime<Utc>>)> {
    let (value, time) = adapter
        .read_versioned()
        .map_err(|code| crate::adapter_error(&code))?;
    Ok((Sensitive(value), time.map(DateTime::<Utc>::from)))
}

impl State {
    pub(crate) fn load(path: &Path, adapter: &dyn ConfigAdapter) -> Result<Self> {
        let (value, saved_time) = export(adapter)?;
        let sha256 = crate::digest(&value.0)?;
        let bytes = platform::read(path, 4096)?;
        let first_use = bytes.is_none();
        let metadata: Metadata = match bytes {
            Some(bytes) => serde_json::from_slice(&bytes).map_err(|_| err("SYNC_CONFIG"))?,
            None => {
                let modified = saved_time.map(|time| time.min(Utc::now()));
                Metadata {
                    current: Stamp {
                        sha256: sha256.clone(),
                        updated_at: modified.map_or_else(|| EPOCH.into(), |time| time.to_rfc3339()),
                    },
                    pending: None,
                    exact_import: false,
                    unreported_edit: modified
                        .is_some_and(|time| time > DateTime::<Utc>::UNIX_EPOCH),
                }
            }
        };
        for stamp in std::iter::once(&metadata.current).chain(metadata.pending.iter()) {
            if !valid_digest(&stamp.sha256) || !valid_time(&stamp.updated_at) {
                return Err(err("SYNC_CONFIG"));
            }
        }
        let mut state = Self {
            path: path.into(),
            metadata,
            dirty: first_use,
        };
        state.observe(
            &sha256,
            || Ok(saved_time.filter(|time| *time <= Utc::now())),
        )?;
        Ok(state)
    }

    fn persist(&mut self) -> Result<()> {
        if self.dirty {
            let bytes = serde_json::to_vec(&self.metadata).map_err(|_| err("SYNC_CONFIG"))?;
            platform::atomic_write(&self.path, &bytes)?;
            self.dirty = false;
        }
        Ok(())
    }

    fn observe(
        &mut self,
        sha256: &str,
        modified_at: impl FnOnce() -> Result<Option<DateTime<Utc>>>,
    ) -> Result<()> {
        if let Some(pending) = self.metadata.pending.take() {
            let exact = std::mem::take(&mut self.metadata.exact_import);
            if sha256 == pending.sha256 || (!exact && sha256 != self.metadata.current.sha256) {
                self.metadata.unreported_edit = false;
                self.metadata.current = Stamp {
                    sha256: sha256.into(),
                    updated_at: pending.updated_at,
                };
            } else if sha256 != self.metadata.current.sha256
                && instant(&pending.updated_at)? > instant(&self.metadata.current.updated_at)?
            {
                // A different edit may have committed after the import.
                self.metadata.current.updated_at = pending.updated_at;
            }
            self.dirty = true;
        }
        if sha256 != self.metadata.current.sha256 {
            let next = instant(&self.metadata.current.updated_at)?
                .checked_add_signed(chrono::Duration::nanoseconds(1))
                .ok_or_else(|| err("SYNC_CONFIG"))?;
            self.metadata.current = Stamp {
                sha256: sha256.into(),
                updated_at: modified_at()?
                    .map_or(next, |time| time.max(next))
                    .to_rfc3339(),
            };
            self.metadata.unreported_edit = true;
            self.dirty = true;
        }
        self.persist()
    }

    pub(crate) fn updated_at(&self) -> &str {
        &self.metadata.current.updated_at
    }

    pub(crate) fn unreported_edit(&self) -> bool {
        self.metadata.unreported_edit
    }

    pub(crate) fn acknowledge(&mut self) -> Result<()> {
        self.metadata.unreported_edit = false;
        self.dirty = true;
        self.persist()
    }

    pub(crate) fn snapshot(
        &mut self,
        adapter: &dyn ConfigAdapter,
    ) -> Result<(Zeroizing<Vec<u8>>, String)> {
        let (value, saved_time) = export(adapter)?;
        let bytes = canonical(&value.0)?;
        self.observe(&crate::hash(&bytes), || {
            // A delayed observation must not move a known save past a newer remote edit.
            let now = Utc::now();
            Ok(Some(saved_time.unwrap_or(now).min(now)))
        })?;
        Ok((bytes, self.metadata.current.updated_at.clone()))
    }

    pub(crate) fn apply(
        &mut self,
        adapter: &dyn ConfigAdapter,
        value: serde_json::Value,
        expected: &str,
        timestamp: &str,
    ) -> Result<()> {
        let mut value = Sensitive(value);
        if !valid_digest(expected) || !valid_time(timestamp) {
            return Err(err("SYNC_CONFIG"));
        }
        let (current, current_time) = self.snapshot(adapter)?;
        if crate::hash(&current) != expected || instant(timestamp)? < instant(&current_time)? {
            return Err(err("SYNC_LOCAL_CHANGED"));
        }
        let imported_digest = adapter
            .imported_digest(&value.0)
            .map_err(|code| crate::adapter_error(&code))?;
        let exact_import = imported_digest.is_some();
        let incoming = match imported_digest {
            Some(digest) if valid_digest(&digest) => digest,
            Some(_) => return Err(err("SYNC_CONFIG")),
            None => crate::digest(&value.0)?,
        };
        self.metadata.exact_import = exact_import;
        self.metadata.pending = Some(Stamp {
            sha256: incoming,
            updated_at: timestamp.into(),
        });
        self.dirty = true;
        // Never mutate application storage until its recovery stamp is durable.
        self.persist()?;
        if let Err(code) = adapter.apply(std::mem::take(&mut value.0), expected) {
            let code = crate::adapter_error(&code);
            if code == "SYNC_LOCAL_CHANGED" {
                // The adapter's CAS rejection is a definite non-commit.
                self.metadata.pending = None;
                self.metadata.exact_import = false;
                self.dirty = true;
                self.persist()?;
            }
            return Err(code);
        }
        if self.metadata.exact_import {
            self.metadata.current = self.metadata.pending.take().expect("pending import");
            self.metadata.unreported_edit = false;
            self.metadata.exact_import = false;
            self.dirty = true;
            self.persist()?;
        } else {
            // Resolve legacy adapters that may normalize to an unknown digest.
            self.snapshot(adapter)?;
        }
        Ok(())
    }
}

pub(crate) fn valid_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn valid_time(value: &str) -> bool {
    value.len() <= 64 && instant(value).is_ok()
}

pub(crate) fn instant(value: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|time| time.with_timezone(&Utc))
        .map_err(|_| err("SYNC_CONFIG"))
}
