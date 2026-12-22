#![allow(clippy::unwrap_used)]

//! Compare JMAP writes and readback with individual fixture quirks.
//! Check the shared data too where a JMAP projection can hide a difference.

use std::path::Path;

use saehrimnir::jmap::{self, JmapRequest, Quirks};
use saehrimnir::{fixture, lua, shared};
use serde_json::{Value, json};

struct Peer {
    live: shared::FixtureHandle,
    account: &'static str,
}

impl Peer {
    fn new(fix: fixture::Fixture, account: &'static str) -> Self {
        Self {
            live: shared::handle(fix),
            account,
        }
    }

    fn mail(quirks: Quirks) -> Self {
        let mut fix = fixture::load(Path::new("fixtures/jmap-small.toml")).unwrap();
        fix.quirks.jmap = quirks;
        Self::new(fix, "account-1")
    }

    fn call(&self, method: &str, mut args: Value) -> Value {
        args["accountId"] = json!(self.account);
        let request = JmapRequest {
            using: vec![
                "urn:ietf:params:jmap:core".into(),
                "urn:ietf:params:jmap:mail".into(),
            ],
            method_calls: vec![(method.into(), args, "c".into())],
            created_ids: None,
        };
        let responses = jmap::handle(&self.live, None, request).method_responses;
        let [(name, body, _)] = responses.as_slice() else {
            panic!("{responses:?}")
        };
        assert!(name == method || name == "error", "{responses:?}");
        body.clone()
    }

    fn get(&self, kind: &str, id: &str) -> Value {
        let response = self.call(&format!("{kind}/get"), json!({"ids":[id]}));
        let item = &response["list"][0];
        assert_eq!(item["id"], id, "{response}");
        item.clone()
    }

    fn patch(&self, patch: &Value) -> Value {
        self.call("Email/set", json!({"update":{"email-001":patch}}))
    }

    fn stored(&self, id: &str) -> Vec<String> {
        self.live
            .read()
            .unwrap()
            .emails
            .iter()
            .find(|e| e.id == id)
            .unwrap()
            .keywords
            .clone()
    }

    fn upload(&self) -> String {
        self.live.write().unwrap().store_uploaded_blob(
            self.account.into(),
            "message/rfc822".into(),
            b"Subject: Uploaded\r\n\r\nBody".to_vec(),
        )
    }
}

#[test]
fn keyword_projection_and_member_patches_are_independent() {
    for stored in [false, true] {
        for exact in [false, true] {
            let source = format!(
                r#"
fixture {{ name = "keywords" }}
quirks {{ jmap = {{ stored_keyword_spelling = {stored}, case_sensitive_keyword_patches = {exact} }} }}
account {{ id = "a", name = "a@example.com" }}
mailbox {{ id = "In", name = "Inbox" }}
email {{ id = "email-001", mailbox_ids = {{"In"}}, keywords = {{"$Seen", "Work/Urgent", "Red", "RED"}},
         received_at = "2026-01-01T00:00:00Z", body_text = "Visible" }}
email {{ id = "hidden", mailbox_ids = {{"In"}}, keywords = {{"$DeLeTeD"}},
         received_at = "2026-01-01T00:00:00Z", body_text = "Hidden" }}
"#
            );
            let peer = Peer::new(lua::load_source(&source, "@keywords").unwrap(), "a");
            let response = peer.call("Email/get", json!({}));
            assert_eq!(response["list"].as_array().unwrap().len(), 1);
            let mail = &response["list"][0];
            assert_eq!(mail["mailboxIds"], json!({"In":true}));
            let expected = if stored {
                json!({"$Seen":true, "Work/Urgent":true, "Red":true, "RED":true})
            } else {
                json!({"$seen":true, "work/urgent":true, "red":true})
            };
            assert_eq!(mail["keywords"], expected);
            assert_eq!(
                peer.stored("email-001"),
                ["$Seen", "Work/Urgent", "Red", "RED"]
            );

            let update = peer.patch(&json!({"keywords/$seen":true, "keywords/work~1urgent":null}));
            assert_eq!(update["updated"], json!({"email-001":null}));
            let after = peer.get("Email", "email-001");
            let keys = after["keywords"].as_object().unwrap();
            assert_eq!(
                keys.contains_key(if stored { "Work/Urgent" } else { "work/urgent" }),
                exact
            );
            assert_eq!(keys.contains_key("$seen"), !stored || exact);
            assert_eq!(keys.contains_key("$Seen"), stored);

            let both = peer.patch(&json!({"keywords/$Seen":null,"keywords/$seen":true}));
            if exact {
                assert_eq!(both["updated"], json!({"email-001":null}));
                assert!(!peer.stored("email-001").iter().any(|k| k == "$Seen"));
            } else {
                assert_eq!(both["notUpdated"]["email-001"]["type"], "invalidPatch");
            }
            for (patch, error) in [
                (json!({"keywords/$DELETED":true}), "invalidProperties"),
                (json!({"keywords":{"$Deleted":true}}), "invalidProperties"),
                (json!({"mailboxIds/in":true}), "invalidProperties"),
                (json!({"keywords/a~2b":true}), "invalidPatch"),
                (json!({"keywords":{}, "keywords/a":true}), "invalidPatch"),
            ] {
                let failed = peer.patch(&patch);
                assert_eq!(failed["notUpdated"]["email-001"]["type"], error);
                assert_eq!(failed["oldState"], failed["newState"]);
            }
            let query = peer.call("Email/query", json!({"filter":{"hasKeyword":"$SEEN"}}));
            assert_eq!(query["ids"], json!(["email-001"]));
        }
    }
}

