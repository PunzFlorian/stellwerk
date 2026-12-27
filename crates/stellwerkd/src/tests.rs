//! Daemon tests on fake hardware: discovery, attach states, leases over HTTP, the
//! per-board thread and serial long-poll. Nothing here touches USB.

use std::collections::HashMap;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::daemon::{self, Shared};
use crate::fake::{Behaviour, Fake, TIMING};

const B: &str = "02:00:00:00:00:01";

struct Daemon {
    app: Router,
    fake: Fake,
    shared: Arc<Shared>,
}

fn start(devices: &[(&str, u32, Behaviour)], auto: bool) -> Daemon {
    let fake = Fake::default();
    fake.world().devices = devices
        .iter()
        .map(|(s, k, b)| (s.to_string(), *k, *b))
        .collect();
    let (tx, rx) = mpsc::channel();
    let shared = Arc::new(Shared::new(tx));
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
        self.wait_state(B, "attached").await;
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

#[tokio::test]
async fn auto_attach_claim_flash_and_auth() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    let b = d.wait_state(B, "attached").await;
    assert_eq!(b["chip"], "esp32s3");
    assert_eq!(b["lease"], Value::Null);

    let token = d.claim("public", 600).await;
    assert_eq!(d.board(B).await["lease"]["holder"], "agent-1");

    assert_eq!(d.flash(Some(&token)).await.0, StatusCode::NO_CONTENT);
    assert_eq!(d.fake.world().log, ["flash /fw/app.elf"]);

    let (s, v) = d.flash(None).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("unauthorized"))
    );
    let (s, _) = d.flash(Some("not-hex")).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, v) = d.flash(Some(&"0".repeat(32))).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("not_held"))
    );

    let reset = format!("/boards/{B}/reset");
    assert_eq!(
        d.call(Method::POST, &reset, Some(&token), None).await.0,
        StatusCode::NO_CONTENT
    );
    let lease = format!("/boards/{B}/lease");
    assert_eq!(
        d.call(Method::DELETE, &lease, Some(&token), None).await.0,
        StatusCode::NO_CONTENT
    );
    let (s, v) = d.json(Method::POST, &reset, Some(&token), None).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("not_held"))
    );
}

#[tokio::test]
async fn claim_errors_map_to_status() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let lease = format!("/boards/{B}/lease");
    let bad_ttl = json!({"holder": "a", "purpose": "p", "read": "public", "ttl_secs": 0});
    let (s, v) = d.json(Method::POST, &lease, None, Some(bad_ttl)).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_ttl"))
    );
    let (s, v) = d
        .json(
            Method::POST,
            "/boards/nope/lease",
            None,
            Some(json!({
        "holder": "a", "purpose": "p", "read": "public", "ttl_secs": 60})),
        )
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("absent"))
    );
    assert_eq!(v["message"], "board nope not present");
    for op in ["attach", "detach"] {
        let uri = format!("/boards/nope/{op}");
        let (_, v) = d.json(Method::POST, &uri, None, None).await;
        assert_eq!(v["message"], "board nope not present", "{op}");
    }
    let (s, v) = d
        .json(Method::POST, &lease, None, Some(json!({"holder": 1})))
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("bad_request"))
    );
}

#[tokio::test]
async fn renew_only_extends() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    let lease = format!("/boards/{B}/lease");
    let (s, v) = d
        .json(
            Method::PUT,
            &lease,
            Some(&token),
            Some(json!({"ttl_secs": 60})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["expires_in_secs"].as_u64().unwrap() > 590);
}

#[tokio::test]
async fn flash_refused_when_lease_nearly_expired() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 30).await;
    let (s, v) = d.flash(Some(&token)).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::CONFLICT, Some("lease_expiring"))
    );
    assert!(v["message"].as_str().unwrap().contains("renew first"));
    assert!(d.fake.world().log.is_empty());
}

#[tokio::test]
async fn flash_paths_must_be_absolute() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    let body = json!({"elf": "app.elf", "bootloader": "/bl", "partition_table": "/pt",
                      "app_partition": "ota_0"});
    let (s, _) = d
        .json(
            Method::POST,
            &format!("/boards/{B}/flash"),
            Some(&token),
            Some(body),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn flash_answers_with_its_note() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    d.fake.world().flash_note = Some("otadata selected ota_1".into());
    let (s, v) = d.flash(Some(&token)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, json!({"note": "otadata selected ota_1"}));
}

