# CLI 使用指南

`ai-config-manager-cli` 与兼容命令 `ai-config` 提供相同功能。运行 `ai-config --help` 查看命令，运行 `ai-config <命令> --help` 查看参数。

默认读取 `~/.config/ai.yml`。配置命令优先连接桌面代理，确认代理不可用时直接操作配置。指定 `--config PATH` 可直接使用指定配置。代理写入发出后，如果连接中断，先读取当前状态，再决定是否重试。同步命令通过桌面代理运行。桌面程序需要支持对应的代理操作。

## 管理对话模型

```sh
ai-config models
ai-config model-add --id local-chat --base-url http://127.0.0.1:8080/v1 --model example-chat --pricing free --size small
ai-config model-edit --id local-chat --model example-chat-v2
ai-config model-default --id local-chat
ai-config model-remove --id default
```

`models` 返回模型元数据和配置文件的 `revision`。`default` 是原有对话模型的 ID，当前默认模型以 `is_default` 为准。切换默认模型后，`read`、`set` 和省略 `--chat-id` 的 `test-model` 使用新默认模型。要删除当前默认模型，先切换默认项。`model-add --id default` 可初始化空的默认模型。

新增模型默认是 `paid` 和 `large`。编辑时保留省略的模型字段和密钥。用 `--api-key-stdin` 从可信管道传入新密钥。保存默认启用加密，只有指定 `--plaintext` 时才按明文保存。自动化可以用 `--expected-revision REV` 限定写入版本。省略时，CLI 使用本次读取的版本。版本冲突返回 `CONFLICT`。

## 测试模型与导出音频

```sh
ai-config test-model --chat-id local-chat
ai-config test-model --endpoint embedding
ai-config test-all
```

实测会发送推理请求，可能产生供应商费用。旧命令 `test` 保留 `GET /models` 连接探测。该命令的 `data.ok` 表示探测结果。

只有在调用方明确确认有权使用 CosyVoice 内置音色时，才可提供 `--voice-consent`。每次请求都需要该确认。省略时不会发送 `/audio/speech` 请求。已配置的 CosyVoice 项返回 `voice_consent_required`，批测继续测试其他模型。

```sh
ai-config test-model --endpoint cosyvoice --voice-consent --save-audio sample.wav
ai-config test-all --voice-consent
```

实测结果包含接口、模型、结果代码、HTTP 状态和耗时。`test-all` 返回各配置模型的结果数组。CosyVoice 单项测试可用 `--save-audio PATH` 将 WAV 保存至新文件。JSON 结果提供音频 MIME 类型和保存路径，音频字节只写入指定文件。

## 配置同步与诊断

```sh
ai-config status
ai-config sync-status
ai-config sync-settings --provider github --repo owner/project --branch main
ai-config sync-settings --provider git --repo ssh://git@example.invalid/project.git
ai-config sync-targets --local /absolute/backup --ssh ssh://backup@example.invalid/backup
ai-config sync-app --app-id example-editor
ai-config sync-app-auto --app-id example-editor --enable
ai-config sync
```

`status` 提供代理连通性、协议版本、令牌是否可用和配置路径。代理无法连接或协议不兼容时，查看 `data.agent_error`。`sync-status` 提供同步状态、每个备份目标的结果、应用结果和最近记录。`sync-app` 同步指定的已注册应用，`sync` 同步所有已启用项。`sync-add --path PATH` 可注册额外文件。`sync-app-auto --app-id ID --disable` 关闭指定应用的自动同步。

`sync-settings --credentials-stdin` 接收一个 JSON 对象，字段 `github_token` 和 `encryption_secret` 可分别省略，以保留已保存的值。自定义 Git 和 SSH 使用系统凭据。`sync-targets` 替换整个备份目标列表，支持重复指定 `--local` 和 `--ssh`。用 `--encryption-secret-stdin` 从可信管道传入新的加密口令。`sync-targets --clear` 清空目标列表。

`agent` 接收一个标准输入 JSON 对象，供自动化调用代理协议。凭据读取端点不适用于 CLI。请用可信进程将密钥或口令写入标准输入。

## JSON 和退出码

| 退出码 | 含义 | JSON |
| --- | --- | --- |
| `0` | 命令完成 | `{"ok":true,"data":...}` |
| `1` | 配置、代理、同步或文件操作出错 | `{"ok":false,"error":{"code":"...","message":"..."}}` |
| `2` | 命令或选项无效 | `{"ok":false,"error":{"code":"INVALID_ARGUMENT","message":"..."}}` |
| `3` | 一项或多项实测未通过，含需要语音确认的项目 | `{"ok":false,"data":...}` |

帮助输出为纯文本。其他命令只向标准输出写一行 JSON。脚本应检查退出码和结果代码。旧连接探测命令 `test` 在取得探测结果后退出 `0`，探测本身是否成功由 `data.ok` 表示。通过 `agent` 调用实测协议时，检查 `data.ok` 或批测数组中每项的 `ok`。

## 本地代理协议

以下 REST 路由和 JSON 操作使用现有的令牌认证。`agent` 命令会脱敏返回的字段，脚本可用 `test-model --save-audio PATH` 导出音频。

| REST | JSON 操作 | 请求字段 |
| --- | --- | --- |
| `GET /ai-config/chat-models` | `chat_models` | 无 |
| `POST /ai-config/chat-models` | `save_chat_model` | `id`、`base_url`、`model`、`pricing`、`size`、`api_key`、`revision`、`encrypt` |
| `POST /ai-config/chat-models/remove` | `remove_chat_model` | `id`、`revision` |
| `POST /ai-config/chat-models/default` | `set_default_chat_model` | `id`、`revision` |
| `POST /ai-config/model-tests` | `test_model` | `endpoint`、可选 `chat_id` 和 `voice_consent` |
| `POST /ai-config/model-tests/all` | `test_all_models` | 可选 `voice_consent` |
| `GET /sync` | `sync_read` | 无 |
| `POST /sync/settings` | `sync_save_settings` | `repo`、可选 `provider`、`git_branch`、`github_token` 和 `encryption_secret` |
| `POST /sync/backup-targets` | `sync_save_backup_targets` | `targets`、可选 `encryption_secret` |
| `POST /sync/applications/{app_id}/run` | `sync_run_application` | `app_id` |
| `PATCH /sync/applications/{app_id}/automation` | `sync_set_application_auto_sync` | `app_id`、`enabled` |

REST 请求体直接使用表中的字段。应用的 REST 路由从路径读取 `app_id`。`save_chat_model`、`sync_save_settings` 和 `sync_save_backup_targets` 的 JSON 代理操作通过 `request` 对象传入字段。每个备份目标包含 `kind` 和 `location`，类型为 `local` 或 `ssh`。

`voice_consent` 是布尔值，默认 `false`。REST 批测兼容空请求体。调用方取得明确确认后，可在当次实测请求中传 `true`。
