//! The HTTP client and the lease keeper against the fake daemon.

use super::*;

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
