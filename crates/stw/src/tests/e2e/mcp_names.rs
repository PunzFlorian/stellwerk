//! Board names in an MCP session, also when a name moves to another board.

use super::*;

/// An MCP server with the names in `h`.
async fn mcp_with_names(d: &Daemon, h: &Home) -> McpClient {
    let s = mcp::Server::new(d.c.clone(), h.get(), "me", mcp::IDLE);
    McpClient::serve(s).await
}

#[tokio::test]
async fn mcp_takes_a_name_or_a_serial() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let h = Home::new();
    let mut m = mcp_with_names(&d, &h).await;
    let named = json!({"board": "sensor-board", "purpose": "test"});
    let e = m.call("claim_board", named.clone()).await.unwrap_err();
    assert_eq!(e["code"], "bad_request");
    let boards = m.call("list_boards", json!({})).await.unwrap();
    assert_eq!(boards[0].get("name"), None);

    // Written while the server runs. The name and the serial are one board and one lease.
    h.config(&format!("[boards]\nsensor-board = \"{B}\"\n"));
    let r = m.call("claim_board", named.clone()).await.unwrap();
    assert_eq!(r["board"], B);
    let boards = m.call("list_boards", json!({})).await.unwrap();
    assert_eq!(
        (&boards[0]["name"], &boards[0]["claimed_here"]),
        (&json!("sensor-board"), &json!(true))
    );
    m.call("reset", json!({"board": B})).await.unwrap();
    let mut flash = json!(image());
    flash["board"] = "sensor-board".into();
    m.call("flash", flash).await.unwrap();
    let write = json!({"board": "sensor-board", "data": "x"});
    m.call("serial_write", write).await.unwrap();
    m.call("serial_read", json!({"board": "sensor-board"}))
        .await
        .unwrap();

    // A broken file stops the names, not the serial number.
    h.config("broken");
    let e = m.call("reset", named.clone()).await.unwrap_err();
    assert_eq!(e["code"], "bad_request");
    m.call("list_boards", json!({})).await.unwrap();
    m.call("release_board", json!({"board": B})).await.unwrap();
    assert!(d.holder().await.is_none());

    h.config(&format!("[boards]\nsensor-board = \"{B}\"\n"));
    let e = m.call("reset", named).await.unwrap_err();
    let msg = format!("no lease on sensor-board ({B}) here; claim_board first");
    assert_eq!(e, json!({"code": "not_claimed", "message": msg}));
    m.close().await;
}

#[tokio::test]
async fn mcp_names_a_board_that_is_not_there() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let h = Home::new();
    h.config(&format!("[boards]\nsensor-board = \"{B}\"\n"));
    let mut m = mcp_with_names(&d, &h).await;
    let claim = json!({"board": "sensor-board", "purpose": "test", "wait": true});
    let named = format!("board sensor-board ({B}) not present");
    let absent = json!({"code": "absent", "message": named});

    // While it waits, and while it holds the board.
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    m.call("claim_board", claim.clone()).await.unwrap();
    d.unplug().await;
    let r = m.call("claim_board", claim.clone()).await.unwrap();
    assert_eq!(r["waiting"]["busy"], absent);
    d.c.release(B, &t).await.unwrap();
    m.call("release_board", claim.clone()).await.unwrap();
    d.fake.world().devices = vec![(B.into(), 2, Behaviour::Ok)];
    d.wait_attached(B).await;
    m.call("claim_board", claim.clone()).await.unwrap();
    d.unplug().await;
    let mut args = json!(image());
    args["board"] = "sensor-board".into();
    args["data"] = "x".into();
    for tool in ["flash", "reset", "serial_read", "serial_write"] {
        let e = m.call(tool, args.clone()).await.unwrap_err();
        assert_eq!(e, absent, "{tool}");
    }
    m.call("release_board", claim.clone()).await.unwrap();

    for wait in [true, false] {
        let claim = json!({"board": "sensor-board", "purpose": "test", "wait": wait});
        assert_eq!(m.call("claim_board", claim).await.unwrap_err(), absent);
    }
    // Without a name, only the serial number.
    h.config("");
    let e = m.call("claim_board", json!({"board": B, "purpose": "test"}));
    let message = format!("board {B} not present");
    assert_eq!(e.await.unwrap_err()["message"], json!(message));
    m.close().await;
}

fn moved_once(old: &str, new: &str) -> serde_json::Value {
    let msg = format!("sensor-board is now {new}, it was {old}; call again if you mean {new}");
    json!({"code": "name_moved", "message": msg})
}

