//! Tests of the client side, and the setup that they share: a fake daemon on a temporary
//! Unix socket, and an MCP client.
//!
//! Small tests of one module stay in that module's file. Tests that need internals go
//! here, one file per topic. Tests that run the built binary go to the crate's `tests/`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rmcp::ServiceExt;
use serde_json::{Value, json};
use stellwerk_proto::{self as proto, ErrorBody, LeaseInfo, ReadPolicy};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::client::{Client, Error, Serial};
use crate::names::tests::Home;
use crate::names::{Config, Names};
use crate::{Args, absolute, board_table, lease, mcp, parse_ttl};

mod args;
mod client;
mod e2e;
mod mcp_server;

const ID: &str = "02:00:00:00:00:01";
const TOKEN: &str = "00112233445566778899aabbccddeeff";
/// Token of board `AA:flaky`: every renew of it fails.
const FLAKY: &str = "ffffffffffffffffffffffffffffffff";

/// What the fake was asked to do: `claim <holder>`, `renew <ttl>`, `release`.
type Log = Arc<Mutex<Vec<String>>>;

fn lease_info(holder: &str) -> LeaseInfo {
    LeaseInfo {
        holder: holder.into(),
        purpose: "test".into(),
        read: ReadPolicy::Public,
        expires_in_secs: 60,
    }
}

fn err(status: StatusCode, code: &str, lease: Option<LeaseInfo>) -> Response {
    let body = ErrorBody {
        code: code.into(),
        message: format!("{code} message"),
        lease,
    };
    (status, Json(body)).into_response()
}

fn authed(h: &HeaderMap) -> bool {
    h.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {TOKEN}"))
}

