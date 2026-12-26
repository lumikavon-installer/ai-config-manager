use crate::{err, ConfigSnapshot, EndpointKind, Result, Store};
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::{blocking::Client, header, StatusCode};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    io::{self, Read},
    sync::{Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

const MAX_CONCURRENT_REQUESTS: usize = 4;
const MAX_JSON_BYTES: u64 = 256 * 1024;
const MAX_WAV_BYTES: u64 = 2 * 1024 * 1024;
const WAV_MIME: &str = "audio/wav";
static ACTIVE_REQUESTS: Mutex<usize> = Mutex::new(0);
static REQUEST_FINISHED: Condvar = Condvar::new();

/// Metadata from an explicit inference request, plus playable audio for a single speech test.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ModelTestResult {
    pub endpoint: EndpointKind,
    pub chat_id: Option<String>,
    pub model: String,
    pub ok: bool,
    pub code: String,
    pub status: Option<u16>,
    pub latency_ms: u64,
    pub audio_base64: Option<String>,
    pub audio_mime: Option<String>,
}

impl ModelTestResult {
    fn new(endpoint: EndpointKind, chat_id: Option<&str>, model: &str, code: &str) -> Self {
        Self {
            endpoint,
            chat_id: chat_id.map(str::to_owned),
            model: model.into(),
            ok: false,
            code: code.into(),
            status: None,
            latency_ms: 0,
            audio_base64: None,
            audio_mime: None,
        }
    }
}

impl Store {
    /// Test one model without authorizing speech synthesis.
    pub fn test_model(
        &self,
        endpoint: EndpointKind,
        chat_id: Option<&str>,
    ) -> Result<ModelTestResult> {
        self.test_model_with_consent(endpoint, chat_id, false)
    }

    /// Test one model. An omitted chat ID selects the active default.
    /// Set `voice_consent` only after confirming permission to use the built-in voice.
    pub fn test_model_with_consent(
        &self,
        endpoint: EndpointKind,
        chat_id: Option<&str>,
        voice_consent: bool,
    ) -> Result<ModelTestResult> {
        let default;
        let chat_id = match (endpoint, chat_id) {
            (EndpointKind::Openai, None) => {
                default = self
                    .chat_models()?
                    .models
                    .into_iter()
                    .find(|chat| chat.is_default)
                    .ok_or_else(|| err("INVALID_CONFIG"))?;
                Some(default.id.as_str())
            }
            (EndpointKind::Openai, id) => id,
            (_, None) => None,
            _ => return Err(err("INVALID_ARGUMENT")),
        };
        self.run_model_test(
            model_client().as_ref(),
            endpoint,
            chat_id,
            voice_consent,
            true,
        )
    }

    /// Test configured models without authorizing speech synthesis.
    pub fn test_all_models(&self) -> Result<Vec<ModelTestResult>> {
        self.test_all_models_with_consent(false)
    }

    /// Test configured models in configuration order.
    /// Set `voice_consent` only after confirming permission to use the built-in voice.
    pub fn test_all_models_with_consent(
        &self,
        voice_consent: bool,
    ) -> Result<Vec<ModelTestResult>> {
        let default_configured = self.load_endpoint(EndpointKind::Openai)?.configured;
        let mut targets: Vec<_> = self
            .chat_models()?
            .models
            .into_iter()
            .filter(|chat| !chat.is_default || default_configured)
            .map(|chat| (EndpointKind::Openai, Some(chat.id), chat.model))
            .collect();
        for endpoint in EndpointKind::ALL
            .into_iter()
            .filter(|endpoint| *endpoint != EndpointKind::Openai)
        {
            let view = self.load_endpoint(endpoint)?;
            if view.configured {
                targets.push((endpoint, None, view.model));
            }
        }

        let mut results = Vec::with_capacity(targets.len());
        if targets.is_empty() {
            return Ok(results);
        }
        let client = model_client();
        let client = client.as_ref();
        for group in targets.chunks(MAX_CONCURRENT_REQUESTS) {
            thread::scope(|scope| -> Result<()> {
                let workers: Vec<_> = group
                    .iter()
                    .map(|(endpoint, chat_id, model)| {
                        scope.spawn(move || {
                            let chat_id = chat_id.as_deref();
                            self.run_model_test(client, *endpoint, chat_id, voice_consent, false)
                                .unwrap_or_else(|error| {
                                    ModelTestResult::new(*endpoint, chat_id, model, &error.code)
                                })
                        })
                    })
                    .collect();
                for worker in workers {
                    results.push(worker.join().map_err(|_| err("IO"))?);
                }
                Ok(())
            })?;
        }
        Ok(results)
    }

