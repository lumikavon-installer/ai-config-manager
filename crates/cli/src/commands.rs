use super::{agent_write, direct_store, error, read_secret_stdin, read_stdin, value, via_agent};
use ai_config_core::agent::{
    self, AgentBackupTargets, AgentChatModelSave, AgentOp, AgentSyncSettings,
};
use ai_config_core::sync::{default_git_branch, BackupTarget, SyncProvider};
use ai_config_core::{EndpointKind, Error, Store};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::HashMap, fs::OpenOptions, io::Write, path::PathBuf};
use zeroize::{Zeroize, Zeroizing};

type Output = Result<(Value, i32), Error>;

const MODEL_FIELDS: &[&str] = &[
    "--config",
    "--id",
    "--expected-revision",
    "--base-url",
    "--model",
    "--pricing",
    "--size",
    "--api-key-stdin",
    "--encrypt",
    "--plaintext",
];

fn command(name: &str) -> Option<(&'static str, &'static [&'static str])> {
    Some(match name {
        "models" => ("models [--config PATH]\nList chat models and the configuration revision.", &["--config"]),
        "model-add" => ("model-add --id ID --base-url URL --model MODEL [--pricing free|paid] [--size large|small]\n  [--api-key-stdin] [--encrypt|--plaintext] [--expected-revision REV] [--config PATH]\nAdd a chat model. Requires an unused ID. Defaults are paid, large and encrypted.", MODEL_FIELDS),
        "model-edit" => ("model-edit --id ID [--base-url URL] [--model MODEL] [--pricing free|paid] [--size large|small]\n  [--api-key-stdin] [--encrypt|--plaintext] [--expected-revision REV] [--config PATH]\nUpdate an existing chat model. Omitted fields retain their values. Encryption is enabled by default.", MODEL_FIELDS),
        "model-remove" => ("model-remove --id ID [--expected-revision REV] [--config PATH]\nRemove a chat model.", &["--config", "--id", "--expected-revision"]),
        "model-default" => ("model-default --id ID [--expected-revision REV] [--config PATH]\nSelect the default chat model.", &["--config", "--id", "--expected-revision"]),
        "test-model" => ("test-model [--endpoint openai|embedding|laya|cosyvoice] [--chat-id ID]\n  [--voice-consent] [--save-audio PATH] [--config PATH]\nSend a live request. --chat-id selects a chat model. --save-audio saves CosyVoice WAV to a new file.\nCosyVoice requires --voice-consent to confirm your right to use the built-in voice.", &["--config", "--endpoint", "--chat-id", "--voice-consent", "--save-audio"]),
        "test-all" => ("test-all [--voice-consent] [--config PATH]\nTest all configured models and report each result. CosyVoice is skipped unless\n--voice-consent confirms your right to use the built-in voice.", &["--config", "--voice-consent"]),
        "sync-settings" => ("sync-settings --repo REPO [--provider github|git] [--branch BRANCH] [--credentials-stdin]\nSave the repository target. Defaults to github and branch main. Pipe a JSON object with optional\n github_token and encryption_secret fields to --credentials-stdin to update saved credentials.", &["--repo", "--provider", "--branch", "--credentials-stdin"]),
        "sync-targets" => ("sync-targets (--local PATH | --ssh LOCATION)... [--encryption-secret-stdin]\nsync-targets --clear\nReplace the backup targets. Repeat --local and --ssh to save multiple destinations.", &["--local", "--ssh", "--clear", "--encryption-secret-stdin"]),
        "sync-app" => ("sync-app --app-id ID\nSynchronize only this registered application.", &["--app-id"]),
        "sync-app-auto" => ("sync-app-auto --app-id ID (--enable | --disable)\nSet automatic sync for this registered application.", &["--app-id", "--enable", "--disable"]),
        _ => return None,
    })
}

pub(super) fn help(name: &str) -> Option<&'static str> {
    if let Some((help, _)) = command(name) {
        return Some(help);
    }
    Some(match name {
        "read" => "read [--endpoint KIND] [--config PATH]\nShow endpoint metadata. Keys are redacted.",
        "check" => "check [--endpoint KIND] [--config PATH]\nValidate the endpoint and check that its key can be decrypted.",
        "history" => "history [--config PATH]\nShow the last ten changes.",
        "test" => "test [--endpoint KIND] [--config PATH]\nProbe GET {base_url}/models. Inspect data.ok for the probe result.",
        "status" => "status [--config PATH]\nShow agent reachability, protocol version, token availability and configuration path.",
        "set" => "set [--endpoint KIND] [--base-url URL] [--model MODEL] [--api-key-stdin]\n  [--encrypt|--plaintext] [--expected-revision REV] [--config PATH]\nUpdate endpoint fields. KIND is openai (default), embedding, laya or cosyvoice.",
        "sync" => "sync\nSynchronize registered configurations. Requires the desktop agent.",
        "sync-status" => "sync-status\nShow saved targets, registered items and recent results. Requires the desktop agent.",
        "sync-add" => "sync-add --path PATH [--label LABEL]\nRegister a third-party configuration file. Requires the desktop agent.",
        "agent" => "agent\nSend one JSON operation from stdin to the desktop agent. Credentials are redacted.",
        _ => return None,
    })
}

