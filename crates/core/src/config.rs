use super::*;

#[derive(Clone)]
pub(super) struct Document(pub(super) Value);

impl std::ops::Deref for Document {
    type Target = Value;

    fn deref(&self) -> &Value {
        &self.0
    }
}

impl std::ops::DerefMut for Document {
    fn deref_mut(&mut self) -> &mut Value {
        &mut self.0
    }
}

impl Drop for Document {
    fn drop(&mut self) {
        wipe_yaml(&mut self.0);
    }
}

pub(super) fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub(super) fn parse(text: &str) -> Result<Document> {
    let mut docs = serde_yaml::Deserializer::from_str(text);
    let first = docs.next().ok_or_else(|| err("INVALID_CONFIG"))?;
    let value = Document(Value::deserialize(first).map_err(|_| err("INVALID_CONFIG"))?);
    if docs.next().is_some() || !value.is_mapping() {
        return Err(err("INVALID_CONFIG"));
    }
    check_document(&value)?;
    Ok(value)
}
pub(super) fn check_document(value: &Value) -> Result<()> {
    check_value(value, 0)?;
    for kind in EndpointKind::ALL {
        if let Some(block) = endpoint(value, kind)? {
            check_endpoint_fields(block)?;
        }
    }
    chat_models::check_chat_models(value)
}
pub(super) fn check_endpoint_fields(block: &Mapping) -> Result<()> {
    if ["base_url", "model", "api_key"]
        .into_iter()
        .any(|name| block.get(name).is_some_and(|value| !value.is_string()))
    {
        return Err(err("INVALID_CONFIG"));
    }
    Ok(())
}
pub(super) fn check_value(v: &Value, depth: usize) -> Result<()> {
    if depth > 64 {
        return Err(err("INVALID_CONFIG"));
    }
    match v {
        Value::Tagged(_) => Err(err("INVALID_CONFIG")),
        Value::Mapping(m) => {
            for (k, v) in m {
                if !k.is_string() {
                    return Err(err("INVALID_CONFIG"));
                }
                check_value(v, depth + 1)?
            }
            Ok(())
        }
        Value::Sequence(s) => {
            for v in s {
                check_value(v, depth + 1)?
            }
            Ok(())
        }
        Value::Number(n) if n.as_f64().is_some_and(|n| !n.is_finite()) => {
            Err(err("INVALID_CONFIG"))
        }
        _ => Ok(()),
    }
}
pub(super) fn endpoint(doc: &Value, kind: EndpointKind) -> Result<Option<&Mapping>> {
    let root = doc.as_mapping().ok_or_else(|| err("INVALID_CONFIG"))?;
    let Some(ai) = root.get(Value::String("ai".into())) else {
        return Ok(None);
    };
    let ai = ai.as_mapping().ok_or_else(|| err("INVALID_CONFIG"))?;
    let Some(block) = ai.get(Value::String(kind.key().into())) else {
        return Ok(None);
    };
    Ok(Some(
        block.as_mapping().ok_or_else(|| err("INVALID_CONFIG"))?,
    ))
}
pub(super) fn field_in<'a>(doc: &'a Value, kind: EndpointKind, name: &str) -> Result<&'a str> {
    Ok(block_field(endpoint(doc, kind)?, name))
}
pub(super) fn block_field<'a>(block: Option<&'a Mapping>, name: &str) -> &'a str {
    block
        .and_then(|block| block.get(name))
        .and_then(Value::as_str)
        .unwrap_or_default()
}
pub(super) fn view(
    doc: &Value,
    kind: EndpointKind,
    revision: String,
    exists: bool,
) -> Result<ConfigView> {
    let key = field_in(doc, kind, "api_key")?;
    Ok(ConfigView {
        exists,
        base_url: field_in(doc, kind, "base_url")?.into(),
        model: field_in(doc, kind, "model")?.into(),
        key_present: !key.is_empty(),
        encrypted: key.starts_with("ENC("),
        revision,
        endpoint: kind,
        configured: endpoint(doc, kind)?.is_some(),
    })
}
pub(super) fn validate(url: &str, model: &str, key: &str, requires_key: bool) -> Result<()> {
    if url.len() > 8192 {
        return Err(err("INVALID_URL"));
    }
    let u = url::Url::parse(url).map_err(|_| err("INVALID_URL"))?;
    if !matches!(u.scheme(), "http" | "https")
        || u.host_str().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
        || url.trim() != url
        || url.chars().any(char::is_control)
        || !url.contains("://")
        || url.split_once("://").is_some_and(|(_, rest)| {
            rest.split(['/', '?', '#'])
                .next()
                .is_some_and(|authority| authority.contains('@'))
        })
    {
        return Err(err("INVALID_URL"));
    }
    if model.trim().is_empty() || model.len() > 1024 || model.chars().any(char::is_control) {
        return Err(err("INVALID_MODEL"));
    }
    if (requires_key && key.trim().is_empty())
        || (!key.is_empty() && key.trim().is_empty())
        || key.len() > 65536
        || key.chars().any(char::is_control)
        || key.starts_with("ENC(")
    {
        return Err(err("INVALID_KEY"));
    }
    Ok(())
}
pub(super) fn ai_mut(doc: &mut Value) -> Result<&mut Mapping> {
    let root = doc.as_mapping_mut().ok_or_else(|| err("INVALID_CONFIG"))?;
    root.entry(Value::String("ai".into()))
        .or_insert(Value::Mapping(Mapping::new()))
        .as_mapping_mut()
        .ok_or_else(|| err("INVALID_CONFIG"))
}
pub(super) fn block_mut<'a>(parent: &'a mut Mapping, name: &str) -> Result<&'a mut Mapping> {
    parent
        .entry(Value::String(name.into()))
        .or_insert(Value::Mapping(Mapping::new()))
        .as_mapping_mut()
        .ok_or_else(|| err("INVALID_CONFIG"))
}
pub(super) fn set_block_fields(block: &mut Mapping, url: &str, model: &str, mut key: Secret) {
    if let Some(Value::String(mut previous_key)) =
        block.insert("api_key".into(), Value::String(std::mem::take(&mut key.0)))
    {
        previous_key.zeroize();
    }
    block.insert("base_url".into(), url.into());
    block.insert("model".into(), model.into());
}
pub(super) fn canonical_json(doc: &Value) -> Result<serde_json::Value> {
    fn norm(v: &Value) -> Result<serde_json::Value> {
        match v {
            Value::Mapping(m) => {
                let mut out = serde_json::Map::new();
                let mut entries = m
                    .iter()
                    .map(|(k, v)| Ok((k.as_str().ok_or_else(|| err("INVALID_CONFIG"))?, v)))
                    .collect::<Result<Vec<_>>>()?;
                entries.sort_by(|a, b| a.0.cmp(b.0));
                for (k, v) in entries {
                    out.insert(k.into(), norm(v)?);
                }
                Ok(serde_json::Value::Object(out))
            }
            Value::Sequence(s) => Ok(serde_json::Value::Array(
                s.iter().map(norm).collect::<Result<_>>()?,
            )),
            _ => serde_json::to_value(v).map_err(|_| err("INVALID_CONFIG")),
        }
    }
    norm(doc)
}
pub(super) fn decrypt_document(
    store: &Store,
    doc: &Document,
    best_effort: bool,
) -> Result<Document> {
    let mut plain = doc.clone();
    visit_keys(&mut plain, |_, key| {
        if key.starts_with("ENC(") {
            match store.decrypt(key) {
                Ok(mut secret) => std::mem::swap(key, &mut secret.0),
                Err(error) if !best_effort => return Err(error),
                Err(_) => {}
            }
        }
        Ok(())
    })?;
    Ok(plain)
}

