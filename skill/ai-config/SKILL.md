---
name: ai-config
description: Manage AI Config Manager endpoints, chat models, live model tests and sync through the installed CLI. Use the desktop agent when available and keep credentials out of arguments and output.
---

# AI configuration

Use the installed `ai-config-manager-cli` binary built by this project. It shares the desktop application's Rust core, YAML rules, encryption envelope and OS vault. Never read the YAML directly into model context: legacy files may contain a plaintext API key.

## Automatic routing

- With no `--config`, configuration commands and model tests first try the desktop app's local agent socket. The socket is a Unix domain socket (AF_UNIX, also on Windows), normally at `~/.config/ai-config-manager/agent.sock`, protected by a private token file. A long home path may use a deterministic per-user temporary directory instead. The CLI resolves it automatically.
- If the app is not running, the same commands operate directly on `~/.config/ai.yml` using the shared file lock and optimistic revision.
- For configuration commands and model tests, use `--config PATH` to operate directly on that file. Sync commands require the desktop agent.
- If the reply to an agent write is lost, read the current state before deciding whether to retry.

## Operations

- `ai-config-manager-cli status`: whether the local agent is reachable, its socket path, token presence and the default configuration path. No secret is printed.
- `ai-config-manager-cli read`: JSON metadata only, including `exists`, `configured`, `endpoint`, `base_url`, `model`, `key_present`, `encrypted` and optimistic `revision`. Add `--endpoint embedding|laya|cosyvoice` for a non-chat interface.
- `ai-config-manager-cli check`: validate the YAML and decrypt the key in memory; returns only `{ "valid": true }`. No network request.
- `ai-config-manager-cli test`: explicit `GET {base_url}/models` network check. Returns a `ProbeResult` with `ok`, `status`, `endpoint`, `latency_ms` and a machine-readable `code` (`ok`, `unauthorized`, `endpoint_unsupported`, `server_error`, `redirect`, `timeout`, `network`, `rejected`, `client`). The response body is never returned. Named endpoints without a credential omit the Authorization header.
- `ai-config-manager-cli history`: last ten masked change records.
- `ai-config-manager-cli models`: list chat models and the current `revision`. Use `model-add`, `model-edit`, `model-default` and `model-remove` with `--id ID`. Add `--expected-revision REV` to guard a write. Switch the default before removing the active model. Pipe new keys through `--api-key-stdin`. Use `<command> --help` for options.
- `ai-config-manager-cli test-model`: send a live inference request. Use `--chat-id ID` for a specific chat model or `--endpoint embedding|laya|cosyvoice` for a named endpoint. Use `test-all` to test every configured model. Live tests may incur charges.
- `ai-config-manager-cli set`: update the configuration. Options:
  - `--endpoint openai|embedding|laya|cosyvoice` (default `openai`)
  - `--base-url URL`
  - `--model MODEL`
  - `--api-key-stdin` (required to change the key; read from stdin only; optional for local named endpoints)
  - `--encrypt` (default) or `--plaintext` (explicit opt-in)
  - `--expected-revision REV` (optional; otherwise the current revision is read first)
  - `--config PATH` (direct file mode)

Examples:

```sh
ai-config-manager-cli status
ai-config-manager-cli read
ai-config-manager-cli read --endpoint embedding
ai-config-manager-cli set --base-url https://api.example.com/v1 --model example-model
printf '%s' "$API_KEY" | ai-config-manager-cli set --api-key-stdin --encrypt
ai-config-manager-cli set --endpoint laya --base-url http://127.0.0.1:8848/v1 --model laya-multilingual
ai-config-manager-cli test
ai-config-manager-cli test --endpoint cosyvoice
ai-config-manager-cli test-model --chat-id example-chat
ai-config-manager-cli test-all
```

