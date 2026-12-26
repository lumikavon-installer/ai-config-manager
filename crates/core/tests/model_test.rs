use ai_config_core::{model_test::ModelTestResult, EndpointKind, Result, SecretKey, Store, Vault};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const FIXTURE_KEY: &str = "synthetic-test-token";

struct TestVault;

impl Vault for TestVault {
    fn get_key(&self) -> Result<Option<SecretKey>> {
        Ok(None)
    }

    fn create_key(&self) -> Result<SecretKey> {
        panic!("these fixtures use synthetic plaintext keys")
    }
}

fn store_with_config(config: &str) -> (tempfile::TempDir, Store) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().canonicalize().unwrap().join("ai.yml");
    fs::write(&path, config).unwrap();
    let store = Store::new(path, Arc::new(TestVault));
    (directory, store)
}

fn all_endpoints(base_url: &str) -> String {
    format!(
        "ai:\n  openai: {{base_url: '{base_url}', model: mock-chat, api_key: '{FIXTURE_KEY}'}}\n  \
         embedding: {{base_url: '{base_url}', model: mock-embedding}}\n  \
         laya: {{base_url: '{base_url}', model: mock-decision}}\n  \
         cosyvoice: {{base_url: '{base_url}', model: mock-speech}}\n"
    )
}

struct Request {
    path: String,
    authorization: Option<String>,
    body: Value,
}

impl Request {
    fn read(stream: &mut TcpStream) -> Self {
        let mut input = BufReader::new(stream);
        let mut line = String::new();
        assert_ne!(input.read_line(&mut line).unwrap(), 0);
        let mut request_line = line.split_whitespace();
        assert_eq!(request_line.next(), Some("POST"));
        let path = request_line.next().unwrap().to_owned();
        let mut authorization = None;
        let mut content_length = None;
        loop {
            line.clear();
            assert_ne!(input.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(value.trim().to_owned());
            } else if name.eq_ignore_ascii_case("content-length") {
                content_length = Some(value.trim().parse().unwrap());
            }
        }
        let mut body = vec![0; content_length.unwrap()];
        input.read_exact(&mut body).unwrap();
        Self {
            path,
            authorization,
            body: serde_json::from_slice(&body).unwrap(),
        }
    }
}

fn accept_request_stream(listener: &TcpListener, deadline: Instant) -> TcpStream {
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "mock request did not arrive");
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("mock accept failed: {error}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
}

fn mock_server(
    count: usize,
    handle: impl Fn(Request, &mut TcpStream) + Send + Sync + 'static,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let base_url = format!("http://{}/v1/", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(15);
        thread::scope(|scope| {
            for _ in 0..count {
                let mut stream = accept_request_stream(&listener, deadline);
                let handle = &handle;
                scope.spawn(move || handle(Request::read(&mut stream), &mut stream));
            }
        });
    });
    (base_url, server)
}

#[test]
fn mock_server_waits_for_request_after_accepting_connection() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let (accepted, wait_for_accept) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let mut stream = accept_request_stream(&listener, Instant::now() + Duration::from_secs(3));
        assert_eq!(stream.read_timeout().unwrap(), Some(Duration::from_secs(3)));
        stream
            .set_read_timeout(Some(Duration::from_millis(150)))
            .unwrap();
        let start = Instant::now();
        let error = stream.peek(&mut [0]).unwrap_err();
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ));
        assert!(start.elapsed() >= Duration::from_millis(100));
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        accepted.send(()).unwrap();
        let request = Request::read(&mut stream);
        assert_eq!(request.path, "/v1/embeddings");
        assert_eq!(request.body, json!({"model": "mock-embedding"}));
        reply(&mut stream, "application/json", b"{}");
    });
    let mut client = TcpStream::connect(address).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    client
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    wait_for_accept
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    thread::sleep(Duration::from_millis(150));
    client.write_all(b"POST /v1/embeddings HTTP/1.1\r\nContent-Length: 26\r\n\r\n{\"model\":\"mock-embedding\"}").unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(response.ends_with("\r\n\r\n{}"));
    server.join().unwrap();
}

fn reply(stream: &mut TcpStream, mime: &str, body: &[u8]) {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .unwrap();
    stream.write_all(body).unwrap();
}

fn fixture_wav(samples: [i16; 2]) -> Vec<u8> {
    let mut wave = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0".to_vec();
    wave.extend_from_slice(&24_000u32.to_le_bytes());
    wave.extend_from_slice(&48_000u32.to_le_bytes());
    wave.extend_from_slice(b"\x02\0\x10\0data\x04\0\0\0");
    for sample in samples {
        wave.extend_from_slice(&sample.to_le_bytes());
    }
    let riff_size = (wave.len() - 8) as u32;
    wave[4..8].copy_from_slice(&riff_size.to_le_bytes());
    wave
}

