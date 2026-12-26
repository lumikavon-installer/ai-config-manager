use ai_config_core::agent::{self, AgentOp, AgentPaths, RestRequest};
use ai_config_core::sync::SyncStore;
use ai_config_core::{EndpointKind, Error, Store};
use std::{
    fs,
    io::{self, Read, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tauri::Emitter;
use zeroize::{Zeroize, Zeroizing};

const MAX_CLIENTS: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(20);
const REGISTRATION_RETRY_TIMEOUT: Duration = Duration::from_secs(5);
const CONFIG_CHANGED: &str = "config-changed";
const SYNC_CHANGED: &str = "sync-changed";

struct Connection {
    stream: agent::Stream,
    stop: Arc<AtomicBool>,
    read_deadline: Instant,
    response: Zeroizing<Vec<u8>>,
}

impl Read for Connection {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let remaining = self.read_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || self.stop.load(Ordering::Acquire) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(remaining))?;
        let count = self.stream.read(buffer)?;
        if self.stop.load(Ordering::Acquire) {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Ok(count)
    }
}

impl Write for Connection {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // serde_json emits even punctuation as separate writes. Batch small
        // fragments without retaining credential-bearing responses after flush.
        if self.response.len() + bytes.len() > self.response.capacity() {
            self.flush()?;
        }
        if bytes.len() >= self.response.capacity() {
            return self.stream.write(bytes);
        }
        self.response.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.write_all(&self.response)?;
        self.response.as_mut_slice().zeroize();
        self.response.clear();
        self.stream.flush()
    }
}

struct Endpoint {
    paths: AgentPaths,
    _lease: fs::File,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.paths.socket);
        let _ = fs::remove_file(&self.paths.token);
    }
}

pub struct AgentServer {
    stop: Arc<AtomicBool>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl AgentServer {
    pub fn start(
        app: tauri::AppHandle,
        store: Arc<Store>,
        sync: Arc<SyncStore>,
    ) -> Result<Self, Error> {
        Self::start_at(agent::paths()?, move |stream, token| {
            let _ = serve_connection(stream, &token, &store, &sync, |event| {
                let _ = app.emit(event, ());
            });
        })
    }

    fn start_at(
        paths: AgentPaths,
        serve: impl Fn(Connection, Arc<Zeroizing<String>>) + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        let bind = || {
            let lease = agent::lock_server(&paths.socket)?;
            let listener = agent::bind(&paths.socket)?;
            let token = Arc::new(Zeroizing::new(agent::new_token()));
            let setup = listener
                .set_nonblocking(true)
                .map_err(|_| protocol_error())
                .and_then(|()| agent::write_token(&paths.token, &token));
            if let Err(error) = setup {
                drop(listener);
                let _ = fs::remove_file(&paths.socket);
                return Err(error);
            }
            Ok((lease, listener, token))
        };
        // A retiring process may still hold the lease during a quick restart.
        let mut delays = [25, 50, 100, 200].into_iter();
        let (lease, listener, token) = loop {
            match bind() {
                Err(error)
                    if matches!(
                        error.code.as_str(),
                        "AGENT_IN_USE" | "AGENT_UNAVAILABLE" | "IO"
                    ) =>
                {
                    let Some(delay) = delays.next() else {
                        return Err(error);
                    };
                    thread::sleep(Duration::from_millis(delay));
                }
                result => break result?,
            }
        };
        let endpoint = Endpoint {
            paths,
            _lease: lease,
        };
        let serve = Arc::new(serve);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let join = thread::Builder::new()
            .name("agent-listener".into())
            .spawn(move || {
                while !stop_flag.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            // One listener reference plus one per worker. Refuse overload
                            // before a queued write outlives the client's timeout.
                            if Arc::strong_count(&serve) > MAX_CLIENTS {
                                continue;
                            }
                            // Winsock accepts with the listener's nonblocking mode.
                            // The protocol reader must wait for a complete request.
                            if stream
                                .set_nonblocking(false)
                                .and_then(|_| stream.set_write_timeout(Some(IO_TIMEOUT)))
                                .is_err()
                            {
                                continue;
                            }
                            let serve = serve.clone();
                            let token = token.clone();
                            let connection = Connection {
                                stream,
                                stop: stop_flag.clone(),
                                read_deadline: Instant::now() + IO_TIMEOUT,
                                response: Zeroizing::new(Vec::with_capacity(8192)),
                            };
                            if thread::Builder::new()
                                .name("agent-request".into())
                                .spawn(move || serve(connection, token))
                                .is_err()
                            {
                                thread::park_timeout(Duration::from_millis(50));
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::park_timeout(Duration::from_millis(20));
                        }
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::Interrupted
                                    | io::ErrorKind::ConnectionAborted
                                    | io::ErrorKind::ConnectionReset
                            ) =>
                        {
                            continue
                        }
                        Err(_) => thread::park_timeout(Duration::from_millis(200)),
                    }
                }
                drop(listener);
                drop(endpoint);
            })
            .map_err(|_| protocol_error())?;
        Ok(Self {
            stop,
            join: Mutex::new(Some(join)),
        })
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut join) = self.join.lock() {
            if let Some(join) = join.take() {
                join.thread().unpark();
                let _ = join.join();
            }
        }
    }
}

