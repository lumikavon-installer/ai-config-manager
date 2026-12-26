use super::*;

pub const DEFAULT_CHAT_MODEL_ID: &str = "default";
const CATALOG: &str = "chat_models";
const ACTIVE_ID: &str = "default_chat_model";
const METADATA: &str = "x-ai-config-manager";

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ChatModelPricing {
    Free,
    #[default]
    Paid,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ChatModelSize {
    #[default]
    Large,
    Small,
}

#[derive(Clone, Debug, Serialize)]
pub struct ChatModelView {
    pub id: String,
    pub base_url: String,
    pub model: String,
    pub pricing: ChatModelPricing,
    pub size: ChatModelSize,
    pub has_api_key: bool,
    pub encrypted: bool,
    pub is_default: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct ChatModelList {
    pub revision: String,
    pub models: Vec<ChatModelView>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveChatModelRequest {
    pub id: String,
    pub base_url: String,
    pub model: String,
    pub pricing: ChatModelPricing,
    pub size: ChatModelSize,
    pub api_key: Option<String>,
    pub revision: String,
    #[serde(default = "default_true")]
    pub encrypt: bool,
}

impl std::fmt::Debug for SaveChatModelRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SaveChatModelRequest")
            .field("id", &self.id)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

impl Drop for SaveChatModelRequest {
    fn drop(&mut self) {
        self.api_key.zeroize();
    }
}

pub(super) fn valid_id(id: &str) -> bool {
    id.len() <= 64
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(super) fn default_id(doc: &Value) -> &str {
    doc.get("ai")
        .and_then(|ai| ai.get(ACTIVE_ID))
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_CHAT_MODEL_ID)
}

pub(super) fn default_requires_key(doc: &Value) -> bool {
    default_id(doc) == DEFAULT_CHAT_MODEL_ID
}

fn catalog(doc: &Value) -> Option<&Mapping> {
    doc.get("ai")?.get(CATALOG)?.as_mapping()
}

pub(super) fn chat_block<'a>(doc: &'a Value, id: &str) -> Option<&'a Mapping> {
    if id == default_id(doc) {
        doc.get("ai")?.get("openai")?.as_mapping()
    } else {
        catalog(doc)?.get(id)?.as_mapping()
    }
}

pub(super) fn additional_ids(doc: &Value) -> impl Iterator<Item = &str> {
    catalog(doc)
        .into_iter()
        .flat_map(Mapping::keys)
        .filter_map(Value::as_str)
}

pub(super) fn check_chat_models(doc: &Value) -> Result<()> {
    let Some(ai) = doc.get("ai") else {
        return Ok(());
    };
    let active_id = default_id(doc);
    if ai
        .get(ACTIVE_ID)
        .is_some_and(|marker| !marker.as_str().is_some_and(valid_id) || ai.get("openai").is_none())
    {
        return Err(err("INVALID_CONFIG"));
    }
    if let Some(active) = chat_block(doc, active_id) {
        check_metadata(active)?;
    }
    if let Some(value) = ai.get(CATALOG) {
        for (id, value) in value.as_mapping().ok_or_else(|| err("INVALID_CONFIG"))? {
            if !id
                .as_str()
                .is_some_and(|id| valid_id(id) && id != active_id)
            {
                return Err(err("INVALID_CONFIG"));
            }
            let block = value.as_mapping().ok_or_else(|| err("INVALID_CONFIG"))?;
            check_endpoint_fields(block)?;
            check_metadata(block)?;
        }
    }
    Ok(())
}

pub(super) fn metadata(block: &Mapping) -> Option<&Mapping> {
    block.get(METADATA)?.as_mapping()
}

fn check_metadata(block: &Mapping) -> Result<()> {
    let Some(value) = block.get(METADATA) else {
        return Ok(());
    };
    let fields = value.as_mapping().ok_or_else(|| err("INVALID_CONFIG"))?;
    if fields
        .get("pricing")
        .is_some_and(|value| !matches!(value.as_str(), Some("free" | "paid")))
        || fields
            .get("size")
            .is_some_and(|value| !matches!(value.as_str(), Some("large" | "small")))
    {
        return Err(err("INVALID_CONFIG"));
    }
    Ok(())
}

pub(super) fn validate_additional_models(doc: &Value) -> Result<bool> {
    let Some(models) = catalog(doc) else {
        return Ok(false);
    };
    for (id, block) in models {
        validate_block(
            block.as_mapping().ok_or_else(|| err("INVALID_CONFIG"))?,
            id.as_str() == Some(DEFAULT_CHAT_MODEL_ID),
        )?;
    }
    Ok(!models.is_empty())
}

fn list(doc: &Value, revision: String) -> ChatModelList {
    let active_id = default_id(doc);
    let mut models: Vec<_> = std::iter::once(active_id)
        .chain(additional_ids(doc))
        .map(|id| {
            let block = chat_block(doc, id);
            let key = block_field(block, "api_key");
            let fields = block.and_then(metadata);
            ChatModelView {
                id: id.into(),
                base_url: block_field(block, "base_url").into(),
                model: block_field(block, "model").into(),
                pricing: match block_field(fields, "pricing") {
                    "free" => ChatModelPricing::Free,
                    _ => ChatModelPricing::Paid,
                },
                size: match block_field(fields, "size") {
                    "small" => ChatModelSize::Small,
                    _ => ChatModelSize::Large,
                },
                has_api_key: !key.is_empty(),
                encrypted: key.starts_with("ENC("),
                is_default: id == active_id,
            }
        })
        .collect();
    models[1..].sort_unstable_by(|left, right| left.id.cmp(&right.id));
    ChatModelList { revision, models }
}

fn check_id(id: &str) -> Result<()> {
    if valid_id(id) {
        Ok(())
    } else {
        Err(err("INVALID_ARGUMENT"))
    }
}

fn activate(doc: &mut Value, id: &str) -> Result<FieldDiff> {
    let previous = default_id(doc).to_owned();
    let ai = ai_mut(doc)?;
    let selected = block_mut(ai, CATALOG)?
        .remove(id)
        .ok_or_else(|| err("CHAT_MODEL_NOT_FOUND"))?;
    if let Some(old) = ai.insert("openai".into(), selected) {
        block_mut(ai, CATALOG)?.insert(previous.as_str().into(), old);
    } else if ai
        .get(CATALOG)
        .and_then(Value::as_mapping)
        .is_some_and(Mapping::is_empty)
    {
        ai.remove(CATALOG);
    }
    if id == DEFAULT_CHAT_MODEL_ID {
        ai.remove(ACTIVE_ID);
    } else {
        ai.insert(ACTIVE_ID.into(), id.into());
    }
    Ok(default_diff(&previous, id))
}

impl Store {
    pub fn chat_models(&self) -> Result<ChatModelList> {
        let _lock = self.lock()?;
        let (doc, revision, _) = self.document()?;
        Ok(list(&doc, revision))
    }

    /// Read the selected stable chat ID in a single validated snapshot.
    pub fn with_chat_model<T>(&self, id: &str, f: impl FnOnce(&ConfigSnapshot) -> T) -> Result<T> {
        check_id(id)?;
        let lock = self.lock()?;
        let (doc, _, _) = self.document()?;
        let block = chat_block(&doc, id).ok_or_else(|| err("CHAT_MODEL_NOT_FOUND"))?;
        let snapshot = self.endpoint_snapshot(
            Some(block),
            EndpointKind::Openai,
            id == DEFAULT_CHAT_MODEL_ID,
        )?;
        drop(doc);
        drop(lock);
        Ok(f(&snapshot))
    }

    pub fn save_chat_model(
        &self,
        mut request: SaveChatModelRequest,
        source: &str,
    ) -> Result<ChatModelList> {
        self.edit_chat_models(&request.revision, source, |doc| {
            let id = request.id.as_str();
            check_id(id)?;
            let active = id == default_id(doc);
            let key_changed = request.api_key.is_some();
            let before = chat_block(doc, id).map(|block| Document(Value::Mapping(block.clone())));
            let previous = before.as_deref().and_then(Value::as_mapping);
            let stored_key = block_field(previous, "api_key");
            let secret = match request.api_key.take() {
                Some(key) => Secret(key),
                None => self.decrypt(stored_key)?,
            };
            validate(
                &request.base_url,
                &request.model,
                &secret.0,
                id == DEFAULT_CHAT_MODEL_ID,
            )?;
            let key = self.store_key(secret, request.encrypt)?;
            let ai = ai_mut(doc)?;
            let first_named = !active && !ai.contains_key("openai");
            let block = if active {
                block_mut(ai, "openai")?
            } else {
                block_mut(block_mut(ai, CATALOG)?, id)?
            };
            set_block_fields(block, &request.base_url, &request.model, key);
            let fields = block_mut(block, METADATA)?;
            fields.insert(
                "pricing".into(),
                match request.pricing {
                    ChatModelPricing::Free => "free",
                    ChatModelPricing::Paid => "paid",
                }
                .into(),
            );
            fields.insert(
                "size".into(),
                match request.size {
                    ChatModelSize::Large => "large",
                    ChatModelSize::Small => "small",
                }
                .into(),
            );
            let mut diff = Vec::new();
            chat_block_diff(&mut diff, id, previous, Some(block), key_changed, true);
            if first_named {
                diff.push(activate(doc, id)?);
            }
            Ok(Some(diff))
        })
    }

    pub fn remove_chat_model(
        &self,
        id: &str,
        revision: &str,
        source: &str,
    ) -> Result<ChatModelList> {
        self.edit_chat_models(revision, source, |doc| {
            check_id(id)?;
            if id == default_id(doc) {
                return Err(err("CHAT_MODEL_DEFAULT"));
            }
            let ai = ai_mut(doc)?;
            let models = block_mut(ai, CATALOG)?;
            let removed = Document(
                models
                    .remove(id)
                    .ok_or_else(|| err("CHAT_MODEL_NOT_FOUND"))?,
            );
            if models.is_empty() {
                ai.remove(CATALOG);
            }
            let mut diff = Vec::new();
            chat_block_diff(&mut diff, id, removed.as_mapping(), None, false, true);
            Ok(Some(diff))
        })
    }

    pub fn set_default_chat_model(
        &self,
        id: &str,
        revision: &str,
        source: &str,
    ) -> Result<ChatModelList> {
        self.edit_chat_models(revision, source, |doc| {
            check_id(id)?;
            if chat_block(doc, id).is_none() {
                return Err(err("CHAT_MODEL_NOT_FOUND"));
            }
            if id == default_id(doc) {
                return Ok(None);
            }
            Ok(Some(vec![activate(doc, id)?]))
        })
    }

    fn edit_chat_models(
        &self,
        revision: &str,
        source: &str,
        edit: impl FnOnce(&mut Document) -> Result<Option<Vec<FieldDiff>>>,
    ) -> Result<ChatModelList> {
        check_source(source)?;
        let _lock = self.lock()?;
        let mut doc = self.document_for_edit(revision)?;
        let Some(diff) = edit(&mut doc)? else {
            return Ok(list(&doc, revision.into()));
        };
        let revision = self.commit_document(&doc, revision, source, diff, None)?;
        let _ = self.mark_dirty();
        Ok(list(&doc, revision))
    }
}

#[cfg(test)]
#[path = "../tests/chat_models/core.rs"]
mod tests;
