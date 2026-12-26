use serde_json::Value;
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn cli(home: &Path, args: &[&str], input: &str, code: i32) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ai-config-manager-cli"))
        .env("HOME", home)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("synthetic-private"));
    }
    assert_eq!(
        output.status.code(),
        Some(code),
        "{:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn direct_model_workflow_preserves_revisions_and_keys() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("ai.yml");
    let config_arg = config.to_str().unwrap();
    let run = |args: &[&str], input, code| {
        let mut args = args.to_vec();
        args.extend(["--config", config_arg]);
        cli(directory.path(), &args, input, code)
    };

    let empty = run(&["models"], "", 0);
    assert_eq!(empty["data"]["models"][0]["id"], "default");
    let initial = run(
        &[
            "model-add",
            "--id",
            "default",
            "--base-url",
            "https://example.invalid/v1",
            "--model",
            "legacy-chat",
            "--plaintext",
            "--api-key-stdin",
        ],
        "synthetic-private-legacy\n",
        0,
    );
    let stale_revision = initial["data"]["revision"].as_str().unwrap();
    let added = run(
        &[
            "model-add",
            "--id",
            "secondary",
            "--base-url",
            "https://example.invalid/v2",
            "--model",
            "secondary-chat",
            "--pricing",
            "free",
            "--size",
            "small",
            "--plaintext",
            "--api-key-stdin",
        ],
        "synthetic-private-secondary",
        0,
    );
    let secondary = added["data"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["id"] == "secondary")
        .unwrap();
    assert_eq!(secondary["has_api_key"], true);
    assert_eq!(secondary["is_default"], false);

    let old_content = std::fs::read(&config).unwrap();
    let conflict = run(
        &[
            "model-edit",
            "--id",
            "secondary",
            "--expected-revision",
            stale_revision,
            "--model",
            "stale",
            "--plaintext",
        ],
        "",
        1,
    );
    assert_eq!(conflict["error"]["code"], "CONFLICT");
    assert_eq!(std::fs::read(&config).unwrap(), old_content);

    let edited = run(
        &[
            "model-edit",
            "--id",
            "secondary",
            "--model",
            "changed",
            "--plaintext",
        ],
        "",
        0,
    );
    let secondary = edited["data"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["id"] == "secondary")
        .unwrap();
    assert_eq!(secondary["pricing"], "free");
    assert_eq!(secondary["size"], "small");
    assert_eq!(secondary["has_api_key"], true);
    let switched = run(&["model-default", "--id", "secondary"], "", 0);
    assert_eq!(switched["data"]["models"][0]["id"], "secondary");
    assert_eq!(switched["data"]["models"][0]["is_default"], true);
    assert_eq!(run(&["read"], "", 0)["data"]["model"], "changed");
    assert!(std::fs::read_to_string(&config)
        .unwrap()
        .contains("synthetic-private-secondary"));
    assert_eq!(
        run(&["model-remove", "--id", "secondary"], "", 1)["error"]["code"],
        "CHAT_MODEL_DEFAULT"
    );
    let removed = run(&["model-remove", "--id", "default"], "", 0);
    assert_eq!(removed["data"]["models"].as_array().unwrap().len(), 1);
    assert_eq!(
        run(
            &["model-edit", "--api-key", "synthetic-private-argv"],
            "",
            2
        )["error"]["code"],
        "INVALID_ARGUMENT"
    );
}

#[test]
fn first_named_model_becomes_default() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("ai.yml");
    let added = cli(
        directory.path(),
        &[
            "model-add",
            "--id",
            "first",
            "--base-url",
            "https://example.invalid/v1",
            "--model",
            "first-chat",
            "--plaintext",
            "--api-key-stdin",
            "--config",
            config.to_str().unwrap(),
        ],
        "synthetic-private-first",
        0,
    );
    let models = added["data"]["models"].as_array().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["id"], "first");
    assert_eq!(models[0]["is_default"], true);
    assert_eq!(models[0]["has_api_key"], true);
}