impl Drop for AgentServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn serve_connection(
    stream: Connection,
    token: &str,
    store: &Store,
    sync: &SyncStore,
    emit: impl Fn(&'static str),
) -> io::Result<()> {
    let stop = stream.stop.clone();
    let json = |op| {
        let events = json_events(&op);
        let result = match op {
            AgentOp::SyncRegisterApplication { request } => retry_registration(
                &stop,
                || {
                    agent::dispatch(
                        store,
                        sync,
                        AgentOp::SyncRegisterApplication {
                            request: request.clone(),
                        },
                    )
                },
                |result| matches!(result, Err(error) if error.code == "SYNC_BUSY"),
            ),
            _ => agent::dispatch(store, sync, op),
        };
        events.iter().copied().for_each(&emit);
        result
    };
    let rest = |request: RestRequest| {
        let method = request.method.as_str();
        let path = request.path.as_str();
        let dispatch = || crate::rest_api::handle_rest(store, sync, &request);
        let response = if (method, path) == ("POST", "/sync/applications") {
            retry_registration(&stop, dispatch, |response| {
                response.status == 409
                    && serde_json::from_slice::<agent::AgentReply>(&response.body).is_ok_and(
                        |reply| {
                            !reply.ok
                                && matches!(&reply.error, Some(error) if error.code == "SYNC_BUSY")
                        },
                    )
            })
        } else {
            dispatch()
        };
        rest_events(method, path).iter().copied().for_each(&emit);
        response
    };
    agent::serve_stream_with_rest(stream, token, &json, &rest)
}

fn json_events(op: &AgentOp) -> &'static [&'static str] {
    match op {
        AgentOp::Save { .. }
        | AgentOp::SaveChatModel { .. }
        | AgentOp::RemoveChatModel { .. }
        | AgentOp::SetDefaultChatModel { .. } => &[CONFIG_CHANGED],
        AgentOp::SaveEndpoint { .. } | AgentOp::SyncRun => &[CONFIG_CHANGED, SYNC_CHANGED],
        AgentOp::SyncSaveSettings { .. }
        | AgentOp::SyncSaveBackupTargets { .. }
        | AgentOp::SyncAddItem { .. }
        | AgentOp::SyncSetItemEnabled { .. }
        | AgentOp::SyncRemoveItem { .. }
        | AgentOp::SyncRunApplication { .. }
        | AgentOp::SyncSetApplicationAutoSync { .. }
        | AgentOp::SyncRegisterApplication { .. }
        | AgentOp::SyncApplicationChanged { .. }
        | AgentOp::SyncSavePolicy { .. }
        | AgentOp::SyncCleanup => &[SYNC_CHANGED],
        AgentOp::Ping
        | AgentOp::Read
        | AgentOp::ReadDecrypted
        | AgentOp::ReadEndpoint { .. }
        | AgentOp::ReadEndpointDecrypted { .. }
        | AgentOp::TestEndpoint { .. }
        | AgentOp::CheckEndpoint { .. }
        | AgentOp::Check
        | AgentOp::History
        | AgentOp::Test
        | AgentOp::ChatModels
        | AgentOp::TestModel { .. }
        | AgentOp::TestAllModels { .. }
        | AgentOp::SyncRead
        | AgentOp::SyncHistory
        | AgentOp::SyncTestRepository { .. } => &[],
    }
}