`set` without `--api-key-stdin` preserves the saved key. `set` defaults to encrypted storage. The next successful encrypted save migrates an existing plaintext key. Never pass a key as an argument, environment dump, URL, log line or chat message. Never print the token file, YAML plaintext, ciphertext, request Authorization header or vault entry.

Use `--voice-consent` for `test-model --endpoint cosyvoice` or `test-all` only after the user explicitly confirms the right to use the built-in voice for that request. Without confirmation, a configured voice test returns `voice_consent_required` and sends no speech request. The batch still tests other models. With confirmation, `test-model --endpoint cosyvoice --voice-consent --save-audio PATH` can save WAV to a new file.

Exit code 0 means completion, 1 means an operation error, and 2 means invalid arguments. Exit code 3 returns `{ "ok": false, "data": ... }` with one or more live test results that did not pass. With the connectivity probe `test`, inspect `data.ok` and `data.code` even when the exit code is 0.

## Synchronization

- `sync-status` shows the targets, registered items and recent sync results. Use `status` to diagnose local agent reachability.
- `sync-settings --repo REPO [--provider github|git] [--branch BRANCH]` saves a repository target. With `--credentials-stdin`, pipe a JSON object containing `github_token`, `encryption_secret`, or both. Omitted values are preserved.
- `sync-targets` replaces the backup list. Repeat `--local PATH` and `--ssh LOCATION` to configure multiple targets. Pipe an encryption secret through `--encryption-secret-stdin`. Use `sync-targets --clear` to clear the list.
- `sync` runs all registered and enabled items. Use `sync-app --app-id ID` to sync a single application, and `sync-app-auto --app-id ID --enable` or `--disable` to change its automatic sync preference.

## REST over the local socket

For non-Rust integrations, the same AF_UNIX socket accepts HTTP/1.1 with `Authorization: Bearer <agent.token>` (or `X-Agent-Token`). Query `GET /ai-config`, `GET /ai-config/endpoints/{kind}`, `GET /sync`, register with `POST /sync/items`, configure with `POST /sync/settings`, remove with `DELETE /sync/items/{id}`, and run the explicit encrypted upload with `POST /sync/run`. Named endpoints use `/ai-config/endpoints/{kind}` with `/check`, `/test`, or `/decrypted` suffixes. Responses are `{ "ok": true, "data": ... }` or `{ "ok": false, "error": ... }`. The token file is private; never print it, and never send the GitHub token or encryption password to a model conversation.

The live test routes are `POST /ai-config/model-tests` and `POST /ai-config/model-tests/all`. Their JSON socket operations are `test_model` and `test_all_models`. Both accept an optional boolean `voice_consent` that defaults to `false`. Send `true` only after the user explicitly confirms the right to use the built-in voice for that request.

## Secret handling and integration

- Never ask the user to paste the API key into a conversation. If a key must be changed, pipe it from the user's secure local source into `--api-key-stdin`.
- Do not use `--plaintext` unless the user explicitly requires it and accepts the risk.
- If a key cannot decrypt or the vault is locked/unavailable, stop and surface the error code. Do not rewrite the file, create a replacement vault key, downgrade encryption or fall back to a different configuration. A new key can replace unrecoverable ciphertext only when the user supplies it.
- Run probes and live tests only when the user requests them. They send the saved credential to the configured endpoint.
- For actual model use, integrate the `ai-config-core` Rust library inside the trusted local process and consume the in-memory secret through its scoped configuration API. Keep the key inside that process and send it only to the endpoint the user has authorized.

## Concurrency and recovery

Reads may create a private lock file. History queries can finalize an already-committed pending journal. Use `check` to validate the YAML separately. After `CONFLICT`, read the current version and reapply the intended field changes. After `AGENT_UNAVAILABLE` on a sync command, start the desktop app and check current sync state. `KEY_MISSING` and `DECRYPT_FAILED` require the user's recovery action. Never delete `.pending.json` blindly. The desktop UI remains the place for a human to confirm plaintext storage.
