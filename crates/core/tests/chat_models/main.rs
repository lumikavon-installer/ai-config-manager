use ai_config_core::*;
use serde_yaml::Value;
use std::fs;
mod fixtures;
use fixtures::*;

#[test]
fn first_named_chat_is_immediately_visible_to_legacy_readers() {
    let directory = tempfile::tempdir().unwrap();
    let (store, path) = test_store(&directory, "ai.yml", 8);
    let saved = store
        .save_chat_model(request("edge", "missing", Some("demo-key"), true), "test")
        .unwrap();
    assert_eq!(saved.models.len(), 1);
    assert_eq!(saved.models[0].id, "edge");
    assert!(saved.models[0].is_default && store.load().unwrap().configured);
    assert_eq!(store.with_secret(str::to_owned).unwrap(), "demo-key");
    let yaml: Value = serde_yaml::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(yaml["ai"]["default_chat_model"], "edge");
    assert_eq!(yaml["ai"]["openai"]["model"], "model-edge");
    assert!(yaml["ai"].get("chat_models").is_none());
}

#[test]
fn legacy_provider_fields_survive_metadata_edits_and_switches() {
    let directory = tempfile::tempdir().unwrap();
    let (store, path) = test_store(&directory, "ai.yml", 9);
    fs::write(
        &path,
        "ai:
  openai:
    model: legacy
    base_url: https://example.invalid
    api_key: fixture
    size: 4096
    pricing: {tier: custom}
",
    )
    .unwrap();
    let original = store.chat_models().unwrap();
    assert_eq!(original.models[0].size, ChatModelSize::Large);
    let edited = store
        .save_chat_model(request("default", &original.revision, None, false), "test")
        .unwrap();
    let added = store
        .save_chat_model(request("edge", &edited.revision, None, true), "test")
        .unwrap();
    let switched = store
        .set_default_chat_model("edge", &added.revision, "test")
        .unwrap();
    assert_eq!(switched.models[1].pricing, ChatModelPricing::Free);
    assert_eq!(switched.models[1].size, ChatModelSize::Small);
    let yaml: Value = serde_yaml::from_slice(&fs::read(path).unwrap()).unwrap();
    let archived = &yaml["ai"]["chat_models"]["default"];
    assert_eq!(archived["size"], 4096);
    assert_eq!(archived["pricing"]["tier"], "custom");
    assert!(!serde_json::to_string(&store.history().unwrap())
        .unwrap()
        .contains("custom"));
}

#[test]
fn switching_at_the_depth_limit_never_commits_an_unreadable_document() {
    let directory = tempfile::tempdir().unwrap();
    let (store, path) = test_store(&directory, "ai.yml", 10);
    let nested = format!("{}0{}", "[".repeat(61), "]".repeat(61));
    fs::write(
        &path,
        format!(
            "ai:
  openai: {{base_url: 'https://example.invalid', model: legacy, api_key: fixture, extra: {nested}}}
  chat_models:
    edge: {{base_url: 'https://edge.invalid', model: local}}
"
        ),
    )
    .unwrap();
    let revision = store.load().unwrap().revision;
    let error = store
        .set_default_chat_model("edge", &revision, "test")
        .unwrap_err();
    assert_eq!(error.code, "INVALID_CONFIG");
    assert_eq!(store.load().unwrap().revision, revision);
    assert!(!path.with_extension("yml.pending.json").exists());
    assert!(!path.with_extension("yml.history.json").exists());
    assert!(!store.has_dirty_flag());
}

#[test]
fn unreadable_keys_block_inaccurate_history_but_can_be_replaced() {
    let directory = tempfile::tempdir().unwrap();
    let (original, _) = test_store(&directory, "ai.yml", 11);
    let saved = original
        .save_chat_model(
            request("default", "missing", Some("lost-key"), true),
            "test",
        )
        .unwrap();
    let (store, path) = test_store(&directory, "ai.yml", 12);
    let history = store.history().unwrap();
    let error = store
        .save_chat_model(request("edge", &saved.revision, None, false), "test")
        .unwrap_err();
    assert_eq!(error.code, "DECRYPT_FAILED");
    assert_eq!(store.load().unwrap().revision, saved.revision);
    assert!(!path.with_extension("yml.pending.json").exists());
    assert_eq!(store.history().unwrap()[0].id, history[0].id);
    store
        .save_chat_model(
            request("default", &saved.revision, Some("replacement"), true),
            "test",
        )
        .unwrap();
    assert_eq!(store.with_secret(str::to_owned).unwrap(), "replacement");
    assert_eq!(store.history().unwrap().len(), 2);
}