#[test]
fn requires_voice_consent_without_connecting_or_blocking_other_models() {
    let speech_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    speech_listener.set_nonblocking(true).unwrap();
    let speech_url = format!("http://{}/v1/", speech_listener.local_addr().unwrap());
    let (base_url, mock) = mock_server(6, |request, stream| {
        let response = match request.path.as_str() {
            "/v1/chat/completions" => json!({"choices":[{"message":{"content":"OK"}}]}),
            "/v1/embeddings" => json!({"data":[{"embedding":[0.2]}]}),
            "/v1/systemone" => json!({"answers":{"probe":{"noul":0.9}}}),
            _ => panic!("unexpected inference path: {}", request.path),
        };
        assert!(request.body.get("consent_attestation").is_none());
        reply(stream, "application/json", response.to_string().as_bytes());
    });
    let config = all_endpoints(&base_url).replace(
        &format!("cosyvoice: {{base_url: '{base_url}'"),
        &format!("cosyvoice: {{base_url: '{speech_url}'"),
    );
    let (_directory, store) = store_with_config(&config);
    let speech = EndpointKind::Cosyvoice;
    for result in [
        store.test_model(speech, None).unwrap(),
        store.test_model_with_consent(speech, None, false).unwrap(),
    ] {
        assert_failure(&result, "voice_consent_required", None);
        assert_eq!(result.endpoint, speech);
        assert_eq!(result.model, "mock-speech");
        assert_eq!(result.latency_ms, 0);
    }
    for batch in [
        store.test_all_models().unwrap(),
        store.test_all_models_with_consent(false).unwrap(),
    ] {
        assert_eq!(batch.len(), 4);
        for (result, endpoint) in batch.iter().zip(EndpointKind::ALL) {
            assert_eq!(result.endpoint, endpoint);
            if endpoint == speech {
                assert_failure(result, "voice_consent_required", None);
                assert_eq!(result.model, "mock-speech");
            } else {
                assert!(result.ok);
                assert_eq!(result.status, Some(200));
            }
        }
    }
    assert_eq!(
        speech_listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    mock.join().unwrap();
}

#[test]
fn posts_the_four_inference_protocols_and_returns_audio_only_for_single_speech() {
    let (base_url, mock) = mock_server(5, |request, stream| {
        let body = request.body;
        if request.path != "/v1/chat/completions" {
            assert!(request.authorization.is_none());
        }
        let response = match request.path.as_str() {
            "/v1/chat/completions" => {
                assert_eq!(
                    request.authorization.unwrap(),
                    format!("Bearer {FIXTURE_KEY}")
                );
                assert_eq!(body["model"], "mock-chat");
                assert_eq!(body["messages"][0]["role"], "user");
                assert_eq!(body["max_completion_tokens"], 64);
                assert_eq!(body["stream"], false);
                json!({"choices":[{"message":{"content":"OK"}}]})
            }
            "/v1/embeddings" => {
                assert_eq!(
                    body,
                    json!({"model":"mock-embedding","input":"test","encoding_format":"float"})
                );
                json!({"data":[{"embedding":[0.2,-0.5]}]})
            }
            "/v1/systemone" => {
                assert_eq!(body["model"], "mock-decision");
                assert!(body["state"].is_string());
                assert_eq!(body["questions"]["probe"]["type"], "noul");
                json!({"answers":{"probe":{"noul":0.9}}})
            }
            "/v1/audio/speech" => {
                assert_eq!(body["model"], "mock-speech");
                assert_eq!(body["input"], "你好。");
                assert_eq!(body["voice"], "zero_shot");
                assert_eq!(body["language"], "zh");
                assert_eq!(body["response_format"], "wav");
                assert_eq!(body["stream"], false);
                assert_eq!(
                    body["consent_attestation"],
                    "The caller confirms permission to use the bundled Apache-2.0 CosyVoice reference voice for this model test."
                );
                let mut wave = fixture_wav([1_200, -1_200]);
                wave.extend_from_slice(b"JUNK");
                wave.extend_from_slice(&(FIXTURE_KEY.len() as u32).to_le_bytes());
                wave.extend_from_slice(FIXTURE_KEY.as_bytes());
                if !FIXTURE_KEY.len().is_multiple_of(2) {
                    wave.push(0);
                }
                let riff_size = (wave.len() - 8) as u32;
                wave[4..8].copy_from_slice(&riff_size.to_le_bytes());
                reply(stream, "audio/wav", &wave);
                return;
            }
            _ => panic!("unexpected inference path: {}", request.path),
        };
        reply(stream, "application/json", response.to_string().as_bytes());
    });
    let (_directory, store) = store_with_config(&all_endpoints(&base_url));
    let batch = store.test_all_models_with_consent(true).unwrap();
    assert_eq!(
        batch
            .iter()
            .map(|result| result.endpoint)
            .collect::<Vec<_>>(),
        EndpointKind::ALL
    );
    assert_eq!(batch[0].chat_id.as_deref(), Some("default"));
    assert!(batch[1..].iter().all(|result| result.chat_id.is_none()));
    assert!(batch
        .iter()
        .all(|result| result.ok && result.status == Some(200) && result.code == "ok"));
    assert!(batch
        .iter()
        .all(|result| result.audio_mime.is_none() && result.audio_base64.is_none()));

    let speech = store
        .test_model_with_consent(EndpointKind::Cosyvoice, None, true)
        .unwrap();
    assert!(speech.ok);
    assert_eq!(speech.audio_mime.as_deref(), Some("audio/wav"));
    assert_eq!(
        STANDARD.decode(speech.audio_base64.unwrap()).unwrap(),
        fixture_wav([1_200, -1_200])
    );
    mock.join().unwrap();
}

#[test]
fn validates_success_response_content_without_returning_it() {
    let (base_url, mock) = mock_server(4, |request, stream| {
        let body = match request.path.as_str() {
            "/v1/chat/completions" => {
                json!({"error":FIXTURE_KEY,"choices":[{"message":{"content":"OK"}}]})
            }
            "/v1/embeddings" => json!({"data":[{"embedding":[0.5,"bogus"]}]}),
            "/v1/systemone" => json!({"answers":{"probe":{"noul":2.0}}}),
            "/v1/audio/speech" => {
                let wave = fixture_wav([1_200, -1_200]);
                reply(stream, "audio/wav", &wave[..wave.len() - 2]);
                return;
            }
            _ => panic!("unexpected inference path: {}", request.path),
        };
        reply(stream, "application/json", body.to_string().as_bytes());
    });
    let (_directory, store) = store_with_config(&all_endpoints(&base_url));
    let results = store.test_all_models_with_consent(true).unwrap();
    assert_eq!(results.len(), 4);
    for result in results {
        assert_failure(&result, "invalid_response", Some(200));
        let serialized = serde_json::to_string(&result).unwrap();
        assert!(!serialized.contains(FIXTURE_KEY));
        assert!(!serialized.contains(&base_url));
    }
    mock.join().unwrap();
}

#[test]
fn rejects_silent_speech_in_single_and_batch_tests() {
    let (base_url, mock) = mock_server(2, |request, stream| {
        assert_eq!(request.path, "/v1/audio/speech");
        reply(stream, "audio/wav", &fixture_wav([0, 0]));
    });
    let (_directory, store) = store_with_config(&format!(
        "ai:\n  cosyvoice: {{base_url: '{base_url}', model: mock-speech}}\n"
    ));
    let speech = store
        .test_model_with_consent(EndpointKind::Cosyvoice, None, true)
        .unwrap();
    assert_failure(&speech, "invalid_response", Some(200));
    let batch = store.test_all_models_with_consent(true).unwrap();
    assert_eq!(batch.len(), 1);
    assert_failure(&batch[0], "invalid_response", Some(200));
    mock.join().unwrap();
}

#[test]
fn selects_the_active_or_explicit_chat_profile_and_keeps_batch_failures() {
    let (base_url, mock) = mock_server(4, |request, stream| {
        match request.path.as_str() {
            "/active/v1/chat/completions" => {
                assert_eq!(request.body["model"], "mock-active");
                assert_eq!(
                    request.authorization.as_deref(),
                    Some("Bearer synthetic-active-key")
                );
            }
            "/v1/chat/completions" => {
                assert_eq!(request.body["model"], "mock-legacy");
                assert_eq!(
                    request.authorization.unwrap(),
                    format!("Bearer {FIXTURE_KEY}")
                );
            }
            _ => panic!("unexpected inference path: {}", request.path),
        }
        reply(
            stream,
            "application/json",
            br#"{"choices":[{"message":{"content":"OK"}}]}"#,
        );
    });
    let active_url = base_url.replace("/v1/", "/active/v1/");
    let (_directory, store) = store_with_config(&format!(
        "ai:\n  openai: {{base_url: '{active_url}', model: mock-active, api_key: synthetic-active-key}}\n  \
         default_chat_model: active\n  chat_models:\n    \
         broken: {{base_url: '{base_url}', model: ''}}\n    \
         default: {{base_url: '{base_url}', model: mock-legacy, api_key: '{FIXTURE_KEY}'}}\n"
    ));
    let active = store.test_model(EndpointKind::Openai, None).unwrap();
    assert!(active.ok);
    assert_eq!(active.chat_id.as_deref(), Some("active"));
    let legacy = store
        .test_model(EndpointKind::Openai, Some("default"))
        .unwrap();
    assert!(legacy.ok);
    assert_eq!(legacy.chat_id.as_deref(), Some("default"));
    let result = serde_json::to_value(&legacy).unwrap();
    assert_eq!(result.as_object().unwrap().len(), 9);
    assert_eq!(result["endpoint"], "openai");
    assert_eq!(result["model"], "mock-legacy");
    assert!(result["latency_ms"].is_u64());

    let batch = store.test_all_models().unwrap();
    assert_eq!(
        batch
            .iter()
            .map(|result| result.chat_id.as_deref())
            .collect::<Vec<_>>(),
        [Some("active"), Some("broken"), Some("default")]
    );
    assert!(batch[0].ok && batch[2].ok);
    assert!(!batch[1].ok);
    assert_eq!(batch[1].code, "INVALID_MODEL");
    assert_eq!(batch[1].status, None);
    mock.join().unwrap();
}

#[test]
fn skips_unconfigured_models_and_rejects_chat_ids_for_other_endpoints() {
    let (_directory, store) = store_with_config("{}\n");
    assert!(store.test_all_models().unwrap().is_empty());
    assert_eq!(
        store
            .test_model(EndpointKind::Embedding, Some("default"))
            .unwrap_err()
            .code,
        "INVALID_ARGUMENT"
    );
}

#[test]
fn bounds_concurrency_across_independent_model_tests() {
    let active_requests = AtomicUsize::new(0);
    let peak_requests = Arc::new(AtomicUsize::new(0));
    let observed_peak = Arc::clone(&peak_requests);
    let (base_url, mock) = mock_server(8, move |request, stream| {
        assert_eq!(request.path, "/v1/embeddings");
        let active = active_requests.fetch_add(1, Ordering::Relaxed) + 1;
        observed_peak.fetch_max(active, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(150));
        active_requests.fetch_sub(1, Ordering::Relaxed);
        reply(
            stream,
            "application/json",
            br#"{"data":[{"embedding":[0.5]}]}"#,
        );
    });
    let (_directory, store) = store_with_config(&all_endpoints(&base_url));
    thread::scope(|scope| {
        let workers: Vec<_> = (0..8)
            .map(|_| scope.spawn(|| store.test_model(EndpointKind::Embedding, None).unwrap()))
            .collect();
        for worker in workers {
            assert!(worker.join().unwrap().ok);
        }
    });
    mock.join().unwrap();
    assert!(peak_requests.load(Ordering::Relaxed) <= 4);
}

#[test]
fn blocks_redirects_and_bounds_chunked_responses() {
    let redirect_target = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    redirect_target.set_nonblocking(true).unwrap();
    let redirect_url = format!(
        "http://{}/credential-sink",
        redirect_target.local_addr().unwrap()
    );
    let (base_url, mock) = mock_server(2, move |request, stream| match request.path.as_str() {
        "/v1/chat/completions" => {
            write!(stream, "HTTP/1.1 307 Temporary Redirect\r\nLocation: {redirect_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        }
        "/v1/embeddings" => {
            let body = vec![b' '; 256 * 1024 + 1];
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n", body.len()).unwrap();
            stream.write_all(&body).unwrap();
            if let Err(error) = stream.write_all(b"\r\n0\r\n\r\n") {
                assert!(
                    matches!(
                        error.kind(),
                        std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                    ),
                    "unexpected error finishing oversized response: {error}"
                );
            }
        }
        _ => panic!("unexpected inference path: {}", request.path),
    });
    let (_directory, store) = store_with_config(&all_endpoints(&base_url));
    let chat = store.test_model(EndpointKind::Openai, None).unwrap();
    assert_failure(&chat, "redirect", Some(307));
    assert_eq!(chat.chat_id.as_deref(), Some("default"));
    assert_eq!(
        redirect_target.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let embedding = store.test_model(EndpointKind::Embedding, None).unwrap();
    assert_failure(&embedding, "response_too_large", Some(200));
    mock.join().unwrap();
}

fn assert_failure(result: &ModelTestResult, code: &str, status: Option<u16>) {
    assert!(!result.ok);
    assert_eq!(result.code, code);
    assert_eq!(result.status, status);
    assert!(result.audio_mime.is_none());
    assert!(result.audio_base64.is_none());
}
