//! Unit tests, and client tests against a fake daemon on a temporary Unix socket.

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

#[test]
fn durations() {
    assert_eq!(parse_ttl("10m").unwrap(), 600);
    assert_eq!(parse_ttl("45s").unwrap(), 45);
    assert_eq!(parse_ttl("0s").unwrap(), 0); // the daemon rejects it
    for bad in [
        "",
        "s",
        "m",
        "10",
        "10h",
        "1.5m",
        "+5s",
        "-5s",
        " 5s",
        "99999999999999999999m",
    ] {
        assert!(parse_ttl(bad).is_err(), "{bad:?}");
    }
    assert!(parse_ttl(&format!("{}m", u64::MAX / 2)).is_err());
}

#[test]
fn paths_become_absolute() {
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(absolute("fw.elf").unwrap(), cwd.join("fw.elf"));
    assert_eq!(absolute("build/a.bin").unwrap(), cwd.join("build/a.bin"));
    assert_eq!(absolute("/abs/fw.elf").unwrap(), Path::new("/abs/fw.elf"));
}

#[test]
fn args_mix_flags_and_positionals() {
    let argv = "flash B --token t fw.elf --bootloader b.bin --private";
    let mut a = Args::parse(argv.split(' ').map(String::from).collect()).unwrap();
    assert_eq!(a.pos, ["flash", "B", "fw.elf"]);
    assert!(a.private);
    assert_eq!(a.need("token").unwrap(), "t");
    assert!(a.need("partitions").is_err());
    let unused = a.done().unwrap_err().to_string();
    assert_eq!(unused, "not used by this command: --bootloader, --private");
    a.claim("stw claim", 60);
    a.get("bootloader");
    assert!(a.done().is_ok());
    assert!(Args::parse(vec!["--token".into()]).is_err());
    assert!(Args::parse(vec!["--nope".into(), "x".into()]).is_err());
}

#[test]
fn wait_takes_only_a_duration() {
    for (argv, wait) in [
        (&["claim", "--wait", ID][..], ""),
        (&["claim", ID, "--wait"], ""),
        (&["claim", "--wait", "10m", ID], "10m"),
        (&["claim", ID, "--wait", "10m"], "10m"),
        (&["claim", ID, "--wait", "--private"], ""),
    ] {
        let mut a = Args::parse(argv.iter().map(|s| s.to_string()).collect()).unwrap();
        assert_eq!(a.pos, ["claim", ID], "{argv:?}");
        assert_eq!(a.get("wait").as_deref(), Some(wait), "{argv:?}");
    }
    // Not a duration, so a third positional: a usage error, not a wait without a limit.
    let a = Args::parse(["claim", ID, "--wait", "10"].map(String::from).into()).unwrap();
    assert_eq!(a.pos, ["claim", ID, "10"]);
}