fn rest_events(method: &str, path: &str) -> &'static [&'static str] {
    match (method, path) {
        (
            "POST",
            "/ai-config/chat-models"
            | "/ai-config/chat-models/remove"
            | "/ai-config/chat-models/default",
        ) => &[CONFIG_CHANGED],
        ("POST", path)
            if path
                .strip_prefix("/ai-config/endpoints/")
                .is_some_and(|kind| {
                    EndpointKind::from_key(kind.trim_end_matches('/')).is_some()
                }) =>
        {
            &[CONFIG_CHANGED]
        }
        ("POST", "/sync/run") => &[SYNC_CHANGED, CONFIG_CHANGED],
        (
            "POST",
            "/sync/settings"
            | "/sync/backup-targets"
            | "/sync/items"
            | "/sync/applications"
            | "/sync/policy"
            | "/sync/history/cleanup",
        ) => &[SYNC_CHANGED],
        ("POST", path) if path.starts_with("/sync/applications/") && path.ends_with("/run") => {
            &[SYNC_CHANGED]
        }
        ("PATCH", path)
            if path.starts_with("/sync/applications/") && path.ends_with("/automation") =>
        {
            &[SYNC_CHANGED]
        }
        ("PATCH" | "DELETE", path)
            if path
                .strip_prefix("/sync/items/")
                .is_some_and(|id| !id.is_empty()) =>
        {
            &[SYNC_CHANGED]
        }
        _ => &[],
    }
}

fn retry_registration<T>(
    stop: &AtomicBool,
    mut register: impl FnMut() -> T,
    is_busy: impl Fn(&T) -> bool,
) -> T {
    // SYNC_BUSY means registration could not acquire the operation lock before writing.
    let deadline = Instant::now() + REGISTRATION_RETRY_TIMEOUT;
    let mut delay = Duration::from_millis(10);
    let mut response = register();
    while is_busy(&response) && !stop.load(Ordering::Acquire) {
        if deadline.saturating_duration_since(Instant::now()) < delay {
            break;
        }
        thread::sleep(delay);
        if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
            break;
        }
        response = register();
        delay = (delay * 2).min(Duration::from_millis(80));
    }
    response
}