#[tokio::test]
async fn refused_flash_leaves_the_board_attached() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    d.fake.world().refuse_flash = Some("ota_1 would start".into());
    let (s, v) = d.flash(Some(&token)).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(v["code"], "would_not_start");
    assert_eq!(
        v["message"],
        "nothing written, board restarted: ota_1 would start"
    );
    d.reset_works(&token).await;
    assert_eq!(d.fake.world().log, ["reset", "reset"]);
    assert_eq!(d.fake.world().attaches, 1);
}

#[tokio::test]
async fn flash_that_wrote_nothing_leaves_the_board_attached() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    d.fake.world().fail_before_write = Some("the table does not fit".into());
    let (s, v) = d.flash(Some(&token)).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    let message = "nothing written, board restarted: the table does not fit";
    assert_eq!(v, json!({"code": "hardware", "message": message}));
    // At once, on the same lease.
    d.reset_works(&token).await;
    assert_eq!(d.flash(Some(&token)).await.0, StatusCode::NO_CONTENT);
    assert_eq!(d.fake.world().log, ["reset", "reset", "flash /fw/app.elf"]);
    assert_eq!(d.fake.world().attaches, 1);
}

#[tokio::test]
async fn failed_flash_reattaches_and_keeps_lease() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    d.fake.world().fail_flash = true;
    let (s, v) = d.flash(Some(&token)).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        v["message"],
        "flash state unknown: usb transfer failed: broken pipe"
    );
    d.wait_reattached(&token).await;
}

#[tokio::test]
async fn queued_command_names_the_board_that_left() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    let running = d.hold("reset", &token).await;
    let uri = format!("/boards/{B}/reset");
    let queued = d.json(Method::POST, &uri, Some(&token), None);
    let unplug = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        d.fake.world().devices.clear();
        d.wait_state(B, "absent").await;
        d.fake.world().hold = false;
    };
    let ((s, v), ()) = tokio::join!(queued, unplug);
    let message = format!("board {B} not present");
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(v, json!({"code": "absent", "message": message}));
    running.await.unwrap();
}

#[tokio::test]
async fn panic_in_flash_answers_and_reattaches() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    d.fake.world().panic_flash = true;
    let (s, v) = d.flash(Some(&token)).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        v["message"],
        "flash state unknown: panicked: fake flash panic"
    );
    d.wait_reattached(&token).await;
}

#[tokio::test]
async fn panic_in_attach_does_not_stop_discovery() {
    let d = start(&[(B, 1, Behaviour::Panic)], false);
    d.wait_state(B, "detached").await;
    let uri = format!("/boards/{B}/attach");
    let (s, v) = d.json(Method::POST, &uri, None, None).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(v["message"], "attach failed: panicked: fake attach panic");
    // Discovery still runs and retries.
    d.fake.world().devices[0].2 = Behaviour::Ok;
    d.wait_state(B, "attached").await;
}

#[tokio::test]
async fn bad_image_is_refused_before_the_board_is_touched() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    d.fake.world().bad_image = true;
    let (s, v) = d.flash(Some(&token)).await;
    assert_eq!(
        (s, v["code"].as_str(), v["message"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("bad_request"),
            Some("bad image: /fw/bl.bin: not found")
        )
    );
    assert!(d.fake.world().log.is_empty());
    d.reset_works(&token).await;
    assert_eq!(d.fake.world().attaches, 1);
}

#[tokio::test]
async fn write_timeout_keeps_the_board() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    d.fake.world().block_write = true;
    let serial = format!("/boards/{B}/serial");
    let (s, v) = d
        .json(Method::POST, &serial, Some(&token), Some(json!("help")))
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::GATEWAY_TIMEOUT, Some("write_timeout"))
    );
    d.reset_works(&token).await;
    assert_eq!(d.fake.world().attaches, 1);
}

#[tokio::test]
async fn panic_outside_a_command_reattaches() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    d.fake.world().panic_read = true;
    d.wait_reattached(&token).await;
}

