//! An MCP session with a board: tools, and how its lease is kept or lost.

use super::*;

#[tokio::test]
async fn mcp_against_daemon() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let mut m = McpClient::start(d.c.clone(), mcp::IDLE).await;
    let b = json!({"board": B});

    let boards = m.call("list_boards", json!({})).await.unwrap();
    assert_eq!(
        (
            &boards[0]["id"],
            &boards[0]["state"],
            &boards[0]["claimed_here"]
        ),
        (&json!(B), &json!("attached"), &json!(false))
    );
    let claim = json!({"board": B, "purpose": "fix uart", "private": true});
    let r = m.call("claim_board", claim).await.unwrap();
    let holder = format!("me (mcp {})", std::process::id());
    assert_eq!(
        (&r["lease"]["holder"], &r["lease"]["read"]),
        (&json!(holder), &json!("private"))
    );
    let boards = m.call("list_boards", json!({})).await.unwrap();
    assert_eq!(boards[0]["claimed_here"], true);
    // The board thread drops input from before the private lease on its next loop;
    // wait for it, so it cannot race the flash or eat output sent later.
    let cleared = || async { d.fake.world().log.iter().any(|e| e == "clear input") };
    until(cleared).await;

    // Another agent finds it busy, sees who holds it and why, and cannot read it.
    let mut other = McpClient::start(d.c.clone(), mcp::IDLE).await;
    let e = other
        .call("claim_board", json!({"board": B, "purpose": "x"}))
        .await
        .unwrap_err();
    assert_eq!(
        (&e["code"], &e["lease"]["holder"], &e["lease"]["purpose"]),
        (&json!("busy"), &json!(holder), &json!("fix uart"))
    );
    let e = other.call("serial_read", b.clone()).await.unwrap_err();
    assert_eq!(e["code"], "busy");

    let flash = json!({
        "board": B,
        "elf": "/fw/app.elf",
        "bootloader": "/fw/bootloader.bin",
        "partition_table": "/fw/partitions.csv",
        "app_partition": "factory",
    });
    let since = m.call("flash", flash).await.unwrap()["serial_since"].clone();
    d.fake.world().input.extend(b"hello from app\n");
    let read = json!({"board": B, "since": since, "wait_ms": 5000});
    let r = m.call("serial_read", read).await.unwrap();
    assert_eq!(
        (&r["data"], &r["dropped"]),
        (&json!("hello from app\n"), &json!(0))
    );
    // The private claim dropped serial input from before it.
    assert_eq!(d.fake.world().log, ["clear input", "flash /fw/app.elf"]);

    m.call("release_board", b.clone()).await.unwrap();
    assert!(d.board(B).await.unwrap().lease.is_none());
    other
        .call("claim_board", json!({"board": B, "purpose": "next"}))
        .await
        .unwrap();
    // Closing stdin releases what the server still holds.
    other.close().await;
    assert!(d.board(B).await.unwrap().lease.is_none());
    m.close().await;
}

#[tokio::test]
async fn mcp_flash_returns_the_note_or_the_refusal() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let mut m = McpClient::start(d.c.clone(), mcp::IDLE).await;
    m.call("claim_board", json!({"board": B, "purpose": "ota"}))
        .await
        .unwrap();
    let mut flash = json!(image());
    flash["board"] = B.into();

    for note in ["otadata selected ota_1; cleared it", "warning: otadata"] {
        d.fake.world().flash_note = Some(note.into());
        let r = m.call("flash", flash.clone()).await.unwrap();
        assert_eq!(r, json!({"serial_since": 0, "note": note}));
    }
    let r = m.call("flash", flash.clone()).await.unwrap();
    assert_eq!(r, json!({"serial_since": 0}));

    d.fake.world().refuse_flash = Some("ota_1 would start".into());
    let e = m.call("flash", flash).await.unwrap_err();
    let message = "nothing written, board restarted: ota_1 would start";
    assert_eq!(e, json!({"code": "would_not_start", "message": message}));
    // The lease goes on.
    m.call("reset", json!({"board": B})).await.unwrap();
}

