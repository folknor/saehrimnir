#![allow(clippy::unwrap_used)]

//! End-to-end test that the Lua scenario loader produces a `Fixture`
//! byte-identical to the equivalent TOML fixture. With this guarantee,
//! any test that validates wire output against the TOML fixture also
//! validates the Lua loader for free. The `.lua` / `.toml` twins
//! asserted equal are named in each fixture's own header.
//!
//! Also: loader error paths, the callback dispatcher (`on(...)`,
//! `call_index`, drop action), the `bulk_emails` / `bulk_threads` /
//! `bulk_mailboxes` builders (seed determinism, limits), the control
//! helpers `wait` / `mock_done` / `mock_fail`, and the `oauth` builder.

use std::path::Path;

use saehrimnir::{fixture, lua};

/// Blank the source-identity digest before a cross-format comparison.
///
/// `Fixture::identity` records the SHA-256 of the SOURCE BYTES and the
/// path they came from, so the TOML and Lua spellings of one fixture
/// differ there by construction - that is the whole point of the
/// field. Everything the loaders are supposed to agree on is the
/// normalised content, which is what these tests compare. The digest
/// has its own coverage in `tests/api.rs`.
fn content(mut f: fixture::Fixture) -> fixture::Fixture {
    f.identity = fixture::FixtureIdentity::default();
    f
}

#[test]
fn scripted_email_files_resolve_beside_the_lua_fixture() {
    let loaded = lua::load_source_with_dir(
        r#"
        fixture({ name = "scripted-files" })
        account({ id = "a", name = "a@example.test" })
        mailbox({ id = "in", name = "Inbox", role = "inbox" })
        change({ id = "deliver", email_create = {
            { id = "raw", mailbox_ids = {"in"}, received_at = "2026-01-01T00:00:00Z",
              body_path = "body-raw.eml" },
            { id = "attached", mailbox_ids = {"in"}, received_at = "2026-01-01T00:00:00Z",
              from = "a@example.test", body_text = "Attached", attachments = {
                { blob_id = "blob", name = "sample.txt", content_type = "text/plain",
                  data_path = "blobs/sample.txt" }
              } }
        } })
        "#,
        "@scripted-files",
        Path::new("fixtures"),
    )
    .unwrap();
    assert_eq!(loaded.identity.path, None);
    let [
        fixture::ChangeOp::EmailCreate(raw),
        fixture::ChangeOp::EmailCreate(attached),
    ] = loaded.change_script[0].ops.as_slice()
    else {
        panic!("expected two creates");
    };
    assert_eq!(
        raw.raw_bytes.as_ref().unwrap(),
        &std::fs::read("fixtures/body-raw.eml").unwrap()
    );
    assert_eq!(
        attached.attachments[0].data,
        std::fs::read("fixtures/blobs/sample.txt").unwrap()
    );
}

#[test]
fn lua_group_change_ops_preserve_sparse_and_empty_replacements() {
    let loaded = lua::load_source(
        r#"
        fixture({ name = "groups" })
        account({ id = "a", name = "a@example.test", primary = true })
        account({ id = "b", name = "b@example.test" })
        group({ id = "g", display_name = "Group", group_types = { "Unified" }, members = { "a", "b" } })
        change({ id = "mutate", group_update = { { id = "g", members = {}, group_types = {} } }, group_destroy = { "g" } })
        "#,
        "@groups",
    ).unwrap();
    assert_eq!(loaded.groups[0].group_types, ["Unified"]);
    assert_eq!(loaded.change_script.len(), 1);
    match &loaded.change_script[0].ops[0] {
        fixture::ChangeOp::GroupUpdate {
            group_types,
            members,
            ..
        } => {
            assert!(group_types.as_ref().is_some_and(Vec::is_empty));
            assert!(members.as_ref().is_some_and(Vec::is_empty));
        }
        other => panic!("expected group update, got {other:?}"),
    }
    assert!(matches!(
        loaded.change_script[0].ops[1],
        fixture::ChangeOp::GroupDestroy { .. }
    ));
}

#[test]
fn dispatcher_invokes_registered_callback() {
    // Smallest dispatcher smoke test: load a scenario that
    // registers `on("test", "ping", ...)`, then dispatch a "test"/
    // "ping" event and verify the callback fired.
    let (_fixture, dispatcher) = lua::load_source_with_dispatcher(
        r#"
        fixture({ name = "cb" })
        account({ id = "a", name = "a@b" })
        on("test", "ping", function(req)
            return { status = "PONG", message = "hello" }
        end)
        "#,
        "@cb",
    )
    .unwrap();

    let result = dispatcher.dispatch("test", "ping", |_state| Ok(()));
    match result {
        lua::Override::Tagged {
            status, message, ..
        } => {
            assert_eq!(status, "PONG");
            assert_eq!(message, "hello");
        }
        other => panic!("expected a Tagged override, got {other:?}"),
    }
}