#[tokio::test]
async fn replug_with_new_device_id_reattaches() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    d.fake.world().devices[0].1 = 2;
    for _ in 0..300 {
        if d.fake.world().attaches == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(d.fake.world().attaches, 2);
    d.wait_state(B, "attached").await;
    let reset = format!("/boards/{B}/reset");
    assert_eq!(
        d.call(Method::POST, &reset, Some(&token), None).await.0,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn unplug_lists_board_absent_and_keeps_lease() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    d.fake.world().devices.clear();
    let b = d.wait_state(B, "absent").await;
    assert_eq!(b["lease"]["holder"], "agent-1");
    assert!(b["chip"].is_null());
    let reset = format!("/boards/{B}/reset");
    assert_eq!(
        d.call(Method::POST, &reset, Some(&token), None).await.0,
        StatusCode::NOT_FOUND
    );
    let lease = format!("/boards/{B}/lease");
    let (s, _) = d
        .json(
            Method::PUT,
            &lease,
            Some(&token),
            Some(json!({"ttl_secs": 60})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn held_and_unsupported_boards_are_listed_not_attached() {
    let d = start(
        &[
            ("held", 1, Behaviour::Held),
            ("c3", 2, Behaviour::Unsupported),
        ],
        true,
    );
    d.wait_state("held", "held_elsewhere").await;
    let c3 = d.wait_state("c3", "unsupported").await;
    assert_eq!(c3["chip"], "IDCODE [0x00005c25]");
    let (s, v) = d.json(Method::POST, "/boards/c3/attach", None, None).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::CONFLICT, Some("unsupported"))
    );
    let (s, v) = d
        .json(
            Method::POST,
            "/boards/c3/lease",
            None,
            Some(json!({
        "holder": "a", "purpose": "p", "read": "public", "ttl_secs": 60})),
        )
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::CONFLICT, Some("unsupported"))
    );
    assert_eq!(v["message"], "unsupported chip: IDCODE [0x00005c25]");
    let (s, v) = d
        .json(
            Method::POST,
            "/boards/held/lease",
            None,
            Some(json!({
        "holder": "a", "purpose": "p", "read": "public", "ttl_secs": 60})),
        )
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::CONFLICT, Some("held_elsewhere"))
    );
    let (s, v) = d.json(Method::GET, "/boards/held/serial", None, None).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::CONFLICT, Some("held_elsewhere"))
    );

    // Once the other process lets go, the retry attaches it.
    d.fake.world().devices[0].2 = Behaviour::Ok;
    d.wait_state("held", "attached").await;
}

#[tokio::test]
async fn manual_mode_attach_and_detach() {
    let d = start(&[(B, 1, Behaviour::Ok)], false);
    d.wait_state(B, "detached").await;
    assert_eq!(d.fake.world().attaches, 0);
    let (attach, detach) = (format!("/boards/{B}/attach"), format!("/boards/{B}/detach"));
    assert_eq!(
        d.call(Method::POST, &attach, None, None).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(d.board(B).await["state"], "attached");

    let token = d.claim("public", 600).await;
    let (s, v) = d.json(Method::POST, &detach, None, None).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::CONFLICT, Some("busy"))
    );
    let lease = format!("/boards/{B}/lease");
    d.call(Method::DELETE, &lease, Some(&token), None).await;
    assert_eq!(
        d.call(Method::POST, &detach, None, None).await.0,
        StatusCode::NO_CONTENT
    );
    // 204 means the daemon no longer holds the hardware.
    assert_eq!(d.fake.world().log.last().unwrap(), "released");
    assert_eq!(d.board(B).await["state"], "detached");
    let (s, v) = d
        .json(
            Method::POST,
            &lease,
            None,
            Some(json!({
        "holder": "a", "purpose": "p", "read": "public", "ttl_secs": 60})),
        )
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::CONFLICT, Some("detached"))
    );
}

#[tokio::test]
async fn board_being_attached_says_retry() {
    let d = start(&[(B, 1, Behaviour::Fail)], true);
    d.wait_state(B, "detached").await;
    let body = json!({"holder": "a", "purpose": "p", "ttl_secs": 60});
    let lease = format!("/boards/{B}/lease");
    let (s, v) = d.json(Method::POST, &lease, None, Some(body)).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(v["message"], "board is being re-attached, retry");
    let token = "00".repeat(16);
    let reset = format!("/boards/{B}/reset");
    let (s, v) = d.json(Method::POST, &reset, Some(&token), None).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(v["message"], "board is being re-attached, retry");
}

