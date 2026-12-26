use super::*;
mod fixtures;
use fixtures::*;

#[test]
fn legacy_identity_and_unknown_values_follow_their_model_through_promotion() {
    let directory = tempfile::tempdir().unwrap();
    let (store, path) = test_store(&directory, "ai.yml", 61);
    let missing = store.chat_models().unwrap();
    assert_eq!(missing.revision, "missing");
    assert_eq!(missing.models[0].id, "default");
    assert!(missing.models[0].is_default);
    fs::write(
        &path,
        "custom: [true, 2, null]\nai:\n  openai:\n    base_url: https://legacy.example/v1\n    model: legacy\n    api_key: legacy-demo-value\n    extra: {enabled: true}\n  embedding:\n    base_url: https://embedding.example/v1\n    model: embedding\n    api_key: ''\n",
    )
    .unwrap();
    let legacy = store.chat_models().unwrap();
    assert_eq!(legacy.models[0].pricing, ChatModelPricing::Paid);
    assert_eq!(legacy.models[0].size, ChatModelSize::Large);
    let mut added_request = request("edge-1", &legacy.revision, Some("edge-demo-value"), true);
    added_request.base_url = "https://edge.example/v1".into();
    assert!(!format!("{added_request:?}").contains("edge-demo-value"));
    let added = store.save_chat_model(added_request, "test").unwrap();
    let model = &added.models[1];
    assert_eq!(model.base_url, "https://edge.example/v1");
    assert!(model.has_api_key && model.encrypted && !model.is_default);
    assert_eq!(
        store
            .remove_chat_model("edge-1", &legacy.revision, "test")
            .unwrap_err()
            .code,
        "CONFLICT"
    );
    assert_eq!(
        store
            .remove_chat_model("default", &added.revision, "test")
            .unwrap_err()
            .code,
        "CHAT_MODEL_DEFAULT"
    );
    let saved_key = |store: &Store, id: &str| {
        store
            .with_chat_model(id, |snapshot| snapshot.with_secret(str::to_owned))
            .unwrap()
    };
    let selected = store
        .set_default_chat_model("edge-1", &added.revision, "test")
        .unwrap();
    assert_eq!(selected.models[0].id, "edge-1");
    assert_eq!(selected.models[1].id, "default");
    assert_eq!(store.load().unwrap().model, "model-edge-1");
    assert_eq!(store.with_secret(str::to_owned).unwrap(), "edge-demo-value");
    assert_eq!(saved_key(&store, "default"), "legacy-demo-value");
    let yaml: Value = serde_yaml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        yaml["ai"]["chat_models"]["default"]["extra"]["enabled"],
        true
    );
    assert_eq!(yaml["custom"][1], 2);
    assert_eq!(yaml["ai"]["embedding"]["model"], "embedding");
    let history = store.history().unwrap();
    let promotion = &history[0].diff[0];
    assert_eq!(
        (&*promotion.field, &*promotion.before, &*promotion.after),
        ("default_chat_model", "default", "edge-1")
    );
    assert!(history[1]
        .diff
        .iter()
        .any(|field| field.field == "chat_models.edge-1.api_key"));
    let list_json = serde_json::to_value(&selected).unwrap();
    assert_eq!(
        list_json["models"][0],
        serde_json::json!({
            "id": "edge-1", "base_url": "https://edge.example/v1", "model": "model-edge-1",
            "pricing": "free", "size": "small", "has_api_key": true, "encrypted": true,
            "is_default": true
        })
    );
    let disk = fs::read_to_string(&path).unwrap();
    let cipher = yaml["ai"]["openai"]["api_key"].as_str().unwrap();
    let views = list_json.to_string();
    let history_json = serde_json::to_string(&history).unwrap();
    for secret in ["legacy-demo-value", "edge-demo-value", cipher] {
        assert!(!views.contains(secret) && !history_json.contains(secret));
    }
    assert!(!disk.contains("edge-demo-value"));
    let mut update = request("edge-1", &selected.revision, None, true);
    update.model = "edge-new-version".into();
    let edited = store.save_chat_model(update, "test").unwrap();
    assert_eq!(edited.models[0].model, "edge-new-version");
    assert_eq!(saved_key(&store, "edge-1"), "edge-demo-value");
    let restored = store
        .set_default_chat_model("default", &edited.revision, "test")
        .unwrap();
    let removed = store
        .remove_chat_model("edge-1", &restored.revision, "test")
        .unwrap();
    assert_eq!(removed.models.len(), 1);
    assert_eq!(store.load().unwrap().model, "legacy");
    assert_eq!(
        store.with_chat_model("edge-1", |_| ()).unwrap_err().code,
        "CHAT_MODEL_NOT_FOUND"
    );
}