#[test]
fn jmap_callback_error_refuses_write_and_allows_next_call_in_batch() {
    let (fixture, dispatcher) = lua::load_source_with_dispatcher(
        r#"
        fixture({ name = "cb" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        email({
            id = "e1",
            mailbox_ids = {"mb"},
            received_at = "2026-01-15T10:00:00Z",
            body_text = "x",
        })
        on("jmap", "Email/set", function()
            error("script diagnostic")
        end)
        "#,
        "@cb",
    )
    .unwrap();
    let fixture = saehrimnir::shared::handle(fixture);
    let dispatcher = lua::into_arc(dispatcher);
    let response = saehrimnir::jmap::handle(
        &fixture,
        Some(&dispatcher),
        serde_json::from_value(serde_json::json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": [
                ["Email/set", {"accountId": "a", "destroy": ["e1"]}, "write"],
                ["Email/get", {"accountId": "a", "ids": ["e1"]}, "read"]
            ],
        }))
        .unwrap(),
    );
    let [write, read] = response.method_responses.as_slice() else {
        panic!(
            "expected two method responses: {:?}",
            response.method_responses
        );
    };
    assert_eq!(write.0, "error");
    assert_eq!(write.1["type"], "serverFail");
    assert_eq!(write.2, "write");
    assert_eq!(read.0, "Email/get");
    assert_eq!(read.1["list"][0]["id"], "e1");
}

#[test]
fn dispatcher_returns_none_when_no_handler_registered() {
    let (_fixture, dispatcher) = lua::load_source_with_dispatcher(
        r#"
        fixture({ name = "no-cb" })
        account({ id = "a", name = "a@b" })
        "#,
        "@no-cb",
    )
    .unwrap();

    let result = dispatcher.dispatch("test", "ping", |_state| Ok(()));
    assert!(matches!(result, lua::Override::None));
}

#[test]
fn dispatcher_call_index_increments_per_protocol_command() {
    // Each dispatch increments req.call_index for that exact
    // (protocol, command) pair. The script branches on it to
    // return distinguishable status tokens.
    let (_fixture, dispatcher) = lua::load_source_with_dispatcher(
        r#"
        fixture({ name = "ix" })
        account({ id = "a", name = "a@b" })
        on("test", "ping", function(req)
            if req.call_index == 1 then
                return { status = "FIRST", message = "x" }
            elseif req.call_index == 2 then
                return { status = "SECOND", message = "x" }
            else
                return { status = "LATER", message = "x" }
            end
        end)
        "#,
        "@ix",
    )
    .unwrap();

    let expected = ["FIRST", "SECOND", "LATER", "LATER"];
    for want in expected {
        let result = dispatcher.dispatch("test", "ping", |_state| Ok(()));
        match result {
            lua::Override::Tagged { status, .. } => assert_eq!(status, want),
            other => panic!("expected a Tagged override, got {other:?}"),
        }
    }
}

#[test]
fn dispatcher_decodes_drop_action() {
    let (_fixture, dispatcher) = lua::load_source_with_dispatcher(
        r#"
        fixture({ name = "drop" })
        account({ id = "a", name = "a@b" })
        on("smtp", "kept", function(req) return { action = "drop" } end)
        on("smtp", "lost", function(req) return { action = "drop", record = false } end)
        on("test", "typo", function(req) return { action = "dorp" } end)
        "#,
        "@drop",
    )
    .unwrap();
    let decode = |cmd| dispatcher.dispatch("smtp", cmd, |_state| Ok(()));
    assert!(matches!(
        decode("kept"),
        lua::Override::Drop { record: true }
    ));
    assert!(matches!(
        decode("lost"),
        lua::Override::Drop { record: false }
    ));
    assert!(matches!(
        dispatcher.dispatch("test", "typo", |_state| Ok(())),
        lua::Override::Failed
    ));
}

#[test]
fn lua_fixture_matches_equivalent_toml() {
    let from_toml = fixture::load(Path::new("fixtures/jmap-small.toml")).unwrap();
    let from_lua = fixture::load(Path::new("fixtures/jmap-small.lua")).unwrap();
    assert_eq!(content(from_toml.clone()), content(from_lua));
}

#[test]
fn discovery_lua_fixture_matches_equivalent_toml() {
    let from_toml = fixture::load(Path::new("fixtures/discovery-small.toml")).unwrap();
    let from_lua = fixture::load(Path::new("fixtures/discovery-small.lua")).unwrap();
    assert_eq!(content(from_toml.clone()), content(from_lua));
}

#[test]
fn body_html_lua_fixture_matches_equivalent_toml() {
    let from_toml = fixture::load(Path::new("fixtures/body-html.toml")).unwrap();
    let from_lua = fixture::load(Path::new("fixtures/body-html.lua")).unwrap();
    assert_eq!(
        from_toml.emails[1].body,
        fixture::Body {
            text: None,
            html: Some("<p>Only HTML.</p>".into()),
        }
    );
    assert_eq!(content(from_toml), content(from_lua));
}

