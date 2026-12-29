//! Daemon tests on fake hardware, and the setup that they share. Nothing here touches USB.
//!
//! Small tests of one module stay in that module's file. Tests that need internals go
//! here, one file per topic. Tests that run the built binary go to the crate's `tests/`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::daemon::{self, Shared};
use crate::fake::{Behaviour, Fake, TIMING};

mod board;
mod flash;
mod guard;
mod leasing;
mod port;
mod serial;
mod socket;

const B: &str = "02:00:00:00:00:01";

struct Daemon {
    app: Router,
    fake: Fake,
    shared: Arc<Shared>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // Again if a board thread, which still runs, made a link meanwhile.
        for _ in 0..100 {
            if std::fs::remove_dir_all(&self.shared.ports).is_ok() {
                break;
            }
        }
    }
}

/// A path for a directory with links to ports.
fn ports_dir() -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("stellwerkd-{}-{n}.ports", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn start(devices: &[(&str, u32, Behaviour)], auto: bool) -> Daemon {
    let fake = Fake::default();
    fake.world().devices = devices
        .iter()
        .map(|(s, k, b)| (s.to_string(), *k, *b))
        .collect();
    let (tx, rx) = mpsc::channel();
    let ports = ports_dir();
    crate::port::prepare_dir(&ports).unwrap();
    let shared = Arc::new(Shared::new(tx, ports));
    daemon::spawn_discovery(fake.clone(), shared.clone(), rx, TIMING, auto);
    Daemon {
        app: crate::api::router(shared.clone()),
        fake,
        shared,
    }
}

impl Daemon {
    async fn call(
        &self,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, HashMap<String, String>, Vec<u8>) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let body = match body {
            Some(v) => {
                req = req.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let resp = self
            .app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp
            .headers()
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap().to_owned()))
            .collect();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, bytes.to_vec())
    }

    async fn json(
        &self,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let (s, _, b) = self.call(method, uri, token, body).await;
        (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }

    async fn board(&self, id: &str) -> Value {
        let (_, list) = self.json(Method::GET, "/boards", None, None).await;
        list.as_array()
            .unwrap()
            .iter()
            .find(|b| b["id"] == id)
            .cloned()
            .unwrap_or(Value::Null)
    }

    async fn wait_state(&self, id: &str, state: &str) -> Value {
        for _ in 0..300 {
            let b = self.board(id).await;
            if b["state"] == state {
                return b;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{id} never became {state}: {}", self.board(id).await);
    }

    /// The board was dropped and attached a second time, and the lease still works and
    /// can be released.
    async fn wait_reattached(&self, token: &str) {
        for _ in 0..300 {
            if self.fake.world().attaches == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(self.fake.world().attaches, 2);
        // Answered once the new attach is published; until then commands go to the old one.
        let attach = format!("/boards/{B}/attach");
        let (s, _, _) = self.call(Method::POST, &attach, None, None).await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        self.reset_works(token).await;
        assert_eq!(self.release(token).await.0, StatusCode::NO_CONTENT);
    }

    async fn release(&self, token: &str) -> (StatusCode, Value) {
        let uri = format!("/boards/{B}/lease");
        self.json(Method::DELETE, &uri, Some(token), None).await
    }

    /// Someone else's claim; returns its error code, or "ok".
    async fn claim_code(&self) -> String {
        let body = json!({"holder": "agent-2", "purpose": "p", "ttl_secs": 60});
        let uri = format!("/boards/{B}/lease");
        let (_, v) = self.json(Method::POST, &uri, None, Some(body)).await;
        v["code"].as_str().unwrap_or("ok").to_owned()
    }

    /// Start `op` (flash, reset or serial) and hold it on the board until `World::hold`
    /// is cleared.
    async fn hold(&self, op: &str, token: &str) -> tokio::task::JoinHandle<StatusCode> {
        self.fake.world().hold = true;
        let before = self.fake.world().started;
        let image = json!({"elf": "/fw/app.elf", "bootloader": "/fw/bl.bin",
                           "partition_table": "/fw/pt.bin", "app_partition": "ota_0"});
        let req = Request::post(format!("/boards/{B}/{op}"))
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(image.to_string()))
            .unwrap();
        let app = self.app.clone();
        let running = tokio::spawn(async move { app.oneshot(req).await.unwrap().status() });
        for _ in 0..300 {
            if self.fake.world().started > before {
                return running;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{op} never started");
    }

    async fn reset_works(&self, token: &str) {
        let uri = format!("/boards/{B}/reset");
        let (s, _, _) = self.call(Method::POST, &uri, Some(token), None).await;
        assert_eq!(s, StatusCode::NO_CONTENT);
    }

    async fn claim(&self, read: &str, ttl: u64) -> String {
        let body = json!({"holder": "agent-1", "purpose": "test", "read": read, "ttl_secs": ttl});
        let (s, v) = self
            .json(
                Method::POST,
                &format!("/boards/{B}/lease"),
                None,
                Some(body),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let token = v["token"].as_str().unwrap().to_owned();
        assert_eq!(token.len(), 32);
        token
    }

    async fn flash(&self, token: Option<&str>) -> (StatusCode, Value) {
        let body = json!({"elf": "/fw/app.elf", "bootloader": "/fw/bl.bin",
                          "partition_table": "/fw/pt.bin", "app_partition": "ota_0"});
        self.json(
            Method::POST,
            &format!("/boards/{B}/flash"),
            token,
            Some(body),
        )
        .await
    }

    fn feed(&self, bytes: &[u8]) {
        self.fake.world().input.extend(bytes);
    }
}
