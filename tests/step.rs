#![allow(clippy::unwrap_used)]

//! Integration tests for `POST /test/fixture/step` and the
//! `change(...)` Lua builder. Exercises the new + change + delete +
//! move trio against `fixtures/jmap-incremental.lua`, asserting that
//! each step's mutation surfaces in the JMAP `Email/changes` delta
//! path with the right RFC 8620 §5.2 dominance.

use http::{Request, StatusCode, header};
use saehrimnir::web::Body;
use serde_json::{Value, json};

use saehrimnir::shared::SharedHandles;
use saehrimnir::{gmail, imap, lua, routes};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

/// Build a router for the incremental fixture, threading the same
/// `SharedHandles` into the AppState so a single instance survives
/// across calls in one test.
fn router() -> (saehrimnir::web::Router, saehrimnir::shared::FixtureHandle) {
    let path = std::path::Path::new("fixtures/jmap-incremental.lua");
    let source = std::fs::read_to_string(path).unwrap();
    let chunk = format!("@{}", path.display());
    let fix = lua::load_source_with_dir(&source, &chunk, path.parent().unwrap()).unwrap();
    let handles = SharedHandles::for_test(fix);
    let handle = std::sync::Arc::clone(&handles.fixture);
    let router = routes::router(routes::AppState::for_test(handles));
    (router, handle)
}

async fn body_json(resp: saehrimnir::web::Response) -> Value {
    let bytes = resp.into_body().bytes().await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn jmap_call(
    router: &saehrimnir::web::Router,
    method: &str,
    args: Value,
    call_id: &str,
) -> Value {
    let req_body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
        "methodCalls": [[method, args, call_id]],
    });
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&req_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await
}

async fn step(router: &saehrimnir::web::Router, body: Value) -> (StatusCode, Value) {
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/fixture/step")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let body = body_json(resp).await;
    (status, body)
}