pub(super) fn run(args: &[String]) -> Option<Output> {
    let name = args.first()?.as_str();
    let (_, allowed) = command(name)?;
    Some(Options::parse(&args[1..], allowed).and_then(|mut options| execute(name, &mut options)))
}

struct Options<'a> {
    values: HashMap<&'a str, &'a str>,
    targets: Vec<BackupTarget>,
}

impl<'a> Options<'a> {
    fn parse(args: &'a [String], allowed: &[&str]) -> Result<Self, Error> {
        let mut values = HashMap::new();
        let mut targets = Vec::new();
        let mut args = args.iter().map(String::as_str);
        while let Some(option) = args.next() {
            if !allowed.contains(&option) {
                return Err(invalid("Unknown option. Use <command> --help."));
            }
            let argument = match option {
                "--api-key-stdin"
                | "--encrypt"
                | "--plaintext"
                | "--credentials-stdin"
                | "--encryption-secret-stdin"
                | "--voice-consent"
                | "--clear"
                | "--enable"
                | "--disable" => "",
                _ => args
                    .next()
                    .filter(|value| !value.trim().is_empty() && !value.starts_with("--"))
                    .ok_or_else(|| invalid(&format!("{option} requires a value.")))?,
            };
            if let "--local" | "--ssh" = option {
                targets.push(BackupTarget {
                    kind: option[2..].into(),
                    location: argument.into(),
                });
            } else if values.insert(option, argument).is_some() {
                return Err(invalid(&format!("{option} can only be specified once.")));
            }
        }
        Ok(Self { values, targets })
    }

    fn get(&self, option: &str) -> Option<&'a str> {
        self.values.get(option).copied()
    }

    fn require(&self, option: &str) -> Result<&'a str, Error> {
        self.get(option)
            .ok_or_else(|| invalid(&format!("{option} is required.")))
    }

    fn has(&self, option: &str) -> bool {
        self.get(option).is_some()
    }

    fn config(&self) -> Option<PathBuf> {
        self.get("--config").map(PathBuf::from)
    }
}

fn invalid(message: &str) -> Error {
    error("INVALID_ARGUMENT", message)
}

fn execute(name: &str, options: &mut Options<'_>) -> Output {
    let data = match name {
        "models" => read_models(options.config())?.0,
        "model-add" | "model-edit" | "model-remove" | "model-default" => {
            change_model(name, options)?
        }
        "test-model" | "test-all" => return test_models(name, options),
        "sync-settings" => agent_write(AgentOp::SyncSaveSettings {
            request: sync_settings(options)?,
        })?,
        "sync-targets" => agent_write(AgentOp::SyncSaveBackupTargets {
            request: backup_targets(options)?,
        })
        .map_err(backup_error)?,
        "sync-app" => agent_write(AgentOp::SyncRunApplication {
            app_id: options.require("--app-id")?.into(),
        })?,
        "sync-app-auto" => {
            let enabled = options.has("--enable");
            if enabled == options.has("--disable") {
                return Err(invalid("Choose exactly one of --enable and --disable."));
            }
            agent_write(AgentOp::SyncSetApplicationAutoSync {
                app_id: options.require("--app-id")?.into(),
                enabled,
            })?
        }
        _ => unreachable!(),
    };
    Ok((data, 0))
}

fn read_models(config: Option<PathBuf>) -> Result<(Value, Option<Store>), Error> {
    if config.is_none() {
        if let Some(reply) = via_agent(AgentOp::ChatModels) {
            return Ok((reply?, None));
        }
    }
    let store = direct_store(config)?;
    Ok((value(&store.chat_models()?)?, Some(store)))
}