#[test]
fn discover_columns_align() {
    let board = |id: &str, chip: Option<&str>, state, lease| proto::Board {
        id: id.into(),
        chip: chip.map(Into::into),
        state,
        lease,
    };
    let boards = [
        board(
            ID,
            Some("esp32s3"),
            proto::BoardState::Attached,
            Some(lease_info("bob")),
        ),
        board(
            "AA:02",
            Some("IDCODE [0x5c25]"),
            proto::BoardState::Unsupported,
            None,
        ),
        board("AA:03", None, proto::BoardState::Absent, None),
    ];
    assert_eq!(
        board_table(&boards, &Names::default()),
        "SERIAL             CHIP             STATE        LEASE\n\
         02:00:00:00:00:01  esp32s3          attached     held by bob (test, public read, expires in 60s)\n\
         AA:02              IDCODE [0x5c25]  unsupported  -\n\
         AA:03              -                absent       -\n"
    );
    assert_eq!(
        board_table(&[], &Names::default()),
        "SERIAL  CHIP  STATE  LEASE\n"
    );

    let h = Home::new();
    h.config(&format!("[boards]\nsensor-board = \"{ID}\"\n"));
    assert_eq!(
        board_table(&boards, &h.get().load().unwrap()),
        "SERIAL             CHIP             STATE        LEASE                                            NAME\n\
         02:00:00:00:00:01  esp32s3          attached     held by bob (test, public read, expires in 60s)  sensor-board\n\
         AA:02              IDCODE [0x5c25]  unsupported  -\n\
         AA:03              -                absent       -\n"
    );
}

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
/// `plain` answers attach with a non-JSON error, board `AA:flaky` loses its lease.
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
            .delete(|State(log): State<Log>, h: HeaderMap| async move {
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

#[tokio::test]
async fn client_against_fake_daemon() {
    let (c, path) = serve().await;

    let boards = c.boards().await.unwrap();
    assert_eq!(boards[0].id, ID);
    assert_eq!(boards[0].lease.as_ref().unwrap().holder, "bob");

    c.attach(ID).await.unwrap();
    c.detach(ID).await.unwrap();
    assert_eq!(api(c.attach("nope").await.unwrap_err()).code, "absent");
    let plain = api(c.attach("plain").await.unwrap_err());
    assert_eq!(plain.code, "http");
    assert!(plain.message.contains("502") && plain.message.contains("boom"));

    let req = proto::ClaimRequest {
        holder: "me".into(),
        purpose: "stw claim".into(),
        read: ReadPolicy::Private,
        ttl_secs: 600,
    };
    let r = c.claim(ID, &req).await.unwrap();
    assert_eq!(r.token, TOKEN);
    assert_eq!(r.lease.holder, format!("{ID}/me"));
    assert_eq!(r.lease.read, ReadPolicy::Private);
    assert_eq!(r.lease.expires_in_secs, 600);
    let busy = api(c.claim("AA:busy", &req).await.unwrap_err());
    assert_eq!(busy.code, "busy");
    assert_eq!(busy.lease.unwrap().holder, "alice");

    assert_eq!(c.renew(ID, TOKEN, 60).await.unwrap().expires_in_secs, 60);
    let e = c.renew(ID, "bad", 60).await.unwrap_err();
    assert_eq!(e.to_string(), "not_held message");
    assert_eq!(api(e).code, "not_held");
    c.release(ID, TOKEN).await.unwrap();

    let flash = proto::FlashRequest {
        elf: absolute("fw.elf").unwrap(),
        bootloader: absolute("b.bin").unwrap(),
        partition_table: absolute("p.csv").unwrap(),
        app_partition: Some("factory".into()),
    };
    c.flash(ID, TOKEN, &flash).await.unwrap();
    assert_eq!(
        api(c.flash(ID, "bad", &flash).await.unwrap_err()).code,
        "not_held"
    );
    c.reset(ID, TOKEN).await.unwrap();
    assert_eq!(api(c.reset(ID, "bad").await.unwrap_err()).code, "not_held");

    let s = c.read_serial(ID, None, 7, 100).await.unwrap();
    let body = b"query since=7&wait_ms=100".to_vec();
    let next = 3 + body.len() as u64;
    assert_eq!(
        s,
        Serial {
            start: 3,
            next,
            data: body
        }
    );
    c.write_serial(ID, TOKEN, b"hi\n".to_vec()).await.unwrap();

    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn keep_returns_the_failed_renew() {
    let (c, path) = serve().await;
    // The first renew goes out at once; a bad token fails it.
    let e = lease::keep(&c, ID, "bad").await;
    assert_eq!(api(e).code, "not_held");
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn no_daemon_is_a_transport_error() {
    let path = std::env::temp_dir().join(format!("stw-{}-none.sock", std::process::id()));
    let e = Client::new(path.clone())
        .unwrap()
        .boards()
        .await
        .unwrap_err();
    assert!(matches!(&e, Error::Unreachable(p) if *p == path), "{e:?}");
    assert!(e.to_string().contains("not reachable at"), "{e}");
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

fn count(log: &Log, entry: &str) -> usize {
    log.lock().unwrap().iter().filter(|e| *e == entry).count()
}

#[tokio::test]
async fn mcp_tools_against_fake_daemon() {
    let (c, path, log) = serve_logged().await;
    let mut m = McpClient::start(c, mcp::IDLE).await;
    let b = json!({"board": ID});

    let tools = m.request("tools/list", json!({})).await;
    let mut names: Vec<_> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    names.sort();
    let want = [
        "claim_board",
        "flash",
        "list_boards",
        "release_board",
        "reset",
        "serial_read",
        "serial_write",
    ];
    assert_eq!(names, want);

    assert_eq!(
        m.call("list_boards", json!({})).await.unwrap()[0]["claimed_here"],
        false
    );
    let e = m.call("reset", b.clone()).await.unwrap_err();
    assert_eq!(e["code"], "not_claimed");

    let claim = json!({"board": ID, "purpose": "test fix"});
    let r = m.call("claim_board", claim.clone()).await.unwrap();
    let holder = format!("{ID}/me (mcp {})", std::process::id());
    assert_eq!(r["lease"]["holder"], holder);
    assert_eq!(r["lease"]["purpose"], "test fix");
    assert_eq!(r["lease"].get("token"), None);
    // Claiming again keeps the lease and renews it.
    let renews = count(&log, "renew 60");
    m.call("claim_board", claim).await.unwrap();
    assert!(count(&log, "renew 60") > renews);
    assert_eq!(
        m.call("list_boards", json!({})).await.unwrap()[0]["claimed_here"],
        true
    );

    let busy = json!({"board": "AA:busy", "purpose": "x"});
    let e = m.call("claim_board", busy).await.unwrap_err();
    assert_eq!(
        (&e["code"], &e["lease"]["holder"]),
        (&json!("busy"), &json!("alice"))
    );

    let mut flash = json!({
        "board": ID,
        "elf": "fw.elf",
        "bootloader": "/b/bootloader.bin",
        "partition_table": "/b/partitions.csv",
        "app_partition": "factory",
    });
    let e = m.call("flash", flash.clone()).await.unwrap_err();
    assert_eq!(e["code"], "bad_request");
    flash["elf"] = "/b/fw.elf".into();
    let r = m.call("flash", flash).await.unwrap();
    // serial_since is where the fake's output ends: 3 + its echoed query.
    let end = 3 + format!("query since={}&wait_ms=0", u64::MAX).len();
    assert_eq!(r["serial_since"], end);
    assert_eq!(count(&log, "renew 120"), 1, "flash needs 60 s left");
    assert_eq!(
        m.call("reset", b.clone()).await.unwrap()["serial_since"],
        end
    );

    let w = json!({"board": ID, "data": "hi\n"});
    assert_eq!(m.call("serial_write", w).await.unwrap()["written"], 3);
    let read = json!({"board": ID, "since": 0, "wait_ms": 100, "max_bytes": 5});
    let r = m.call("serial_read", read).await.unwrap();
    let want = json!({"start": 3, "next": 8, "dropped": 3, "truncated": true, "data": "query"});
    assert_eq!(r, want);
    // Unclaimed boards read without a token; no `since` reports nothing dropped.
    let r = m
        .call("serial_read", json!({"board": "AA:other"}))
        .await
        .unwrap();
    assert_eq!((&r["dropped"], &r["truncated"]), (&json!(0), &json!(false)));
    assert_eq!(r["data"], "query since=0&wait_ms=5000");
    let big = json!({"board": ID, "max_bytes": 70000});
    assert_eq!(
        m.call("serial_read", big).await.unwrap_err()["code"],
        "bad_request"
    );

    m.call("release_board", b.clone()).await.unwrap();
    assert_eq!(count(&log, "release"), 1);
    let e = m.call("release_board", b.clone()).await.unwrap_err();
    assert_eq!(e["code"], "not_claimed");

    // Stdin EOF releases what is still held.
    let claim = json!({"board": ID, "purpose": "again"});
    m.call("claim_board", claim).await.unwrap();
    m.close().await;
    assert_eq!(count(&log, "release"), 2);
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn mcp_reports_lost_and_idle_leases() {
    let (c, path, log) = serve_logged().await;
    let idle = Duration::from_secs(2);
    let mut m = McpClient::start(c, idle).await;

    // The first renew goes out at once and fails for `flaky`.
    let flaky = json!({"board": "AA:flaky", "purpose": "x"});
    m.call("claim_board", flaky).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let w = json!({"board": "AA:flaky", "data": "x"});
    let e = m.call("serial_write", w.clone()).await.unwrap_err();
    assert_eq!(e["code"], "lease_lost");
    assert!(
        e["message"].as_str().unwrap().contains("not_held message"),
        "{e}"
    );
    let e = m.call("serial_write", w).await.unwrap_err();
    assert_eq!(e["code"], "not_claimed", "lease_lost is reported once");

    // Any call naming the board, serial_read included, resets the idle timer.
    let b = json!({"board": ID});
    m.call("claim_board", json!({"board": ID, "purpose": "x"}))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let read = json!({"board": ID, "wait_ms": 0});
    m.call("serial_read", read).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    m.call("reset", b.clone()).await.unwrap();
    assert_eq!(count(&log, "release"), 0);

    tokio::time::sleep(Duration::from_millis(2800)).await;
    assert_eq!(count(&log, "release"), 1);
    let e = m.call("reset", b).await.unwrap_err();
    let msg = format!("lease on {ID} released after 2 s without a tool call; claim_board again");
    assert_eq!(
        (&e["code"], &e["message"]),
        (&json!("lease_lost"), &json!(msg))
    );
    m.close().await;
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn mcp_without_daemon_is_unreachable() {
    let path = std::env::temp_dir().join(format!("stw-{}-mcp-none.sock", std::process::id()));
    let mut m = McpClient::start(Client::new(path).unwrap(), mcp::IDLE).await;
    let e = m.call("list_boards", json!({})).await.unwrap_err();
    assert_eq!(e["code"], "unreachable");
    m.close().await;
}

/// Every connection gets `answer` to its request and is closed.
async fn mcp_list_error(name: &str, answer: &'static str) -> Value {
    let path = std::env::temp_dir().join(format!("stw-{}-{name}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            assert!(s.read(&mut [0; 4096]).await.unwrap() > 0);
            s.write_all(answer.as_bytes()).await.unwrap();
        }
    });
    let mut m = McpClient::start(Client::new(path.clone()).unwrap(), mcp::IDLE).await;
    let e = m.call("list_boards", json!({})).await.unwrap_err();
    m.close().await;
    let _ = std::fs::remove_file(path);
    e
}

#[tokio::test]
async fn mcp_tells_a_lost_answer_from_a_bad_one() {
    let e = mcp_list_error("lost", "").await;
    assert_eq!(e["code"], "no_answer", "{e}");
    let cut = "HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n[";
    let e = mcp_list_error("cut", cut).await;
    assert_eq!(e["code"], "no_answer", "{e}");
    let bad = "HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\nnope";
    let e = mcp_list_error("bad", bad).await;
    assert_eq!(e["code"], "http", "{e}");
}

/// The clock is paused, so it jumps to the next timer once nothing else can run.
#[tokio::test(start_paused = true)]
async fn only_listing_times_out() {
    let path = std::env::temp_dir().join(format!("stw-{}-stall.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    // Never accepts, so nothing is ever answered.
    let _listener = tokio::net::UnixListener::bind(&path).unwrap();
    let c = Client::new(path.clone()).unwrap();
    match c.boards().await.unwrap_err() {
        Error::Http(e) => assert!(e.is_timeout(), "{e:?}"),
        e => panic!("{e}"),
    }
    let hour = Duration::from_secs(3600);
    let renew = tokio::time::timeout(hour, c.renew(ID, TOKEN, 60)).await;
    assert!(renew.is_err(), "{renew:?}");
    let _ = std::fs::remove_file(path);
}
