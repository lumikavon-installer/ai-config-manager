use ai_config_core::agent::{self, AgentOp, AgentPaths, RestRequest};
use ai_config_core::sync::SyncStore;
use ai_config_core::{Error, Store};
use std::{
    fs,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use tauri::Emitter;
use zeroize::Zeroizing;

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
            let app = app.clone();
            let store = store.clone();
            let sync = sync.clone();
            thread::spawn(move || {
                let handler = |op: AgentOp| {
                    let config_changed = matches!(
                        &op,
                        AgentOp::Save { .. } | AgentOp::SaveEndpoint { .. } | AgentOp::SyncRun
                    );
                    let sync_changed = !matches!(
                        &op,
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
                            | AgentOp::Save { .. }
                            | AgentOp::SyncRead
                            | AgentOp::SyncHistory
                            | AgentOp::SyncTestRepository { .. }
                    );
                    let result = agent::dispatch(&store, &sync, op);
                    if config_changed {
                        let _ = app.emit("config-changed", ());
                    }
                    if sync_changed {
                        let _ = app.emit("sync-changed", ());
                    }
                    result
                };
                let rest = |request: RestRequest| {
                    let changed = request.method != "GET"
                        && request.path.starts_with("/sync/")
                        && request.path != "/sync/test";
                    let response = crate::rest_api::handle_rest(&store, &sync, &request);
                    if changed {
                        let _ = app.emit("sync-changed", ());
                        if request.path == "/sync/run" {
                            let _ = app.emit("config-changed", ());
                        }
                    }
                    response
                };
                let _ = agent::serve_stream_with_rest(stream, &token, &handler, &rest);
            });
        })
    }

    fn start_at(
        paths: AgentPaths,
        serve: impl Fn(agent::Stream, Arc<Zeroizing<String>>) + Send + 'static,
    ) -> Result<Self, Error> {
        let lease = agent::lock_server(&paths.socket)?;
        // The bind check also detects a listener from before the lease was introduced.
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
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let join = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // Winsock accepts with the listener's nonblocking mode.
                        // The protocol reader must wait for a complete request.
                        if stream
                            .set_nonblocking(false)
                            .and_then(|_| stream.set_read_timeout(Some(Duration::from_secs(20))))
                            .and_then(|_| stream.set_write_timeout(Some(Duration::from_secs(20))))
                            .is_err()
                        {
                            continue;
                        }
                        serve(stream, token.clone());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(100));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(200)),
                }
            }
            drop(listener);
            let _ = fs::remove_file(&paths.socket);
            let _ = fs::remove_file(&paths.token);
            drop(lease);
        });
        Ok(Self {
            stop,
            join: Mutex::new(Some(join)),
        })
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut join) = self.join.lock() {
            if let Some(join) = join.take() {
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

fn protocol_error() -> Error {
    Error {
        code: "AGENT_PROTOCOL".into(),
        message: "The local agent interface could not be started.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