#[test]
fn full_keyword_maps_collapse_case_on_create_import_and_replacement() {
    for stored in [false, true] {
        let peer = Peer::mail(Quirks {
            stored_keyword_spelling: stored,
            ..Quirks::default()
        });
        let keys = json!({"Blue":true,"blue":true,"bLue":false});
        let mut item = json!({"mailboxIds":{"mbx-inbox":true},"keywords":keys});
        let create = peer.call("Email/set", json!({"create":{"x":item}}));
        item["blobId"] = json!(peer.upload());
        let import = peer.call("Email/import", json!({"emails":{"x":item}}));
        let update = peer.patch(&json!({"keywords":keys}));
        assert_eq!(update["updated"], json!({"email-001":null}));
        for id in [
            create["created"]["x"]["id"].as_str().unwrap(),
            import["created"]["x"]["id"].as_str().unwrap(),
            "email-001",
        ] {
            let expected = if stored {
                json!({"Blue":true, "blue":true})
            } else {
                json!({"blue":true})
            };
            assert_eq!(peer.get("Email", id)["keywords"], expected);
            assert_eq!(
                peer.stored(id),
                if stored {
                    vec!["Blue", "blue"]
                } else {
                    vec!["Blue"]
                }
            );
        }
        // Echo the lowercase JMAP key without renaming the shared category.
        peer.patch(&json!({"keywords":{"blue":true}}));
        assert_eq!(
            peer.stored("email-001"),
            [if stored { "blue" } else { "Blue" }]
        );
    }
}

#[test]
fn lossy_import_fields_and_malformed_keyword_containers_are_separate() {
    for quirks in [
        Quirks::default(),
        Quirks {
            ignore_extra_import_properties: true,
            ..Quirks::default()
        },
        Quirks {
            ignore_non_map_keywords: true,
            ..Quirks::default()
        },
    ] {
        let peer = Peer::mail(quirks);
        let mut items = json!({
            "bad":{"mailboxIds":{"mbx-inbox":true},"keywords":[]},
            "member":{"mailboxIds":{"mbx-inbox":true},"keywords":{"test":null}},
            "deleted":{"mailboxIds":{"mbx-inbox":true},"keywords":{"$dELETED":true}},
        });
        let create = peer.call("Email/set", json!({"create":items}));
        items["extra"] = json!({"mailboxIds":{"mbx-inbox":true}, "subject":"Override"});
        let blob = peer.upload();
        for item in items.as_object_mut().unwrap().values_mut() {
            item["blobId"] = json!(blob);
        }
        let import = peer.call("Email/import", json!({"emails":items}));
        for result in [&create, &import] {
            for key in ["member", "deleted"] {
                assert_eq!(result["notCreated"][key]["properties"], json!(["keywords"]));
            }
            if quirks.ignore_non_map_keywords {
                let id = result["created"]["bad"]["id"].as_str().unwrap();
                assert_eq!(peer.get("Email", id)["keywords"], json!({}));
            } else {
                assert_eq!(
                    result["notCreated"]["bad"]["properties"],
                    json!(["keywords"])
                );
            }
        }
        if quirks.ignore_extra_import_properties {
            let id = import["created"]["extra"]["id"].as_str().unwrap();
            assert_eq!(peer.get("Email", id)["subject"], "Uploaded");
        } else {
            assert_eq!(
                import["notCreated"]["extra"]["properties"],
                json!(["subject"])
            );
        }
        let update = peer.patch(&json!({"keywords":[]}));
        assert_eq!(
            update["notUpdated"]["email-001"]["type"],
            "invalidProperties"
        );
    }
}