#[test]
fn portable_import_applies_local_encryption_by_stable_id_and_bounds_history() {
    let directory = tempfile::tempdir().unwrap();
    let (source, _) = test_store(&directory, "source.yml", 36);
    let (target, target_path) = test_store(&directory, "target.yml", 64);
    let original = source
        .save_chat_model(
            request("default", "missing", Some("source-original-key"), true),
            "test",
        )
        .unwrap();
    let source_list = source
        .save_chat_model(
            request("paid", &original.revision, Some("source-paid-key"), true),
            "test",
        )
        .unwrap();
    let mut revision = source
        .set_default_chat_model("paid", &source_list.revision, "test")
        .unwrap()
        .revision;
    for number in 0..6 {
        let id = format!("additional-{number}");
        revision = source
            .save_chat_model(
                request(&id, &revision, Some("source-additional-key"), true),
                "test",
            )
            .unwrap()
            .revision;
    }
    let local = target
        .save_chat_model(
            request("default", "missing", Some("target-original-key"), false),
            "test",
        )
        .unwrap();
    let local = target
        .save_chat_model(
            request("paid", &local.revision, Some("target-paid-key"), true),
            "test",
        )
        .unwrap();
    let portable = source.export_portable().unwrap();
    assert!(portable.contains("source-original-key") && portable.contains("source-additional-key"));
    assert!(!portable.contains("ENC("));
    target
        .sync_import(portable.as_bytes(), &local.revision, "2026-01-02T00:00:00Z")
        .unwrap();
    let imported = target.chat_models().unwrap();
    let old_default = imported
        .models
        .iter()
        .find(|model| model.id == "default")
        .unwrap();
    assert!(!old_default.is_default && !old_default.encrypted);
    assert!(imported.models[0].is_default && imported.models[0].encrypted);
    assert_eq!(
        target.with_secret(str::to_owned).unwrap(),
        "source-paid-key"
    );
    let source_disk = fs::read_to_string(target_path).unwrap();
    assert!(source_disk.contains("source-original-key"));
    assert!(
        !source_disk.contains("source-paid-key") && !source_disk.contains("source-additional-key")
    );
    let history = target.history().unwrap();
    let latest = &history[0];
    assert_eq!(latest.diff[0].field, "default_chat_model");
    assert_eq!(latest.diff[0].after, "paid");
    assert_eq!(latest.diff.last().unwrap().field, "chat_models");
    assert_eq!(latest.sha256, source.history().unwrap()[0].sha256);
    assert!(!serde_json::to_string(&history).unwrap().contains("source-"));
    let invalid = portable.replace("source-additional-key", "ENC(fake)");
    assert_eq!(
        target
            .sync_import(
                invalid.as_bytes(),
                &imported.revision,
                "2026-01-02T00:00:00Z"
            )
            .unwrap_err()
            .code,
        "SYNC_BUNDLE"
    );
    assert_eq!(target.chat_models().unwrap().revision, imported.revision);
}