fn change_model(name: &str, options: &Options<'_>) -> Result<Value, Error> {
    let id = options.require("--id")?;
    if options.has("--encrypt") && options.has("--plaintext") {
        return Err(invalid("--encrypt and --plaintext cannot be combined."));
    }
    let adding = name == "model-add";
    if adding {
        options.require("--base-url")?;
        options.require("--model")?;
    }
    if name == "model-edit"
        && !options
            .values
            .keys()
            .any(|option| !matches!(*option, "--config" | "--id" | "--expected-revision"))
    {
        return Err(invalid(
            "Specify at least one field or encryption option to update.",
        ));
    }
    let pricing = options.get("--pricing");
    if pricing.is_some_and(|pricing| !matches!(pricing, "free" | "paid")) {
        return Err(invalid("--pricing must be free or paid."));
    }
    let size = options.get("--size");
    if size.is_some_and(|size| !matches!(size, "large" | "small")) {
        return Err(invalid("--size must be large or small."));
    }

    let (list, store) = read_models(options.config())?;
    let revision = list
        .get("revision")
        .and_then(Value::as_str)
        .ok_or_else(protocol)?;
    if options
        .get("--expected-revision")
        .is_some_and(|expected| expected != revision)
    {
        return Err(error(
            "CONFLICT",
            "Configuration changed. Reload the model list before saving.",
        ));
    }
    let current = list
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(protocol)?
        .iter()
        .find(|model| model.get("id").and_then(Value::as_str) == Some(id));
    if adding
        && current.is_some_and(|model| {
            id != ai_config_core::DEFAULT_CHAT_MODEL_ID
                || model.get("base_url").and_then(Value::as_str) != Some("")
                || model.get("model").and_then(Value::as_str) != Some("")
                || model.get("has_api_key").and_then(Value::as_bool) != Some(false)
        })
    {
        return Err(error(
            "MODEL_EXISTS",
            "This model ID already exists. Use model-edit.",
        ));
    }
    if !adding && current.is_none() {
        return Err(error(
            "CHAT_MODEL_NOT_FOUND",
            "This model ID does not exist. Run models to list IDs.",
        ));
    }

    let op = match name {
        "model-remove" => AgentOp::RemoveChatModel {
            id: id.into(),
            revision: revision.into(),
        },
        "model-default" => AgentOp::SetDefaultChatModel {
            id: id.into(),
            revision: revision.into(),
        },
        _ => {
            let field = |option, name, default| {
                options
                    .get(option)
                    .or_else(|| {
                        current
                            .and_then(|model| model.get(name))
                            .and_then(Value::as_str)
                    })
                    .or(default)
                    .map(str::to_owned)
                    .ok_or_else(protocol)
            };
            AgentOp::SaveChatModel {
                request: AgentChatModelSave {
                    id: id.into(),
                    base_url: field("--base-url", "base_url", None)?,
                    model: field("--model", "model", None)?,
                    pricing: enum_value(field("--pricing", "pricing", Some("paid"))?)?,
                    size: enum_value(field("--size", "size", Some("large"))?)?,
                    api_key: options
                        .has("--api-key-stdin")
                        .then(read_secret_stdin)
                        .transpose()?,
                    revision: revision.into(),
                    encrypt: !options.has("--plaintext"),
                },
            }
        }
    };
    let Some(store) = store else {
        return agent_write(op);
    };
    let list = match op {
        AgentOp::SaveChatModel { request } => store.save_chat_model(request.into_save(), "cli")?,
        AgentOp::RemoveChatModel { id, revision } => {
            store.remove_chat_model(&id, &revision, "cli")?
        }
        AgentOp::SetDefaultChatModel { id, revision } => {
            store.set_default_chat_model(&id, &revision, "cli")?
        }
        _ => unreachable!(),
    };
    value(&list)
}

fn enum_value<T: serde::de::DeserializeOwned>(value: String) -> Result<T, Error> {
    serde_json::from_value(Value::String(value)).map_err(|_| protocol())
}