#[test]
fn direct_model_tests_require_voice_consent_for_single_and_batch() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("ai.yml");
    // A deliberately unsupported envelope fails before any vault or network access.
    std::fs::write(
        &config,
        "ai:\n  embedding: {base_url: 'http://127.0.0.1:1/v1', model: mock-embedding, api_key: 'ENC(v99:fixture)'}\n  \
         cosyvoice: {base_url: 'http://127.0.0.1:1/v1', model: mock-speech, api_key: 'ENC(v99:fixture)'}\n",
    )
    .unwrap();
    let run = |args: &[&str], code| {
        let mut args = args.to_vec();
        args.extend(["--config", config.to_str().unwrap()]);
        cli(home.path(), &args, "", code)
    };

    let skipped = run(&["test-model", "--endpoint", "cosyvoice"], 3);
    assert_eq!(skipped["data"]["code"], "voice_consent_required");
    assert_eq!(skipped["data"]["status"], Value::Null);
    let confirmed = run(
        &["test-model", "--endpoint", "cosyvoice", "--voice-consent"],
        1,
    );
    assert_eq!(confirmed["error"]["code"], "DECRYPT_FAILED");

    for (args, speech_code) in [
        (&["test-all"][..], "voice_consent_required"),
        (&["test-all", "--voice-consent"][..], "DECRYPT_FAILED"),
    ] {
        let batch = run(args, 3);
        assert_eq!(batch["data"][0]["endpoint"], "embedding");
        assert_eq!(batch["data"][0]["code"], "DECRYPT_FAILED");
        assert_eq!(batch["data"][1]["endpoint"], "cosyvoice");
        assert_eq!(batch["data"][1]["code"], speech_code);
    }
}

