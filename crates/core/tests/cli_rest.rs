use ai_config_core::{
    agent::{self, AgentOp, RestRequest},
    rest::handle_rest,
    sync::{SyncSecrets, SyncStore},
    Result, SecretKey, Store, Vault,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

struct NoVault;

impl Vault for NoVault {
    fn get_key(&self) -> Result<Option<SecretKey>> {
        panic!("unexpected vault read")
    }

    fn create_key(&self) -> Result<SecretKey> {
        panic!("unexpected vault write")
    }
}

#[derive(Default)]
struct MemorySyncSecrets(Mutex<BTreeMap<String, String>>);

impl SyncSecrets for MemorySyncSecrets {
    fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        self.0.lock().unwrap().insert(key.into(), value.into());
        Ok(())
    }
}

#[test]
fn model_and_backup_rest_routes_share_agent_validation() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let store = Arc::new(Store::new(root.join("ai.yml"), Arc::new(NoVault)));
    let sync = SyncStore::new(
        root.join("sync.json"),
        store.clone(),
        Arc::new(MemorySyncSecrets::default()),
    );
    let call = |method: &str, path: &str, body: Value, status: u16| {
        let response = handle_rest(
            &store,
            &sync,
            &RestRequest {
                method: method.into(),
                path: path.into(),
                headers: Default::default(),
                body: serde_json::to_vec(&body).unwrap(),
            },
        );
        assert_eq!(response.status, status);
        assert!(!String::from_utf8_lossy(&response.body).contains("synthetic-rest-secret"));
        serde_json::from_slice::<Value>(&response.body).unwrap()
    };

    let list = call("GET", "/ai-config/chat-models", Value::Null, 200);
    let revision = &list["data"]["revision"];
    let saved = call(
        "POST",
        "/ai-config/chat-models",
        json!({
            "id":"test", "base_url":"https://example.invalid", "model":"test-model",
            "pricing":"free", "size":"small", "api_key":"synthetic-rest-secret",
            "revision":revision, "encrypt":false,
        }),
        200,
    );
    let models = saved["data"]["models"].as_array().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["id"], "test");
    assert_eq!(models[0]["is_default"], true);
    assert_eq!(
        models.iter().find(|model| model["id"] == "test").unwrap()["has_api_key"],
        true
    );
    let stale = call(
        "POST",
        "/ai-config/chat-models/default",
        json!({"id":"test","revision":revision}),
        409,
    );
    assert_eq!(stale["error"]["code"], "CONFLICT");
    let added = call(
        "POST",
        "/ai-config/chat-models",
        json!({
            "id":"second", "base_url":"https://example.invalid", "model":"second-model",
            "pricing":"paid", "size":"large", "api_key":"synthetic-rest-secret-second",
            "revision":saved["data"]["revision"], "encrypt":false,
        }),
        200,
    );
    let models = added["data"]["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0]["id"], "test");
    assert_eq!(models[0]["is_default"], true);
    let second = models.iter().find(|model| model["id"] == "second").unwrap();
    assert_eq!(second["has_api_key"], true);
    assert_eq!(second["is_default"], false);
    let switched = call(
        "POST",
        "/ai-config/chat-models/default",
        json!({"id":"second", "revision":added["data"]["revision"]}),
        200,
    );
    assert_eq!(switched["data"]["models"][0]["id"], "second");
    assert_eq!(switched["data"]["models"][0]["is_default"], true);
    let active = call(
        "POST",
        "/ai-config/chat-models/default",
        json!({
            "id":"test", "revision":switched["data"]["revision"],
        }),
        200,
    );
    assert_eq!(active["data"]["models"][0]["id"], "test");
    assert_eq!(active["data"]["models"][0]["is_default"], true);
    let rejected = call(
        "POST",
        "/ai-config/chat-models/remove",
        json!({
            "id":"test", "revision":active["data"]["revision"],
        }),
        409,
    );
    assert_eq!(rejected["error"]["code"], "CHAT_MODEL_DEFAULT");

    let sync_view = call(
        "POST",
        "/sync/backup-targets",
        json!({
            "targets":[{"kind":"ssh","location":"ssh://example.invalid/backup"}],
            "encryption_secret":"synthetic-rest-secret-backup",
        }),
        200,
    );
    assert_eq!(sync_view["data"]["backup_targets"][0]["kind"], "ssh");
    let invalid = call(
        "POST",
        "/ai-config/model-tests",
        json!({"endpoint":"unknown"}),
        400,
    );
    assert_eq!(invalid["error"]["code"], "INVALID_ARGUMENT");
}

#[test]
fn model_test_protocols_require_explicit_voice_consent() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let config = root.join("ai.yml");
    // The fixture fails before vault or network access when consent is granted.
    std::fs::write(
        &config,
        "ai:\n  cosyvoice: {base_url: 'http://127.0.0.1:1/v1', model: mock-speech, api_key: 'ENC(v99:fixture)'}\n",
    )
    .unwrap();
    let store = Arc::new(Store::new(config, Arc::new(NoVault)));
    let sync = SyncStore::new(
        root.join("sync.json"),
        store.clone(),
        Arc::new(MemorySyncSecrets::default()),
    );
    let rest = |path: &str, body: &str, status| {
        let response = handle_rest(
            &store,
            &sync,
            &RestRequest {
                method: "POST".into(),
                path: path.into(),
                headers: Default::default(),
                body: body.as_bytes().to_vec(),
            },
        );
        assert_eq!(response.status, status);
        serde_json::from_slice::<Value>(&response.body).unwrap()
    };
    let single = "/ai-config/model-tests";
    let batch = "/ai-config/model-tests/all";

    for request in [
        r#"{"endpoint":"cosyvoice"}"#,
        r#"{"endpoint":"cosyvoice","voice_consent":false}"#,
    ] {
        let result = rest(single, request, 200);
        assert_eq!(result["data"]["code"], "voice_consent_required");
        assert_eq!(result["data"]["status"], Value::Null);
    }
    let confirmed = rest(
        single,
        r#"{"endpoint":"cosyvoice","voice_consent":true}"#,
        500,
    );
    assert_eq!(confirmed["error"]["code"], "DECRYPT_FAILED");
    for request in ["", "{}", r#"{"voice_consent":false}"#] {
        assert_eq!(
            rest(batch, request, 200)["data"][0]["code"],
            "voice_consent_required"
        );
    }
    assert_eq!(
        rest(batch, r#"{"voice_consent":true}"#, 200)["data"][0]["code"],
        "DECRYPT_FAILED"
    );
    assert_eq!(
        rest(batch, r#"{"voice_consent":"true"}"#, 400)["error"]["code"],
        "INVALID_ARGUMENT"
    );

    let call = |request| {
        let op: AgentOp = serde_json::from_str(request).unwrap();
        agent::dispatch(&store, &sync, op)
    };
    let single = call(r#"{"op":"test_model","endpoint":"cosyvoice"}"#).unwrap();
    assert_eq!(single["code"], "voice_consent_required");
    let single = call(r#"{"op":"test_model","endpoint":"cosyvoice","voice_consent":true}"#);
    assert_eq!(single.unwrap_err().code, "DECRYPT_FAILED");
    let batch = call(r#"{"op":"test_all_models"}"#).unwrap();
    assert_eq!(batch[0]["code"], "voice_consent_required");
    let batch = call(r#"{"op":"test_all_models","voice_consent":true}"#).unwrap();
    assert_eq!(batch[0]["code"], "DECRYPT_FAILED");
}
