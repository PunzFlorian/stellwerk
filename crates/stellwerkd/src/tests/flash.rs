//! Flashing: what is refused, what fails, and the state of the board afterwards.

use super::*;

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
