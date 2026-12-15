//! Unit tests, and client tests against a fake daemon on a temporary Unix socket.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use axum::Json;
use axum::Router;
use axum::extract::Path as UrlPath;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use stellwerk_proto::{self as proto, ErrorBody, LeaseInfo, ReadPolicy};

use crate::client::{Client, Error, Serial};
use crate::{Args, absolute, board_table, lease, parse_ttl};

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
fn discover_columns_align() {
    let board = |id: &str, chip: Option<&str>, state, lease| proto::Board {
        id: id.into(),
        chip: chip.map(Into::into),
        state,
        lease,
    };
    let table = board_table(&[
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
    ]);
    assert_eq!(
        table,
        "80:B5:4E:E9:98:74  esp32s3          attached     held by bob (test, public read, expires in 60s)\n\
         AA:02              IDCODE [0x5c25]  unsupported  -\n\
         AA:03              -                absent       -\n"
    );
    assert_eq!(board_table(&[]), "");
}

const ID: &str = "80:B5:4E:E9:98:74";
const TOKEN: &str = "00112233445566778899aabbccddeeff";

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

/// A fake stellwerkd: board `ID` is free, board `busy` is held by `alice`, board
/// `plain` answers attach with a non-JSON error.
fn fake() -> Router {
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
                |UrlPath(id): UrlPath<String>, Json(req): Json<proto::ClaimRequest>| async move {
                    if id == "busy" {
                        return err(StatusCode::CONFLICT, "busy", Some(lease_info("alice")));
                    }
                    // Echo the id and request back, to check what was sent.
                    Json(proto::ClaimResponse {
                        token: TOKEN.into(),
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
                |h: HeaderMap, Json(req): Json<proto::RenewRequest>| async move {
                    if !authed(&h) {
                        return err(StatusCode::FORBIDDEN, "not_held", None);
                    }
                    let mut l = lease_info("me");
                    l.expires_in_secs = req.ttl_secs;
                    Json(l).into_response()
                },
            )
            .delete(|h: HeaderMap| async move {
                match authed(&h) {
                    true => StatusCode::NO_CONTENT.into_response(),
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
                    } else if req.elf.is_absolute() && req.app_partition == "factory" {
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
}

/// Serve [`fake`] on a fresh socket in the temp dir; returns a client for it.
async fn serve() -> (Client, PathBuf) {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("stw-{}-{n}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    tokio::spawn(async move { axum::serve(listener, fake()).await });
    (Client::new(path.clone()).unwrap(), path)
}

fn api(e: Error) -> ErrorBody {
    match e {
        Error::Api(b) => b,
        Error::Http(e) => panic!("not an API error: {e}"),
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
    let busy = api(c.claim("busy", &req).await.unwrap_err());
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
        app_partition: "factory".into(),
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
    let e = Client::new(path).unwrap().boards().await.unwrap_err();
    assert!(matches!(e, Error::Http(_)), "{e}");
}