pub(super) fn validate_portable(doc: &mut Value) -> Result<()> {
    visit_keys(doc, |_, key| {
        if key.starts_with("ENC(") {
            return Err(err("SYNC_BUNDLE"));
        }
        Ok(())
    })
}

pub(super) fn validate_document(doc: &Value) -> Result<()> {
    let mut any = chat_models::validate_additional_models(doc)?;
    for kind in EndpointKind::ALL {
        if let Some(block) = endpoint(doc, kind)? {
            any = true;
            let requires_key = kind.requires_key() && chat_models::default_requires_key(doc);
            validate_block(block, requires_key)?;
        }
    }
    if !any {
        return Err(err("INVALID_CONFIG"));
    }
    Ok(())
}
pub(super) fn validate_block(block: &Mapping, requires_key: bool) -> Result<()> {
    validate(
        block_field(Some(block), "base_url"),
        block_field(Some(block), "model"),
        block_field(Some(block), "api_key"),
        requires_key,
    )
}

/// Chat IDs can have the same name as an independent endpoint.
pub(super) enum KeySlot<'a> {
    Chat(&'a str),
    Endpoint(EndpointKind),
}

pub(super) fn visit_keys(
    doc: &mut Value,
    mut visit: impl FnMut(KeySlot<'_>, &mut String) -> Result<()>,
) -> Result<()> {
    let active_id = chat_models::default_id(doc).to_owned();
    let Some(ai) = doc.get_mut("ai").and_then(Value::as_mapping_mut) else {
        return Ok(());
    };
    for kind in EndpointKind::ALL {
        if let Some(Value::String(key)) = ai
            .get_mut(kind.key())
            .and_then(|block| block.get_mut("api_key"))
        {
            let slot = match kind {
                EndpointKind::Openai => KeySlot::Chat(&active_id),
                _ => KeySlot::Endpoint(kind),
            };
            visit(slot, key)?;
        }
    }
    if let Some(models) = ai.get_mut("chat_models").and_then(Value::as_mapping_mut) {
        for (id, block) in models.iter_mut() {
            if let Some(Value::String(key)) = block.get_mut("api_key") {
                visit(
                    KeySlot::Chat(id.as_str().ok_or_else(|| err("INVALID_CONFIG"))?),
                    key,
                )?;
            }
        }
    }
    Ok(())
}
pub(super) fn wipe_yaml(v: &mut Value) {
    match v {
        Value::String(s) => s.zeroize(),
        Value::Sequence(a) => a.iter_mut().for_each(wipe_yaml),
        Value::Mapping(m) => {
            for (_, value) in m.iter_mut() {
                wipe_yaml(value);
            }
        }
        _ => {}
    }
}
pub(super) fn wipe_json(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::String(s) => s.zeroize(),
        serde_json::Value::Array(a) => a.iter_mut().for_each(wipe_json),
        serde_json::Value::Object(o) => o.values_mut().for_each(wipe_json),
        _ => {}
    }
}