#[test]
fn mailbox_create_defaults_extras_and_order_can_fail_independently() {
    for quirks in [
        Quirks::default(),
        Quirks {
            default_malformed_mailbox_fields: true,
            ..Quirks::default()
        },
        Quirks {
            ignore_extra_mailbox_properties: true,
            ..Quirks::default()
        },
        Quirks {
            out_of_range_sort_order: true,
            ..Quirks::default()
        },
    ] {
        let peer = Peer::mail(quirks);
        let set = peer.call(
            "Mailbox/set",
            json!({"create":{
            "types":{"name":"Types","role":false,"sortOrder":1.5,"isSubscribed":"false"},
            "extra":{"name":"Extra","unknown":42,"totalEmails":50,"isSubscribed":false},
            "range":{"name":"Range","sortOrder":-1},
            "share":{"name":"Share","shareWith":null},
            "role":{"name":"Role","role":"unknown"},
            "parent":{"name":"Parent","parentId":false}
        }, "update":{"mbx-archive":{"sortOrder":1_u64<<53}}}),
        );
        for (key, allowed) in [
            ("types", quirks.default_malformed_mailbox_fields),
            ("extra", quirks.ignore_extra_mailbox_properties),
            ("range", quirks.out_of_range_sort_order),
            ("role", false),
            ("parent", false),
            ("share", false),
        ] {
            if allowed {
                let id = set["created"][key]["id"].as_str().unwrap();
                let row = peer.get("Mailbox", id);
                assert_eq!(row["role"], Value::Null);
                assert_eq!(row["sortOrder"], if key == "range" { -1 } else { 0 });
                assert_eq!(row["isSubscribed"], key != "extra");
                assert_eq!(row["totalEmails"], 0);
                assert!(row.get("unknown").is_none());
            } else {
                assert_eq!(set["notCreated"][key]["type"], "invalidProperties", "{set}");
            }
        }
        let archive = peer.get("Mailbox", "mbx-archive");
        assert_eq!(
            archive["sortOrder"],
            if quirks.out_of_range_sort_order {
                1_u64 << 53
            } else {
                1
            }
        );
        let bad = peer.call(
            "Mailbox/set",
            json!({"update":{"mbx-archive":{"sortOrder":"1"}}}),
        );
        assert_eq!(
            bad["notUpdated"]["mbx-archive"]["type"],
            "invalidProperties"
        );
    }
}

#[test]
fn discarded_shares_never_grant_or_revoke_imap_access() {
    for enabled in [false, true] {
        let mut fix = fixture::load(Path::new("fixtures/imap-acl-lifecycle.toml")).unwrap();
        fix.quirks.jmap.ignore_share_with = enabled;
        let acls = fix.acls.clone();
        let peer = Peer::new(fix, "account-bob");
        let set = peer.call("Mailbox/set",json!({
            "create":{"new":{"name":"New","shareWith":{"account-alice":{"mayReadItems":true}}}},
            "update":{
                "mbx-bob-projects":{"name":"Renamed","shareWith/account-alice/mayReadItems":true},
                "mbx-bob-inbox":{"shareWith/account-alice":null}
            }
        }));
        if enabled {
            let id = set["created"]["new"]["id"].as_str().unwrap();
            assert!(peer.get("Mailbox", id).get("shareWith").is_none());
            assert_eq!(
                set["updated"],
                json!({"mbx-bob-projects":null,"mbx-bob-inbox":null})
            );
            let changes = peer.call("Mailbox/changes", json!({"sinceState":set["oldState"]}));
            assert_eq!(changes["created"], json!([id]));
            assert_eq!(changes["updated"].as_array().unwrap().len(), 2);
        } else {
            assert_eq!(set["notCreated"]["new"]["type"], "invalidProperties");
            assert_eq!(set["oldState"], set["newState"]);
        }
        let row = peer.get("Mailbox", "mbx-bob-projects");
        assert_eq!(row["name"], if enabled { "Renamed" } else { "Projects" });
        assert!(row.get("shareWith").is_none());
        let clear = peer.call(
            "Mailbox/set",
            json!({"update":{"mbx-bob-inbox":{"shareWith":null}}}),
        );
        assert_eq!(clear["updated"].is_object(), enabled);
        for patch in [
            json!({"shareWith/x/y/z":true}),
            json!({"shareWith":null,"shareWith/x":null}),
        ] {
            let bad = peer.call("Mailbox/set", json!({"update":{"mbx-bob-projects":patch}}));
            assert_eq!(
                bad["notUpdated"]["mbx-bob-projects"]["type"],
                "invalidPatch"
            );
        }
        assert_eq!(peer.live.read().unwrap().acls, acls);
    }
}

