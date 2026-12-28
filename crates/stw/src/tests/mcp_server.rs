//! The MCP server against the fake daemon.

use super::*;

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
async fn mcp_tries_a_refused_release_again_when_it_stops() {
    let (c, path, log) = serve_logged().await;
    let mut m = McpClient::start(c, mcp::IDLE).await;
    let claim = json!({"board": "AA:running", "purpose": "x"});
    m.call("claim_board", claim).await.unwrap();
    m.close().await;
    assert_eq!(count(&log, "refused"), 2);
    assert_eq!(count(&log, "release"), 1);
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