    fn run_model_test(
        &self,
        client: Option<&Client>,
        endpoint: EndpointKind,
        chat_id: Option<&str>,
        voice_consent: bool,
        include_audio: bool,
    ) -> Result<ModelTestResult> {
        if endpoint == EndpointKind::Cosyvoice && !voice_consent {
            let view = self.load_endpoint(endpoint)?;
            if !view.configured {
                return Err(err("INVALID_CONFIG"));
            }
            return Ok(ModelTestResult::new(
                endpoint,
                chat_id,
                &view.model,
                "voice_consent_required",
            ));
        }
        let test = |config: &ConfigSnapshot| {
            let mut result = ModelTestResult::new(endpoint, chat_id, &config.model, "client");
            if let Some(client) = client {
                let _slot = RequestSlot::acquire();
                let started = Instant::now();
                let outcome = config.with_secret(|key| {
                    request_model(client, config, key, include_audio, &mut result.status)
                });
                match outcome {
                    Ok(audio) => {
                        result.ok = true;
                        result.code = "ok".into();
                        result.audio_mime = audio.as_ref().map(|_| WAV_MIME.into());
                        result.audio_base64 = audio;
                    }
                    Err(code) => result.code = code.into(),
                }
                result.latency_ms = started.elapsed().as_millis() as u64;
            }
            result
        };
        match chat_id {
            Some(id) => self.with_chat_model(id, test),
            None => self.with_endpoint(endpoint, test),
        }
    }
}

struct RequestSlot;

impl RequestSlot {
    fn acquire() -> Self {
        let active = ACTIVE_REQUESTS.lock().unwrap();
        let mut active = REQUEST_FINISHED
            .wait_while(active, |active| *active >= MAX_CONCURRENT_REQUESTS)
            .unwrap();
        *active += 1;
        Self
    }
}

impl Drop for RequestSlot {
    fn drop(&mut self) {
        *ACTIVE_REQUESTS.lock().unwrap() -= 1;
        REQUEST_FINISHED.notify_one();
    }
}

fn model_client() -> Option<Client> {
    Client::builder()
        .connect_timeout(Duration::from_secs(6))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .user_agent(concat!("ai-config-manager/", env!("CARGO_PKG_VERSION")))
        .build()
        .ok()
}

fn request_model(
    client: &Client,
    config: &ConfigSnapshot,
    api_key: &str,
    include_audio: bool,
    status: &mut Option<u16>,
) -> std::result::Result<Option<String>, &'static str> {
    let model = &config.model;
    let (path, timeout, body) = match config.endpoint {
        EndpointKind::Openai => (
            "chat/completions",
            30,
            json!({"model":model,"messages":[{"role":"user","content":"Reply with OK."}],"max_completion_tokens":64,"stream":false}),
        ),
        EndpointKind::Embedding => (
            "embeddings",
            30,
            json!({"model":model,"input":"test","encoding_format":"float"}),
        ),
        EndpointKind::Laya => (
            "systemone",
            60,
            json!({"model":model,"state":"The sky is blue.","questions":{
                "probe":{"type":"noul","instructions":"Is the sky blue?"}
            }}),
        ),
        EndpointKind::Cosyvoice => (
            "audio/speech",
            90,
            json!({"model":model,"input":"你好。","voice":"zero_shot","language":"zh",
                "response_format":"wav","stream":false,
                "consent_attestation":"The caller confirms permission to use the bundled Apache-2.0 CosyVoice reference voice for this model test."
            }),
        ),
    };
    let is_speech = config.endpoint == EndpointKind::Cosyvoice;
    let accept = if is_speech {
        WAV_MIME
    } else {
        "application/json"
    };
    let mut request = client
        .post(format!("{}/{path}", config.base_url.trim_end_matches('/')))
        .timeout(Duration::from_secs(timeout))
        .header(header::ACCEPT, accept)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.to_string());
    if !api_key.is_empty() {
        request = request.bearer_auth(api_key);
    }
    let response = request.send().map_err(|error| {
        if error.is_timeout() {
            "timeout"
        } else {
            "network"
        }
    })?;
    let response_status = response.status();
    *status = Some(response_status.as_u16());
    if !response_status.is_success() {
        return Err(match response_status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => "unauthorized",
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => "endpoint_unsupported",
            status if status.is_redirection() => "redirect",
            status if status.is_server_error() => "server_error",
            _ => "rejected",
        });
    }

    let limit = if is_speech {
        MAX_WAV_BYTES
    } else {
        MAX_JSON_BYTES
    };
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        return Err("response_too_large");
    }
    if is_speech {
        let mime = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|mime| mime.to_str().ok())
            .and_then(|mime| mime.split(';').next())
            .unwrap_or_default()
            .trim();
        let wav_types = [
            WAV_MIME,
            "audio/x-wav",
            "audio/wave",
            "audio/vnd.wave",
            "application/octet-stream",
        ];
        if !wav_types
            .iter()
            .any(|supported| mime.eq_ignore_ascii_case(supported))
        {
            return Err("invalid_response");
        }
    }
    let mut bytes = Vec::new();
    response
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            if error.kind() == io::ErrorKind::TimedOut
                || error
                    .get_ref()
                    .and_then(|source| source.downcast_ref::<reqwest::Error>())
                    .is_some_and(reqwest::Error::is_timeout)
            {
                "timeout"
            } else {
                "invalid_response"
            }
        })?;
    if bytes.len() as u64 > limit {
        return Err("response_too_large");
    }

    if is_speech {
        let (format, samples) = wav_parts(&bytes).ok_or("invalid_response")?;
        return Ok(include_audio.then(|| encode_wav(format, samples)));
    }
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid_response")?;
    if body.get("error").is_some_and(|error| !error.is_null())
        || !valid_json(config.endpoint, &body)
    {
        return Err("invalid_response");
    }
    Ok(None)
}