#[test]
fn malformed_buckets_only_skip_the_bad_map_and_keep_guards() {
    for enabled in [false, true] {
        let mut fix = fixture::load(Path::new("fixtures/multi-account-small.toml")).unwrap();
        fix.quirks.jmap.ignore_malformed_set_buckets = enabled;
        let other_state = fix.state_for("account-secondary").to_owned();
        let peer = Peer::new(fix, "account-primary");
        for (kind, id, patch, path, expected) in [
            (
                "CalendarEvent",
                "ev-primary-001",
                json!({"title":"New"}),
                "/title",
                json!("New"),
            ),
            (
                "ContactCard",
                "contact-primary-001",
                json!({"name":{"full":"New"}}),
                "/name/full",
                json!("New"),
            ),
            (
                "Mailbox",
                "mbx-primary-inbox",
                json!({"name":"New"}),
                "/name",
                json!("New"),
            ),
            (
                "Email",
                "email-primary-001",
                json!({"keywords/Work":true}),
                "/keywords/work",
                json!(true),
            ),
        ] {
            let method = format!("{kind}/set");
            let before = peer.get(kind, id);
            let args = json!({"create":[],"update":{(id):patch}});
            for (key, value) in [("destroy", json!([id, false])), ("ifInState", json!(1))] {
                let mut invalid = args.clone();
                invalid[key] = value;
                assert_eq!(peer.call(&method, invalid)["type"], "invalidArguments");
            }
            assert_eq!(peer.get(kind, id), before);
            let result = peer.call(&method, args);
            let after = peer.get(kind, id);
            if enabled {
                assert_eq!(result["updated"], json!({(id):null}), "{result}");
                assert_ne!(result["oldState"], result["newState"]);
                assert_eq!(after.pointer(path), Some(&expected));
                let stale = peer.call(
                    &method,
                    json!({"update":false,"ifInState":result["oldState"],"destroy":[id]}),
                );
                assert_eq!(stale["type"], "stateMismatch");
                assert_eq!(peer.get(kind, id), after);
            } else {
                assert_eq!(result["type"], "invalidArguments");
                assert_eq!(after, before);
            }
        }
        let create = peer.call(
            "Mailbox/set",
            json!({"update":false,"create":{"x":{"name":"Made"}}}),
        );
        assert_eq!(create["created"]["x"]["id"].is_string(), enabled);
        for method in ["Identity/set", "EmailSubmission/set"] {
            for key in ["create", "update"] {
                assert_eq!(
                    peer.call(method, json!({(key):false}))["type"],
                    "invalidArguments"
                );
            }
        }
        assert_eq!(
            peer.live.read().unwrap().state_for("account-secondary"),
            other_state
        );
        assert_eq!(
            peer.call("Email/import", json!({"emails":[]}))["type"],
            "invalidArguments"
        );
    }
}

#[test]
fn empty_invalid_import_checks_state_and_never_advances_it() {
    for enabled in [false, true] {
        let peer = Peer::mail(Quirks {
            empty_invalid_import: enabled,
            ..Quirks::default()
        });
        let before = peer.call("Email/get", json!({}));
        for args in [json!({}), json!({"emails":null}), json!({"emails":[]})] {
            let result = peer.call("Email/import", args);
            if enabled {
                assert_eq!(result["oldState"], before["state"]);
                assert_eq!(result["newState"], before["state"]);
                assert!(result["created"].is_null() && result["notCreated"].is_null());
            } else {
                assert_eq!(result["type"], "invalidArguments");
            }
        }
        let stale = peer.call("Email/import", json!({"emails":[],"ifInState":"stale"}));
        assert_eq!(
            stale["type"],
            if enabled {
                "stateMismatch"
            } else {
                "invalidArguments"
            }
        );
        assert_eq!(
            peer.call("Email/import", json!({"ifInState":false}))["type"],
            "invalidArguments"
        );
        assert_eq!(peer.call("Email/get", json!({})), before);
    }
}