#[tokio::test]
async fn auto_mode_detach_holds_until_replug() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let detach = format!("/boards/{B}/detach");
    assert_eq!(
        d.call(Method::POST, &detach, None, None).await.0,
        StatusCode::NO_CONTENT
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(d.board(B).await["state"], "detached");
    assert_eq!(d.fake.world().attaches, 1);
    d.fake.world().devices[0].1 = 2;
    d.wait_state(B, "attached").await;
}

#[tokio::test]
async fn serial_read_write_and_long_poll() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let serial = format!("/boards/{B}/serial");

    let (app, uri) = (d.app.clone(), format!("{serial}?since=0&wait_ms=5000"));
    let poll = tokio::spawn(async move {
        let req = Request::get(uri).body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let next = resp.headers()["stellwerk-next"]
            .to_str()
            .unwrap()
            .to_owned();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (next, body)
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    d.feed(b"boot ok\n");
    let (next, body) = tokio::time::timeout(Duration::from_secs(2), poll)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&body[..], b"boot ok\n");
    assert_eq!(next, "8");

    let (s, h, body) = d
        .call(Method::GET, &format!("{serial}?since=8"), None, None)
        .await;
    assert_eq!(
        (s, h["stellwerk-start"].as_str(), body.len()),
        (StatusCode::OK, "8", 0)
    );

    // Writing needs the lease.
    let mut req = Request::post(&serial);
    req = req.header("authorization", "Bearer 00000000000000000000000000000000");
    let resp = d
        .app
        .clone()
        .oneshot(req.body(Body::from("x")).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let token = d.claim("public", 600).await;
    let req = Request::post(&serial)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from("help\n"))
        .unwrap();
    assert_eq!(
        d.app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(d.fake.world().log, ["write help\n"]);
}

#[tokio::test]
async fn private_lease_hides_and_clears_serial() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let serial = format!("/boards/{B}/serial");
    d.feed(b"before");
    let read_all = |token: Option<String>| {
        let (d, serial) = (&d, &serial);
        async move {
            d.call(
                Method::GET,
                &format!("{serial}?since=0&wait_ms=500"),
                token.as_deref(),
                None,
            )
            .await
        }
    };
    assert_eq!(read_all(None).await.2, b"before");

    let token = d.claim("private", 600).await;
    // The ring is cleared when the private lease starts.
    let (s, h, body) = read_all(Some(token.clone())).await;
    assert_eq!(
        (s, body.len(), h["stellwerk-start"].as_str()),
        (StatusCode::OK, 0, "6")
    );
    d.feed(b"secret");
    assert_eq!(read_all(Some(token.clone())).await.2, b"secret");
    let (s, h, _) = read_all(None).await;
    assert_eq!(s, StatusCode::CONFLICT, "{h:?}");

    // And again when it ends: nobody else sees what was sent under it.
    let lease = format!("/boards/{B}/lease");
    d.call(Method::DELETE, &lease, Some(&token), None).await;
    let (s, h, body) = read_all(None).await;
    assert_eq!(
        (s, body.len(), h["stellwerk-start"].as_str()),
        (StatusCode::OK, 0, "12")
    );
    // The tty input buffer is flushed on both changes, so leftovers do not leak.
    for _ in 0..200 {
        if d.fake
            .world()
            .log
            .iter()
            .filter(|l| *l == "clear input")
            .count()
            == 2
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("tty input not flushed twice: {:?}", d.fake.world().log);
}

#[test]
fn private_ring_cleared_on_passive_expiry() {
    use std::time::Instant;
    use stellwerk_core::ReadPolicy;
    let (tx, _rx) = mpsc::channel();
    let shared = Shared::new(tx);
    let mut st = shared.lock();
    let t0 = Instant::now();
    st.reg.reconcile([B]);
    st.reg
        .claim(
            B,
            "a".into(),
            "p".into(),
            ReadPolicy::Private,
            Duration::from_secs(60),
            [1; 16],
            t0,
        )
        .unwrap();
    st.lease_changed(B, t0);
    st.ring(B, t0).push(b"secret");
    let later = t0 + Duration::from_secs(60);
    assert_eq!(st.ring(B, later).read(0), (6, vec![]));
}

/// A fresh directory for a test's socket.
fn socket_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("stellwerkd-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn stale_socket_replaced_live_one_kept() {
    let dir = socket_dir("stale");
    let path = dir.join("s.sock");
    let live = crate::bind_socket(&path).unwrap();
    let e = crate::bind_socket(&path).unwrap_err().to_string();
    assert!(e.contains("another daemon answers"), "{e}");
    assert!(std::os::unix::net::UnixStream::connect(&path).is_ok());

    drop(live); // the file stays, nothing listens: stale
    assert!(path.exists());
    let _live = crate::bind_socket(&path).unwrap();
    assert!(std::os::unix::net::UnixStream::connect(&path).is_ok());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn existing_files_are_kept() {
    let dir = socket_dir("file");
    let path = dir.join("notes.txt");
    std::fs::write(&path, "keep").unwrap();
    assert!(crate::bind_socket(&path).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep");

    // The lock file is opened without emptying it, and never through a symlink.
    std::fs::write(dir.join("s.sock.lock"), "keep").unwrap();
    crate::bind_socket(&dir.join("s.sock")).unwrap();
    let lock = std::fs::read_to_string(dir.join("s.sock.lock")).unwrap();
    assert_eq!(lock, "keep");
    std::os::unix::fs::symlink(&path, dir.join("link.lock")).unwrap();
    assert!(crate::bind_socket(&dir.join("link")).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Of daemons starting together on a stale socket, one wins and is reachable.
#[tokio::test]
async fn concurrent_starts_leave_one_reachable_daemon() {
    let dir = socket_dir("race");
    let path = dir.join("s.sock");
    let rt = tokio::runtime::Handle::current();
    for _ in 0..200 {
        let _ = std::fs::remove_file(&path);
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        let barrier = std::sync::Barrier::new(4);
        let start = || {
            let _rt = rt.enter();
            barrier.wait();
            crate::bind_socket(&path).ok()
        };
        let bound: Vec<_> = std::thread::scope(|s| {
            let starts: Vec<_> = (0..4).map(|_| s.spawn(start)).collect();
            starts
                .into_iter()
                .filter_map(|t| t.join().unwrap())
                .collect()
        });
        assert_eq!(bound.len(), 1);
        assert!(std::os::unix::net::UnixStream::connect(&path).is_ok());
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn detach_and_unplug_end_long_poll() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let poll = || {
        let (app, uri) = (d.app.clone(), format!("/boards/{B}/serial?wait_ms=20000"));
        tokio::spawn(async move {
            let req = Request::get(uri).body(Body::empty()).unwrap();
            app.oneshot(req).await.unwrap().status()
        })
    };
    let ended = |p| async { tokio::time::timeout(Duration::from_secs(2), p).await };

    let p = poll();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let detach = format!("/boards/{B}/detach");
    assert_eq!(
        d.call(Method::POST, &detach, None, None).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(ended(p).await.unwrap().unwrap(), StatusCode::CONFLICT);

    let attach = format!("/boards/{B}/attach");
    assert_eq!(
        d.call(Method::POST, &attach, None, None).await.0,
        StatusCode::NO_CONTENT
    );
    d.wait_state(B, "attached").await;
    let p = poll();
    tokio::time::sleep(Duration::from_millis(50)).await;
    d.fake.world().devices.clear();
    assert_eq!(ended(p).await.unwrap().unwrap(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn shutdown_ends_long_poll_and_refuses_new_commands() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    let (app, uri) = (d.app.clone(), format!("/boards/{B}/serial?wait_ms=20000"));
    let poll = tokio::spawn(async move {
        let req = Request::get(uri).body(Body::empty()).unwrap();
        app.oneshot(req).await.unwrap().status()
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    d.shared.shutdown.send_replace(true);
    let status = tokio::time::timeout(Duration::from_secs(2), poll)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, StatusCode::OK);
    let (s, v) = d.flash(Some(&token)).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("shutting_down"))
    );
}

#[tokio::test]
async fn blocked_image_check_does_not_hold_the_lease() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    d.fake.world().hold_image = true;
    let release = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let released = d.release(&token).await.0;
        let claimed = d.claim_code().await;
        d.fake.world().hold_image = false;
        (released, claimed)
    };
    let (flash, (released, claimed)) = tokio::join!(d.flash(Some(&token)), release);
    assert_eq!((released, claimed.as_str()), (StatusCode::NO_CONTENT, "ok"));
    // The lease is checked again after the files.
    assert_eq!(flash.1["code"], "not_held");
    assert!(d.fake.world().log.is_empty());
}

#[tokio::test]
async fn claim_read_defaults_to_public() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let body = json!({"holder": "agent-1", "purpose": "test", "ttl_secs": 60});
    let (s, v) = d
        .json(
            Method::POST,
            &format!("/boards/{B}/lease"),
            None,
            Some(body),
        )
        .await;
    assert_eq!(
        (s, &v["lease"]["read"]),
        (StatusCode::OK, &json!("public")),
        "{v}"
    );
}

#[tokio::test]
async fn running_operation_refuses_release() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    for op in ["flash", "reset", "serial"] {
        let running = d.hold(op, &token).await;
        let (s, v) = d.release(&token).await;
        assert_eq!(
            (s, v["code"].as_str()),
            (StatusCode::CONFLICT, Some("running")),
            "{op}"
        );
        assert_eq!(d.claim_code().await, "busy", "{op}");
        d.fake.world().hold = false;
        assert_eq!(running.await.unwrap(), StatusCode::NO_CONTENT, "{op}");
    }
    assert_eq!(d.release(&token).await.0, StatusCode::NO_CONTENT);
    assert_eq!(d.claim_code().await, "ok");
}

#[tokio::test]
async fn lease_stays_live_until_the_operation_ends() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("private", 1).await;
    let running = d.hold("reset", &token).await;
    d.feed(b"secret");
    tokio::time::sleep(Duration::from_millis(1100)).await;

    assert_eq!(d.board(B).await["lease"]["expires_in_secs"], 0);
    assert_eq!(d.claim_code().await, "busy");
    let detach = format!("/boards/{B}/detach");
    let (_, v) = d.json(Method::POST, &detach, None, None).await;
    assert_eq!(v["code"], "busy");
    let serial = format!("/boards/{B}/serial?wait_ms=200");
    let (_, v) = d.json(Method::GET, &serial, None, None).await;
    assert_eq!(v["code"], "busy");

    d.fake.world().hold = false;
    assert_eq!(running.await.unwrap(), StatusCode::NO_CONTENT);
    assert_eq!(d.board(B).await["lease"], Value::Null);
    let (s, _, body) = d.call(Method::GET, &serial, None, None).await;
    assert_eq!((s, body.len()), (StatusCode::OK, 0));
    assert_eq!(d.claim_code().await, "ok");
}

#[tokio::test]
async fn renew_during_an_operation_keeps_the_lease() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 1).await;
    let running = d.hold("reset", &token).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (uri, ttl) = (format!("/boards/{B}/lease"), json!({"ttl_secs": 60}));
    let (s, _) = d.json(Method::PUT, &uri, Some(&token), Some(ttl)).await;
    assert_eq!(s, StatusCode::OK);
    d.fake.world().hold = false;
    assert_eq!(running.await.unwrap(), StatusCode::NO_CONTENT);
    d.reset_works(&token).await;
}

#[tokio::test]
async fn write_stops_when_the_lease_time_is_used_up() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 1).await;
    // The board never takes the data: `hold` stays set.
    let write = d.hold("serial", &token).await;
    let status = tokio::time::timeout(Duration::from_secs(5), write).await;
    assert_eq!(status.unwrap().unwrap(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(d.claim_code().await, "ok");
}

#[tokio::test]
async fn replug_during_an_operation_frees_the_lease_when_it_ends() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_state(B, "attached").await;
    let token = d.claim("public", 600).await;
    let running = d.hold("flash", &token).await;
    d.fake.world().devices[0].1 = 2;
    for _ in 0..300 {
        if d.fake.world().attaches == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(d.release(&token).await.1["code"], "running");
    d.fake.world().hold = false;
    running.await.unwrap();
    d.wait_reattached(&token).await;
}