#[tokio::test]
async fn mcp_reports_an_idle_lease_lost() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let mut m = McpClient::start(d.c.clone(), Duration::from_secs(1)).await;
    let claim = json!({"board": B, "purpose": "x"});
    m.call("claim_board", claim.clone()).await.unwrap();
    until(|| async { d.board(B).await.unwrap().lease.is_none() }).await;
    let e = m.call("reset", json!({"board": B})).await.unwrap_err();
    let msg = format!("lease on {B} released after 1 s without a tool call; claim_board again");
    assert_eq!(
        (&e["code"], &e["message"]),
        (&json!("lease_lost"), &json!(msg))
    );
    m.call("claim_board", claim).await.unwrap();
    m.close().await;
    assert!(d.board(B).await.unwrap().lease.is_none());
}

#[tokio::test]
async fn mcp_claims_again_after_a_daemon_restart() {
    let mut d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let mut m = McpClient::start(d.c.clone(), mcp::IDLE).await;
    let b = json!({"board": B});
    let claim = json!({"board": B, "purpose": "x"});
    m.call("claim_board", claim.clone()).await.unwrap();
    d.restart().await;
    let e = m.call("reset", b.clone()).await.unwrap_err();
    assert_eq!(e["code"], "not_held");
    m.call("claim_board", claim.clone()).await.unwrap();
    m.call("reset", b.clone()).await.unwrap();

    // Two claims at once share the new lease; neither finds the other's busy.
    d.restart().await;
    for r in m.call_twice("claim_board", claim.clone()).await {
        r.unwrap();
    }
    m.call("reset", b.clone()).await.unwrap();

    // Someone else was faster: the claim names them, and the old lease is forgotten.
    d.restart().await;
    d.claim("bob", ReadPolicy::Public, 60).await.unwrap();
    let e = m.call("claim_board", claim).await.unwrap_err();
    assert_eq!(
        (&e["code"], &e["lease"]["holder"]),
        (&json!("busy"), &json!("bob"))
    );
    let e = m.call("reset", b).await.unwrap_err();
    assert_eq!(e["code"], "not_claimed");
    m.close().await;
}

#[tokio::test]
async fn mcp_refuses_private_on_a_public_lease() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let mut m = McpClient::start(d.c.clone(), mcp::IDLE).await;
    let public = json!({"board": B, "purpose": "x"});
    let private = json!({"board": B, "purpose": "y", "private": true});
    m.call("claim_board", public.clone()).await.unwrap();
    let e = m.call("claim_board", private.clone()).await.unwrap_err();
    assert_eq!(e["code"], "already_claimed");
    // The lease is still there, unchanged.
    let l = d.board(B).await.unwrap().lease.unwrap();
    assert_eq!((l.read, &*l.purpose), (ReadPolicy::Public, "x"));

    m.call("release_board", json!({"board": B})).await.unwrap();
    m.call("claim_board", private).await.unwrap();
    // Leaving `private` out keeps a private lease private.
    let r = m.call("claim_board", public).await.unwrap();
    assert_eq!(r["lease"]["read"], "private");
    m.close().await;
}

#[tokio::test]
async fn mcp_keeps_its_lease_when_release_is_refused() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let mut m = McpClient::start(d.c.clone(), mcp::IDLE).await;
    let b = json!({"board": B});
    m.call("claim_board", json!({"board": B, "purpose": "test"}))
        .await
        .unwrap();
    d.fake.world().hold = true;
    m.start_call("reset", b.clone()).await;
    until(|| async { d.fake.world().started == 1 }).await;
    m.start_call("release_board", b.clone()).await;
    assert_eq!(m.answer().await.unwrap_err()["code"], "running");
    d.fake.world().hold = false;
    m.answer().await.unwrap();
    // The server still has the token.
    m.call("release_board", b).await.unwrap();
    assert!(d.board(B).await.unwrap().lease.is_none());
    m.close().await;
}