async fn current_state(router: &saehrimnir::web::Router) -> String {
    let resp = jmap_call(
        router,
        "Mailbox/get",
        json!({ "accountId": "account-1", "ids": Value::Null }),
        "c0",
    )
    .await;
    resp["methodResponses"][0][1]["state"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn email_changes(router: &saehrimnir::web::Router, since: &str) -> Value {
    let resp = jmap_call(
        router,
        "Email/changes",
        json!({ "accountId": "account-1", "sinceState": since }),
        "ec",
    )
    .await;
    resp["methodResponses"][0][1].clone()
}

#[tokio::test]
async fn fixture_step_walks_new_change_delete_move_through_email_changes() {
    let (app, _handle) = router();

    // Baseline: 2 emails, fixture state is "inc-0".
    let s0 = current_state(&app).await;
    assert_eq!(s0, "inc-0");

    // Step 1: new email arrives.
    let (status, v) = step(&app, json!({ "expect": "new" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["ok"], true);
    assert_eq!(v["step"], "new");
    assert_eq!(v["applied"], 1);
    assert_eq!(v["fixture"], "jmap-incremental");
    assert_eq!(
        v["changes"]["emails"]["created"],
        json!(["email-003"]),
        "step response should advertise the create"
    );
    assert_eq!(v["changes"]["emails"]["updated"], json!([]));
    assert_eq!(v["changes"]["emails"]["destroyed"], json!([]));
    assert_eq!(v["changes"]["emails"]["moved"], json!([]));
    let s1 = v["state"].as_str().unwrap().to_string();
    assert_ne!(s1, s0, "state token must advance after a real mutation");

    // The same delta surfaces through `Email/changes` from S0 -> now.
    let changes = email_changes(&app, &s0).await;
    assert_eq!(changes["created"], json!(["email-003"]));
    assert_eq!(changes["updated"], json!([]));
    assert_eq!(changes["destroyed"], json!([]));
    assert_eq!(changes["oldState"], json!(s0));
    assert_eq!(changes["newState"], json!(s1));

    // Step 2: existing email gets flagged.
    let (status, v) = step(&app, json!({ "expect": "change" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["step"], "change");
    assert_eq!(v["changes"]["emails"]["updated"], json!(["email-002"]));
    let s2 = v["state"].as_str().unwrap().to_string();

    // Email/changes from S1 collapses to a single update on email-002.
    let changes = email_changes(&app, &s1).await;
    assert_eq!(changes["created"], json!([]));
    assert_eq!(changes["updated"], json!(["email-002"]));
    assert_eq!(changes["destroyed"], json!([]));

    // Step 3: an existing email is destroyed.
    let (status, v) = step(&app, json!({ "expect": "delete" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["step"], "delete");
    assert_eq!(v["changes"]["emails"]["destroyed"], json!(["email-001"]));
    let s3 = v["state"].as_str().unwrap().to_string();

    let changes = email_changes(&app, &s2).await;
    assert_eq!(changes["destroyed"], json!(["email-001"]));

    // Step 4: a move surfaces under `email_updated` AND under
    // `changes.emails.moved`.
    let (status, v) = step(&app, json!({ "expect": "move" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["step"], "move");
    assert_eq!(
        v["changes"]["emails"]["updated"],
        json!(["email-002"]),
        "moves are reported as updates for delta-walking purposes"
    );
    assert_eq!(
        v["changes"]["emails"]["moved"],
        json!(["email-002"]),
        "moves are also surfaced separately for harness asserts"
    );

    let changes = email_changes(&app, &s3).await;
    assert_eq!(changes["updated"], json!(["email-002"]));

    // Driven across the whole walk: created+destroyed of email-001
    // cancels per RFC §5.2; email-002 collapses to a single update;
    // email-003 stays created.
    let changes = email_changes(&app, &s0).await;
    assert_eq!(changes["created"], json!(["email-003"]));
    assert_eq!(changes["updated"], json!(["email-002"]));
    assert_eq!(changes["destroyed"], json!(["email-001"]));

    // End of script.
    let (status, v) = step(&app, json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["ok"], true);
    assert_eq!(v["applied"], false);
    assert!(v["step"].is_null());
}

#[tokio::test]
async fn fixture_step_missing_content_type_cannot_bypass_expect() {
    let (router, _) = router();
    for (body, status) in [
        (
            Body::from(r#"{"expect":"wrong"}"#),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        (Body::empty(), StatusCode::OK),
    ] {
        let resp = router
            .clone()
            .oneshot(Request::post("/test/fixture/step").body(body).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), status);
        if status == StatusCode::OK {
            assert_eq!(body_json(resp).await["step"], "new");
        }
    }
}

#[tokio::test]
async fn invalid_latency_patch_leaves_all_settings_unchanged() {
    let (router, _) = router();
    for (body, status) in [
        (
            json!({"global_ms": 7, "per_protocol": {"graph": 10}}),
            StatusCode::OK,
        ),
        (
            json!({"global_ms": 0, "per_protocol": {"graph": 0, "imap": 60001}}),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let resp = router
            .clone()
            .oneshot(
                Request::post("/test/latency")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), status);
    }
    let resp = router
        .oneshot(Request::get("/test/latency").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(body_json(resp).await, json!({"global": 7, "graph": 10}));
}

#[tokio::test]
async fn fixture_step_expect_mismatch_returns_409_without_advancing() {
    let (app, _handle) = router();

    let (status, v) = step(&app, json!({ "expect": "delete" })).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(v["error"], "expect mismatch");
    assert_eq!(v["cursor_step"], "new");

    // Cursor did not advance: the actual next step still applies.
    let (status, v) = step(&app, json!({ "expect": "new" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["step"], "new");
}

/// An `email_create` whose id extends a live email's id by a generated
/// part suffix is refused: `blob-e1-html` would be both the new email's
/// whole-message blob and `e1`'s HTML part, and the download route
/// would serve one under the other's advertised id.
#[tokio::test]
async fn fixture_step_refuses_an_email_id_aliasing_a_generated_blob_id() {
    let scenario = r#"
        fixture({ name = "blob-alias" })
        account({ id = "a", name = "test@example.com" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        email({
            id = "e1", mailbox_ids = { "mb" }, received_at = "2026-01-15T10:00:00Z",
            body_text = "plain", body_html = "<p>html</p>",
        })
        change({
            id = "alias",
            email_create = {
                {
                    id = "e1-html", mailbox_ids = { "mb" },
                    received_at = "2026-01-15T11:00:00Z", body_text = "other",
                },
            },
        })
    "#;
    let fix = lua::load_source(scenario, "@blob-alias").unwrap();
    let handles = SharedHandles::for_test(fix);
    let handle = std::sync::Arc::clone(&handles.fixture);
    let app = routes::router(routes::AppState::for_test(handles));

    let (status, v) = step(&app, json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["kind"], "blobIdConflict", "{v}");
    assert!(
        v["detail"].as_str().unwrap().contains("blob-e1-html"),
        "{v}"
    );
    let ids: Vec<String> = handle
        .read()
        .unwrap()
        .emails
        .iter()
        .map(|e| e.id.clone())
        .collect();
    assert_eq!(ids, ["e1"]);
}

#[tokio::test]
async fn fixture_step_rewind_covers_contacts_and_contact_folders() {
    // Regression: a step that successfully creates a contact and
    // then errors on a later op must roll the contact back out.
    // Previously the snapshot covered only emails / mailboxes /
    // events, leaving the contact persisted and the cursor
    // un-advanced - the script became un-replayable.
    let scenario = r#"
        fixture({ name = "rewind" })
        account({ id = "a", name = "test@example.com" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        contact_folder({ id = "cf-1", display_name = "People" })
        change({
            id = "creates-contact-then-fails",
            contact_folder_create = {
                { id = "cf-2", display_name = "Late additions" },
            },
            contact_create = {
                {
                    id = "c-1",
                    folder_id = "cf-2",
                    display_name = "Carol",
                    emails = { "carol@example.com" },
                },
            },
            email_destroy = { "missing-email" },
        })
    "#;
    let fix = lua::load_source(scenario, "@rewind").unwrap();
    let handles = SharedHandles::for_test(fix);
    let app = routes::router(routes::AppState::for_test(handles));

    let (status, _v) = step(&app, json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let snap_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/test/snapshot-state")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(snap_resp.status(), StatusCode::OK);
    let snap = body_json(snap_resp).await;

    // Both the contact and the contact_folder created earlier in
    // the step must be rolled back; only the baseline `cf-1` folder
    // declared at fixture-load time should remain, and no contacts.
    let folders = snap["contact_folders"].as_array().unwrap();
    let folder_ids: Vec<&str> = folders.iter().map(|f| f["id"].as_str().unwrap()).collect();
    assert_eq!(folder_ids, vec!["cf-1"], "snapshot folders: {folders:?}");
    assert_eq!(
        snap["contacts"].as_array().unwrap().len(),
        0,
        "contact survived rewind: {:?}",
        snap["contacts"]
    );

    // Cursor stayed at the failed step; replaying it returns the
    // same error rather than skipping.
    let (status, _v) = step(&app, json!({ "expect": "creates-contact-then-fails" })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn scripted_contact_folder_defaults_are_unique_per_account() {
    let fix = lua::load_source(
        r#"
        fixture({ name = "contact-defaults" })
        account({ id = "a", name = "a@example.com", primary = true })
        account({ id = "b", name = "b@example.com" })
        contact_folder({ id = "a-default", display_name = "A", is_default = true })
        change({
            id = "secondary-default",
            contact_folder_create = {{
                id = "b-default", display_name = "B", account_id = "b", is_default = true,
            }},
        })
        change({
            id = "duplicate-default",
            contact_folder_create = {{
                id = "b-duplicate", display_name = "Duplicate", parent_folder_id = "b-default",
                is_default = true,
            }},
        })
        "#,
        "@contact-defaults",
    )
    .unwrap();
    let handles = SharedHandles::for_test(fix);
    let handle = std::sync::Arc::clone(&handles.fixture);
    let app = routes::router(routes::AppState::for_test(handles));
    let (status, body) = step(&app, json!({"expect": "secondary-default"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let before = {
        let fix = handle.read().unwrap();
        assert_eq!(fix.default_contact_folder("a").unwrap().id, "a-default");
        assert_eq!(fix.default_contact_folder("b").unwrap().id, "b-default");
        fix.state_for("b").to_owned()
    };
    let (status, body) = step(&app, json!({"expect": "duplicate-default"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["kind"], "duplicateDefault");
    let fix = handle.read().unwrap();
    assert_eq!(fix.state_for("b"), before);
    assert_eq!(fix.contact_folders_for("b").count(), 1);
}

#[tokio::test]
async fn scripted_contact_folders_preserve_the_parent_forest() {
    for (op, expected) in [
        (
            r#"contact_folder_update = {{ id = "root", parent_folder_id = "child" }}"#,
            Some("invalidPatch"),
        ),
        (
            r#"contact_folder_update = {{ id = "child", parent_folder_id = "child" }}"#,
            Some("invalidPatch"),
        ),
        (
            r#"contact_folder_update = {{ id = "child", parent_folder_id = "missing" }}"#,
            Some("invalidPatch"),
        ),
        (
            r#"contact_folder_update = {{ id = "child", parent_folder_id = "foreign" }}"#,
            Some("invalidPatch"),
        ),
        (
            r#"contact_folder_destroy = { "root" }"#,
            Some("folderHasChildren"),
        ),
        (
            r#"contact_folder_update = {{ id = "child", parent_folder_id = "other" }}"#,
            None,
        ),
    ] {
        let fix = lua::load_source(
            &format!(r#"
                fixture({{ name = "contact-folder-forest" }})
                account({{ id = "a", name = "a@example.com", primary = true }})
                account({{ id = "b", name = "b@example.com" }})
                contact_folder({{ id = "root", display_name = "Root" }})
                contact_folder({{ id = "child", display_name = "Child", parent_folder_id = "root" }})
                contact_folder({{ id = "other", display_name = "Other root" }})
                contact_folder({{ id = "foreign", display_name = "Foreign", account_id = "b" }})
                change({{ id = "step", {op} }})
            "#),
            "@contact-folder-forest",
        )
        .unwrap();
        let before = fix.state_for("a").to_owned();
        let handles = SharedHandles::for_test(fix);
        let handle = std::sync::Arc::clone(&handles.fixture);
        let app = routes::router(routes::AppState::for_test(handles));
        let (status, body) = step(&app, json!({})).await;
        let fix = handle.read().unwrap();
        let child = fix
            .contact_folders_for("a")
            .find(|f| f.id == "child")
            .unwrap();
        if let Some(kind) = expected {
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{op}: {body}");
            assert_eq!(body["kind"], kind, "{op}: {body}");
            assert_eq!(fix.state_for("a"), before);
            assert_eq!(child.parent_folder_id.as_deref(), Some("root"));
            assert_eq!(fix.contact_folders_for("a").count(), 3);
        } else {
            assert_eq!(status, StatusCode::OK, "{op}: {body}");
            assert_ne!(fix.state_for("a"), before);
            assert_eq!(child.parent_folder_id.as_deref(), Some("other"));
        }
    }
}

#[tokio::test]
async fn fixture_step_reset_rewinds_image_and_cursor() {
    let (app, _handle) = router();
    let s0 = current_state(&app).await;

    // Apply the first two steps.
    let (status, _) = step(&app, json!({})).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = step(&app, json!({})).await;
    assert_eq!(status, StatusCode::OK);

    // Reset.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/fixture/reset")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // State token is back to baseline; the cursor is back at 0 so
    // step-1 ("new") applies again.
    let s_after = current_state(&app).await;
    assert_eq!(s_after, s0);

    let (status, v) = step(&app, json!({ "expect": "new" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["step"], "new");
    assert_eq!(v["changes"]["emails"]["created"], json!(["email-003"]));
}

#[tokio::test]
async fn fixture_step_malformed_body_returns_400() {
    let (app, _handle) = router();
    // `expect` must be a string when present.
    let (status, v) = step(&app, json!({ "expect": 42 })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"], "malformed body");
}

/// End-to-end IMAP observation: the same fixture handle that the
/// step handler mutates is what `imap::serve_connection` reads
/// from. After step "new", an IMAP `STATUS Inbox` should report 3
/// messages where the baseline had 2.
#[tokio::test]
async fn fixture_step_mutation_is_visible_through_imap_status() {
    let (app, handle) = router();

    // Quick baseline: STATUS reports 2 messages in INBOX.
    let baseline = run_imap(
        &handle,
        b"a1 LOGIN \"u\" \"p\"\r\na2 STATUS \"INBOX\" (MESSAGES)\r\na3 LOGOUT\r\n",
    )
    .await;
    assert!(
        baseline.contains("* STATUS \"INBOX\" (MESSAGES 2)\r\n"),
        "baseline STATUS should report 2; got: {baseline:?}"
    );

    // Apply step "new" via the HTTP route.
    let (status, _) = step(&app, json!({ "expect": "new" })).await;
    assert_eq!(status, StatusCode::OK);

    // After the step, a fresh IMAP connection sees 3 messages.
    let after = run_imap(
        &handle,
        b"a1 LOGIN \"u\" \"p\"\r\na2 STATUS \"INBOX\" (MESSAGES)\r\na3 LOGOUT\r\n",
    )
    .await;
    assert!(
        after.contains("* STATUS \"INBOX\" (MESSAGES 3)\r\n"),
        "post-step STATUS should report 3; got: {after:?}"
    );
}

/// Regression for cross-folder contact moves. The Graph
/// `contacts/delta` walker filters tombstones by current
/// `folder_id`, so a `contact_update` that moves a contact from
/// folder A to folder B would silently disappear from A's delta
/// (the contact is no longer in A; no contact_destroyed entry is
/// recorded). Real Graph doesn't expose `folder_id` as a writable
/// property either; clients destroy + create instead. The mock
/// rejects the move at apply time so the script author has to use
/// the supported shape.
#[tokio::test]
async fn change_script_contact_folder_id_move_is_rejected() {
    let scenario = r#"
        fixture({ name = "contact-move" })
        account({ id = "a", name = "test@example.com" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        contact_folder({ id = "cf-a", display_name = "A" })
        contact_folder({ id = "cf-b", display_name = "B" })
        contact({
            id = "c-1",
            folder_id = "cf-a",
            display_name = "Carol",
            emails = { "carol@example.com" },
        })
        change({
            id = "move-via-update",
            contact_update = {
                { id = "c-1", folder_id = "cf-b" },
            },
        })
    "#;
    let fix = lua::load_source(scenario, "@contact-move").unwrap();
    let handles = SharedHandles::for_test(fix);
    let app = routes::router(routes::AppState::for_test(handles));

    let (status, v) = step(&app, json!({ "expect": "move-via-update" })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let detail = v["detail"].as_str().unwrap_or("");
    assert!(
        detail.contains("not supported")
            && detail.contains("contact_destroy")
            && detail.contains("contact_create"),
        "error should point at the supported shape: {v:?}"
    );

    // The contact must remain in cf-a (failed step rewinds).
    let snap_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/test/snapshot-state")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let snap = body_json(snap_resp).await;
    let contacts = snap["contacts"].as_array().unwrap();
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0]["folder_id"], "cf-a");
}

/// Regression for the IMAP UID stability contract across change-
/// script mutations. Pre-fix, deleting an email made the freed UID
/// available for reuse on the next `email_create`; any IMAP client
/// caching by UID would silently see a different message at the
/// same UID. Tests the full delete-then-create sequence: baseline
/// has 2 emails (UIDs 1, 2), destroy UID 1, create a third email,
/// the new email gets UID 3 (NOT UID 1).
#[tokio::test]
async fn change_script_destroy_then_create_does_not_reuse_imap_uid() {
    let scenario = r#"
        fixture({ name = "uid-stability" })
        account({ id = "a", name = "test@example.com" })
        mailbox({ id = "mb-inbox", name = "Inbox", role = "inbox" })
        email({
            id = "email-001",
            mailbox_ids = {"mb-inbox"},
            received_at = "2026-01-15T10:00:00Z",
            body_text = "first",
            message_id = {"<001@x>"},
        })
        email({
            id = "email-002",
            mailbox_ids = {"mb-inbox"},
            received_at = "2026-01-15T11:00:00Z",
            body_text = "second",
            message_id = {"<002@x>"},
        })
        change({
            id = "destroy",
            email_destroy = { "email-001" },
        })
        change({
            id = "create",
            email_create = {
                {
                    id = "email-003",
                    mailbox_ids = {"mb-inbox"},
                    received_at = "2026-01-15T12:00:00Z",
                    body_text = "third",
                    message_id = {"<003@x>"},
                },
            },
        })
    "#;
    let fix = lua::load_source(scenario, "@uid-stability").unwrap();
    let handles = SharedHandles::for_test(fix);
    let handle = std::sync::Arc::clone(&handles.fixture);
    let app = routes::router(routes::AppState::for_test(handles));

    // Baseline: UIDs 1 and 2 belong to email-001 and email-002.
    // STATUS UIDNEXT = 3.
    let baseline = run_imap(
        &handle,
        b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\nc UID FETCH 1:* (UID)\r\nd STATUS \"INBOX\" (UIDNEXT)\r\ne LOGOUT\r\n",
    )
    .await;
    assert!(
        baseline.contains("* 1 FETCH (UID 1)"),
        "baseline: {baseline:?}"
    );
    assert!(
        baseline.contains("* 2 FETCH (UID 2)"),
        "baseline: {baseline:?}"
    );
    assert!(
        baseline.contains("UIDNEXT 3"),
        "baseline UIDNEXT: {baseline:?}"
    );

    // Step "destroy": email-001 (UID 1) goes away.
    let (status, _) = step(&app, json!({ "expect": "destroy" })).await;
    assert_eq!(status, StatusCode::OK);

    // Step "create": email-003 arrives.
    let (status, _) = step(&app, json!({ "expect": "create" })).await;
    assert_eq!(status, StatusCode::OK);

    // After both steps: email-002 keeps UID 2; email-003 gets UID 3
    // (NOT UID 1 - that slot is retired). UIDNEXT advances to 4.
    let after = run_imap(
        &handle,
        b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\nc UID FETCH 1:* (UID)\r\nd STATUS \"INBOX\" (UIDNEXT)\r\ne LOGOUT\r\n",
    )
    .await;
    assert!(
        after.contains("* 1 FETCH (UID 2)"),
        "email-002 should be sequence 1, UID 2 (UID stays put after sibling delete): {after:?}"
    );
    assert!(
        after.contains("* 2 FETCH (UID 3)"),
        "email-003 should be sequence 2, UID 3 (fresh allocation, not reusing UID 1): {after:?}"
    );
    assert!(
        !after.contains("UID 1)"),
        "UID 1 must not appear (it was retired by the destroy step): {after:?}"
    );
    assert!(
        after.contains("UIDNEXT 4"),
        "UIDNEXT should reflect the post-create allocation count, not the live email count: {after:?}"
    );
}

/// The change-script `email_update` op routes through the same
/// `apply_email_patch` as JMAP `Email/set`, so it inherits the RFC 8621
/// §4.1.1 rule: a `mailbox_ids` full-replace that names nothing leaves
/// the email in no mailbox, which is not a representable state, and the
/// step fails instead of silently orphaning the message. The loader
/// rejects the same shape at load time and `email_move` rejects it at
/// build time; this closes the third door. Scripts that mean "the
/// message is gone" use `email_destroy`.
#[tokio::test]
async fn change_script_email_update_to_empty_mailbox_ids_is_rejected() {
    let scenario = r#"
        fixture({ name = "empty-mailbox-update" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "mb-inbox", name = "Inbox", role = "inbox" })
        email({
            id = "email-001",
            mailbox_ids = {"mb-inbox"},
            received_at = "2026-01-15T10:00:00Z",
            body_text = "first",
            message_id = {"<001@x>"},
        })
        change({
            id = "orphan",
            email_update = {
                { id = "email-001", mailbox_ids = {} },
            },
        })
    "#;
    let fix = lua::load_source(scenario, "@empty-mailbox-update").unwrap();
    let handles = SharedHandles::for_test(fix);
    let app = routes::router(routes::AppState::for_test(handles));

    let before = current_state(&app).await;

    let (status, v) = step(&app, json!({ "expect": "orphan" })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let detail = v["detail"].as_str().unwrap_or("");
    assert!(
        detail.contains("mailboxIds must name at least one mailbox"),
        "error should name the membership rule: {v:?}"
    );

    // Failed step: membership intact, state token unmoved.
    assert_eq!(current_state(&app).await, before);
    let v = jmap_call(
        &app,
        "Email/get",
        json!({ "accountId": "account-1", "ids": ["email-001"] }),
        "c0",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["list"][0]["mailboxIds"],
        json!({ "mb-inbox": true }),
    );
}

async fn run_imap(handle: &saehrimnir::shared::FixtureHandle, script: &[u8]) -> String {
    let fix = std::sync::Arc::clone(handle);
    let (server, mut client) = tokio::io::duplex(32 * 1024);
    let (_tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut rx = rx;
        imap::serve_connection(server, imap::Handles::new(fix), &mut rx).await
    });
    client.write_all(script).await.unwrap();
    client.shutdown().await.unwrap();
    let mut buf = Vec::new();
    client.read_to_end(&mut buf).await.unwrap();
    task.await.unwrap().unwrap();
    String::from_utf8(buf).unwrap()
}

/// End-to-end Graph observation: drive a 3-step contact script, then
/// assert the resulting deltas surface through
/// `/v1.0/me/contactFolders/{id}/contacts/delta` with the right
/// RFC-style dominance (created+destroyed cancels; update collapses
/// against destroyed).
#[tokio::test]
async fn fixture_step_mutations_visible_through_graph_contacts_delta() {
    use saehrimnir::graph;

    let path = std::path::Path::new("fixtures/graph-contacts-incremental.lua");
    let source = std::fs::read_to_string(path).unwrap();
    let chunk = format!("@{}", path.display());
    let fix = lua::load_source_with_dir(&source, &chunk, path.parent().unwrap()).unwrap();
    let handles = SharedHandles::for_test(fix);
    let route_state = routes::AppState::for_test(handles);
    let graph_state = graph::AppState {
        shared: route_state.shared.clone(),
    };
    let app = routes::router(route_state);
    let graph_app = graph::router(graph_state);

    // Bootstrap: Graph delta dump returns the two baseline contacts +
    // a deltaLink pinned to the current state.
    let baseline = graph_get_json(
        &graph_app,
        "/v1.0/me/contactFolders/cf-default/contacts/delta?$select=id",
    )
    .await;
    let baseline_value = baseline["value"].as_array().unwrap();
    assert_eq!(baseline_value.len(), 2);
    let baseline_delta = baseline["@odata.deltaLink"].as_str().unwrap().to_string();
    let baseline_path = baseline_delta
        .split_once("/v1.0/")
        .map(|(_, p)| format!("/v1.0/{p}"))
        .unwrap();

    // Apply all three steps.
    for expect in ["new", "change", "delete"] {
        let (status, _) = step(&app, json!({ "expect": expect })).await;
        assert_eq!(status, StatusCode::OK);
    }

    // Following the baseline deltaLink: created (contact-003), updated
    // (contact-002), destroyed (contact-001). RFC §5.2 dominance
    // applies but no within-window collapses fire here.
    let v = graph_get_json(&graph_app, &baseline_path).await;
    let mut ids: Vec<String> = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["contact-001", "contact-002", "contact-003"]);
    // contact-001 is the tombstone.
    let tombstone = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == "contact-001")
        .unwrap();
    assert_eq!(tombstone["@removed"]["reason"], "deleted");
}

/// End-to-end Graph mail observation: bootstrap a `messages/delta`
/// dump on INBOX, capture its deltaLink, then drive the change script
/// and assert each mutation surfaces by *walking the change log* on the
/// follow-up delta call (the gap this fix closes: the old handler
/// no-op'd on any `$deltatoken`). A create surfaces as a full message
/// body; a destroy surfaces as a Graph `@removed` tombstone.
#[tokio::test]
async fn fixture_step_mutations_visible_through_graph_messages_delta() {
    use saehrimnir::graph;

    let path = std::path::Path::new("fixtures/jmap-incremental.lua");
    let source = std::fs::read_to_string(path).unwrap();
    let chunk = format!("@{}", path.display());
    let fix = lua::load_source_with_dir(&source, &chunk, path.parent().unwrap()).unwrap();
    let handles = SharedHandles::for_test(fix);
    let route_state = routes::AppState::for_test(handles);
    let graph_state = graph::AppState {
        shared: route_state.shared.clone(),
    };
    let app = routes::router(route_state);
    let graph_app = graph::router(graph_state);

    // Helper: pull the relative path out of an absolute deltaLink.
    fn delta_path(link: &str) -> String {
        link.split_once("/v1.0/")
            .map(|(_, p)| format!("/v1.0/{p}"))
            .unwrap()
    }

    // Bootstrap: the initial dump returns the 2 baseline inbox emails +
    // a deltaLink pinned to the current (pre-mutation) state.
    let baseline = graph_get_json(&graph_app, "/v1.0/me/mailFolders/mb-inbox/messages/delta").await;
    assert_eq!(baseline["value"].as_array().unwrap().len(), 2);
    let baseline_path = delta_path(baseline["@odata.deltaLink"].as_str().unwrap());

    // Step "new": email-003 arrives in the inbox.
    let (status, _) = step(&app, json!({ "expect": "new" })).await;
    assert_eq!(status, StatusCode::OK);

    // Following the baseline deltaLink now walks the log: just the
    // created email-003, projected as a full message body (not a bare
    // id). The old no-op handler returned an empty value here.
    let v = graph_get_json(&graph_app, &baseline_path).await;
    let value = v["value"].as_array().unwrap();
    assert_eq!(
        value.len(),
        1,
        "delta should surface the one created email: {v:?}"
    );
    assert_eq!(value[0]["id"], "email-003");
    assert_eq!(value[0]["subject"], "Lunch?", "full body, not a bare id");
    assert!(value[0].get("@removed").is_none());
    let after_new_path = delta_path(v["@odata.deltaLink"].as_str().unwrap());

    // Steps "change" (email-002 flags) and "delete" (email-001 gone).
    for expect in ["change", "delete"] {
        let (status, _) = step(&app, json!({ "expect": expect })).await;
        assert_eq!(status, StatusCode::OK);
    }

    // Walking from the post-"new" deltaLink: email-002 updated (full
    // body, still in inbox) and email-001 destroyed (a tombstone).
    let v2 = graph_get_json(&graph_app, &after_new_path).await;
    let value2 = v2["value"].as_array().unwrap();
    let updated = value2
        .iter()
        .find(|e| e["id"] == "email-002")
        .expect("updated email-002 present");
    assert!(updated.get("@removed").is_none());
    assert!(
        updated.get("body").is_some(),
        "updated email is a full body"
    );
    let tombstone = value2
        .iter()
        .find(|e| e["id"] == "email-001")
        .expect("destroyed email-001 present");
    assert_eq!(tombstone["@removed"]["reason"], "deleted");
}

/// A reaction's whole lifecycle through the change script: added,
/// changed, then removed. The consumer's reconciliation only works if
/// each transition is observable, and if "removed" reads back as the
/// property being absent rather than present with an empty value.
#[tokio::test]
async fn fixture_step_drives_reaction_add_change_and_clear() {
    use saehrimnir::graph;

    const OWNER_ID: &str = "String {41F28F13-83F4-4114-A584-EEDB5A6B0BFF} Name OwnerReactionType";
    const COUNT_ID: &str = "Integer {41F28F13-83F4-4114-A584-EEDB5A6B0BFF} Name ReactionsCount";

    let path = std::path::Path::new("fixtures/graph-reactions.lua");
    let source = std::fs::read_to_string(path).unwrap();
    let chunk = format!("@{}", path.display());
    let fix = lua::load_source_with_dir(&source, &chunk, path.parent().unwrap()).unwrap();
    let handles = SharedHandles::for_test(fix);
    let route_state = routes::AppState::for_test(handles);
    let graph_state = graph::AppState {
        shared: route_state.shared.clone(),
    };
    let app = routes::router(route_state);
    let graph_app = graph::router(graph_state);

    // Percent-encoded `$expand=singleValueExtendedProperties($filter=
    // id eq '<owner>' or id eq '<count>')`.
    let expand = format!(
        "$expand=singleValueExtendedProperties($filter=id%20eq%20%27{}%27%20or%20id%20eq%20%27{}%27)",
        OWNER_ID
            .replace(' ', "%20")
            .replace('{', "%7B")
            .replace('}', "%7D"),
        COUNT_ID
            .replace(' ', "%20")
            .replace('{', "%7B")
            .replace('}', "%7D"),
    );
    let read = |uri: String| {
        let graph_app = graph_app.clone();
        async move { graph_get_json(&graph_app, &uri).await }
    };
    let uri = format!("/v1.0/me/messages/email-003?{expand}");
    let prop = |v: &Value, id: &str| -> Option<String> {
        v["singleValueExtendedProperties"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == id)
            .map(|p| p["value"].as_str().unwrap().to_string())
    };

    // Baseline: no reaction staged at all.
    let v = read(uri.clone()).await;
    assert_eq!(v["singleValueExtendedProperties"], json!([]));

    // Step "react": the owner reacts.
    let (status, r) = step(&app, json!({ "expect": "react" })).await;
    assert_eq!(status, StatusCode::OK);
    // A reaction change is an update, so a delta consumer re-hydrates.
    assert_eq!(r["changes"]["emails"]["updated"], json!(["email-003"]));
    let v = read(uri.clone()).await;
    assert_eq!(prop(&v, OWNER_ID).as_deref(), Some("heart"));
    assert_eq!(prop(&v, COUNT_ID).as_deref(), Some("1"));

    // Step "rereact": the owner swaps reaction, count grows.
    let (status, _) = step(&app, json!({ "expect": "rereact" })).await;
    assert_eq!(status, StatusCode::OK);
    let v = read(uri.clone()).await;
    assert_eq!(prop(&v, OWNER_ID).as_deref(), Some("laugh"));
    assert_eq!(prop(&v, COUNT_ID).as_deref(), Some("2"));

    // Step "unreact": both properties go away. Absent, not empty.
    let (status, _) = step(&app, json!({ "expect": "unreact" })).await;
    assert_eq!(status, StatusCode::OK);
    let v = read(uri).await;
    assert_eq!(
        v["singleValueExtendedProperties"],
        json!([]),
        "cleared reaction must read back as absent: {v}"
    );
}

#[tokio::test]
async fn jmap_contact_move_reconciles_both_graph_folder_deltas() {
    let fix = saehrimnir::fixture::load(std::path::Path::new("fixtures/graph-contacts-small.toml"))
        .unwrap();
    let shared = SharedHandles::for_test(fix);
    let graph = saehrimnir::graph::router(saehrimnir::graph::AppState {
        shared: shared.clone(),
    });
    let jmap = routes::router(routes::AppState::for_test(shared));
    let mut links = Vec::new();
    for folder in ["cf-default", "cf-vendors"] {
        let baseline = graph_get_json(
            &graph,
            &format!("/v1.0/me/contactFolders/{folder}/contacts/delta"),
        )
        .await;
        let link = baseline["@odata.deltaLink"].as_str().unwrap();
        links.push(format!("/v1.0/{}", link.split_once("/v1.0/").unwrap().1));
    }

    let response = jmap_call(
        &jmap,
        "ContactCard/set",
        json!({
            "accountId": "account-1",
            "update": {"contact-001": {
                "addressBookIds/cf-default": null,
                "addressBookIds/cf-vendors": true
            }}
        }),
        "move",
    )
    .await;
    assert!(
        response["methodResponses"][0][1]["updated"]
            .get("contact-001")
            .is_some(),
        "{response}"
    );

    let source = graph_get_json(&graph, &links[0]).await;
    assert_eq!(
        source["value"],
        json!([
            {"id": "contact-001", "@removed": {"reason": "deleted"}}
        ])
    );
    let destination = graph_get_json(&graph, &links[1]).await;
    let rows = destination["value"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{destination}");
    assert_eq!(rows[0]["id"], "contact-001");
    assert!(rows[0].get("@removed").is_none(), "{destination}");
}

async fn graph_get_json(app: &saehrimnir::web::Router, uri: &str) -> Value {
    let resp = app
        .clone()
        .oneshot(
            http::Request::builder()
                .method("GET")
                .uri(uri)
                .header(http::header::HOST, "127.0.0.1:9999")
                .header(http::header::AUTHORIZATION, "Bearer x")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await
}

#[tokio::test]
async fn fixture_step_request_log_records_step_endpoint_separately() {
    // Record the step control call separately from protocol traffic.
    let (app, _handle) = router();

    // Initial sync via JMAP.
    let _ = jmap_call(
        &app,
        "Email/get",
        json!({
            "accountId": "account-1",
            "ids": Value::Null,
            "properties": ["id", "keywords"]
        }),
        "c0",
    )
    .await;

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/test/requests")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let log_before = body_json(resp).await;
    let cmd_before: Vec<String> = log_before
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["command"].as_str().unwrap().to_string())
        .collect();
    assert!(cmd_before.iter().any(|c| c == "Email/get"));

    // Apply a step.
    let (status, _) = step(&app, json!({})).await;
    assert_eq!(status, StatusCode::OK);

    // Follow-up delta sync: Email/changes lands in the log.
    let _ = email_changes(&app, "inc-0").await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/test/requests")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let log_after = body_json(resp).await;
    let cmd_after: Vec<String> = log_after
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["command"].as_str().unwrap().to_string())
        .collect();
    assert!(
        cmd_after.iter().any(|c| c == "Email/changes"),
        "follow-up sync should use Email/changes after a step"
    );
    // /test/fixture/step itself does not appear: the route does not
    // record into the cross-protocol log (it's admin, not protocol).
    assert!(
        !cmd_after.iter().any(|c| c.contains("fixture/step")),
        "step endpoint must not pollute the protocol-level request log"
    );
}

// ── Gmail history.list incremental projection ───────────────────────

/// Build a JMAP/admin router (for `/test/fixture/step`) and a Gmail
/// router (for `/gmail/v1/users/me/...`) sharing one fixture handle,
/// loaded from `fixtures/gmail-incremental.lua`. The step path mutates
/// the shared fixture; the Gmail path reads it.
fn gmail_routers() -> (saehrimnir::web::Router, saehrimnir::web::Router) {
    let path = std::path::Path::new("fixtures/gmail-incremental.lua");
    let source = std::fs::read_to_string(path).unwrap();
    let chunk = format!("@{}", path.display());
    let fix = lua::load_source_with_dir(&source, &chunk, path.parent().unwrap()).unwrap();
    let handles = SharedHandles::for_test(fix);
    let admin = routes::router(routes::AppState::for_test(handles.clone()));
    let mail = gmail::router(gmail::AppState::for_test(handles));
    (admin, mail)
}

async fn gmail_get(router: &saehrimnir::web::Router, uri: &str) -> (StatusCode, Value) {
    let resp = router
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    (status, body_json(resp).await)
}

/// Find a history record by its numeric id in a `history.list` body.
fn record(history: &Value, id: u64) -> &Value {
    let needle = id.to_string();
    history["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"].as_str() == Some(needle.as_str()))
        .unwrap_or_else(|| panic!("no history record with id {id}"))
}

#[tokio::test]
async fn gmail_history_projects_each_step_into_records() {
    let (admin, mail) = gmail_routers();

    // Load-time historyId is the seeded 1, on profile and bodies.
    let (status, profile) = gmail_get(&mail, "/gmail/v1/users/me/profile").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(profile["historyId"], "1");

    // A poll before any mutation: empty delta, same id.
    let (_, h0) = gmail_get(&mail, "/gmail/v1/users/me/history?startHistoryId=1").await;
    assert_eq!(h0["history"].as_array().unwrap().len(), 0);
    assert_eq!(h0["historyId"], "1");

    // Apply all four steps.
    for id in ["new", "delete", "label", "thread-label"] {
        let (status, _) = step(&admin, json!({ "expect": id })).await;
        assert_eq!(status, StatusCode::OK, "step {id} should apply");
    }

    // historyId advanced by four (counter 4 -> reported 5).
    let (_, profile_after) = gmail_get(&mail, "/gmail/v1/users/me/profile").await;
    assert_eq!(profile_after["historyId"], "5");

    // Replay every record from the seed cursor.
    let (status, hist) = gmail_get(&mail, "/gmail/v1/users/me/history?startHistoryId=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hist["historyId"], "5");
    assert_eq!(hist["history"].as_array().unwrap().len(), 4);

    // Step "new" (id 2): messagesAdded carries the new message with
    // its derived label set (INBOX + UNREAD).
    let r_new = record(&hist, 2);
    let added = r_new["messagesAdded"].as_array().unwrap();
    assert_eq!(added.len(), 1);
    assert_eq!(added[0]["message"]["id"], "email-100");
    assert_eq!(added[0]["message"]["threadId"], "thread-100");
    let labels: Vec<&str> = added[0]["message"]["labelIds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(labels.contains(&"INBOX"));
    assert!(labels.contains(&"UNREAD"));

    // Step "delete" (id 3): messagesDeleted keys on the message id.
    let r_del = record(&hist, 3);
    let deleted = r_del["messagesDeleted"].as_array().unwrap();
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0]["message"]["id"], "email-001");

    // Step "label" (id 4): one label swapped out for another.
    let r_label = record(&hist, 4);
    let la = r_label["labelsAdded"].as_array().unwrap();
    assert_eq!(la.len(), 1);
    assert_eq!(la[0]["message"]["id"], "email-002");
    assert_eq!(la[0]["labelIds"], json!(["Label_new"]));
    let lr = r_label["labelsRemoved"].as_array().unwrap();
    assert_eq!(lr.len(), 1);
    assert_eq!(lr[0]["message"]["id"], "email-002");
    assert_eq!(lr[0]["labelIds"], json!(["Label_old"]));

    // Step "thread-label" (id 5): STARRED added to ONE message of the
    // two-message thread - the record names email-003a alone.
    let r_thread = record(&hist, 5);
    let ta = r_thread["labelsAdded"].as_array().unwrap();
    assert_eq!(ta.len(), 1);
    assert_eq!(ta[0]["message"]["id"], "email-003a");
    assert_eq!(ta[0]["message"]["threadId"], "thread-003");
    assert_eq!(ta[0]["labelIds"], json!(["STARRED"]));
}

/// The other half of the multi-message-thread contract, for a change
/// that arrives from the SERVER (another client starred one message)
/// rather than from the consumer's own mutation: the sibling's
/// membership must survive untouched, and no history record may name
/// it. Asserting only the record's shape leaves the interesting
/// failure - a thread-wide write masquerading as a message-scoped
/// record - undetected.
#[tokio::test]
async fn gmail_single_message_step_leaves_thread_siblings_intact() {
    let (admin, mail) = gmail_routers();

    let (status, before) = gmail_get(&mail, "/gmail/v1/users/me/threads/thread-003").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(before["messages"].as_array().unwrap().len(), 2);
    let sibling_before = message_labels(&before, "email-003b");

    for id in ["new", "delete", "label", "thread-label"] {
        let (status, _) = step(&admin, json!({ "expect": id })).await;
        assert_eq!(status, StatusCode::OK, "step {id} should apply");
    }

    let (status, after) = gmail_get(&mail, "/gmail/v1/users/me/threads/thread-003").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after["messages"].as_array().unwrap().len(), 2);
    assert!(
        message_labels(&after, "email-003a")
            .iter()
            .any(|l| l == "STARRED")
    );
    assert_eq!(
        message_labels(&after, "email-003b"),
        sibling_before,
        "the sibling's membership must survive a label change on its thread-mate"
    );

    // No record anywhere in the delta names the sibling.
    let (_, hist) = gmail_get(&mail, "/gmail/v1/users/me/history?startHistoryId=1").await;
    let named: Vec<&str> = hist["history"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| {
            ["labelsAdded", "labelsRemoved"]
                .into_iter()
                .filter_map(|k| r.get(k))
                .filter_map(Value::as_array)
                .flatten()
                .filter_map(|e| e["message"]["id"].as_str())
        })
        .collect();
    assert!(
        !named.contains(&"email-003b"),
        "label delta named the untouched sibling: {named:?}"
    );
}

/// The Gmail label set of `message_id` inside a `threads.get` body.
fn message_labels(thread: &Value, message_id: &str) -> Vec<String> {
    let message = thread["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == message_id)
        .unwrap_or_else(|| panic!("thread carries no message {message_id}: {thread}"));
    message["labelIds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn gmail_history_partial_cursor_and_unknown() {
    let (admin, mail) = gmail_routers();
    for id in ["new", "delete", "label", "thread-label"] {
        let (status, _) = step(&admin, json!({ "expect": id })).await;
        assert_eq!(status, StatusCode::OK);
    }

    // A mid-stream cursor returns only records strictly newer than it.
    let (_, hist) = gmail_get(&mail, "/gmail/v1/users/me/history?startHistoryId=3").await;
    let ids: Vec<&str> = hist["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["4", "5"]);
    assert_eq!(hist["historyId"], "5");

    // The current cursor: caught up, empty delta.
    let (_, caught_up) = gmail_get(&mail, "/gmail/v1/users/me/history?startHistoryId=5").await;
    assert_eq!(caught_up["history"].as_array().unwrap().len(), 0);
    assert_eq!(caught_up["historyId"], "5");
}

#[tokio::test]
async fn scripted_mailbox_owner_defaults_and_validation() {
    let source = r#"
        fixture { name = "owners" }
        account { id = "a", name = "a@example.org", primary = true }
        account { id = "b", name = "b@example.org" }
        change { id = "secondary", mailbox_create = {
            { id = "root", name = "Root", account_id = "b" },
            { id = "child", name = "Child", parent_id = "root" },
        } }
        change { id = "primary", mailbox_create = {
            { id = "default", name = "Root" },
        } }
        change { id = "invalid", mailbox_create = {
            { id = "bad", name = "Bad", account_id = "a", parent_id = "child" },
        } }
    "#;
    for (source, kind) in [
        (source.to_owned(), "accountMismatch"),
        (
            source.replace(
                r#"account_id = "a", parent_id = "child""#,
                r#"account_id = "missing""#,
            ),
            "unknownAccount",
        ),
    ] {
        let fix = lua::load_source(&source, "@owners").unwrap();
        let handles = SharedHandles::for_test(fix);
        let handle = std::sync::Arc::clone(&handles.fixture);
        let app = routes::router(routes::AppState::for_test(handles));
        let (status, v) = step(&app, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        {
            let fix = handle.read().unwrap();
            assert_eq!(fix.state_for("a"), fix.state_seed);
            assert_eq!(fix.state_for("b"), format!("{}.1", fix.state_seed));
            for id in ["root", "child"] {
                assert_eq!(fix.mailbox_by_id(id).unwrap().account_id, "b");
            }
        }
        let (status, v) = step(&app, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let (status, v) = step(&app, json!({})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        assert_eq!(v["kind"], kind, "{v}");
        let fix = handle.read().unwrap();
        assert_eq!(fix.mailbox_by_id("default").unwrap().account_id, "a");
        assert!(fix.mailbox_by_id("bad").is_none());
    }
}

#[tokio::test]
async fn duplicate_authored_attachment_ids_fail_load_or_roll_back_the_step() {
    let source = r#"
        fixture { name = "attachments" }
        account { id = "a", name = "a@example.org", primary = true }
        account { id = "b", name = "b@example.org" }
        mailbox { id = "ma", name = "Inbox" }
        mailbox { id = "mb", name = "Inbox", account_id = "b" }
        function message(id, mailbox, path)
            return {
                id = id, mailbox_ids = { mailbox }, received_at = "2026-01-15T10:00:00Z",
                body_text = "body", attachments = {{
                    blob_id = "shared", name = "file", content_type = "text/plain", data_path = path
                }}
            }
        end
        email(message("one", "ma", "fixtures/blobs/sample.txt"))
        email(message("two", "mb", "fixtures/body-raw.eml"))
    "#;
    let invalid = source.replace(r#""two", "mb""#, r#""two", "ma""#);
    let error = lua::load_source(&invalid, "@duplicate").unwrap_err();
    for part in ["one", "two", "shared"] {
        assert!(error.contains(part), "{error}");
    }
    let script = r#"
        change { id = "duplicate", email_create = {
            { id = "first", mailbox_ids = { "ma" }, received_at = "2026-01-15T10:00:00Z", body_text = "ok" },
            message("later", "ma", "fixtures/body-raw.eml")
        } }
    "#;
    let fix = lua::load_source(&format!("{source}{script}"), "@duplicate").unwrap();
    let handles = SharedHandles::for_test(fix);
    let handle = std::sync::Arc::clone(&handles.fixture);
    let app = routes::router(routes::AppState::for_test(handles));
    let (status, v) = step(&app, json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["kind"], "blobIdConflict", "{v}");
    assert!(v["detail"].as_str().unwrap().contains("shared"), "{v}");
    let fix = handle.read().unwrap();
    assert_eq!(fix.emails.len(), 2);
    assert_eq!(fix.state_for("a"), fix.state_seed);
}

#[tokio::test]
async fn jmap_sort_order_quirk_does_not_relax_scripted_updates() {
    let fix = lua::load_source(
        r#"
        fixture({ name = "sort-order" })
        account({ id = "a", name = "a@example.org" })
        mailbox({ id = "in", name = "Inbox", sort_order = 2147483647 })
        change({ id = "over", mailbox_update = {{ id = "in", sort_order = 2147483648 }} })
        quirks({ jmap = { out_of_range_sort_order = true } })
        "#,
        "@sort-order",
    )
    .unwrap();
    let app = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));
    let get = || jmap_call(&app, "Mailbox/get", json!({"accountId":"a"}), "g");
    let before = get().await;
    let (status, body) = step(&app, json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["kind"], "invalidPatch");
    assert_eq!(get().await, before);

    let set = jmap_call(
        &app,
        "Mailbox/set",
        json!({"accountId":"a", "update":{"in":{"sortOrder":1_i64 << 31}}}),
        "s",
    )
    .await;
    assert_eq!(set["methodResponses"][0][1]["updated"], json!({"in":null}));
    let after = get().await;
    assert_eq!(
        after["methodResponses"][0][1]["list"][0]["sortOrder"],
        1_i64 << 31
    );
}

#[tokio::test]
async fn fixture_quirks_match_across_loaders_steps_and_reset() {
    let load = |path: &str| {
        let mut fix = saehrimnir::fixture::load(std::path::Path::new(path)).unwrap();
        fix.identity = Default::default();
        fix
    };
    let fix = load("fixtures/quirks.toml");
    assert_eq!(fix, load("fixtures/quirks.lua"));
    let handles = SharedHandles::for_test(fix);
    let app = routes::router(routes::AppState::for_test(handles.clone()));
    for _ in 0..2 {
        let get = || jmap_call(&app, "Mailbox/get", json!({"accountId":"a"}), "g");
        let before = get().await;
        assert_eq!(before["methodResponses"][0][1]["list"][0]["sortOrder"], -1);
        // The fixture exception must not relax validation of client writes.
        let write = jmap_call(
            &app,
            "Mailbox/set",
            json!({
                "accountId":"a", "update":{"in":{"sortOrder":-3}}
            }),
            "s",
        )
        .await;
        assert_eq!(
            write["methodResponses"][0][1]["notUpdated"]["in"]["type"],
            "invalidProperties"
        );
        let (status, body) = step(&app, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let after = get().await;
        let rows = &after["methodResponses"][0][1]["list"];
        assert_eq!(rows[0]["sortOrder"], -2);
        assert_eq!(rows[1]["sortOrder"], 1_i64 << 31);
        let emails = jmap_call(&app, "Email/get", json!({"accountId":"a"}), "e").await;
        let messages = emails["methodResponses"][0][1]["list"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["keywords"], json!({"Work":true}));
        assert!(
            messages
                .iter()
                .all(|m| m["attachments"][0]["blobId"] == "shared")
        );
        let response = app
            .clone()
            .oneshot(
                Request::get("/jmap/download/a/shared/message.eml")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.into_body().bytes().await.unwrap().as_ref(),
            include_bytes!("../fixtures/blobs/sample.txt")
        );
        let reset = app
            .clone()
            .oneshot(
                Request::post("/test/fixture/reset")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reset.status(), StatusCode::NO_CONTENT);
    }
}
