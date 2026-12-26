use super::*;
use crate::chat_models::{
    additional_ids, chat_block, default_id, metadata, valid_id, DEFAULT_CHAT_MODEL_ID,
};
use std::collections::BTreeSet;

const FIELDS: [&str; 5] = ["api_key", "base_url", "model", "encrypted", "configured"];
const METADATA_FIELDS: [&str; 2] = ["pricing", "size"];
const MAX_DIFFS: usize = 20;

fn valid_field(field: &str) -> Option<&str> {
    if FIELDS.contains(&field) || matches!(field, "default_chat_model" | "chat_models") {
        return Some(field);
    }
    if let Some(rest) = field.strip_prefix("chat_models.") {
        let (id, name) = rest.split_once('.')?;
        return (valid_id(id) && (FIELDS.contains(&name) || METADATA_FIELDS.contains(&name)))
            .then_some(name);
    }
    let (kind, name) = field.split_once('.')?;
    EndpointKind::ALL
        .iter()
        .any(|value| value.key() == kind)
        .then(|| FIELDS.contains(&name).then_some(name))
        .flatten()
}
pub(super) fn validate_history(h: &[HistoryEntry]) -> Result<()> {
    if h.len() > 10 {
        return Err(err("HISTORY_CORRUPT"));
    }
    for e in h {
        if e.id.len() != 32
            || !e.id.bytes().all(|b| b.is_ascii_hexdigit())
            || e.sha256.len() != 64
            || !e.sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || chrono::DateTime::parse_from_rfc3339(&e.timestamp).is_err()
            || !matches!(e.source.as_str(), "desktop" | "cli" | "skill" | "test")
            || e.diff.len() > MAX_DIFFS
        {
            return Err(err("HISTORY_CORRUPT"));
        }
        for d in &e.diff {
            let Some(name) = valid_field(&d.field) else {
                return Err(err("HISTORY_CORRUPT"));
            };
            if d.before.len() > 8192 || d.after.len() > 8192 {
                return Err(err("HISTORY_CORRUPT"));
            }
            if name == "api_key"
                && (!matches!(d.before.as_str(), "[REDACTED]" | "[EMPTY]")
                    || !matches!(d.after.as_str(), "[REDACTED]" | "[EMPTY]"))
            {
                return Err(err("HISTORY_CORRUPT"));
            }
            if name == "default_chat_model" && (!valid_id(&d.before) || !valid_id(&d.after)) {
                return Err(err("HISTORY_CORRUPT"));
            }
            if name == "chat_models"
                && (!d.before.is_empty()
                    || d.after.parse::<usize>().map_or(true, |count| count == 0))
            {
                return Err(err("HISTORY_CORRUPT"));
            }
        }
    }
    Ok(())
}

fn field_diff(name: String, before: &str, after: &str) -> FieldDiff {
    let bounded_value = |value: &str| {
        if value.len() > 8192 {
            "[VALUE EXCEEDS LIMIT]".into()
        } else {
            value.into()
        }
    };
    FieldDiff {
        field: name,
        before: bounded_value(before),
        after: bounded_value(after),
    }
}