fn protocol_error() -> Error {
    Error {
        code: "AGENT_PROTOCOL".into(),
        message: "The local agent interface could not be started.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ai_config_core::{sync::SyncSecrets, SecretKey, Vault};
    use serde_json::json;

    #[test]
    fn model_and_backup_agent_changes_notify_their_own_views() {
        let backup = json!({ "targets": [] });
        let model = json!({
            "id": "model", "base_url": "https://example.invalid", "model": "synthetic",
            "pricing": "free", "size": "small", "revision": "missing", "encrypt": false,
        });
        for (op, method, path, events) in [
            (
                json!({"op": "save_chat_model", "request": model}),
                "POST",
                "/ai-config/chat-models",
                &[CONFIG_CHANGED][..],
            ),
            (
                json!({"op": "remove_chat_model", "id": "model", "revision": "missing"}),
                "POST",
                "/ai-config/chat-models/remove",
                &[CONFIG_CHANGED][..],
            ),
            (
                json!({"op": "set_default_chat_model", "id": "model", "revision": "missing"}),
                "POST",
                "/ai-config/chat-models/default",
                &[CONFIG_CHANGED][..],
            ),
            (
                json!({"op": "chat_models"}),
                "GET",
                "/ai-config/chat-models",
                &[][..],
            ),
            (
                json!({"op": "test_model", "endpoint": "openai"}),
                "POST",
                "/ai-config/model-tests",
                &[][..],
            ),
            (
                json!({"op": "test_all_models"}),
                "POST",
                "/ai-config/model-tests/all",
                &[][..],
            ),
            (
                json!({"op": "sync_save_backup_targets", "request": backup}),
                "POST",
                "/sync/backup-targets",
                &[SYNC_CHANGED][..],
            ),
        ] {
            assert_eq!(json_events(&serde_json::from_value(op).unwrap()), events);
            assert_eq!(rest_events(method, path), events);
        }
    }

    #[test]
    fn registration_retries_only_explicit_busy_and_stops_retrying_on_shutdown() {
        let stop = AtomicBool::new(false);
        let is_busy = |code: &&str| *code == "SYNC_BUSY";
        let mut results = ["SYNC_BUSY", "SYNC_BUSY", "IO"].into_iter();
        assert_eq!(
            retry_registration(&stop, || results.next().unwrap(), is_busy),
            "IO"
        );
        let mut attempts = 0;
        assert_eq!(
            retry_registration(
                &stop,
                || {
                    attempts += 1;
                    stop.store(true, Ordering::Release);
                    "SYNC_BUSY"
                },
                is_busy
            ),
            "SYNC_BUSY"
        );
        assert_eq!(attempts, 1);
    }

    #[test]
    fn legacy_clients_register_concurrently_with_one_request_each() {
        struct NoVault;
        impl Vault for NoVault {
            fn get_key(&self) -> ai_config_core::Result<Option<SecretKey>> {
                panic!("unexpected vault read")
            }
            fn create_key(&self) -> ai_config_core::Result<SecretKey> {
                panic!("unexpected vault write")
            }
        }
        struct NoSyncSecrets;
        impl SyncSecrets for NoSyncSecrets {
            fn get(&self, _: &str) -> ai_config_core::Result<Option<String>> {
                panic!("unexpected sync secret read")
            }
            fn set(&self, _: &str, _: &str) -> ai_config_core::Result<()> {
                panic!("unexpected sync secret write")
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let paths = AgentPaths {
            socket: root.join("agent.sock"),
            token: root.join("agent.token"),
        };
        let store = Arc::new(Store::new(root.join("ai.yml"), Arc::new(NoVault)));
        let sync = Arc::new(SyncStore::new(
            root.join("sync.json"),
            store.clone(),
            Arc::new(NoSyncSecrets),
        ));
        let server_sync = sync.clone();
        let server = AgentServer::start_at(paths.clone(), move |stream, token| {
            serve_connection(stream, &token, &store, &server_sync, |event| {
                assert_eq!(event, SYNC_CHANGED)
            })
            .unwrap();
        })
        .unwrap();
        let token = Zeroizing::new(agent::read_token(&paths.token).unwrap());
        let callback = root.join("callback.sock");
        let clients = std::sync::Barrier::new(8);
        thread::scope(|scope| {
            for client in 0..8 {
                let request = json!({
                    "app_id": format!("client-{client}"), "app_name": "Client", "config_id": "settings",
                    "label": "Settings", "sync_interface": {"socket_path": callback, "path": "/config"},
                });
                let (clients, paths, token) = (&clients, &paths, &token);
                scope.spawn(move || {
                    clients.wait();
                    if client % 2 == 0 {
                        agent::request_at(&paths.socket, token, AgentOp::SyncRegisterApplication {
                            request: serde_json::from_value(request).unwrap(),
                        }).unwrap().into_result().unwrap();
                    } else {
                        let mut stream = agent::Stream::connect(&paths.socket).unwrap();
                        stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
                        let body = request.to_string();
                        write!(stream, "POST /sync/applications HTTP/1.1\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\n\r\n{body}", token.as_str(), body.len()).unwrap();
                        let mut response = String::new();
                        io::BufRead::read_line(&mut io::BufReader::new(stream), &mut response).unwrap();
                        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
                    }
                });
            }
        });
        let items = sync.view().items;
        for client in 0..8 {
            assert_eq!(
                items
                    .iter()
                    .filter(|item| item.id == format!("app:client-{client}:settings"))
                    .count(),
                1
            );
        }
        server.stop();
        assert!(!root.join("ai.yml").exists());
    }

    #[test]
    fn restart_waits_for_lease_and_partial_clients_do_not_block_requests() {
        let directory = tempfile::tempdir().unwrap();
        let paths = AgentPaths {
            socket: directory.path().join("agent.sock"),
            token: directory.path().join("agent.token"),
        };
        let lease = agent::lock_server(&paths.socket).unwrap();
        let retire = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            drop(lease);
        });
        let server = AgentServer::start_at(paths.clone(), |stream, token| {
            let _ = agent::serve_stream(stream, &token, &|_| {
                Ok(serde_json::json!({"items": vec!["synthetic"; 1024]}))
            });
        })
        .unwrap();
        retire.join().unwrap();
        let token = Zeroizing::new(agent::read_token(&paths.token).unwrap());
        let mut stalled = agent::Stream::connect(&paths.socket).unwrap();
        stalled.write_all(b"{").unwrap();
        let started = Instant::now();
        thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let response = agent::request_at(&paths.socket, &token, AgentOp::Ping)
                        .unwrap()
                        .into_result()
                        .unwrap();
                    assert_eq!(response["items"].as_array().unwrap().len(), 1024);
                });
            }
        });
        assert!(started.elapsed() < Duration::from_secs(3));
        server.stop();
        drop(stalled);
    }

    #[test]
    fn stopped_server_cannot_remove_its_successor() {
        let directory = tempfile::tempdir().unwrap();
        let paths = AgentPaths {
            socket: directory.path().join("agent.sock"),
            token: directory.path().join("agent.token"),
        };
        let start = || {
            AgentServer::start_at(paths.clone(), |stream, token| {
                let _ = agent::serve_stream(stream, &token, &|_| Ok(serde_json::Value::Null));
            })
        };
        let first = start().unwrap();
        let retired_token = Zeroizing::new(agent::read_token(&paths.token).unwrap());
        assert_eq!(start().err().unwrap().code, "AGENT_IN_USE");
        assert!(
            agent::request_at(&paths.socket, &retired_token, AgentOp::Ping)
                .unwrap()
                .ok
        );

        thread::scope(|scope| {
            scope.spawn(|| first.stop());
            first.stop();
        });
        assert!(!paths.socket.exists());
        assert!(agent::read_token(&paths.token).is_err());

        // Re-create the files left by an unclean exit at the same paths.
        drop(agent::bind(&paths.socket).unwrap());
        agent::write_token(&paths.token, &retired_token).unwrap();
        assert!(agent::request_at(&paths.socket, &retired_token, AgentOp::Ping).is_err());
        let successor = start().unwrap();
        first.stop();
        drop(first);
        let active_token = Zeroizing::new(agent::read_token(&paths.token).unwrap());
        assert!(*active_token != *retired_token);
        assert!(
            agent::request_at(&paths.socket, &active_token, AgentOp::Ping)
                .unwrap()
                .ok
        );
        drop(successor);
        assert!(!paths.socket.exists());
        assert!(agent::read_token(&paths.token).is_err());
    }
}