/// A fake stellwerkd: board `ID` is free, board `AA:busy` is held by `alice`, board
/// `plain` answers attach with a non-JSON error, board `AA:flaky` loses its lease, board
/// `AA:running` refuses the first two releases.
fn fake(log: Log) -> Router {
    Router::new()
        .route(
            "/boards",
            get(|| async {
                Json(vec![proto::Board {
                    id: ID.into(),
                    chip: Some("esp32s3".into()),
                    state: proto::BoardState::Attached,
                    lease: Some(lease_info("bob")),
                }])
            }),
        )
        .route(
            "/boards/{id}/attach",
            post(|UrlPath(id): UrlPath<String>| async move {
                match id.as_str() {
                    ID => StatusCode::NO_CONTENT.into_response(),
                    "plain" => (StatusCode::BAD_GATEWAY, "boom").into_response(),
                    _ => err(StatusCode::NOT_FOUND, "absent", None),
                }
            }),
        )
        .route(
            "/boards/{id}/lease",
            post(
                |State(log): State<Log>,
                 UrlPath(id): UrlPath<String>,
                 Json(req): Json<proto::ClaimRequest>| async move {
                    if id == "AA:busy" {
                        return err(StatusCode::CONFLICT, "busy", Some(lease_info("alice")));
                    }
                    log.lock().unwrap().push(format!("claim {}", req.holder));
                    // Echo the id and request back, to check what was sent.
                    Json(proto::ClaimResponse {
                        token: if id == "AA:flaky" { FLAKY } else { TOKEN }.into(),
                        lease: LeaseInfo {
                            holder: format!("{id}/{}", req.holder),
                            purpose: req.purpose,
                            read: req.read,
                            expires_in_secs: req.ttl_secs,
                        },
                    })
                    .into_response()
                },
            )
            .put(
                |State(log): State<Log>,
                 h: HeaderMap,
                 Json(req): Json<proto::RenewRequest>| async move {
                    log.lock().unwrap().push(format!("renew {}", req.ttl_secs));
                    if !authed(&h) {
                        return err(StatusCode::FORBIDDEN, "not_held", None);
                    }
                    let mut l = lease_info("me");
                    l.expires_in_secs = req.ttl_secs;
                    Json(l).into_response()
                },
            )
            .delete(|State(log): State<Log>, UrlPath(id): UrlPath<String>, h: HeaderMap| async move {
                let refused = |l: &Vec<String>| l.iter().filter(|e| *e == "refused").count();
                if id == "AA:running" && refused(&log.lock().unwrap()) < 2 {
                    log.lock().unwrap().push("refused".into());
                    return err(StatusCode::CONFLICT, "running", None);
                }
                match authed(&h) {
                    true => {
                        log.lock().unwrap().push("release".into());
                        StatusCode::NO_CONTENT.into_response()
                    }
                    false => err(StatusCode::FORBIDDEN, "not_held", None),
                }
            }),
        )
        .route(
            "/boards/{id}/detach",
            post(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/boards/{id}/reset",
            post(|h: HeaderMap| async move {
                match authed(&h) {
                    true => StatusCode::NO_CONTENT.into_response(),
                    false => err(StatusCode::FORBIDDEN, "not_held", None),
                }
            }),
        )
        .route(
            "/boards/{id}/flash",
            post(
                |h: HeaderMap, Json(req): Json<proto::FlashRequest>| async move {
                    if !authed(&h) {
                        err(StatusCode::FORBIDDEN, "not_held", None)
                    } else if req.elf.is_absolute() && req.app_partition.as_deref() == Some("factory") {
                        StatusCode::NO_CONTENT.into_response()
                    } else {
                        err(StatusCode::BAD_REQUEST, "bad_request", None)
                    }
                },
            ),
        )
        .route(
            "/boards/{id}/serial",
            get(
                |axum::extract::RawQuery(q): axum::extract::RawQuery| async move {
                    let q = q.unwrap_or_default();
                    let body = format!("query {q}");
                    let headers = [
                        (proto::SERIAL_START_HEADER, "3".to_string()),
                        (proto::SERIAL_NEXT_HEADER, (3 + body.len()).to_string()),
                    ];
                    (headers, body)
                },
            )
            .post(|h: HeaderMap, body: axum::body::Bytes| async move {
                match authed(&h) && &body[..] == b"hi\n" {
                    true => StatusCode::NO_CONTENT.into_response(),
                    false => err(StatusCode::FORBIDDEN, "not_held", None),
                }
            }),
        )
        .with_state(log)
}

/// Serve [`fake`] on a fresh socket in the temp dir; returns a client for it.
async fn serve() -> (Client, PathBuf) {
    let (c, path, _) = serve_logged().await;
    (c, path)
}

async fn serve_logged() -> (Client, PathBuf, Log) {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("stw-{}-{n}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let log = Log::default();
    let app = fake(log.clone());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (Client::new(path.clone()).unwrap(), path, log)
}

fn api(e: Error) -> ErrorBody {
    match e {
        Error::Api(b) => b,
        e => panic!("not an API error: {e}"),
    }
}

/// An MCP client talking JSON-RPC lines to an [`mcp::Server`] over an in-memory pipe.
pub(crate) struct McpClient {
    tx: tokio::io::DuplexStream,
    rx: tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    id: u64,
    /// Ends after stdin EOF, once the server has released its leases.
    server: tokio::task::JoinHandle<()>,
}

impl McpClient {
    pub(crate) async fn start(c: Client, idle: Duration) -> Self {
        Self::serve(mcp::Server::new(c, Config::default(), "me", idle)).await
    }

    pub(crate) async fn serve(s: mcp::Server) -> Self {
        // One pipe per direction, so dropping `tx` is EOF on the server's stdin.
        let (tx, stdin) = tokio::io::duplex(1 << 16);
        let (stdout, rx) = tokio::io::duplex(1 << 16);
        let server = tokio::spawn(async move {
            let service = s.clone().serve((stdin, stdout)).await.unwrap();
            service.waiting().await.unwrap();
            s.release_all().await;
        });
        let mut m = McpClient {
            tx,
            rx: BufReader::new(rx).lines(),
            id: 0,
            server,
        };
        let init = json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"},
        });
        let r = m.request("initialize", init).await;
        assert_eq!(r["serverInfo"]["name"], "stw");
        m.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        m
    }

    async fn send(&mut self, msg: Value) {
        let line = format!("{msg}\n");
        self.tx.write_all(line.as_bytes()).await.unwrap();
    }

    pub(crate) async fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let id = self.id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        let line = self.rx.next_line().await.unwrap().unwrap();
        let mut r: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(r["id"], id, "{line}");
        r["result"].take()
    }

    /// Calls a tool; returns its JSON result, or Err with its error body.
    pub(crate) async fn call(&mut self, tool: &str, args: Value) -> Result<Value, Value> {
        let r = self
            .request("tools/call", json!({"name": tool, "arguments": args}))
            .await;
        tool_result(r)
    }

    /// Calls a tool without waiting for its answer.
    pub(crate) async fn start_call(&mut self, tool: &str, args: Value) {
        self.id += 1;
        let params = json!({"name": tool, "arguments": args});
        self.send(
            json!({"jsonrpc": "2.0", "id": self.id, "method": "tools/call", "params": params}),
        )
        .await;
    }

    /// The next answer to a [`McpClient::start_call`], whichever comes first.
    pub(crate) async fn answer(&mut self) -> Result<Value, Value> {
        let line = self.rx.next_line().await.unwrap().unwrap();
        let mut r: Value = serde_json::from_str(&line).unwrap();
        tool_result(r["result"].take())
    }

    /// Calls a tool twice without waiting in between; the answers come in any order.
    pub(crate) async fn call_twice(
        &mut self,
        tool: &str,
        args: Value,
    ) -> [Result<Value, Value>; 2] {
        self.start_call(tool, args.clone()).await;
        self.start_call(tool, args).await;
        [self.answer().await, self.answer().await]
    }

    /// Closes stdin and waits until the server has stopped.
    pub(crate) async fn close(self) {
        drop(self.tx);
        self.server.await.unwrap();
    }
}

fn tool_result(r: Value) -> Result<Value, Value> {
    let body = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
    if r["isError"] == true {
        Err(body)
    } else {
        Ok(body)
    }
}
