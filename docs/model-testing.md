# Model inference tests

`Store::test_model(endpoint, chat_id)` tests the selected saved model without authorizing speech synthesis. Pass `None` to select the active chat profile. Pass a profile ID to select that exact chat profile. The original chat profile uses the ID `default`. Pass `None` for other endpoints.

`Store::test_all_models()` returns rows for configured chat profiles, then configured embedding, Laya, and CosyVoice endpoints. A failure for one configured model appears in its row. A configuration read or discovery failure returns a Store error.

Use `Store::test_model_with_consent(endpoint, chat_id, voice_consent)` or `Store::test_all_models_with_consent(voice_consent)` to pass explicit voice consent for one call. Pass `true` only after confirming permission to use the built-in CosyVoice voice. The original methods pass `false`. A configured CosyVoice endpoint without consent returns `ok: false`, `code: "voice_consent_required"`, and `status: null` without making an HTTP request. Batch testing continues for the other models.

The existing `Store::test_endpoint_kind` connectivity check uses `GET {base_url}/models`. Inference tests run only when a caller explicitly invokes a model test method.

## Requests and success criteria

Each inference request sends a JSON `POST` to the saved base URL plus the suffix below. A nonempty key is sent as a Bearer credential. Prompts and inputs are fixed, short test phrases.

| Endpoint | Appended path | Test input | Successful response |
| --- | --- | --- | --- |
| Chat (`openai`) | `/chat/completions` | One user message, nonstreaming, with `max_completion_tokens: 64` | At least one `choices[].message.content` has nonblank text |
| Embedding (`embedding`) | `/embeddings` | `test` with float encoding | `data[0].embedding` is a nonempty numeric array |
| Laya (`laya`) | `/systemone` | One statement and one `noul` question | `answers.probe.noul` is a number from 0 through 1 |
| CosyVoice (`cosyvoice`) | `/audio/speech` | `你好。` with the built-in Apache-2.0 `zero_shot` voice, Chinese language, and nonstreaming WAV | A complete WAV with a valid PCM16 header and at least one nonzero sample |

With explicit consent, the CosyVoice request includes the `consent_attestation` required by the qwen3 API for the built-in voice. A successful single speech test returns a Base64-encoded `audio/wav` with only PCM format and sample chunks. A batch test validates the audio and discards it.

## Result and limits

Each result contains `endpoint`, `chat_id`, `model`, `ok`, `code`, `status`, `latency_ms`, `audio_base64`, and `audio_mime`. The selected chat profile supplies `chat_id`. The field is null for other endpoints. `status` is the HTTP status when available. `latency_ms` measures the request and response validation. Audio fields are null except on successful single speech tests.

Network result codes are `ok`, `client`, `network`, `timeout`, `unauthorized`, `endpoint_unsupported`, `redirect`, `server_error`, `rejected`, `invalid_response`, and `response_too_large`. Errors loading an individual batch target use the Store error code. Provider error bodies, response metadata, and credentials are omitted from results.

The process allows four concurrent inference requests. The HTTP client connects directly to the configured server, with a six-second connect timeout and no redirects or automatic retries. The total request deadlines are 30 seconds for chat and embeddings, 60 seconds for Laya, and 90 seconds for CosyVoice. Successful response bodies are limited to 256 KiB for JSON and 2 MiB for WAV, including chunked responses.

Run `cargo test --locked -p ai-config-core --test model_test` to verify the protocols using loopback servers, temporary configuration files, and synthetic credentials.