fn valid_json(endpoint: EndpointKind, body: &Value) -> bool {
    match endpoint {
        EndpointKind::Openai => body["choices"].as_array().is_some_and(|choices| {
            choices.iter().any(|choice| {
                choice["message"]["content"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
            })
        }),
        EndpointKind::Embedding => body["data"][0]["embedding"]
            .as_array()
            .is_some_and(|vector| !vector.is_empty() && vector.iter().all(Value::is_number)),
        EndpointKind::Laya => body["answers"]["probe"]["noul"]
            .as_f64()
            .is_some_and(|probability| (0.0..=1.0).contains(&probability)),
        EndpointKind::Cosyvoice => false,
    }
}

fn wav_parts(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    if bytes.get(..4)? != b"RIFF"
        || bytes.get(8..12)? != b"WAVE"
        || u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize != bytes.len() - 8
    {
        return None;
    }

    let mut chunks = &bytes[12..];
    let (mut format, mut samples) = (None, None);
    while !chunks.is_empty() {
        let kind = chunks.get(..4)?;
        let size = u32::from_le_bytes(chunks.get(4..8)?.try_into().ok()?) as usize;
        let (chunk, remaining) = chunks[8..].split_at_checked(size)?;
        chunks = remaining.get(size % 2..)?;
        match kind {
            b"fmt " if format.is_none() => format = Some(chunk.get(..16)?),
            b"data" if samples.is_none() => samples = Some(chunk),
            b"fmt " | b"data" => return None,
            _ => {}
        }
    }

    let (format, samples) = (format?, samples?);
    let channels = u16::from_le_bytes(format[2..4].try_into().ok()?);
    let sample_rate = u32::from_le_bytes(format[4..8].try_into().ok()?);
    let byte_rate = u32::from_le_bytes(format[8..12].try_into().ok()?);
    let block_size = u16::from_le_bytes(format[12..14].try_into().ok()?);
    (format[..2] == [1, 0]
        && (1..=2).contains(&channels)
        && (8_000..=192_000).contains(&sample_rate)
        && format[14..16] == [16, 0]
        && block_size == channels * 2
        && byte_rate == sample_rate * u32::from(block_size)
        && samples.len().is_multiple_of(usize::from(block_size))
        && samples.iter().any(|&byte| byte != 0))
    .then_some((format, samples))
}

fn encode_wav(format: &[u8], samples: &[u8]) -> String {
    let mut wav = Vec::with_capacity(44 + samples.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + samples.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\0\0\0");
    wav.extend_from_slice(format);
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(samples.len() as u32).to_le_bytes());
    wav.extend_from_slice(samples);
    STANDARD.encode(wav)
}
