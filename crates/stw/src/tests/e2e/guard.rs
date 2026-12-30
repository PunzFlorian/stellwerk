//! Guards over a real connection: how they end, and what the line for a board does.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use super::*;

impl Daemon {
    /// Begin a guard, as a program would. It lasts until the connection is closed.
    async fn guard(&self) -> UnixStream {
        let mut s = UnixStream::connect(&self.path).await.unwrap();
        let body = r#"{"name": "updater", "purpose": "update"}"#;
        let head = "content-type: application/json\r\nhost: stellwerk";
        let len = body.len();
        let req = format!(
            "POST /boards/{B}/guard HTTP/1.1\r\n{head}\r\ncontent-length: {len}\r\n\r\n{body}"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let (mut got, mut buf) = (String::new(), [0; 1024]);
        while !got.contains("}\n") {
            let n = s.read(&mut buf).await.unwrap();
            assert!(n > 0, "{got}");
            got.push_str(std::str::from_utf8(&buf[..n]).unwrap());
        }
        assert!(got.starts_with("HTTP/1.1 200"), "{got}");
        s
    }

    async fn reset_code(&self, token: &str) -> String {
        match self.c.reset(B, token).await {
            Ok(()) => "ok".into(),
            Err(e) => api(e).code,
        }
    }
}

#[tokio::test]
async fn guard_ends_with_its_connection() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let open = d.guard().await;
    assert_eq!(d.reset_code(&t).await, "guarded");
    drop(open);
    until(|| async { d.reset_code(&t).await == "ok" }).await;

    // Half closed, by a program that goes on reading.
    let mut open = d.guard().await;
    open.shutdown().await.unwrap();
    until(|| async { d.reset_code(&t).await == "ok" }).await;
}

#[tokio::test]
async fn shutdown_ends_a_guard() {
    let mut d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let mut open = d.guard().await;
    d.shutdown().await;
    let mut rest = vec![];
    let end = tokio::time::timeout(DEADLINE, open.read_to_end(&mut rest)).await;
    end.unwrap().unwrap();
}

#[tokio::test]
async fn line_keeps_its_order_during_a_guard() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    // One lease ends by a release, the other by its time.
    for (ttl, release) in [(600, true), (1, false)] {
        let t = d.claim("holder", ReadPolicy::Public, ttl).await.unwrap();
        let mut first = d.wait("first", 60, None, 1).await;
        let open = d.guard().await;
        if release {
            d.c.release(B, &t).await.unwrap();
        }
        until(|| async { d.holder().await.is_none() }).await;
        let mut second = d.wait("second", 60, None, 2).await;
        still_waiting(&mut first).await;
        assert_eq!(d.holder().await, None);

        drop(open);
        let t = turn(&mut first).await.unwrap();
        d.c.renew(B, &t, 60).await.unwrap();
        still_waiting(&mut second).await;
        d.c.release(B, &t).await.unwrap();
        let t = turn(&mut second).await.unwrap();
        d.c.renew(B, &t, 60).await.unwrap();
        d.c.release(B, &t).await.unwrap();
    }
}