/// The agent has the board that the name means now, so nothing else stops a flash.
#[tokio::test]
async fn mcp_says_once_that_a_name_moved() {
    const OTHER: &str = "02:00:00:00:00:02";
    let d = start(&[(B, 1, Behaviour::Ok), (OTHER, 2, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    d.wait_attached(OTHER).await;
    let h = Home::new();
    let names = |sensor: &str, display: &str| {
        h.config(&format!(
            "[boards]\nsensor-board = \"{sensor}\"\ndisplay-board = \"{display}\"\n"
        ))
    };
    let claim = |board: &str| json!({"board": board, "purpose": "test"});
    let mut flash = json!(image());
    flash["board"] = "sensor-board".into();
    let flashed = || format!("{:?}", d.fake.world().log).contains("flash");

    // Known only from the list; both boards are claimed by serial.
    names(B, OTHER);
    let mut m = mcp_with_names(&d, &h).await;
    m.call("list_boards", json!({})).await.unwrap();
    m.call("claim_board", claim(B)).await.unwrap();
    m.call("claim_board", claim(OTHER)).await.unwrap();
    names(OTHER, B);
    let e = m.call("flash", flash.clone()).await.unwrap_err();
    assert_eq!(e, moved_once(B, OTHER));
    assert!(!flashed());
    // Listed again, the agent knows.
    names(B, OTHER);
    m.call("list_boards", json!({})).await.unwrap();
    m.call("reset", claim("sensor-board")).await.unwrap();
    m.close().await;

    // The lease by that name is lost, and the agent has not heard of it yet.
    let idle = Duration::from_secs(1);
    let s = mcp::Server::new(d.c.clone(), h.get(), "me", idle);
    let mut m = McpClient::serve(s).await;
    m.call("claim_board", claim("sensor-board")).await.unwrap();
    until(|| async { d.holder().await.is_none() }).await;
    m.call("claim_board", claim(OTHER)).await.unwrap();
    names(OTHER, B);
    let e = m.call("flash", flash).await.unwrap_err();
    assert_eq!(e, moved_once(B, OTHER));
    assert!(!flashed());
    m.close().await;
    names(B, OTHER);

    // Swapped after a release, both names work, also while the other board is held.
    let mut m = mcp_with_names(&d, &h).await;
    m.call("claim_board", claim("sensor-board")).await.unwrap();
    m.call("release_board", claim("sensor-board"))
        .await
        .unwrap();
    names(OTHER, B);
    m.call("claim_board", claim("display-board")).await.unwrap();
    let e = m.call("claim_board", claim("sensor-board")).await;
    assert_eq!(e.unwrap_err(), moved_once(B, OTHER));
    m.call("claim_board", claim("sensor-board")).await.unwrap();
    m.close().await;
}

#[tokio::test]
async fn mcp_refuses_a_name_that_moved() {
    const OTHER: &str = "02:00:00:00:00:02";
    let d = start(&[(B, 1, Behaviour::Ok), (OTHER, 2, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    d.wait_attached(OTHER).await;
    let h = Home::new();
    let name = |serial: &str| h.config(&format!("[boards]\nsensor-board = \"{serial}\"\n"));
    let mut m = mcp_with_names(&d, &h).await;
    let claim = json!({"board": "sensor-board", "purpose": "test", "wait": true});
    let mut flash = json!(image());
    flash["board"] = "sensor-board".into();
    let msg = format!(
        "sensor-board is now {OTHER}, but you have {B} by that name; release_board {B} first"
    );
    let moved = json!({"code": "name_moved", "message": msg});

    // The agent holds both boards, so nothing else would stop the flash.
    name(B);
    m.call("claim_board", claim.clone()).await.unwrap();
    m.call("claim_board", json!({"board": OTHER, "purpose": "test"}))
        .await
        .unwrap();
    name(OTHER);
    for (tool, args) in [
        ("flash", &flash),
        ("claim_board", &claim),
        ("release_board", &claim),
    ] {
        assert_eq!(m.call(tool, args.clone()).await.unwrap_err(), moved);
    }
    assert!(!format!("{:?}", d.fake.world().log).contains("flash"));
    assert!(d.holder().await.is_some());
    m.call("release_board", json!({"board": B})).await.unwrap();
    m.call("flash", flash.clone()).await.unwrap();

    // The same while it waits: the place in line stays with the first board.
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    name(B);
    m.call("release_board", json!({"board": OTHER}))
        .await
        .unwrap();
    let e = m.call("claim_board", claim.clone()).await.unwrap_err();
    assert_eq!(e, moved_once(OTHER, B));
    let r = m.call("claim_board", claim.clone()).await.unwrap();
    assert_eq!(r["waiting"]["board"], B);
    let wait = r["waiting"]["wait"].as_str().unwrap();
    name(OTHER);
    assert_eq!(m.call("claim_board", claim).await.unwrap_err(), moved);
    d.c.release(B, &t).await.unwrap();
    d.until_granted(wait).await;
    name(B);
    let text = crate::wait(&d.c, wait, &h.get()).await.unwrap();
    let want = format!("sensor-board ({B}) is held for you for ");
    assert!(text.starts_with(&want), "{text}");
    m.close().await;
}