fn test_models(name: &str, options: &Options<'_>) -> Output {
    let endpoint = EndpointKind::from_key(options.get("--endpoint").unwrap_or("openai"))
        .ok_or_else(|| invalid("--endpoint must be openai, embedding, laya, or cosyvoice."))?;
    let chat_id = options.get("--chat-id");
    let audio_path = options.get("--save-audio");
    if chat_id.is_some() && endpoint != EndpointKind::Openai {
        return Err(invalid("--chat-id requires the openai endpoint."));
    }
    if audio_path.is_some() && endpoint != EndpointKind::Cosyvoice {
        return Err(invalid("--save-audio requires the cosyvoice endpoint."));
    }
    let all = name == "test-all";
    let voice_consent = options.has("--voice-consent");
    let op = if all {
        AgentOp::TestAllModels { voice_consent }
    } else {
        AgentOp::TestModel {
            endpoint,
            chat_id: chat_id.map(str::to_owned),
            voice_consent,
        }
    };
    let config = options.config();
    let mut data = match config.is_none().then(|| via_agent(op)).flatten() {
        Some(reply) => reply?,
        None => {
            let store = direct_store(config)?;
            if all {
                value(&store.test_all_models_with_consent(voice_consent)?)?
            } else {
                value(&store.test_model_with_consent(endpoint, chat_id, voice_consent)?)?
            }
        }
    };
    let passed = if all {
        let mut passed = true;
        for result in data.as_array_mut().ok_or_else(protocol)? {
            passed &= finish_test(result, None)?;
        }
        passed
    } else {
        finish_test(&mut data, audio_path)?
    };
    Ok((data, if passed { 0 } else { 3 }))
}

fn finish_test(result: &mut Value, audio_path: Option<&str>) -> Result<bool, Error> {
    let fields = result.as_object_mut().ok_or_else(protocol)?;
    let mut audio = fields.remove("audio_base64").and_then(|value| match value {
        Value::String(audio) => Some(Zeroizing::new(audio)),
        _ => None,
    });
    let passed = fields
        .get("ok")
        .and_then(Value::as_bool)
        .ok_or_else(protocol)?;
    if let Some(path) = audio_path.filter(|_| passed) {
        let encoded = audio
            .take()
            .ok_or_else(|| error("AUDIO_MISSING", "The model test returned no audio."))?;
        let bytes = agent::decode_model_test_audio(&encoded)?;
        let file_error = || {
            error(
                "AUDIO_WRITE",
                "Could not save audio to a new file. Check the path and permissions.",
            )
        };
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|_| file_error())?;
        if file.write_all(&bytes).is_err() {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(file_error());
        }
        fields.insert("audio_saved_to".into(), Value::String(path.into()));
    }
    Ok(passed)
}

fn protocol() -> Error {
    error(
        "AGENT_PROTOCOL",
        "The local agent returned an invalid result.",
    )
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncCredentials {
    github_token: Option<String>,
    encryption_secret: Option<String>,
}

impl Drop for SyncCredentials {
    fn drop(&mut self) {
        self.github_token.zeroize();
        self.encryption_secret.zeroize();
    }
}

fn sync_settings(options: &Options<'_>) -> Result<AgentSyncSettings, Error> {
    let repo = options.require("--repo")?;
    let provider = match options.get("--provider").unwrap_or("github") {
        "github" => SyncProvider::Github,
        "git" => SyncProvider::Git,
        _ => return Err(invalid("--provider must be github or git.")),
    };
    let mut credentials: SyncCredentials = if options.has("--credentials-stdin") {
        serde_json::from_str(&read_stdin(64 * 1024)?).map_err(|_| {
            invalid("Expected a JSON object with github_token and/or encryption_secret.")
        })?
    } else {
        SyncCredentials::default()
    };
    Ok(AgentSyncSettings {
        provider,
        repo: repo.into(),
        git_branch: options
            .get("--branch")
            .map_or_else(default_git_branch, str::to_owned),
        github_token: credentials.github_token.take(),
        encryption_secret: credentials.encryption_secret.take(),
    })
}

fn backup_targets(options: &mut Options<'_>) -> Result<AgentBackupTargets, Error> {
    let clear = options.has("--clear");
    let with_secret = options.has("--encryption-secret-stdin");
    if clear != options.targets.is_empty() || clear && with_secret {
        return Err(invalid(
            "Specify one or more --local or --ssh targets, or use --clear alone.",
        ));
    }
    Ok(AgentBackupTargets {
        targets: std::mem::take(&mut options.targets),
        encryption_secret: if with_secret {
            let supplied = read_stdin(64 * 1024)?;
            let secret = supplied
                .strip_suffix("\r\n")
                .or_else(|| supplied.strip_suffix('\n'))
                .unwrap_or(&supplied);
            if secret.is_empty() || secret.chars().any(char::is_control) {
                return Err(invalid("Supply a nonempty encryption secret on stdin."));
            }
            Some(secret.to_owned())
        } else {
            None
        },
    })
}

fn backup_error(failure: Error) -> Error {
    let message = match failure.code.as_str() {
        "BACKUP_LOCATION" => "Use an absolute local path or ssh://[user@]host[:port]/directory.",
        "BACKUP_UNSAFE_PATH" => "Use a safe local directory path without symbolic links.",
        _ => return failure,
    };
    error(&failure.code, message)
}