fn block_diff(
    diff: &mut Vec<FieldDiff>,
    before: Option<&Mapping>,
    after: Option<&Mapping>,
    name: impl Fn(&str) -> String,
    key_changed: bool,
    include_encryption: bool,
    include_metadata: bool,
) {
    if before.is_some() != after.is_some() {
        diff.push(field_diff(
            name("configured"),
            present(before.is_some()),
            present(after.is_some()),
        ));
    }
    for field in ["base_url", "model"] {
        let (previous, current) = (block_field(before, field), block_field(after, field));
        if previous != current {
            diff.push(field_diff(name(field), previous, current));
        }
    }
    if include_metadata {
        for (field, default) in [("pricing", "paid"), ("size", "large")] {
            let metadata_value = |block: Option<&Mapping>| {
                block
                    .map(|block| {
                        metadata(block)
                            .and_then(|fields| fields.get(field))
                            .and_then(Value::as_str)
                            .unwrap_or(default)
                            .to_owned()
                    })
                    .unwrap_or_default()
            };
            let (previous, current) = (metadata_value(before), metadata_value(after));
            if previous != current {
                diff.push(field_diff(name(field), &previous, &current));
            }
        }
    }
    let (previous_key, current_key) = (
        block_field(before, "api_key"),
        block_field(after, "api_key"),
    );
    if key_changed || previous_key.is_empty() != current_key.is_empty() {
        let redacted = |key: &str| {
            if key.is_empty() {
                "[EMPTY]"
            } else {
                "[REDACTED]"
            }
        };
        diff.push(field_diff(
            name("api_key"),
            redacted(previous_key),
            redacted(current_key),
        ));
    }
    let (was_encrypted, is_encrypted) = (
        previous_key.starts_with("ENC("),
        current_key.starts_with("ENC("),
    );
    if include_encryption && was_encrypted != is_encrypted {
        diff.push(field_diff(
            name("encrypted"),
            present(was_encrypted),
            present(is_encrypted),
        ));
    }
}

fn present(value: bool) -> &'static str {
    if value {
        "true"
    } else {
        "false"
    }
}

pub(super) fn endpoint_diff(
    diff: &mut Vec<FieldDiff>,
    kind: EndpointKind,
    before: Option<&Mapping>,
    after: Option<&Mapping>,
    key_changed: bool,
    include_encryption: bool,
) {
    let name = |field: &str| {
        if kind == EndpointKind::Openai {
            field.into()
        } else {
            format!("{}.{field}", kind.key())
        }
    };
    block_diff(
        diff,
        before,
        after,
        name,
        key_changed,
        include_encryption,
        false,
    );
}

pub(super) fn chat_block_diff(
    diff: &mut Vec<FieldDiff>,
    id: &str,
    before: Option<&Mapping>,
    after: Option<&Mapping>,
    key_changed: bool,
    include_encryption: bool,
) {
    let name = |field: &str| format!("chat_models.{id}.{field}");
    block_diff(
        diff,
        before,
        after,
        name,
        key_changed,
        include_encryption,
        true,
    );
}

pub(super) fn default_diff(before: &str, after: &str) -> FieldDiff {
    field_diff("default_chat_model".into(), before, after)
}

/// Compare the portable model records by their stable IDs. A default switch
/// changes the marker even when both blocks have identical field values.
pub(super) fn import_diff(old: &Value, new: &Value) -> Result<Vec<FieldDiff>> {
    let mut diff = Vec::new();
    let (previous_id, current_id) = (default_id(old), default_id(new));
    if previous_id != current_id {
        diff.push(default_diff(previous_id, current_id));
    }
    let ids = BTreeSet::from_iter(
        [previous_id, current_id]
            .into_iter()
            .chain(additional_ids(old))
            .chain(additional_ids(new)),
    );
    for kind in EndpointKind::ALL
        .into_iter()
        .filter(|kind| *kind != EndpointKind::Openai)
    {
        let (before, after) = (endpoint(old, kind)?, endpoint(new, kind)?);
        let key_changed = block_field(before, "api_key") != block_field(after, "api_key");
        endpoint_diff(&mut diff, kind, before, after, key_changed, false);
    }
    for id in ids {
        let (before, after) = (chat_block(old, id), chat_block(new, id));
        let key_changed = block_field(before, "api_key") != block_field(after, "api_key");
        if id == DEFAULT_CHAT_MODEL_ID
            && previous_id == id
            && current_id == id
            && [before, after]
                .into_iter()
                .flatten()
                .all(|block| metadata(block).is_none())
        {
            endpoint_diff(
                &mut diff,
                EndpointKind::Openai,
                before,
                after,
                key_changed,
                false,
            );
        } else {
            chat_block_diff(&mut diff, id, before, after, key_changed, false);
        }
    }
    if diff.len() > MAX_DIFFS {
        let omitted = diff.len() - (MAX_DIFFS - 1);
        diff.truncate(MAX_DIFFS - 1);
        diff.push(field_diff("chat_models".into(), "", &omitted.to_string()));
    }
    Ok(diff)
}