#[test]
fn an_email_with_neither_body_text_nor_body_html_is_rejected() {
    let err = lua::load_source(
        r#"
        fixture({ name = "nobody" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        email({ id = "e1", mailbox_ids = {"mb"}, received_at = "2026-01-15T10:00:00Z" })
        "#,
        "@nobody",
    )
    .unwrap_err();
    assert!(err.contains("body_text, body_html or both"), "{err}");
}

#[test]
fn body_raw_bytes_loads_and_lives_alongside_body_text() {
    // Adversarial-shape escape hatch: body_raw_bytes coexists with
    // body_text. Structured projections (JMAP/Gmail/Graph) read
    // body_text; the IMAP wire emits body_raw_bytes verbatim.
    let fix = lua::load_source(
        r#"
        fixture({ name = "raw" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        email({
            id = "e1",
            mailbox_ids = {"mb"},
            received_at = "2026-01-15T10:00:00Z",
            body_text = "structured view",
            body_raw_bytes = "From: x@y\r\n\r\nbroken body",
        })
        "#,
        "@raw",
    )
    .unwrap();
    let em = &fix.emails[0];
    assert_eq!(em.body, fixture::Body::text("structured view".into()));
    assert_eq!(
        em.raw_bytes.as_deref(),
        Some(b"From: x@y\r\n\r\nbroken body".as_slice())
    );
}

#[test]
fn body_raw_bytes_with_attachments_is_rejected() {
    // The raw block IS the entire body, so attachments make no sense
    // alongside it. Validation flags this at load time.
    let err = lua::load_source(
        r#"
        fixture({ name = "raw-att" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        email({
            id = "e1",
            mailbox_ids = {"mb"},
            received_at = "2026-01-15T10:00:00Z",
            body_text = "ignored",
            body_raw_bytes = "raw",
            attachments = {
                {
                    blob_id = "b",
                    name = "x.txt",
                    content_type = "text/plain",
                    data_path = "fixtures/blobs/sample.txt",
                },
            },
        })
        "#,
        "@raw-att",
    )
    .unwrap_err();
    assert!(
        err.contains("body_raw_bytes is mutually exclusive with attachments"),
        "wrong error: {err}"
    );
}

#[test]
fn duplicate_message_id_across_emails_is_accepted() {
    // Adversarial-shape carve-out: two distinct emails sharing the
    // same Message-Id load successfully. None of the per-protocol
    // projections key on Message-Id (verified by grep at the time
    // this test was written: it appears only in JMAP `messageId`,
    // IMAP `Message-ID:` header, and Gmail `Message-ID:` header
    // emission - never as a HashMap key or thread-grouping seed).
    let fix = lua::load_source(
        r#"
        fixture({ name = "dup-msgid" })
        account({ id = "a", name = "test@example.com" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        email({
            id = "e1",
            mailbox_ids = {"mb"},
            from = "alice@example.com",
            to = {"test@example.com"},
            received_at = "2026-01-15T10:00:00Z",
            subject = "first",
            body_text = "first body",
            message_id = {"<shared@example.com>"},
        })
        email({
            id = "e2",
            mailbox_ids = {"mb"},
            from = "bob@example.com",
            to = {"test@example.com"},
            received_at = "2026-01-15T11:00:00Z",
            subject = "second",
            body_text = "second body",
            message_id = {"<shared@example.com>"},
        })
        "#,
        "@dup-msgid",
    )
    .unwrap();
    assert_eq!(fix.emails.len(), 2);
    assert_eq!(fix.emails[0].message_id, fix.emails[1].message_id);
    assert_eq!(fix.emails[0].id, "e1");
    assert_eq!(fix.emails[1].id, "e2");
}

#[test]
fn lua_incremental_fixture_matches_equivalent_toml() {
    let from_toml = fixture::load(Path::new("fixtures/jmap-incremental.toml")).unwrap();
    let from_lua = fixture::load(Path::new("fixtures/jmap-incremental.lua")).unwrap();
    assert_eq!(content(from_toml.clone()), content(from_lua));
    // Spot-check that the change script actually populated rather
    // than passing trivially as two empty Vecs.
    assert_eq!(from_toml.change_script.len(), 4);
    assert_eq!(from_toml.change_script[0].id, "new");
    assert_eq!(from_toml.change_script[3].id, "move");
}

/// `mailbox_reset_uids` reads through both loaders into the same op.
#[test]
fn lua_uid_reset_fixture_matches_equivalent_toml() {
    let from_toml = fixture::load(Path::new("fixtures/imap-uid-reset.toml")).unwrap();
    let from_lua = fixture::load(Path::new("fixtures/imap-uid-reset.lua")).unwrap();
    assert_eq!(content(from_toml.clone()), content(from_lua));
    assert_eq!(
        from_toml.change_script[2].ops,
        vec![
            fixture::ChangeOp::MailboxResetUids {
                id: "mbx-inbox".into()
            },
            fixture::ChangeOp::MailboxResetUids {
                id: "mbx-inbox".into()
            },
        ]
    );
}

/// The reaction slots and the `email_reaction` change op have to land
/// identically on both authoring paths - they share `RawFixture` and
/// `normalize`, so a field wired into one loader and not the other is
/// the failure mode this pins.
#[test]
fn lua_reactions_fixture_matches_equivalent_toml() {
    let from_toml = fixture::load(Path::new("fixtures/graph-reactions.toml")).unwrap();
    let from_lua = fixture::load(Path::new("fixtures/graph-reactions.lua")).unwrap();
    assert_eq!(content(from_toml.clone()), content(from_lua));

    // Baseline covers all three authorable states.
    let by_id = |id: &str| {
        from_toml
            .emails
            .iter()
            .find(|e| e.id == id)
            .unwrap_or_else(|| panic!("no {id}"))
    };
    assert_eq!(by_id("email-001").reaction_type.as_deref(), Some("like"));
    assert_eq!(by_id("email-001").reaction_count, Some(3));
    // Count with no owner type: the slots are independent.
    assert_eq!(by_id("email-002").reaction_type, None);
    assert_eq!(by_id("email-002").reaction_count, Some(2));
    // Neither.
    assert_eq!(by_id("email-003").reaction_type, None);
    assert_eq!(by_id("email-003").reaction_count, None);

    // add -> change -> remove.
    assert_eq!(from_toml.change_script.len(), 3);
    assert_eq!(
        from_toml.change_script[0].ops,
        vec![fixture::ChangeOp::EmailReaction {
            id: "email-003".into(),
            reaction_type: Some("heart".into()),
            reaction_count: Some(1),
            clear: false,
        }]
    );
    assert_eq!(
        from_toml.change_script[2].ops,
        vec![fixture::ChangeOp::EmailReaction {
            id: "email-003".into(),
            reaction_type: None,
            reaction_count: None,
            clear: true,
        }]
    );
}

#[test]
fn lua_reaction_op_rejects_clear_with_values() {
    let err = lua::load_source(
        r#"
        fixture({ name = "x", state = "s" })
        account({ id = "a1", name = "a@b.test" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        email({
            id = "e1",
            mailbox_ids = {"mb"},
            received_at = "2026-01-15T10:00:00Z",
            body_text = "hi",
        })
        change({
            id = "bad",
            email_reaction = { { id = "e1", clear = true, reaction_type = "like" } },
        })
        "#,
        "@bad-reaction",
    )
    .unwrap_err();
    assert!(
        err.contains("mutually exclusive"),
        "unexpected error: {err}"
    );
}

#[test]
fn lua_reaction_op_rejects_empty_entry() {
    let err = lua::load_source(
        r#"
        fixture({ name = "x", state = "s" })
        account({ id = "a1", name = "a@b.test" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        email({
            id = "e1",
            mailbox_ids = {"mb"},
            received_at = "2026-01-15T10:00:00Z",
            body_text = "hi",
        })
        change({ id = "bad", email_reaction = { { id = "e1" } } })
        "#,
        "@empty-reaction",
    )
    .unwrap_err();
    assert!(err.contains("at least one of"), "unexpected error: {err}");
}

#[test]
fn lua_attach_fixture_matches_equivalent_toml() {
    let from_toml = fixture::load(Path::new("fixtures/jmap-attach.toml")).unwrap();
    let from_lua = fixture::load(Path::new("fixtures/jmap-attach.lua")).unwrap();
    assert_eq!(content(from_toml.clone()), content(from_lua));

    let em = &from_toml.emails[0];
    assert!(em.has_attachment);
    assert_eq!(em.attachments.len(), 1);
    let att = &em.attachments[0];
    assert_eq!(att.blob_id, "blob-att-001");
    assert_eq!(att.name, "sample.txt");
    assert_eq!(att.content_type, "text/plain");
    assert_eq!(att.disposition, fixture::Disposition::Attachment);
    // size auto-derived from data.len() since the fixture omits it.
    assert_eq!(usize::try_from(att.size).unwrap(), att.data.len());
    assert!(att.data.starts_with(b"attachment payload"));
}

#[test]
fn lua_loader_rejects_missing_fixture_call() {
    let err = lua::load_source(r#"account({ id = "a", name = "a@b" })"#, "@test").unwrap_err();
    assert!(err.contains("fixture"), "unexpected error: {err}");
}

#[test]
fn lua_loader_rejects_missing_account_call() {
    let err = lua::load_source(r#"fixture({ name = "x" })"#, "@test").unwrap_err();
    assert!(err.contains("account"), "unexpected error: {err}");
}

#[test]
fn lua_loader_propagates_normalize_errors() {
    // mailbox_ids references a mailbox that doesn't exist - normalize
    // should reject.
    let err = lua::load_source(
        r#"
        fixture({ name = "x" })
        account({ id = "a", name = "a@b" })
        email({
            id = "e1",
            mailbox_ids = {"ghost"},
            received_at = "2026-01-15T10:00:00Z",
            body_text = "x",
        })
        "#,
        "@test",
    )
    .unwrap_err();
    assert!(err.contains("ghost"), "unexpected error: {err}");
}

#[test]
fn lua_loader_supports_table_address_form() {
    let fix = lua::load_source(
        r#"
        fixture({ name = "addr" })
        account({ id = "a", name = "alice@example.com" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        email({
            id = "e",
            mailbox_ids = {"mb"},
            from = {{ name = "Alice", email = "alice@example.com" }, "bea@example.com"},
            to = {{ name = "Bob", email = "bob@example.com" }},
            received_at = "2026-01-15T10:00:00Z",
            body_text = "hi",
        })
        "#,
        "@test",
    )
    .unwrap();
    let from = fix.emails[0].from.first().unwrap();
    assert_eq!(from.name.as_deref(), Some("Alice"));
    assert_eq!(from.email, "alice@example.com");
    assert_eq!(fix.emails[0].from[1].email, "bea@example.com");
    let to = &fix.emails[0].to[0];
    assert_eq!(to.name.as_deref(), Some("Bob"));
    assert_eq!(to.email, "bob@example.com");
}

#[test]
fn bulk_emails_generates_count_and_is_seed_deterministic() {
    let script = r#"
        fixture({ name = "bulk" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        bulk_emails({ count = 100, mailbox = "mb", seed = 7 })
    "#;
    let a = lua::load_source(script, "@bulk").unwrap();
    let b = lua::load_source(script, "@bulk").unwrap();
    assert_eq!(a.emails.len(), 100);
    // Same seed -> byte-identical output across runs.
    assert_eq!(a, b);
    // First/last id zero-padded so lex order matches numeric order.
    assert_eq!(a.emails[0].id, "bulk-000");
    assert_eq!(a.emails[99].id, "bulk-099");
    // Each email belongs to the named mailbox and gets its own thread.
    for (i, em) in a.emails.iter().enumerate() {
        assert_eq!(em.mailbox_ids, vec!["mb".to_string()]);
        assert_eq!(em.thread_id, em.id);
        assert!(em.subject.is_some());
        assert_eq!(em.from.len(), 1);
        // received_at increases monotonically.
        if i > 0 {
            assert!(em.received_at > a.emails[i - 1].received_at);
        }
    }
}

#[test]
fn bulk_emails_different_seeds_produce_different_subjects() {
    let mk = |seed: u64| {
        let src = format!(
            r#"
            fixture({{ name = "bulk" }})
            account({{ id = "a", name = "a@b" }})
            mailbox({{ id = "mb", name = "Inbox", role = "inbox" }})
            bulk_emails({{ count = 5, mailbox = "mb", seed = {seed} }})
            "#
        );
        lua::load_source(&src, "@bulk").unwrap()
    };
    let a = mk(1);
    let b = mk(2);
    let subj_a: Vec<_> = a.emails.iter().map(|e| e.subject.clone()).collect();
    let subj_b: Vec<_> = b.emails.iter().map(|e| e.subject.clone()).collect();
    assert_ne!(subj_a, subj_b);
}

#[test]
fn bulk_emails_pure_lua_loop_is_equivalent_for_explicit_emails() {
    // Pure-Lua-loop variant - not using bulk_emails. Validates the
    // existing email() builder scales fine for the small-N case.
    let src = r#"
        fixture({ name = "loop" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        for i = 1, 10 do
            email({
                id = "e" .. i,
                mailbox_ids = {"mb"},
                received_at = "2026-01-15T10:00:00Z",
                body_text = "body " .. i,
            })
        end
    "#;
    let fix = lua::load_source(src, "@loop").unwrap();
    assert_eq!(fix.emails.len(), 10);
    assert_eq!(fix.emails[0].id, "e1");
    assert_eq!(fix.emails[9].id, "e10");
}

#[test]
fn bulk_threads_default_three_messages_per_thread() {
    let fix = lua::load_source(
        r#"
        fixture({ name = "thr" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        bulk_threads({ count = 5, mailbox = "mb", seed = 9 })
        "#,
        "@thr",
    )
    .unwrap();
    assert_eq!(fix.emails.len(), 5 * 3);

    // Every thread shares one thread_id.
    let mut by_thread: std::collections::BTreeMap<String, Vec<&_>> = Default::default();
    for em in &fix.emails {
        by_thread.entry(em.thread_id.clone()).or_default().push(em);
    }
    assert_eq!(by_thread.len(), 5);
    for (_, msgs) in by_thread {
        assert_eq!(msgs.len(), 3);
    }
}

#[test]
fn bulk_threads_chains_in_reply_to_and_references() {
    let fix = lua::load_source(
        r#"
        fixture({ name = "thr" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        bulk_threads({
            count = 1,
            mailbox = "mb",
            messages_per_thread = 4,
            seed = 1,
        })
        "#,
        "@thr",
    )
    .unwrap();
    let msgs = &fix.emails;
    assert_eq!(msgs.len(), 4);
    let m0_id = &msgs[0].message_id[0];
    let m1_id = &msgs[1].message_id[0];
    let m2_id = &msgs[2].message_id[0];

    // First message: no in_reply_to / references.
    assert!(msgs[0].in_reply_to.is_empty());
    assert!(msgs[0].references.is_empty());
    // Second: replies to first; references = [m0].
    assert_eq!(msgs[1].in_reply_to, vec![m0_id.clone()]);
    assert_eq!(msgs[1].references, vec![m0_id.clone()]);
    // Third: replies to second; references = [m0, m1].
    assert_eq!(msgs[2].in_reply_to, vec![m1_id.clone()]);
    assert_eq!(msgs[2].references, vec![m0_id.clone(), m1_id.clone()]);
    // Fourth: replies to third; references = [m0, m1, m2].
    assert_eq!(msgs[3].in_reply_to, vec![m2_id.clone()]);
    assert_eq!(
        msgs[3].references,
        vec![m0_id.clone(), m1_id.clone(), m2_id.clone()]
    );
}

#[test]
fn bulk_threads_subjects_use_re_prefix_on_replies() {
    let fix = lua::load_source(
        r#"
        fixture({ name = "thr" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        bulk_threads({ count = 1, mailbox = "mb", messages_per_thread = 3 })
        "#,
        "@thr",
    )
    .unwrap();
    let s0 = fix.emails[0].subject.as_ref().unwrap();
    let s1 = fix.emails[1].subject.as_ref().unwrap();
    let s2 = fix.emails[2].subject.as_ref().unwrap();
    assert!(!s0.starts_with("Re: "));
    assert_eq!(s1, &format!("Re: {s0}"));
    assert_eq!(s2, &format!("Re: {s0}"));
}

#[test]
fn bulk_threads_seed_determinism() {
    let script = r#"
        fixture({ name = "thr" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        bulk_threads({ count = 10, mailbox = "mb", seed = 42 })
    "#;
    let a = lua::load_source(script, "@thr").unwrap();
    let b = lua::load_source(script, "@thr").unwrap();
    assert_eq!(a, b);
}

#[test]
fn bulk_threads_received_at_monotonic_within_and_across_threads() {
    let fix = lua::load_source(
        r#"
        fixture({ name = "thr" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        bulk_threads({
            count = 3,
            mailbox = "mb",
            messages_per_thread = 2,
            thread_interval_seconds = 7200,
            reply_interval_seconds = 600,
        })
        "#,
        "@thr",
    )
    .unwrap();
    // Within each thread, the second message is 600s after the first.
    // Each thread starts 7200s after the previous.
    let ts: Vec<_> = fix.emails.iter().map(|e| e.received_at).collect();
    assert_eq!(ts[1].duration_since(ts[0]).as_secs(), 600);
    assert_eq!(ts[3].duration_since(ts[2]).as_secs(), 600);
    assert_eq!(ts[2].duration_since(ts[0]).as_secs(), 7200);
}

#[test]
fn bulk_threads_validates_expansion_before_allocating() {
    for (options, expected) in [
        ("count = 4000000", "count * messages_per_thread"),
        (
            "count = 10, messages_per_thread = 1000000000000000000",
            "count * messages_per_thread",
        ),
        ("count = 1, messages_per_thread = 5000", "References"),
        (
            "count = 2, messages_per_thread = 2, thread_interval_seconds = 1000000000000, reply_interval_seconds = -1000000000000",
            "datetime range",
        ),
    ] {
        let script = format!(r#"bulk_threads({{ mailbox = "in", {options} }})"#);
        let err = lua::load_source(&script, "@limits").unwrap_err();
        assert!(err.contains(expected), "{options}: {err}");
    }
}

#[test]
fn bulk_threads_zero_messages_per_thread_errors() {
    let err = lua::load_source(
        r#"
        fixture({ name = "thr" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        bulk_threads({ count = 1, mailbox = "mb", messages_per_thread = 0 })
        "#,
        "@thr",
    )
    .unwrap_err();
    assert!(err.contains("messages_per_thread"), "got: {err}");
}

#[test]
fn bulk_emails_count_above_max_errors() {
    let err = lua::load_source(
        r#"
        fixture({ name = "x" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        bulk_emails({ count = 9000000000, mailbox = "mb" })
        "#,
        "@bulk",
    )
    .unwrap_err();
    assert!(err.contains("MAX_BULK_COUNT"), "got: {err}");
}

#[test]
fn bulk_emails_negative_interval_overflow_caught_clean() {
    // Combining a large count with an obscene interval exceeds
    // the timestamp range; should error cleanly, not panic.
    let err = lua::load_source(
        r#"
        fixture({ name = "x" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        bulk_emails({
            count = 1000000,
            mailbox = "mb",
            interval_seconds = 9223372036854775000,
        })
        "#,
        "@bulk",
    )
    .unwrap_err();
    assert!(err.contains("range"), "got: {err}");
}

#[test]
fn bulk_threads_count_above_max_errors() {
    let err = lua::load_source(
        r#"
        fixture({ name = "x" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        bulk_threads({ count = 9000000000, mailbox = "mb" })
        "#,
        "@thr",
    )
    .unwrap_err();
    assert!(err.contains("MAX_BULK_COUNT"), "got: {err}");
}

#[test]
fn bulk_mailboxes_breadth_first_tree_with_default_branching() {
    let script = r#"
        fixture({ name = "tree" })
        account({ id = "a", name = "a@b" })
        bulk_mailboxes({ count = 21, branching = 4, seed = 7 })
    "#;
    let a = lua::load_source(script, "@tree").unwrap();
    let b = lua::load_source(script, "@tree").unwrap();
    assert_eq!(a, b, "same seed -> byte-identical tree");
    assert_eq!(a.mailboxes.len(), 21);
    // BFS layout with branching=4: root + 4 children + 16 grandchildren.
    assert_eq!(a.mailboxes[0].id, "mb-00");
    assert!(a.mailboxes[0].parent_id.is_none());
    // First-tier children mb-01..mb-04 all parent root.
    for mb in &a.mailboxes[1..=4] {
        assert_eq!(mb.parent_id.as_deref(), Some("mb-00"));
    }
    // mb-05 is the first grandchild; parent (5-1)/4 = 1 -> mb-01.
    assert_eq!(a.mailboxes[5].parent_id.as_deref(), Some("mb-01"));
    // Last entry mb-20: parent (20-1)/4 = 4 -> mb-04.
    assert_eq!(a.mailboxes[20].parent_id.as_deref(), Some("mb-04"));
    // sort_order is the BFS index.
    for (i, mb) in a.mailboxes.iter().enumerate() {
        assert_eq!(mb.sort_order, Some(i64::try_from(i).unwrap()));
    }
}

#[test]
fn bulk_mailboxes_branching_one_is_a_linear_chain() {
    let script = r#"
        fixture({ name = "chain" })
        account({ id = "a", name = "a@b" })
        bulk_mailboxes({ count = 5, branching = 1 })
    "#;
    let f = lua::load_source(script, "@chain").unwrap();
    assert_eq!(f.mailboxes.len(), 5);
    assert!(f.mailboxes[0].parent_id.is_none());
    for i in 1..5 {
        assert_eq!(
            f.mailboxes[i].parent_id.as_deref(),
            Some(f.mailboxes[i - 1].id.as_str()),
        );
    }
}

#[test]
fn bulk_mailboxes_names_disambiguate_when_count_exceeds_pool() {
    // PROJECTS has 20 entries; with count > 20 names must include
    // the index suffix so duplicates don't trip a future fixture
    // that wants unique display names.
    let script = r#"
        fixture({ name = "names" })
        account({ id = "a", name = "a@b" })
        bulk_mailboxes({ count = 25 })
    "#;
    let f = lua::load_source(script, "@names").unwrap();
    let names: std::collections::HashSet<_> = f.mailboxes.iter().map(|m| m.name.clone()).collect();
    assert_eq!(names.len(), 25, "names must be unique across the tree");
}

#[test]
fn bulk_mailboxes_branching_zero_errors() {
    let err = lua::load_source(
        r#"
        fixture({ name = "x" })
        account({ id = "a", name = "a@b" })
        bulk_mailboxes({ count = 1, branching = 0 })
        "#,
        "@x",
    )
    .unwrap_err();
    assert!(err.contains("branching"), "got: {err}");
}

#[test]
fn bulk_mailboxes_count_above_max_errors() {
    let err = lua::load_source(
        r#"
        fixture({ name = "x" })
        account({ id = "a", name = "a@b" })
        bulk_mailboxes({ count = 9000000000 })
        "#,
        "@x",
    )
    .unwrap_err();
    assert!(err.contains("MAX_BULK_COUNT"), "got: {err}");
}

#[test]
fn bulk_mailboxes_composes_with_bulk_emails_using_a_generated_id() {
    // Real workflow: generate a tree, then point bulk_emails at one
    // of its leaves. Validates the id format is stable enough for a
    // script to interpolate.
    let script = r#"
        fixture({ name = "compose" })
        account({ id = "a", name = "a@b" })
        bulk_mailboxes({ count = 10 })
        bulk_emails({ count = 4, mailbox = "mb-01" })
    "#;
    let f = lua::load_source(script, "@compose").unwrap();
    assert_eq!(f.mailboxes.len(), 10);
    assert_eq!(f.emails.len(), 4);
    for em in &f.emails {
        assert_eq!(em.mailbox_ids, vec!["mb-01".to_string()]);
    }
}

#[test]
fn bulk_emails_validates_mailbox_at_normalize_time() {
    // bulk_emails accepts the mailbox id without checking it exists -
    // but normalize() catches the bad reference at the end.
    let err = lua::load_source(
        r#"
        fixture({ name = "x" })
        account({ id = "a", name = "a@b" })
        bulk_emails({ count = 3, mailbox = "ghost" })
        "#,
        "@bulk",
    )
    .unwrap_err();
    assert!(err.contains("ghost"), "unexpected error: {err}");
}

#[test]
fn wait_helper_blocks_for_at_least_the_requested_duration() {
    let start = std::time::Instant::now();
    let (_fixture, dispatcher) = lua::load_source_with_dispatcher(
        r#"
        fixture({ name = "w" })
        account({ id = "a", name = "a@b" })
        on("test", "ping", function(req)
            wait(50)
            return { status = "OK", message = "slept" }
        end)
        "#,
        "@wait",
    )
    .unwrap();
    let result = dispatcher.dispatch("test", "ping", |_state| Ok(()));
    let elapsed = start.elapsed();
    assert!(matches!(result, lua::Override::Tagged { .. }));
    assert!(
        elapsed >= std::time::Duration::from_millis(50),
        "got: {elapsed:?}"
    );
}

#[test]
fn wait_helper_rejects_negative_argument() {
    let err = lua::load_source(
        r#"
        fixture({ name = "w" })
        account({ id = "a", name = "a@b" })
        wait(-1)
        "#,
        "@wait-neg",
    )
    .unwrap_err();
    assert!(err.contains("non-negative"), "got: {err}");
}

#[test]
fn mock_done_at_load_time_surfaces_via_dispatcher() {
    let (_fixture, dispatcher) = lua::load_source_with_dispatcher(
        r#"
        fixture({ name = "d" })
        account({ id = "a", name = "a@b" })
        mock_done()
        "#,
        "@done",
    )
    .unwrap();
    assert_eq!(dispatcher.current_exit(), Some(lua::MockExit::Done));
}

#[test]
fn mock_fail_at_load_time_surfaces_with_reason() {
    let (_fixture, dispatcher) = lua::load_source_with_dispatcher(
        r#"
        fixture({ name = "f" })
        account({ id = "a", name = "a@b" })
        mock_fail("missing fixture preset")
        "#,
        "@fail",
    )
    .unwrap();
    assert_eq!(
        dispatcher.current_exit(),
        Some(lua::MockExit::Fail("missing fixture preset".to_string()))
    );
}

#[test]
fn mock_done_inside_callback_is_observable_after_dispatch() {
    let (_fixture, dispatcher) = lua::load_source_with_dispatcher(
        r#"
        fixture({ name = "cbd" })
        account({ id = "a", name = "a@b" })
        on("test", "ping", function(req)
            mock_done()
            return { status = "OK", message = "bye" }
        end)
        "#,
        "@cb-done",
    )
    .unwrap();
    assert_eq!(dispatcher.current_exit(), None);
    let _ = dispatcher.dispatch("test", "ping", |_state| Ok(()));
    assert_eq!(dispatcher.current_exit(), Some(lua::MockExit::Done));
}

#[test]
fn mock_done_then_mock_fail_first_call_wins() {
    let (_fixture, dispatcher) = lua::load_source_with_dispatcher(
        r#"
        fixture({ name = "fcw" })
        account({ id = "a", name = "a@b" })
        mock_done()
        mock_fail("too late")
        "#,
        "@fcw",
    )
    .unwrap();
    assert_eq!(dispatcher.current_exit(), Some(lua::MockExit::Done));
}

#[test]
fn mock_fail_requires_string_reason() {
    let err = lua::load_source(
        r#"
        fixture({ name = "x" })
        account({ id = "a", name = "a@b" })
        mock_fail(123)
        "#,
        "@bad-fail",
    )
    .unwrap_err();
    assert!(err.contains("reason"), "got: {err}");
}

/// `oauth { enforce = true|false, issuer = ... }` writes through to
/// `Fixture::oauth` so Lua-authored scenarios can opt into bearer
/// enforcement on the JMAP / Graph / Gmail listeners. Mirrors the
/// TOML `[oauth]` block.
#[test]
fn lua_oauth_builder_sets_enforce_and_issuer() {
    let fix = lua::load_source(
        r#"
        fixture({ name = "x" })
        oauth({ enforce = true, issuer = "https://example.test/oauth" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "m", name = "Inbox", role = "inbox", sort_order = 0 })
        "#,
        "@test",
    )
    .unwrap();
    assert!(fix.oauth.enforce);
    assert_eq!(fix.oauth.issuer, "https://example.test/oauth");
}

#[test]
fn lua_oauth_builder_defaults_match_toml_default() {
    // Omitting `oauth { ... }` in Lua must produce the same default
    // (`enforce = false`, project-default issuer) as omitting the
    // `[oauth]` block in TOML.
    let fix = lua::load_source(
        r#"
        fixture({ name = "x" })
        account({ id = "a", name = "a@b" })
        mailbox({ id = "m", name = "Inbox", role = "inbox", sort_order = 0 })
        "#,
        "@test",
    )
    .unwrap();
    assert!(!fix.oauth.enforce);
    assert_eq!(fix.oauth.issuer, "https://saehrimnir.test/oauth");
}

#[test]
fn lua_oauth_builder_double_call_errors() {
    let err = lua::load_source(
        r#"
        fixture({ name = "x" })
        oauth({ enforce = true })
        oauth({ enforce = false })
        account({ id = "a", name = "a@b" })
        "#,
        "@test",
    )
    .unwrap_err();
    assert!(err.contains("oauth"), "unexpected error: {err}");
}

#[test]
fn lua_loader_double_account_call_errors() {
    let err = lua::load_source(
        r#"
        fixture({ name = "x" })
        account({ id = "a", name = "a@b" })
        account({ id = "a2", name = "b@c" })
        "#,
        "@test",
    )
    .unwrap_err();
    assert!(err.contains("account"), "unexpected error: {err}");
}