#[test]
fn portable_import_keeps_each_endpoint_storage_policy_independent() {
    let directory = tempfile::tempdir().unwrap();
    let (store, path) = test_store(&directory, "target.yml", 27);
    let chat = store
        .save_chat_model(
            request("embedding", "missing", Some("local-chat"), false),
            "test",
        )
        .unwrap();
    let mut revision = chat.revision;
    for (kind, encrypt) in [(EndpointKind::Embedding, true), (EndpointKind::Laya, false)] {
        revision = store
            .save_endpoint(
                kind,
                SaveRequest {
                    base_url: "https://local.invalid".into(),
                    model: kind.key().into(),
                    api_key: Some("local-key".into()),
                    encrypt,
                    expected_revision: revision,
                },
                "test",
            )
            .unwrap()
            .revision;
    }
    let portable = b"ai:
  default_chat_model: embedding
  openai: {base_url: 'https://remote.invalid', model: chat, api_key: remote-chat}
  embedding: {base_url: 'https://remote.invalid', model: embed, api_key: remote-embedding}
  laya: {base_url: 'https://remote.invalid', model: laya, api_key: remote-laya}
  cosyvoice: {base_url: 'https://remote.invalid', model: voice, api_key: remote-voice}
";
    store
        .sync_import(portable, &revision, "2026-01-02T00:00:00Z")
        .unwrap();
    let disk = fs::read_to_string(path).unwrap();
    assert!(disk.contains("remote-chat") && disk.contains("remote-laya"));
    assert!(!disk.contains("remote-embedding") && !disk.contains("remote-voice"));
    for kind in [EndpointKind::Embedding, EndpointKind::Cosyvoice] {
        assert!(store.load_endpoint(kind).unwrap().encrypted);
    }
}

#[test]
fn chat_requests_validate_ids_and_keyless_defaults_and_keep_hashes_stable() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _) = test_store(&directory, "ai.yml", 73);
    for id in [
        "",
        "-prefix",
        "escape.id",
        "escape/id",
        "汉字",
        &"x".repeat(65),
    ] {
        assert_eq!(
            store
                .save_chat_model(request(id, "missing", None, true), "test")
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
    }
    let decoded: SaveChatModelRequest = serde_json::from_value(serde_json::json!({
        "id": "edge", "base_url": "http://localhost:9000/v1", "model": "local-chat",
        "pricing": "free", "size": "small", "api_key": null, "revision": "missing"
    }))
    .unwrap();
    assert!(decoded.encrypt);
    let created = store.save_chat_model(decoded, "test").unwrap();
    assert_eq!(created.models.len(), 1);
    assert!(created.models[0].is_default && store.load().unwrap().configured);
    let active = store
        .set_default_chat_model("edge", &created.revision, "test")
        .unwrap();
    assert_eq!(active.models.len(), 1);
    assert!(!active.models[0].has_api_key && !active.models[0].encrypted);
    assert!(store.with_secret(str::to_owned).unwrap().is_empty());
    assert_eq!(
        store
            .set_default_chat_model("edge", &active.revision, "test")
            .unwrap()
            .revision,
        active.revision
    );
    let saved = store
        .save_chat_model(
            request("edge", &active.revision, Some("local-test-key"), true),
            "test",
        )
        .unwrap();
    let digest = store.history().unwrap()[0].sha256.clone();
    let plaintext = store
        .save_chat_model(request("edge", &saved.revision, None, false), "test")
        .unwrap();
    assert_ne!(plaintext.revision, saved.revision);
    assert_eq!(store.history().unwrap()[0].sha256, digest);
}

#[test]
fn pending_default_switch_recovers_its_redacted_history() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _) = test_store(&directory, "ai.yml", 80);
    let legacy = store
        .save(SaveRequest {
            base_url: "https://legacy.invalid".into(),
            model: "legacy".into(),
            api_key: Some("legacy-demo-value".into()),
            encrypt: true,
            expected_revision: "missing".into(),
        })
        .unwrap();
    let original = serde_json::to_value(&store.history().unwrap()[0]).unwrap();
    let configured = store
        .save_chat_model(
            request("edge", &legacy.revision, Some("edge-demo-value"), true),
            "test",
        )
        .unwrap();
    filesystem::FAIL_WRITE.with(|fault| {
        *fault.borrow_mut() = Some((store.side(".history.json"), false));
    });
    let failed = store.set_default_chat_model("edge", &configured.revision, "test");
    assert_eq!(failed.unwrap_err().code, "HISTORY_PENDING");
    let journal = fs::read_to_string(store.side(".pending.json")).unwrap();
    assert!(!journal.contains("demo-value") && !journal.contains("ENC("));
    let selected = store.chat_models().unwrap();
    assert_eq!(selected.models[0].id, "edge");
    assert_ne!(selected.revision, configured.revision);
    let recovered = store.history().unwrap();
    assert_eq!(recovered[0].diff[0].after, "edge");
    assert_eq!(serde_json::to_value(&recovered[2]).unwrap(), original);
    assert!(!store.side(".pending.json").exists());
}
