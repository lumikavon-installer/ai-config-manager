use ai_config_core::{
    agent::{self, AgentOp},
    sync::{ApplicationRegistration, SyncSecrets, SyncStore},
    Result, SecretKey, Store, Vault,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Barrier, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Default)]
struct MemorySecrets(Mutex<HashMap<String, String>>);

impl SyncSecrets for MemorySecrets {
    fn get(&self, account: &str) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(account).cloned())
    }

    fn set(&self, account: &str, value: &str) -> Result<()> {
        self.0.lock().unwrap().insert(account.into(), value.into());
        Ok(())
    }
}

struct NoVault;

impl Vault for NoVault {
    fn get_key(&self) -> Result<Option<SecretKey>> {
        panic!("registration must not read credentials")
    }

    fn create_key(&self) -> Result<SecretKey> {
        panic!("registration must not create credentials")
    }
}

#[test]
fn concurrent_clients_register_without_losing_items() {
    const CLIENTS: usize = 8;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let socket = root.join("agent.sock");
    let callback = root.join("callback.sock");
    assert!(callback.to_string_lossy().len() <= 100);
    let listener = agent::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let token = agent::new_token();
    let store = Arc::new(Store::new(root.join("ai.yml"), Arc::new(NoVault)));
    let sync = Arc::new(SyncStore::new(
        root.join("sync.json"),
        store.clone(),
        Arc::new(MemorySecrets::default()),
    ));
    let stopped = Arc::new(AtomicBool::new(false));
    let server = {
        let stopped = stopped.clone();
        let token = token.clone();
        thread::spawn(move || {
            let mut workers = Vec::new();
            while !stopped.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(10)))
                            .unwrap();
                        let token = token.clone();
                        let store = store.clone();
                        let sync = sync.clone();
                        workers.push(thread::spawn(move || {
                            agent::serve_stream(stream, &token, &|op| {
                                agent::dispatch(&store, &sync, op)
                            })
                            .unwrap();
                        }));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("accept failed: {error}"),
                }
            }
            for worker in workers {
                worker.join().unwrap();
            }
        })
    };

    let barrier = Arc::new(Barrier::new(CLIENTS));
    let clients: Vec<_> = (0..CLIENTS)
        .map(|index| {
            let barrier = barrier.clone();
            let socket = socket.clone();
            let callback = callback.clone();
            let token = token.clone();
            thread::spawn(move || {
                let id = format!("client-{index}");
                let request: ApplicationRegistration = serde_json::from_value(json!({
                    "app_id": id, "app_name": "Client", "config_id": "settings",
                    "label": "Settings", "enabled": true,
                    "sync_interface": {"socket_path": callback, "path": "/config"},
                }))
                .unwrap();
                barrier.wait();
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    let reply = agent::request_at(
                        &socket,
                        &token,
                        AgentOp::SyncRegisterApplication {
                            request: request.clone(),
                        },
                    )
                    .unwrap();
                    match reply.into_result() {
                        Ok(view) => {
                            assert!(view["items"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .any(|item| { item["id"] == format!("app:{id}:settings") }));
                            break;
                        }
                        Err(error) if error.code == "SYNC_BUSY" && Instant::now() < deadline => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => panic!("registration failed: {}", error.code),
                    }
                }
            })
        })
        .collect();
    for client in clients {
        client.join().unwrap();
    }
    let view: Value = agent::request_at(&socket, &token, AgentOp::SyncRead)
        .unwrap()
        .into_result()
        .unwrap();
    let items = view["items"].as_array().unwrap();
    for index in 0..CLIENTS {
        let id = format!("app:client-{index}:settings");
        assert_eq!(items.iter().filter(|item| item["id"] == id).count(), 1);
    }
    stopped.store(true, Ordering::Release);
    server.join().unwrap();
    assert!(!root.join("ai.yml").exists());
}