#[cfg(unix)]
#[test]
fn authenticated_commands_route_targets_tests_and_failed_replies_safely() {
    use ai_config_core::agent::{self, AgentOp};
    use serde_json::json;
    use std::{
        io::{BufRead, BufReader},
        thread,
    };

    let home = tempfile::tempdir().unwrap();
    let paths = agent::paths_for_home(home.path());
    let listener = agent::bind(&paths.socket).unwrap();
    let token = agent::new_token();
    agent::write_token(&paths.token, &token).unwrap();
    let server = thread::spawn(move || {
        for expected in [
            "status",
            "sync-status",
            "backup",
            "repo",
            "app",
            "auto",
            "single-skipped",
            "single",
            "single",
            "batch-skipped",
            "batch",
            "list",
        ] {
            let (stream, _) = listener.accept().unwrap();
            agent::serve_stream(stream, &token, &|op| {
                let reply = match (expected, op) {
                    ("status", AgentOp::Ping) => json!({"version":agent::AGENT_VERSION}),
                    ("sync-status", AgentOp::SyncRead) => json!({"backup_targets":[]}),
                    ("backup", AgentOp::SyncSaveBackupTargets { request }) => {
                        assert_eq!(request.targets[0].kind, "local");
                        assert_eq!(request.targets[1].location, "ssh://example.invalid/backup");
                        assert_eq!(request.encryption_secret.as_deref(), Some("synthetic-private-backup"));
                        json!({"backup_targets":["local", "ssh"]})
                    }
                    ("repo", AgentOp::SyncSaveSettings { request }) => {
                        assert_eq!(request.repo, "owner/project");
                        assert_eq!(request.github_token.as_deref(), Some("synthetic-private-token"));
                        json!({"repo":request.repo})
                    }
                    ("app", AgentOp::SyncRunApplication { app_id }) => json!({"app_id":app_id}),
                    ("auto", AgentOp::SyncSetApplicationAutoSync { app_id, enabled }) => {
                        json!({"app_id":app_id, "enabled":enabled})
                    }
                    ("single-skipped" | "single", AgentOp::TestModel { endpoint, chat_id, voice_consent }) => {
                        assert_eq!(endpoint.key(), "cosyvoice");
                        assert!(chat_id.is_none());
                        assert_eq!(voice_consent, expected == "single");
                        if voice_consent {
                            json!({"ok":true,"audio_base64":"UklGRg==","audio_mime":"audio/wav"})
                        } else {
                            json!({"ok":false,"code":"voice_consent_required"})
                        }
                    }
                    ("batch-skipped", AgentOp::TestAllModels { voice_consent: false }) => {
                        json!([{"ok":true},{"ok":false,"code":"voice_consent_required"}])
                    }
                    ("batch", AgentOp::TestAllModels { voice_consent: true }) => {
                        json!([{"ok":true,"audio_base64":"UklGRg=="},{"ok":false,"code":"rejected"}])
                    }
                    ("list", AgentOp::ChatModels) => json!({"revision":"missing","models":[]}),
                    _ => panic!("unexpected operation for {expected}"),
                };
                Ok(reply)
            }).unwrap();
        }
        // Accept the save and close without a reply. A subsequent Store fallback
        // would create the config or its lock in the temporary profile.
        let (stream, _) = listener.accept().unwrap();
        let mut request = String::new();
        BufReader::new(stream).read_line(&mut request).unwrap();
        let request: agent::AgentRequest = serde_json::from_str(&request).unwrap();
        let AgentOp::SaveChatModel { request } = &request.op else {
            panic!("expected model save")
        };
        assert_eq!(request.revision, "missing");
        assert_eq!(request.api_key.as_deref(), Some("synthetic-private-agent"));
    });

    let run = |args: &[&str], input, code| cli(home.path(), args, input, code);
    let status = run(&["status"], "", 0);
    assert_eq!(status["data"]["running"], true);
    assert_eq!(status["data"]["agent_version"], agent::AGENT_VERSION);
    assert_eq!(
        run(&["sync-status"], "", 0)["data"]["backup_targets"],
        json!([])
    );
    let targets = run(
        &[
            "sync-targets",
            "--local",
            "/backup",
            "--ssh",
            "ssh://example.invalid/backup",
            "--encryption-secret-stdin",
        ],
        "synthetic-private-backup",
        0,
    );
    assert_eq!(targets["data"]["backup_targets"], json!(["local", "ssh"]));
    assert_eq!(
        run(
            &[
                "sync-settings",
                "--repo",
                "owner/project",
                "--credentials-stdin"
            ],
            r#"{"github_token":"synthetic-private-token"}"#,
            0
        )["data"]["repo"],
        "owner/project"
    );
    assert_eq!(
        run(&["sync-app", "--app-id", "editor"], "", 0)["data"]["app_id"],
        "editor"
    );
    assert_eq!(
        run(&["sync-app-auto", "--app-id", "editor", "--disable"], "", 0)["data"]["enabled"],
        false
    );

    let audio = home.path().join("sample.wav");
    let skipped = run(&["test-model", "--endpoint", "cosyvoice"], "", 3);
    assert_eq!(skipped["data"]["code"], "voice_consent_required");
    let audio_args = [
        "test-model",
        "--endpoint",
        "cosyvoice",
        "--voice-consent",
        "--save-audio",
        audio.to_str().unwrap(),
    ];
    let saved = run(&audio_args, "", 0);
    assert!(saved["data"].get("audio_base64").is_none());
    assert_eq!(std::fs::read(&audio).unwrap(), b"RIFF");
    assert_eq!(run(&audio_args, "", 1)["error"]["code"], "AUDIO_WRITE");
    assert_eq!(std::fs::read(&audio).unwrap(), b"RIFF");
    let skipped = run(&["test-all"], "", 3);
    assert_eq!(skipped["data"][1]["code"], "voice_consent_required");
    let batch = run(&["test-all", "--voice-consent"], "", 3);
    assert_eq!(batch["ok"], false);
    assert!(batch["data"][0].get("audio_base64").is_none());
    assert_eq!(batch["data"][1]["code"], "rejected");

    let uncertain = run(
        &[
            "model-add",
            "--id",
            "extra",
            "--base-url",
            "https://example.invalid",
            "--model",
            "agent-model",
            "--plaintext",
            "--api-key-stdin",
        ],
        "synthetic-private-agent",
        1,
    );
    assert_eq!(uncertain["error"]["code"], "AGENT_PROTOCOL");
    assert!(uncertain["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Read the current state"));
    let profile_files = std::fs::read_dir(home.path().join(".config"))
        .unwrap()
        .count();
    assert_eq!(profile_files, 1);
    server.join().unwrap();
}
