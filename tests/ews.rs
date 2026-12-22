#![allow(clippy::unwrap_used)]

//! End-to-end EWS SOAP + Autodiscover tests, driven via
//! `Router::oneshot` (no socket bind). SOAP + POX
//! Autodiscover, the public-folder read path (FindFolder / FindItem /
//! GetItem / GetAttachment), the Graph co-mount, and the streaming-
//! notification lifecycle (Subscribe / GetStreamingEvents /
//! Unsubscribe) wired through the PushHub.
//!
//! Detail: Autodiscover GetUserSettings (ExternalEwsUrl), POX
//! Autodiscover (AlternativeMailboxes projection, unknown-mailbox
//! fallback to primary, non-Autodiscover body gives a POX error doc),
//! the dedicated-listener vs Graph-mount response identity (and that
//! the merge loses no Graph route), FindFolder shallow / deep with
//! child / item counts, FolderClass and per-folder EffectiveRights,
//! FindItem shapes and message-only fields, GetItem body hydration (HTML
//! preferred) with attachment metadata and per-item not-found,
//! GetAttachment bytes and per-item invalid-id error, and the streaming
//! lifecycle (Subscribe, empty heartbeat, raw delivery, NewMailEvent
//! drain, one-shot, Unsubscribe, Closed). Batch polls exercise request
//! order, duplicate ids and mixed-owner rejection without draining.
//! Item moves carry both item and folder handles. Public-item writes
//! (UpdateItem / DeleteItem / MoveItem), read-right gating and the
//! public PIM views are covered too.

use http::{Request, StatusCode, header};
use saehrimnir::web::Body;

use saehrimnir::ews;
use saehrimnir::shared::SharedHandles;

fn fixture() -> SharedHandles {
    handle_for("fixtures/ews-public.toml")
}

fn handle_for(path: &str) -> SharedHandles {
    SharedHandles::for_test(saehrimnir::fixture::load(std::path::Path::new(path)).unwrap())
}

/// The EWS router as it is mounted on the Graph listener: merged into
/// the Graph router over the same shared handles. `main.rs` does the
/// same thing, because the harness driving this mock has no EWS
/// endpoint variable and can only reach the surface through Graph.
fn graph_mounted_router(fixture: SharedHandles) -> saehrimnir::web::Router {
    saehrimnir::graph::router(saehrimnir::graph::AppState::for_test(fixture.clone()))
        .merge(ews::router(ews::AppState::for_test(fixture)))
}

async fn post(
    router: saehrimnir::web::Router,
    path: &str,
    soap_body: &str,
) -> (StatusCode, String) {
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::CONTENT_TYPE, "text/xml; charset=utf-8")
                .body(Body::from(soap_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().bytes().await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn ews_and_autodiscover_reject_bodies_over_two_mib() {
    let app = graph_mounted_router(fixture());
    let mut body = envelope("<m:FindFolder/>");
    body.push_str(&" ".repeat(2 * 1024 * 1024 - body.len()));
    let (status, _) = post(app.clone(), "/EWS/Exchange.asmx", &body).await;
    assert_eq!(status, StatusCode::OK);
    body.push(' ');
    for path in [
        "/EWS/Exchange.asmx",
        "/autodiscover/autodiscover.svc",
        "/autodiscover/autodiscover.xml",
    ] {
        let (status, _) = post(app.clone(), path, &body).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{path}");
    }
}

fn envelope(inner: &str) -> String {
    format!(
        "<?xml version=\"1.0\"?>\
<soap:Envelope xmlns:soap=\"http://schemas.xmlsoap.org/soap/envelope/\" \
xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\" \
xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\">\
<soap:Body>{inner}</soap:Body></soap:Envelope>"
    )
}

#[tokio::test]
async fn autodiscover_returns_external_ews_url() {
    let app = ews::router(ews::AppState::for_test(fixture()));
    let body = envelope(
        "<GetUserSettingsRequestMessage xmlns=\"http://schemas.microsoft.com/exchange/2010/Autodiscover\">\
<Request><Users><User><Mailbox>user@example.com</Mailbox></User></Users>\
<RequestedSettings><Setting>ExternalEwsUrl</Setting></RequestedSettings></Request>\
</GetUserSettingsRequestMessage>",
    );
    let (status, out) = post(app, "/autodiscover/autodiscover.svc", &body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        out.contains("<a:Name>ExternalEwsUrl</a:Name>"),
        "got: {out}"
    );
    assert!(
        out.contains("/EWS/Exchange.asmx</a:Value>"),
        "EWS url missing: {out}"
    );
}

/// POX Autodiscover (`/autodiscover/autodiscover.xml`) is the
/// delegate / shared-mailbox discovery channel: the response describes
/// the requested user and lists every *other* declared account as an
/// alternative mailbox.
#[tokio::test]
async fn pox_autodiscover_projects_other_accounts_as_alternative_mailboxes() {
    let app = ews::router(ews::AppState::for_test(fixture()));
    let body = "<Autodiscover \
xmlns=\"http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006\">\
<Request><EMailAddress>user@example.com</EMailAddress>\
<AcceptableResponseSchema>\
http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a\
</AcceptableResponseSchema></Request></Autodiscover>";
    let (status, out) = post(app, "/autodiscover/autodiscover.xml", body).await;
    assert_eq!(status, StatusCode::OK);

    // The requesting user is the account whose name matches.
    assert!(
        out.contains("<EMailAddress>user@example.com</EMailAddress>"),
        "{out}"
    );
    // ... and it binds back to this process's EWS endpoint.
    assert!(out.contains("<EwsUrl>"), "{out}");
    assert!(out.contains("/EWS/Exchange.asmx</EwsUrl>"), "{out}");

    // The other declared account shows up as an alternative mailbox,
    // and the requesting one does not.
    assert!(out.contains("<AlternativeMailboxes>"), "{out}");
    assert!(
        out.contains("<SmtpAddress>shared-team@example.com</SmtpAddress>"),
        "alternative mailbox missing: {out}"
    );
    assert!(
        !out.contains("<SmtpAddress>user@example.com</SmtpAddress>"),
        "requesting mailbox leaked into the alternatives: {out}"
    );
    assert_eq!(
        out.matches("<AlternativeMailbox>").count(),
        1,
        "exactly one alternative expected: {out}"
    );
}

/// A request naming an account we do not know falls back to the
/// primary, and then every other account (including the shared one) is
/// an alternative.
#[tokio::test]
async fn pox_autodiscover_falls_back_to_primary_for_an_unknown_mailbox() {
    let app = ews::router(ews::AppState::for_test(fixture()));
    let body = "<Autodiscover><Request>\
<EMailAddress>nobody@elsewhere.test</EMailAddress></Request></Autodiscover>";
    let (status, out) = post(app, "/autodiscover/autodiscover.xml", body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        out.contains("<EMailAddress>user@example.com</EMailAddress>"),
        "should fall back to the primary: {out}"
    );
    assert!(
        out.contains("<SmtpAddress>shared-team@example.com</SmtpAddress>"),
        "{out}"
    );
}

/// A body that is not an Autodiscover request gets the POX in-band
/// error document, not a SOAP fault (POX is not SOAP).
#[tokio::test]
async fn pox_autodiscover_rejects_a_non_autodiscover_body() {
    let app = ews::router(ews::AppState::for_test(fixture()));
    let (status, out) = post(app, "/autodiscover/autodiscover.xml", "<nonsense/>").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(out.contains("<ErrorCode>600</ErrorCode>"), "{out}");
    assert!(!out.contains("Envelope"), "POX must not be SOAP: {out}");
}

/// The Autodiscover + EWS routes answer identically whether they are
/// reached on the dedicated EWS listener or co-mounted on the Graph
/// listener. Same handlers, same shared fixture - and merging them
/// into the Graph router must not disturb the Graph routes either.
#[tokio::test]
async fn autodiscover_and_ews_answer_identically_on_the_graph_mount() {
    let dedicated = ews::router(ews::AppState::for_test(fixture()));
    let graph_mount = graph_mounted_router(fixture());

    let pox = "<Autodiscover><Request>\
<EMailAddress>user@example.com</EMailAddress></Request></Autodiscover>";
    let soap_autodiscover = envelope(
        "<GetUserSettingsRequestMessage xmlns=\"http://schemas.microsoft.com/exchange/2010/Autodiscover\">\
<Request><Users><User><Mailbox>user@example.com</Mailbox></User></Users>\
<RequestedSettings><Setting>ExternalEwsUrl</Setting></RequestedSettings></Request>\
</GetUserSettingsRequestMessage>",
    );
    let find_folder = envelope(
        "<m:FindFolder Traversal=\"Deep\"><m:FolderShape><t:BaseShape>Default</t:BaseShape>\
</m:FolderShape><m:ParentFolderIds>\
<t:DistinguishedFolderId Id=\"publicfoldersroot\"/></m:ParentFolderIds></m:FindFolder>",
    );
    let get_item = envelope(
        "<m:GetItem><m:ItemShape><t:BaseShape>AllProperties</t:BaseShape></m:ItemShape>\
<m:ItemIds><t:ItemId Id=\"pi-eng-001\"/></m:ItemIds></m:GetItem>",
    );

    for (path, req) in [
        ("/autodiscover/autodiscover.xml", pox.to_string()),
        ("/autodiscover/autodiscover.svc", soap_autodiscover),
        ("/EWS/Exchange.asmx", find_folder),
        ("/EWS/Exchange.asmx", get_item),
    ] {
        let (dedicated_status, dedicated_body) = post(dedicated.clone(), path, &req).await;
        let (graph_status, graph_body) = post(graph_mount.clone(), path, &req).await;
        assert_eq!(dedicated_status, graph_status, "{path}");
        assert_eq!(dedicated_body, graph_body, "{path}");
        assert_eq!(dedicated_status, StatusCode::OK, "{path}");
    }

    // The Graph surface itself still works through the merged router.
    let resp = graph_mount
        .oneshot(
            Request::builder()
                .uri("/v1.0/me")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "graph route lost by merge");
}

/// `folder_class` distinguishes a mail public folder from a non-mail
/// one, so a consumer can keep `IPF.Appointment` out of its mail path.
#[tokio::test]
async fn find_folder_reports_the_fixture_folder_class() {
    let app = ews::router(ews::AppState::for_test(fixture()));
    let body = envelope(
        "<m:FindFolder Traversal=\"Deep\"><m:FolderShape><t:BaseShape>Default</t:BaseShape>\
</m:FolderShape><m:ParentFolderIds>\
<t:DistinguishedFolderId Id=\"publicfoldersroot\"/></m:ParentFolderIds></m:FindFolder>",
    );
    let (_, out) = post(app, "/EWS/Exchange.asmx", &body).await;

    // The calendar folder is the only non-mail one; every other folder
    // takes the IPF.Note default.
    assert_eq!(
        out.matches("<t:FolderClass>IPF.Appointment</t:FolderClass>")
            .count(),
        1,
        "{out}"
    );
    assert_eq!(
        out.matches("<t:FolderClass>IPF.Note</t:FolderClass>")
            .count(),
        3,
        "{out}"
    );
    // The non-mail folder is identifiable by class next to its name.
    let calendar = out
        .split("<t:Folder>")
        .find(|f| f.contains("Team Calendar"))
        .unwrap();
    assert!(
        calendar.contains("<t:FolderClass>IPF.Appointment</t:FolderClass>"),
        "{calendar}"
    );
}

/// `effective_rights` is fixture-driven per folder: one fixture stages
/// a read-only and a writable public folder and `FindFolder` reports
/// different rights for each.
#[tokio::test]
async fn find_folder_reports_per_folder_effective_rights() {
    let app = ews::router(ews::AppState::for_test(handle_for(
        "fixtures/shared-rights.toml",
    )));
    let body = envelope(
        "<m:FindFolder Traversal=\"Deep\"><m:FolderShape><t:BaseShape>Default</t:BaseShape>\
</m:FolderShape><m:ParentFolderIds>\
<t:DistinguishedFolderId Id=\"publicfoldersroot\"/></m:ParentFolderIds></m:FindFolder>",
    );
    let (_, out) = post(app, "/EWS/Exchange.asmx", &body).await;

    let notices = out
        .split("<t:Folder>")
        .find(|f| f.contains("Team Notices"))
        .unwrap();
    let drafts = out
        .split("<t:Folder>")
        .find(|f| f.contains("Team Drafts"))
        .unwrap();

    // Read-only: readable, nothing else.
    assert!(notices.contains("<t:Read>true</t:Read>"), "{notices}");
    assert!(
        notices.contains("<t:CreateContents>false</t:CreateContents>"),
        "{notices}"
    );
    assert!(notices.contains("<t:Modify>false</t:Modify>"), "{notices}");
    assert!(notices.contains("<t:Delete>false</t:Delete>"), "{notices}");

    // Writable: the create / modify / delete bits are on.
    assert!(drafts.contains("<t:Read>true</t:Read>"), "{drafts}");
    assert!(
        drafts.contains("<t:CreateContents>true</t:CreateContents>"),
        "{drafts}"
    );
    assert!(drafts.contains("<t:Modify>true</t:Modify>"), "{drafts}");
    assert!(drafts.contains("<t:Delete>true</t:Delete>"), "{drafts}");
}

#[tokio::test]
async fn find_folder_shallow_lists_top_level_and_deep_lists_all() {
    let app = ews::router(ews::AppState::for_test(fixture()));

    // Shallow on publicfoldersroot -> the two top-level folders, not
    // the nested "Releases".
    let body = envelope(
        "<m:FindFolder Traversal=\"Shallow\"><m:FolderShape><t:BaseShape>Default</t:BaseShape>\
</m:FolderShape><m:ParentFolderIds>\
<t:DistinguishedFolderId Id=\"publicfoldersroot\"/></m:ParentFolderIds></m:FindFolder>",
    );
    let (_, out) = post(app.clone(), "/EWS/Exchange.asmx", &body).await;
    assert!(
        out.contains("<t:DisplayName>Engineering</t:DisplayName>"),
        "{out}"
    );
    assert!(
        out.contains("<t:DisplayName>Announcements</t:DisplayName>"),
        "{out}"
    );
    assert!(
        !out.contains("<t:DisplayName>Releases</t:DisplayName>"),
        "{out}"
    );
    // Engineering reports one child (Releases) and one item.
    assert!(
        out.contains("<t:ChildFolderCount>1</t:ChildFolderCount>"),
        "{out}"
    );

    // Deep -> the whole tree including Releases.
    let body = envelope(
        "<m:FindFolder Traversal=\"Deep\"><m:FolderShape><t:BaseShape>Default</t:BaseShape>\
</m:FolderShape><m:ParentFolderIds>\
<t:DistinguishedFolderId Id=\"publicfoldersroot\"/></m:ParentFolderIds></m:FindFolder>",
    );
    let (_, out) = post(app.clone(), "/EWS/Exchange.asmx", &body).await;
    assert!(
        out.contains("<t:DisplayName>Releases</t:DisplayName>"),
        "deep: {out}"
    );

    // Shallow under Engineering -> just Releases.
    let body = envelope(
        "<m:FindFolder Traversal=\"Shallow\"><m:FolderShape><t:BaseShape>Default</t:BaseShape>\
</m:FolderShape><m:ParentFolderIds>\
<t:FolderId Id=\"pf-root-eng\"/></m:ParentFolderIds></m:FindFolder>",
    );
    let (_, out) = post(app, "/EWS/Exchange.asmx", &body).await;
    assert!(
        out.contains("<t:DisplayName>Releases</t:DisplayName>"),
        "{out}"
    );
    assert!(
        !out.contains("<t:DisplayName>Engineering</t:DisplayName>"),
        "{out}"
    );
}

/// A GetFolder body, verbatim in shape: Default shape plus
/// EffectiveRights, FolderClass and `PR_REPLICA_LIST` (0x6698).
fn get_folder_with_replica_list_body(folder_id: &str) -> String {
    envelope(&format!(
        "<m:GetFolder>
  <m:FolderShape>
    <t:BaseShape>Default</t:BaseShape>
    <t:AdditionalProperties>
      <t:FieldURI FieldURI=\"folder:EffectiveRights\"/>
      <t:FieldURI FieldURI=\"folder:FolderClass\"/>
      <t:ExtendedFieldURI PropertyTag=\"0x6698\" PropertyType=\"Binary\"/>
    </t:AdditionalProperties>
  </m:FolderShape>
  <m:FolderIds>
    <t:FolderId Id=\"{folder_id}\"/>
  </m:FolderIds>
</m:GetFolder>"
    ))
}

/// A GetUserSettings SOAP body.
fn get_user_settings_body(mailbox: &str, settings: &[&str]) -> String {
    let settings: String = settings
        .iter()
        .map(|s| format!("<a:Setting>{s}</a:Setting>"))
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>
<soap:Envelope xmlns:soap=\"http://schemas.xmlsoap.org/soap/envelope/\"
               xmlns:a=\"http://schemas.microsoft.com/exchange/2010/Autodiscover\">
  <soap:Header><a:RequestedServerVersion>Exchange2016</a:RequestedServerVersion></soap:Header>
  <soap:Body><a:GetUserSettingsRequestMessage><a:Request>
    <a:Users><a:User><a:Mailbox>{mailbox}</a:Mailbox></a:User></a:Users>
    <a:RequestedSettings>{settings}</a:RequestedSettings>
  </a:Request></a:GetUserSettingsRequestMessage></soap:Body>
</soap:Envelope>"
    )
}

/// The `<a:Value>` of the named UserSetting, if present.
fn setting_value(out: &str, name: &str) -> Option<String> {
    let after = out
        .split(&format!("<a:Name>{name}</a:Name><a:Value>"))
        .nth(1)?;
    Some(after.split("</a:Value>").next()?.to_string())
}

/// `GetFolder` asking for the replica list returns the folder with its
/// `PR_REPLICA_LIST`, whose GUID Autodiscover then resolves to the
/// content mailbox - the whole content-routing chain walked per
/// public folder. Before GetFolder was served, every folder fell back
/// to hierarchy routing with a support-only warning.
#[tokio::test]
async fn get_folder_replica_list_resolves_to_a_content_mailbox() {
    let app = ews::router(ews::AppState::for_test(fixture()));
    let (status, out) = post(
        app.clone(),
        "/EWS/Exchange.asmx",
        &get_folder_with_replica_list_body("pf-root-eng"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert!(
        out.contains("<m:GetFolderResponseMessage ResponseClass=\"Success\">"),
        "{out}"
    );
    assert!(out.contains("<t:FolderId Id=\"pf-root-eng\""), "{out}");
    assert!(
        out.contains("<t:DisplayName>Engineering</t:DisplayName>"),
        "{out}"
    );
    assert!(
        out.contains("<t:FolderClass>IPF.Note</t:FolderClass>"),
        "{out}"
    );
    assert!(
        out.contains("<t:ChildFolderCount>1</t:ChildFolderCount>"),
        "{out}"
    );
    assert!(out.contains("<t:EffectiveRights>"), "{out}");

    // The replica list: base64 of NUL-terminated ASCII `{GUID}`.
    let value = out
        .split("PropertyTag=\"0x6698\" PropertyType=\"Binary\"/><t:Value>")
        .nth(1)
        .expect("replica list missing")
        .split("</t:Value>")
        .next()
        .unwrap();
    let mut raw = format!("{{{}}}", ews::PUBLIC_FOLDER_MAILBOX_GUID).into_bytes();
    raw.push(0);
    assert_eq!(value, saehrimnir::b64::encode(&raw));
    // Schema order: ExtendedProperty precedes EffectiveRights.
    assert!(out.find("<t:ExtendedProperty>") < out.find("<t:EffectiveRights>"));

    // The address is `<guid>@<domain>` (braces stripped) and asks for
    // AutoDiscoverSMTPAddress.
    let replica_smtp = format!("{}@example.com", ews::PUBLIC_FOLDER_MAILBOX_GUID);
    let (_, out) = post(
        app.clone(),
        "/autodiscover/autodiscover.svc",
        &get_user_settings_body(&replica_smtp, &["AutoDiscoverSMTPAddress"]),
    )
    .await;
    assert_eq!(
        setting_value(&out, "AutoDiscoverSMTPAddress").as_deref(),
        Some("PFMailbox1@example.com"),
        "{out}"
    );

    // The hierarchy hint is answered too.
    let (_, out) = post(
        app.clone(),
        "/autodiscover/autodiscover.svc",
        &get_user_settings_body(
            "user@example.com",
            &["PublicFolderInformation", "InternalRpcClientServer"],
        ),
    )
    .await;
    assert_eq!(
        setting_value(&out, "PublicFolderInformation").as_deref(),
        Some("PFMailbox1@example.com"),
        "{out}"
    );
    // An ordinary address resolves to itself.
    let (_, out) = post(
        app.clone(),
        "/autodiscover/autodiscover.svc",
        &get_user_settings_body("user@example.com", &["AutoDiscoverSMTPAddress"]),
    )
    .await;
    assert_eq!(
        setting_value(&out, "AutoDiscoverSMTPAddress").as_deref(),
        Some("user@example.com"),
        "{out}"
    );

    // Unknown folder degrades that message, not the batch.
    let (status, out) = post(
        app,
        "/EWS/Exchange.asmx",
        &get_folder_with_replica_list_body("pf-bogus"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(out.contains("ErrorFolderNotFound"), "{out}");
    assert!(!out.contains("<t:Folder>"), "{out}");
}

/// GetFolder without the 0x6698 property omits the replica list.
#[tokio::test]
async fn get_folder_omits_replica_list_unless_requested() {
    let app = ews::router(ews::AppState::for_test(fixture()));
    let body = envelope(
        "<m:GetFolder><m:FolderShape><t:BaseShape>Default</t:BaseShape></m:FolderShape>\
<m:FolderIds><t:FolderId Id=\"pf-eng-releases\"/></m:FolderIds></m:GetFolder>",
    );
    let (_, out) = post(app, "/EWS/Exchange.asmx", &body).await;
    assert!(
        out.contains("<t:ParentFolderId Id=\"pf-root-eng\""),
        "{out}"
    );
    assert!(!out.contains("<t:ExtendedProperty>"), "{out}");
}

/// Every ChangeKey in a response: `(Id, ChangeKey)` pairs for each
/// `ItemId` / `FolderId`.
fn change_keys(out: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for tag in ["<t:ItemId Id=\"", "<t:FolderId Id=\""] {
        for chunk in out.split(tag).skip(1) {
            let id = chunk.split('"').next().unwrap().to_string();
            let ck = chunk
                .split("ChangeKey=\"")
                .nth(1)
                .unwrap()
                .split('"')
                .next()
                .unwrap()
                .to_string();
            pairs.push((id, ck));
        }
    }
    pairs
}

/// ChangeKey is per item: distinct items carry distinct keys, and a
/// mutation of the primary account's mail state (which has nothing to
/// do with the public tree) moves none of them. It used to derive from
/// the primary state, so every public item re-versioned on any
/// primary-account change.
/// Every public item's and folder's ChangeKey, via FindItem (IdOnly)
/// per item-bearing folder plus a Deep FindFolder.
async fn change_key_snapshot(app: &saehrimnir::web::Router) -> Vec<(String, String)> {
    let mut keys = Vec::new();
    for folder in ["pf-root-eng", "pf-root-announce"] {
        let body = envelope(&format!(
            "<m:FindItem Traversal=\"Shallow\"><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape>\
</m:ItemShape><m:ParentFolderIds><t:FolderId Id=\"{folder}\"/></m:ParentFolderIds></m:FindItem>"
        ));
        let (_, out) = post(app.clone(), "/EWS/Exchange.asmx", &body).await;
        keys.extend(change_keys(&out));
    }
    let deep = envelope(
        "<m:FindFolder Traversal=\"Deep\"><m:FolderShape><t:BaseShape>Default</t:BaseShape>\
</m:FolderShape><m:ParentFolderIds>\
<t:DistinguishedFolderId Id=\"publicfoldersroot\"/></m:ParentFolderIds></m:FindFolder>",
    );
    let (_, out) = post(app.clone(), "/EWS/Exchange.asmx", &deep).await;
    keys.extend(change_keys(&out));
    keys
}

#[tokio::test]
async fn change_keys_are_per_item_and_ignore_primary_mutations() {
    let handle = fixture();
    let app = ews::router(ews::AppState::for_test(handle.clone()));
    let handle = handle.fixture;

    let before = change_key_snapshot(&app).await;
    assert!(before.len() >= 6, "{before:?}");
    let eng = before.iter().find(|(id, _)| id == "pi-eng-001").unwrap();
    let ann = before
        .iter()
        .find(|(id, _)| id == "pi-announce-001")
        .unwrap();
    assert_ne!(eng.1, ann.1, "two items share a ChangeKey: {before:?}");

    // GetItem reports the same key FindItem did.
    let (_, out) = post(
        app.clone(),
        "/EWS/Exchange.asmx",
        &envelope(
            "<m:GetItem><m:ItemShape><t:BaseShape>AllProperties</t:BaseShape></m:ItemShape>\
<m:ItemIds><t:ItemId Id=\"pi-eng-001\"/></m:ItemIds></m:GetItem>",
        ),
    )
    .await;
    assert!(change_keys(&out).contains(eng), "{out}");

    // Advance the primary account's state.
    let state_before = handle.read().unwrap().primary_state().to_string();
    let _ = handle
        .write()
        .unwrap()
        .mutate(|_| saehrimnir::fixture::MutationDiff {
            email_destroyed: vec!["ghost".to_string()],
            email_destroyed_accounts: vec!["account-primary".to_string()],
            ..Default::default()
        });
    assert_ne!(handle.read().unwrap().primary_state(), state_before);

    assert_eq!(change_key_snapshot(&app).await, before);
}

#[tokio::test]
async fn find_item_lists_folder_items() {
    let app = ews::router(ews::AppState::for_test(fixture()));
    let body = envelope(
        "<m:FindItem Traversal=\"Shallow\"><m:ItemShape><t:BaseShape>Default</t:BaseShape>\
</m:ItemShape><m:ParentFolderIds><t:FolderId Id=\"pf-root-eng\"/></m:ParentFolderIds></m:FindItem>",
    );
    let (status, out) = post(app.clone(), "/EWS/Exchange.asmx", &body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(out.contains("<t:ItemId Id=\"pi-eng-001\""), "{out}");
    assert!(
        out.contains("<t:Subject>Team sync notes</t:Subject>"),
        "{out}"
    );
    assert!(
        out.contains("<t:EmailAddress>lead@example.com</t:EmailAddress>"),
        "{out}"
    );
    // Announcements item does not leak into Engineering's listing.
    assert!(!out.contains("Office closed Friday"), "{out}");
    // The item class is inherited from the IPF.Note folder. The consumer
    // drops a public item whose ItemClass is absent (it reads as an
    // empty, non-mail class), so this element is load-bearing.
    assert!(
        out.contains("<t:Message><t:ItemId Id=\"pi-eng-001\""),
        "{out}"
    );
    assert!(out.contains("<t:ItemClass>IPM.Note</t:ItemClass>"), "{out}");

    // IdOnly shape drops the subject/from projection.
    let body = envelope(
        "<m:FindItem Traversal=\"Shallow\"><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape>\
</m:ItemShape><m:ParentFolderIds><t:FolderId Id=\"pf-root-eng\"/></m:ParentFolderIds></m:FindItem>",
    );
    let (_, out) = post(app.clone(), "/EWS/Exchange.asmx", &body).await;
    assert!(out.contains("<t:ItemId Id=\"pi-eng-001\""), "{out}");
    assert!(!out.contains("<t:Subject>"), "IdOnly leaked subject: {out}");
    assert!(!out.contains("<t:From>"), "IdOnly leaked From: {out}");

    // Unknown folder -> ErrorFolderNotFound.
    let body = envelope(
        "<m:FindItem Traversal=\"Shallow\"><m:ItemShape><t:BaseShape>Default</t:BaseShape>\
</m:ItemShape><m:ParentFolderIds><t:FolderId Id=\"pf-bogus\"/></m:ParentFolderIds></m:FindItem>",
    );
    let (_, out) = post(app, "/EWS/Exchange.asmx", &body).await;
    assert!(
        out.contains(
            "<m:MessageText>no such public folder</m:MessageText>\
<m:ResponseCode>ErrorFolderNotFound</m:ResponseCode></m:FindItemResponseMessage>"
        ),
        "{out}"
    );
}

#[tokio::test]
async fn legacy_item_reads_can_include_addresses_but_keep_is_read_message_only() {
    for enabled in [false, true] {
        check_legacy_addresses(enabled).await;
    }
}

async fn check_legacy_addresses(enabled: bool) {
    let mut fixture =
        saehrimnir::fixture::load(std::path::Path::new("fixtures/ews-public-writes.toml")).unwrap();
    fixture.quirks.ews.legacy_message_addresses = enabled;
    // Keep a legacy public_item in each folder so all three use the mail projection.
    fixture
        .public_folders
        .iter_mut()
        .find(|folder| folder.id == "pf-ro")
        .unwrap()
        .folder_class = "IPF.Contact.Team".into();
    let app = ews::router(ews::AppState::for_test(SharedHandles::for_test(fixture)));

    let fields = r#"<t:FieldURI FieldURI="message:From"/><t:FieldURI FieldURI="message:IsRead"/>"#;
    for (folder, id, element) in [
        ("pf-rw", "pi-rw-1", "Message"),
        ("pf-cal", "pi-cal-1", "CalendarItem"),
        ("pf-ro", "pubitem-5", "Contact"),
    ] {
        let minimal = ews(&app, &indexed_public_find(folder, 0, "", "")).await;
        assert!(!minimal.contains("<t:From>"), "{minimal}");
        for request in [
            format!(
                r#"<m:FindItem><m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape>
<m:ParentFolderIds><t:FolderId Id="{folder}"/></m:ParentFolderIds></m:FindItem>"#
            ),
            indexed_public_find(folder, 0, fields, ""),
        ] {
            let out = ews(&app, &request).await;
            assert!(out.contains(&format!("<t:{element}><t:ItemId ")), "{out}");
            assert_eq!(
                out.contains("<t:From>"),
                enabled || element == "Message",
                "{out}"
            );
            assert_eq!(out.contains("<t:IsRead>"), element == "Message", "{out}");
        }

        let out = ews(
            &app,
            &format!(
                r#"<m:GetItem><m:ItemShape><t:BaseShape>AllProperties</t:BaseShape></m:ItemShape>
<m:ItemIds><t:ItemId Id="{id}"/></m:ItemIds></m:GetItem>"#
            ),
        )
        .await;
        assert!(out.contains(&format!("<t:{element}><t:ItemId ")), "{out}");
        for field in ["From", "ToRecipients", "IsRead"] {
            assert_eq!(
                out.contains(&format!("<t:{field}>")),
                element == "Message" || (enabled && field != "IsRead"),
                "{out}"
            );
        }
    }
}

#[tokio::test]
async fn get_item_returns_body_and_per_item_error() {
    let app = ews::router(ews::AppState::for_test(fixture()));
    let body = envelope(
        "<m:GetItem><m:ItemShape><t:BaseShape>AllProperties</t:BaseShape></m:ItemShape>\
<m:ItemIds><t:ItemId Id=\"pi-announce-001\"/><t:ItemId Id=\"pi-bogus\"/></m:ItemIds></m:GetItem>",
    );
    let (status, out) = post(app, "/EWS/Exchange.asmx", &body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        out.contains("<t:Subject>Office closed Friday</t:Subject>"),
        "{out}"
    );
    assert!(
        out.contains("<t:Body BodyType=\"Text\">The office is closed this Friday.</t:Body>"),
        "{out}"
    );
    // Hydration re-checks the class, so GetItem carries it too.
    assert!(out.contains("<t:ItemClass>IPM.Note</t:ItemClass>"), "{out}");
    // The unknown id degrades to a per-item error, not a batch failure.
    assert!(
        out.contains(
            "<m:MessageText>item not found</m:MessageText>\
<m:ResponseCode>ErrorItemNotFound</m:ResponseCode><m:Items/></m:GetItemResponseMessage>"
        ),
        "{out}"
    );
    assert!(out.contains("ResponseClass=\"Success\""), "{out}");
}

/// `GetItem` hydrates the staged body and the attachment metadata -
/// everything a reading pane needs except the bytes, which come from
/// `GetAttachment`.
#[tokio::test]
async fn get_item_returns_html_body_and_attachment_metadata() {
    let app = ews::router(ews::AppState::for_test(fixture()));
    let body = envelope(
        "<m:GetItem><m:ItemShape><t:BaseShape>AllProperties</t:BaseShape></m:ItemShape>\
<m:ItemIds><t:ItemId Id=\"pi-eng-001\"/></m:ItemIds></m:GetItem>",
    );
    let (status, out) = post(app, "/EWS/Exchange.asmx", &body).await;
    assert_eq!(status, StatusCode::OK);

    // The HTML body wins over the plain-text one when the fixture
    // stages both, and rides escaped inside the SOAP document.
    assert!(out.contains("<t:Body BodyType=\"HTML\">"), "{out}");
    assert!(
        out.contains("&lt;p&gt;Notes from the &lt;b&gt;weekly sync&lt;/b&gt;.&lt;/p&gt;"),
        "html body missing: {out}"
    );
    assert!(
        !out.contains("BodyType=\"Text\""),
        "text body should not also be emitted: {out}"
    );

    // Attachment metadata, but deliberately no bytes.
    assert!(
        out.contains("<t:HasAttachments>true</t:HasAttachments>"),
        "{out}"
    );
    assert!(
        out.contains("<t:AttachmentId Id=\"pf-blob-001\"/>"),
        "{out}"
    );
    assert!(
        out.contains("<t:Name>sync-notes.txt</t:Name>"),
        "attachment name: {out}"
    );
    assert!(
        out.contains("<t:ContentType>text/plain</t:ContentType>"),
        "{out}"
    );
    assert!(out.contains("<t:IsInline>false</t:IsInline>"), "{out}");
    assert!(
        !out.contains("<t:Content>"),
        "GetItem must not inline the bytes: {out}"
    );

    // The parent folder is named so a consumer can route the item.
    assert!(
        out.contains("<t:ParentFolderId Id=\"pf-root-eng\""),
        "{out}"
    );
}

/// An item with no staged attachments reports so, and keeps the plain
/// text body shape.
#[tokio::test]
async fn get_item_without_attachments_reports_none() {
    let app = ews::router(ews::AppState::for_test(fixture()));
    let body = envelope(
        "<m:GetItem><m:ItemShape><t:BaseShape>AllProperties</t:BaseShape></m:ItemShape>\
<m:ItemIds><t:ItemId Id=\"pi-announce-001\"/></m:ItemIds></m:GetItem>",
    );
    let (_, out) = post(app, "/EWS/Exchange.asmx", &body).await;
    assert!(
        out.contains("<t:HasAttachments>false</t:HasAttachments>"),
        "{out}"
    );
    assert!(!out.contains("<t:Attachments>"), "{out}");
    assert!(out.contains("<t:Body BodyType=\"Text\">"), "{out}");
}

/// `GetAttachment` serves the bytes for the id `GetItem` handed out,
/// base64'd into `<t:Content>`; an unknown id degrades that one
/// response message rather than the batch.
#[tokio::test]
async fn get_attachment_returns_the_bytes_and_a_per_item_error() {
    let app = ews::router(ews::AppState::for_test(fixture()));
    let body = envelope(
        "<m:GetAttachment><m:AttachmentShape/><m:AttachmentIds>\
<t:AttachmentId Id=\"pf-blob-001\"/><t:AttachmentId Id=\"pf-blob-bogus\"/>\
</m:AttachmentIds></m:GetAttachment>",
    );
    let (status, out) = post(app, "/EWS/Exchange.asmx", &body).await;
    assert_eq!(status, StatusCode::OK);

    let expected = saehrimnir::b64::encode(&std::fs::read("fixtures/blobs/sample.txt").unwrap());
    assert!(
        out.contains(&format!("<t:Content>{expected}</t:Content>")),
        "attachment bytes missing: {out}"
    );
    assert!(
        out.contains("<t:Name>sync-notes.txt</t:Name>"),
        "attachment name: {out}"
    );
    assert!(out.contains("<m:MessageText>attachment not found</m:MessageText>\
<m:ResponseCode>ErrorInvalidAttachmentId</m:ResponseCode><m:Attachments/></m:GetAttachmentResponseMessage>"), "{out}");
    assert!(out.contains("ResponseClass=\"Success\""), "{out}");
}

fn streaming_subscribe(folders: &str, events: &[&str]) -> String {
    let events: String = events
        .iter()
        .map(|event| format!("<t:EventType>{event}</t:EventType>"))
        .collect();
    envelope(&format!(
        "<m:Subscribe><m:StreamingSubscriptionRequest><t:FolderIds>{folders}</t:FolderIds>\
<t:EventTypes>{events}</t:EventTypes></m:StreamingSubscriptionRequest></m:Subscribe>"
    ))
}

fn subscription_id(response: &str) -> &str {
    response
        .split_once("<m:SubscriptionId>")
        .unwrap()
        .1
        .split_once("</m:SubscriptionId>")
        .unwrap()
        .0
}

fn streaming_poll(ids: &[&str]) -> String {
    let ids: String = ids
        .iter()
        .map(|id| format!("<t:SubscriptionId>{id}</t:SubscriptionId>"))
        .collect();
    envelope(&format!(
        "<m:GetStreamingEvents><m:SubscriptionIds>{ids}</m:SubscriptionIds>\
<m:ConnectionTimeout>1</m:ConnectionTimeout></m:GetStreamingEvents>"
    ))
}

async fn deliver_for_streaming(
    admin: &saehrimnir::web::Router,
    mailbox: &str,
    keywords: &[&str],
) -> String {
    let response = admin.clone().oneshot(Request::post("/test/email")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::json!({
            "mailbox_ids": [mailbox],
            "keywords": keywords,
            "received_at": "2025-12-31T20:00:00Z",
            "raw": "From: sender@example.com\r\nTo: user@example.com\r\nSubject: delivery\r\n\r\nHello"
        }).to_string())).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().bytes().await.unwrap();
    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["email_id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn streaming_subscription_delivers_events_on_state_advance() {
    let shared = handle_for("fixtures/ews-mixed-moves.toml");
    let admin = saehrimnir::routes::router(saehrimnir::routes::AppState::for_test(shared.clone()));
    let app = ews::router(ews::AppState::for_test(shared));

    let inbox = streaming_subscribe("<t:DistinguishedFolderId Id=\"inbox\"/>", &["NewMailEvent"]);
    let archive = streaming_subscribe("<t:FolderId Id=\"ews.61726368697665\"/>", &["NewMailEvent"]);
    let (_, first) = post(app.clone(), "/EWS/Exchange.asmx", &inbox).await;
    let (_, second) = post(app.clone(), "/EWS/Exchange.asmx", &inbox).await;
    let (_, other) = post(app.clone(), "/EWS/Exchange.asmx", &archive).await;
    let (first, second, other) = (
        subscription_id(&first),
        subscription_id(&second),
        subscription_id(&other),
    );

    let poll = streaming_poll(&[second, other, first, second]);
    let heartbeat = concat!(
        "<m:ResponseCode>NoError</m:ResponseCode>",
        "<m:Notifications></m:Notifications>",
        "<m:ConnectionStatus>OK</m:ConnectionStatus>"
    );
    let (_, out) = post(app.clone(), "/EWS/Exchange.asmx", &poll).await;
    assert!(out.contains(heartbeat), "{out}");
    let item = deliver_for_streaming(&admin, "inbox", &[]).await;

    let (_, out) = post(app.clone(), "/EWS/Exchange.asmx", &poll).await;
    assert!(
        out.contains("</m:Notifications><m:ConnectionStatus>OK</m:ConnectionStatus>"),
        "{out}"
    );
    let rows = ews::xml::blocks(&out, "Notification");
    let ids: Vec<_> = rows
        .iter()
        .map(|row| ews::xml::element_text(row, "SubscriptionId").unwrap())
        .collect();
    assert_eq!(ids, [second, first]);
    let item = saehrimnir::graph::exchange_ids::encode(&item);
    for row in rows {
        assert!(row.contains("<t:NewMailEvent><t:Watermark>W"), "{row}");
        assert!(
            row.contains(&format!(
                "<t:TimeStamp>2026-01-01T00:00:01Z</t:TimeStamp>\
<t:ItemId Id=\"{item}\"/><t:ParentFolderId Id=\"ews.696e626f78\"/></t:NewMailEvent>"
            )),
            "{row}"
        );
        assert!(!row.contains("CreatedEvent"), "{row}");
    }
    let (_, out) = post(app.clone(), "/EWS/Exchange.asmx", &poll).await;
    assert!(out.contains(heartbeat), "{out}");

    let unsub = envelope(&format!(
        "<m:Unsubscribe><m:SubscriptionId>{first}</m:SubscriptionId></m:Unsubscribe>"
    ));
    let (_, out) = post(app.clone(), "/EWS/Exchange.asmx", &unsub).await;
    assert!(out.contains("ResponseClass=\"Success\""), "{out}");
    let (_, out) = post(app, "/EWS/Exchange.asmx", &poll).await;
    assert!(
        out.contains(&format!(
            "<m:ResponseCode>ErrorInvalidSubscription</m:ResponseCode>\
<m:ErrorSubscriptionIds><t:SubscriptionId>{first}</t:SubscriptionId></m:ErrorSubscriptionIds>\
<m:ConnectionStatus>Closed</m:ConnectionStatus>"
        )),
        "{out}"
    );
}

#[tokio::test]
async fn streaming_mixed_case_draft_is_created_without_new_mail() {
    let shared = handle_for("fixtures/ews-mixed-moves.toml");
    let admin = saehrimnir::routes::router(saehrimnir::routes::AppState::for_test(shared.clone()));
    let app = ews::router(ews::AppState::for_test(shared));
    let subscribe = streaming_subscribe(
        "<t:DistinguishedFolderId Id=\"inbox\"/>",
        &["CreatedEvent", "NewMailEvent"],
    );
    let (_, out) = post(app.clone(), "/EWS/Exchange.asmx", &subscribe).await;
    let poll = streaming_poll(&[subscription_id(&out)]);
    deliver_for_streaming(&admin, "inbox", &["$Draft"]).await;
    let (_, out) = post(app, "/EWS/Exchange.asmx", &poll).await;
    assert!(out.contains("<t:CreatedEvent>"), "{out}");
    assert!(!out.contains("<t:NewMailEvent>"), "{out}");
}

#[tokio::test]
async fn streaming_item_move_carries_both_folders_and_ignores_unrelated_folder_changes() {
    check_streaming_move(false).await;
}

#[tokio::test]
async fn stable_move_ids_keep_the_source_handle_in_streaming_events() {
    check_streaming_move(true).await;
}

async fn check_streaming_move(stable: bool) {
    use saehrimnir::fixture::{ChangeOp, ChangeStep};
    use saehrimnir::graph::exchange_ids;

    let mut fixture =
        saehrimnir::fixture::load(std::path::Path::new("fixtures/ews-mixed-moves.toml")).unwrap();
    fixture.quirks.ews.stable_move_ids = stable;
    let shared = SharedHandles::for_test(fixture);
    let admin = saehrimnir::routes::router(saehrimnir::routes::AppState::for_test(shared.clone()));
    let app = ews::router(ews::AppState::for_test(shared.clone()));
    let id = deliver_for_streaming(&admin, "inbox", &[]).await;
    shared.fixture.write().unwrap().change_script = vec![
        ChangeStep {
            id: "move".to_string(),
            ops: vec![
                ChangeOp::EmailMove {
                    id: id.clone(),
                    mailbox_ids: vec!["archive".to_string()],
                },
                ChangeOp::EmailUpdate {
                    id: id.clone(),
                    patch: serde_json::json!({"keywords/$seen": true}),
                },
            ],
        },
        ChangeStep {
            id: "rename".to_string(),
            ops: vec![ChangeOp::MailboxUpdate {
                id: "archive".to_string(),
                patch: serde_json::json!({"name": "Old Mail"}),
            }],
        },
    ];
    let subscribe = streaming_subscribe(
        "<t:DistinguishedFolderId Id=\"inbox\"/>",
        &["MovedEvent", "ModifiedEvent"],
    );
    let (_, out) = post(app.clone(), "/EWS/Exchange.asmx", &subscribe).await;
    let poll = streaming_poll(&[subscription_id(&out)]);
    let step = || {
        admin.clone().oneshot(
            Request::post("/test/fixture/step")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
    };

    assert_eq!(step().await.unwrap().status(), StatusCode::OK);
    let (_, out) = post(app.clone(), "/EWS/Exchange.asmx", &poll).await;
    assert!(out.contains("<t:MovedEvent>"), "{out}");
    let item = exchange_ids::encode(&id);
    let target = if stable {
        item.clone()
    } else {
        format!("{item}.1")
    };
    let inbox = exchange_ids::encode("inbox");
    let archive = exchange_ids::encode("archive");
    assert!(
        out.contains(&format!(
            "<t:ItemId Id=\"{target}\"/><t:ParentFolderId Id=\"{archive}\"/>\
<t:OldItemId Id=\"{item}\"/><t:OldParentFolderId Id=\"{inbox}\"/></t:MovedEvent>"
        )),
        "{out}"
    );
    assert!(!out.contains("<t:ModifiedEvent>"), "{out}");

    assert_eq!(step().await.unwrap().status(), StatusCode::OK);
    let (_, out) = post(app, "/EWS/Exchange.asmx", &poll).await;
    assert!(out.contains("<m:Notifications></m:Notifications>"), "{out}");
}

fn stage_streaming_folder_steps(shared: &SharedHandles, id: &str) {
    use saehrimnir::fixture::{ChangeOp, ChangeStep, Mailbox};

    let patch = |patch| ChangeOp::MailboxUpdate {
        id: id.into(),
        patch,
    };
    shared.fixture.write().unwrap().change_script = [
        ChangeOp::MailboxCreate(Box::new(Mailbox {
            id: id.into(),
            account_id: "account-primary".into(),
            name: "Test folder".into(),
            role: None,
            parent_id: None,
            sort_order: None,
            is_subscribed: true,
        })),
        patch(serde_json::json!({"name": "Renamed"})),
        patch(serde_json::json!({"name": "Renamed"})),
        patch(serde_json::json!({"parentId": "inbox"})),
        ChangeOp::MailboxDestroy { id: id.into() },
    ]
    .into_iter()
    .enumerate()
    .map(|(i, op)| ChangeStep {
        id: i.to_string(),
        ops: vec![op],
    })
    .collect();
}

#[tokio::test]
async fn streaming_folder_events_name_the_object_and_its_parents() {
    use saehrimnir::graph::exchange_ids;

    let shared = handle_for("fixtures/ews-mixed-moves.toml");
    let id = "msgfolderroot";
    stage_streaming_folder_steps(&shared, id);
    let admin = saehrimnir::routes::router(saehrimnir::routes::AppState::for_test(shared.clone()));
    let app = ews::router(ews::AppState::for_test(shared));
    let folder = exchange_ids::encode(id);
    let inbox = exchange_ids::encode("inbox");
    let subscribe = async |folders: &str| {
        let body = streaming_subscribe(
            folders,
            &[
                "CreatedEvent",
                "ModifiedEvent",
                "MovedEvent",
                "DeletedEvent",
            ],
        );
        let (_, out) = post(app.clone(), "/EWS/Exchange.asmx", &body).await;
        subscription_id(&out).to_string()
    };
    let root_sub = subscribe("<t:DistinguishedFolderId Id=\"msgfolderroot\"/>").await;
    let step = || {
        admin.clone().oneshot(
            Request::post("/test/fixture/step")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
    };
    let poll = async |ids: &[&str]| {
        post(app.clone(), "/EWS/Exchange.asmx", &streaming_poll(ids))
            .await
            .1
    };
    let assert_event = |out: &str, kind: &str, children: &str| {
        assert_eq!(out.matches(&format!("<t:{kind}Event>")).count(), 1, "{out}");
        assert!(
            out.contains(&format!("{children}</t:{kind}Event>")),
            "{out}"
        );
        assert!(!out.contains("<t:ItemId "), "{out}");
    };

    assert_eq!(step().await.unwrap().status(), StatusCode::OK);
    let out = poll(&[&root_sub]).await;
    let root = ews::xml::element_attr(&out, "ParentFolderId", "Id").unwrap();
    assert_ne!(root, folder);
    let root_fields = format!("<t:FolderId Id=\"{folder}\"/><t:ParentFolderId Id=\"{root}\"/>");
    let inbox_fields = format!("<t:FolderId Id=\"{folder}\"/><t:ParentFolderId Id=\"{inbox}\"/>");
    assert_event(&out, "Created", &root_fields);

    // A reported root handle can be reused as an explicit subscription.
    let opaque_root_sub = subscribe(&format!("<t:FolderId Id=\"{root}\"/>")).await;
    let own_sub = subscribe(&format!("<t:FolderId Id=\"{folder}\"/>")).await;
    let inbox_sub = subscribe("<t:DistinguishedFolderId Id=\"inbox\"/>").await;
    for (kind, fields, expected) in [
        (
            "Modified",
            root_fields,
            vec![&root_sub, &opaque_root_sub, &own_sub],
        ),
        ("", String::new(), vec![]),
        (
            "Moved",
            format!(
                "{inbox_fields}<t:OldFolderId Id=\"{folder}\"/><t:OldParentFolderId Id=\"{root}\"/>"
            ),
            vec![&root_sub, &opaque_root_sub, &own_sub, &inbox_sub],
        ),
        ("Deleted", inbox_fields, vec![&own_sub, &inbox_sub]),
    ] {
        assert_eq!(step().await.unwrap().status(), StatusCode::OK);
        let out = poll(&[&root_sub, &opaque_root_sub, &own_sub, &inbox_sub]).await;
        let rows = ews::xml::blocks(&out, "Notification");
        assert_eq!(rows.len(), expected.len(), "{out}");
        for (row, subscription) in rows.into_iter().zip(expected) {
            assert_eq!(
                ews::xml::element_text(row, "SubscriptionId").as_deref(),
                Some(subscription.as_str())
            );
            assert_event(row, kind, &fields);
        }
    }
}

// ── Bearer enforcement ──────────────────────────────────────────────

/// Shared handles over `ews-public.toml` with `[oauth] enforce = true`
/// and the caller's token store, so a test can mint tokens the routers
/// will accept.
fn enforcing_handles(store: saehrimnir::oauth::TokenStore) -> saehrimnir::shared::SharedHandles {
    let mut fix =
        saehrimnir::fixture::load(std::path::Path::new("fixtures/ews-public.toml")).unwrap();
    fix.oauth = saehrimnir::fixture::OAuthConfig {
        enforce: true,
        issuer: "https://saehrimnir.test/oauth".to_string(),
    };
    SharedHandles::for_test(fix).with_token_store(store)
}

/// Both mounts over one set of enforcing handles: the dedicated EWS
/// router, and the Graph router with EWS merged in after Graph's
/// layers, exactly as `main.rs` builds the Graph listener.
fn enforcing_mounts(
    shared: &saehrimnir::shared::SharedHandles,
) -> (saehrimnir::web::Router, saehrimnir::web::Router) {
    let ews_state = || ews::AppState {
        shared: shared.clone(),
        base_url: "http://127.0.0.1:0".to_string(),
    };
    let dedicated = ews::router(ews_state());
    let graph_mounted = saehrimnir::graph::router(saehrimnir::graph::AppState {
        shared: shared.clone(),
    })
    .merge(ews::router(ews_state()));
    (dedicated, graph_mounted)
}

async fn post_as(
    router: saehrimnir::web::Router,
    path: &str,
    body: &str,
    token: Option<&str>,
) -> (StatusCode, Option<String>, String) {
    let mut req = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::HOST, "127.0.0.1:9999")
        .header(header::CONTENT_TYPE, "text/xml; charset=utf-8");
    if let Some(token) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let resp = router
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let www = resp
        .headers()
        .get(header::WWW_AUTHENTICATE)
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = resp.into_body().bytes().await.unwrap();
    (status, www, String::from_utf8(bytes.to_vec()).unwrap())
}

/// Under `[oauth] enforce = true` every EWS and Autodiscover route
/// answers a token-less request 401 + `WWW-Authenticate: Bearer`, on
/// the dedicated listener AND on the Graph co-mount. The co-mount used
/// to sit outside Graph's bearer layer, so an enforcing fixture had an
/// unauthenticated hole on the Graph port. With a valid token both
/// mounts serve the request.
#[tokio::test]
async fn bearer_enforcement_covers_both_ews_mounts() {
    let store = saehrimnir::oauth::TokenStore::default();
    let shared = enforcing_handles(store.clone());
    let (dedicated, graph_mounted) = enforcing_mounts(&shared);

    let autodiscover = envelope(
        "<GetUserSettingsRequestMessage xmlns=\"http://schemas.microsoft.com/exchange/2010/Autodiscover\">\
<Request><Users><User><Mailbox>user@example.com</Mailbox></User></Users>\
<RequestedSettings><Setting>ExternalEwsUrl</Setting></RequestedSettings></Request>\
</GetUserSettingsRequestMessage>",
    );
    let pox = "<Autodiscover><Request><EMailAddress>user@example.com</EMailAddress>\
<AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a</AcceptableResponseSchema>\
</Request></Autodiscover>"
        .to_string();
    let find_folder = envelope(
        "<m:FindFolder Traversal=\"Deep\"><m:FolderShape><t:BaseShape>Default</t:BaseShape>\
</m:FolderShape><m:ParentFolderIds><t:DistinguishedFolderId Id=\"publicfoldersroot\"/>\
</m:ParentFolderIds></m:FindFolder>",
    );
    let routes = [
        ("/autodiscover/autodiscover.svc", &autodiscover),
        ("/Autodiscover/Autodiscover.svc", &autodiscover),
        ("/autodiscover/autodiscover.xml", &pox),
        ("/Autodiscover/Autodiscover.xml", &pox),
        ("/EWS/Exchange.asmx", &find_folder),
    ];

    let token = store.mint("authorization_code", "account-primary");
    for (mount, app) in [("dedicated", &dedicated), ("graph", &graph_mounted)] {
        for (path, body) in routes {
            let (status, www, _) = post_as(app.clone(), path, body, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{mount} {path}");
            assert_eq!(www.as_deref(), Some("Bearer"), "{mount} {path}");

            let (status, _, out) = post_as(app.clone(), path, body, Some("not-a-token")).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{mount} {path}: {out}");

            let (status, _, out) = post_as(app.clone(), path, body, Some(&token)).await;
            assert_eq!(status, StatusCode::OK, "{mount} {path}: {out}");
        }
    }

    // The Graph routes the EWS ones are merged beside keep their own
    // enforcement and envelope.
    let req = Request::builder()
        .uri("/v1.0/me/mailFolders")
        .header(header::HOST, "127.0.0.1:9999")
        .body(Body::empty())
        .unwrap();
    let resp = graph_mounted.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let bytes = resp.into_body().bytes().await.unwrap();
    assert!(
        String::from_utf8_lossy(&bytes).contains("InvalidAuthenticationToken"),
        "graph 401 envelope"
    );
}

/// Under enforcement a valid bearer only proves the caller is SOME
/// account. A streaming subscription belongs to the account that
/// created it: another account's token gets
/// `ErrorSubscriptionAccessDenied` on `GetStreamingEvents` and
/// `Unsubscribe`, and neither drains nor drops the subscription.
#[tokio::test]
async fn streaming_subscription_is_owner_only_under_enforcement() {
    let store = saehrimnir::oauth::TokenStore::default();
    let mut fixture =
        saehrimnir::fixture::load(std::path::Path::new("fixtures/ews-mixed-moves.toml")).unwrap();
    fixture.oauth.enforce = true;
    let shared = SharedHandles::for_test(fixture).with_token_store(store.clone());
    let (app, _) = enforcing_mounts(&shared);
    let admin = saehrimnir::routes::router(saehrimnir::routes::AppState::for_test(shared));
    let owner = store.mint("authorization_code", "account-primary");
    let other = store.mint("authorization_code", "account-shared");
    let subscribe =
        streaming_subscribe("<t:DistinguishedFolderId Id=\"inbox\"/>", &["NewMailEvent"]);

    let (_, _, local) = post_as(app.clone(), "/EWS/Exchange.asmx", &subscribe, Some(&owner)).await;
    let (_, _, foreign) =
        post_as(app.clone(), "/EWS/Exchange.asmx", &subscribe, Some(&other)).await;
    let (local, foreign) = (subscription_id(&local), subscription_id(&foreign));
    deliver_for_streaming(&admin, "inbox", &[]).await;
    deliver_for_streaming(&admin, "shared-inbox", &[]).await;

    let mixed = streaming_poll(&[local, "unknown&amp;id", foreign]);
    let (status, _, out) = post_as(app.clone(), "/EWS/Exchange.asmx", &mixed, Some(&owner)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        out.contains(&format!(
            "<m:ResponseCode>ErrorSubscriptionAccessDenied</m:ResponseCode><m:ErrorSubscriptionIds>\
<t:SubscriptionId>unknown&amp;id</t:SubscriptionId><t:SubscriptionId>{foreign}</t:SubscriptionId>\
</m:ErrorSubscriptionIds><m:ConnectionStatus>Closed</m:ConnectionStatus>"
        )),
        "{out}"
    );
    assert!(!out.contains("<t:Notification>"), "{out}");

    let empty_id = streaming_poll(&[local, ""]);
    let (_, _, out) = post_as(app.clone(), "/EWS/Exchange.asmx", &empty_id, Some(&owner)).await;
    assert!(
        out.contains("<m:ResponseCode>ErrorInvalidSubscription</m:ResponseCode>"),
        "{out}"
    );
    assert!(!out.contains("<m:ErrorSubscriptionIds>"), "{out}");

    let unsub = envelope(&format!(
        "<m:Unsubscribe><m:SubscriptionId>{local}</m:SubscriptionId></m:Unsubscribe>"
    ));
    let (_, _, out) = post_as(app.clone(), "/EWS/Exchange.asmx", &unsub, Some(&other)).await;
    assert!(
        out.contains("<m:ResponseCode>ErrorSubscriptionAccessDenied</m:ResponseCode>"),
        "{out}"
    );

    for (id, token) in [(local, &owner), (foreign, &other)] {
        let poll = streaming_poll(&[id]);
        let (_, _, out) = post_as(app.clone(), "/EWS/Exchange.asmx", &poll, Some(token)).await;
        assert!(out.contains("<t:NewMailEvent>"), "{out}");
    }
    let (_, _, out) = post_as(app, "/EWS/Exchange.asmx", &unsub, Some(&owner)).await;
    assert!(out.contains("ResponseClass=\"Success\""), "{out}");
}

// ── Public-mail writes (UpdateItem / DeleteItem / MoveItem) ─────────
//
// Request bodies are spelled the way a client's public-folder write path
// builds them: fixed `m:` / `t:` prefixes,
// one item per request, `&` escaped in ids and values.

fn writes_app() -> (saehrimnir::shared::FixtureHandle, saehrimnir::web::Router) {
    let handle = handle_for("fixtures/ews-public-writes.toml");
    let app = ews::router(ews::AppState::for_test(handle.clone()));
    (handle.fixture, app)
}

async fn ews(app: &saehrimnir::web::Router, inner: &str) -> String {
    let (status, out) = post(app.clone(), "/EWS/Exchange.asmx", &envelope(inner)).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    out
}

fn get_item_body(id: &str) -> String {
    format!(
        "<m:GetItem><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape><t:AdditionalProperties>\
<t:FieldURI FieldURI=\"item:Categories\"/></t:AdditionalProperties></m:ItemShape>\
<m:ItemIds><t:ItemId Id=\"{id}\"/></m:ItemIds></m:GetItem>"
    )
}

fn set_field(path: &str, item_type: &str, property: &str) -> String {
    format!(
        "<t:SetItemField><t:FieldURI FieldURI=\"{path}\"/><t:{item_type}>{property}</t:{item_type}></t:SetItemField>"
    )
}

fn update_body(conflict: &str, id: &str, key: Option<&str>, updates: &str) -> String {
    let validator = key
        .map(|k| format!(" ChangeKey=\"{k}\""))
        .unwrap_or_default();
    format!(
        "<m:UpdateItem MessageDisposition=\"SaveOnly\" ConflictResolution=\"{conflict}\" \
SuppressReadReceipts=\"true\"><m:ItemChanges><t:ItemChange><t:ItemId Id=\"{id}\"{validator}/>\
<t:Updates>{updates}</t:Updates></t:ItemChange></m:ItemChanges></m:UpdateItem>"
    )
}

fn delete_body(id: &str) -> String {
    format!(
        "<m:DeleteItem DeleteType=\"HardDelete\" SuppressReadReceipts=\"true\"><m:ItemIds>\
<t:ItemId Id=\"{id}\"/></m:ItemIds></m:DeleteItem>"
    )
}

fn move_body(id: &str, to: &str) -> String {
    format!(
        "<m:MoveItem><m:ToFolderId><t:FolderId Id=\"{to}\"/></m:ToFolderId><m:ItemIds>\
<t:ItemId Id=\"{id}\"/></m:ItemIds><m:ReturnNewItemIds>true</m:ReturnNewItemIds></m:MoveItem>"
    )
}

fn code(out: &str) -> &str {
    response_codes(out).next().unwrap()
}

fn response_codes(out: &str) -> impl Iterator<Item = &str> {
    out.split("<m:ResponseCode>")
        .skip(1)
        .map(|message| message.split('<').next().unwrap())
}

#[tokio::test]
async fn public_read_right_follows_moved_mail_and_its_attachment() {
    let (fixture, app) = writes_app();
    for folder in &mut fixture.write().unwrap().public_folders {
        if matches!(folder.id.as_str(), "pf-rw2" | "pf-cal") {
            folder.effective_rights.read = false;
        }
    }
    let discover = ews(
        &app,
        r#"<m:GetFolder><m:FolderIds><t:FolderId Id="pf-rw2"/></m:FolderIds></m:GetFolder>"#,
    )
    .await;
    assert_eq!(code(&discover), "NoError", "{discover}");
    assert!(discover.contains("<t:Read>false</t:Read>"), "{discover}");

    let attachment = r#"<m:GetAttachment><m:AttachmentIds>
<t:AttachmentId Id="att-rw-1"/><t:AttachmentId Id="missing"/>
</m:AttachmentIds></m:GetAttachment>"#;
    let before = ews(&app, attachment).await;
    assert_eq!(
        response_codes(&before).collect::<Vec<_>>(),
        ["NoError", "ErrorInvalidAttachmentId"],
        "{before}"
    );
    assert!(before.contains("<t:Content>"), "{before}");

    let moved = ews(&app, &move_body("pi-rw-1", "pf-rw2")).await;
    assert_eq!(code(&moved), "NoError", "{moved}");
    let (new_id, _) = change_keys(&moved).into_iter().next().unwrap();
    let items = ews(
        &app,
        &format!(
            r#"<m:GetItem><m:ItemIds><t:ItemId Id="{new_id}"/><t:ItemId Id="a&amp;b"/>
<t:ItemId Id="pi-rw-1"/><t:ItemId Id="pi-cal-1"/></m:ItemIds></m:GetItem>"#
        ),
    )
    .await;
    assert_eq!(
        response_codes(&items).collect::<Vec<_>>(),
        [
            "ErrorAccessDenied",
            "NoError",
            "ErrorItemNotFound",
            "ErrorAccessDenied"
        ],
        "{items}"
    );
    assert!(
        items.contains("<m:ResponseCode>ErrorAccessDenied</m:ResponseCode><m:Items/></m:GetItemResponseMessage>"),
        "{items}"
    );
    assert!(!items.contains("Quarterly numbers"), "{items}");
    assert!(!items.contains("Offsite"), "{items}");

    for folder in ["pf-rw2", "pf-cal"] {
        let found = ews(&app, &indexed_public_find(folder, 0, "", "")).await;
        assert_eq!(code(&found), "ErrorAccessDenied", "{found}");
        assert!(!found.contains("<t:ItemId"), "{found}");
    }

    let after = ews(&app, attachment).await;
    assert_eq!(
        response_codes(&after).collect::<Vec<_>>(),
        ["ErrorAccessDenied", "ErrorInvalidAttachmentId"],
        "{after}"
    );
    assert!(!after.contains("<t:Content>"), "{after}");
}

#[tokio::test]
async fn public_read_right_gates_typed_items_and_master_selectors() {
    let handles = handle_for("fixtures/ews-public-pim.toml");
    for folder in &mut handles.fixture.write().unwrap().public_folders {
        folder.effective_rights.read = false;
    }
    let app = ews::router(ews::AppState::for_test(handles));
    for request in [
        indexed_public_find("contacts", 0, "", ""),
        r#"<m:FindItem>
<m:CalendarView StartDate="2026-06-01T00:00:00Z" EndDate="2026-06-03T00:00:00Z" MaxEntriesReturned="2"/>
<m:ParentFolderIds><t:FolderId Id="calendar"/></m:ParentFolderIds></m:FindItem>"#
            .to_string(),
    ] {
        let found = ews(&app, &request).await;
        assert_eq!(code(&found), "ErrorAccessDenied", "{found}");
        assert!(!found.contains("<t:ItemId"), "{found}");
    }

    let items = ews(
        &app,
        r#"<m:GetItem><m:ItemIds><t:ItemId Id="ada"/><t:ItemId Id="all-day"/>
<t:RecurringMasterItemId OccurrenceId="occ&amp;1"/><t:RecurringMasterItemId OccurrenceId="all-day"/>
<t:RecurringMasterItemId OccurrenceId="missing"/></m:ItemIds></m:GetItem>"#,
    )
    .await;
    assert_eq!(
        response_codes(&items).collect::<Vec<_>>(),
        [
            "ErrorAccessDenied",
            "ErrorAccessDenied",
            "ErrorAccessDenied",
            "ErrorAccessDenied",
            "ErrorItemNotFound"
        ],
        "{items}"
    );
    assert!(!items.contains("<t:ItemId"), "{items}");
}

fn item_key(out: &str, id: &str) -> String {
    change_keys(out)
        .into_iter()
        .find(|(i, _)| i == id)
        .unwrap_or_else(|| panic!("no ItemId {id}: {out}"))
        .1
}

#[test]
fn lua_public_builders_load_the_same_fixture_as_toml() {
    let mut toml =
        saehrimnir::fixture::load(std::path::Path::new("fixtures/ews-public-writes.toml")).unwrap();
    let mut lua =
        saehrimnir::fixture::load(std::path::Path::new("fixtures/ews-public-writes.lua")).unwrap();
    toml.identity = saehrimnir::fixture::FixtureIdentity::default();
    lua.identity = saehrimnir::fixture::FixtureIdentity::default();
    assert_eq!(toml.public_folders, lua.public_folders);
    assert_eq!(toml.public_items, lua.public_items);
    assert_eq!(toml, lua);
}

/// The flag path (AlwaysOverwrite, no key) applies read state and flag,
/// echoes the same id with a new key, and the next GetItem / FindItem
/// read both fields back.
#[tokio::test]
async fn update_item_writes_read_state_and_flag_and_reads_them_back() {
    let (_, app) = writes_app();
    let before = item_key(&ews(&app, &get_item_body("pi-rw-1")).await, "pi-rw-1");
    let out = ews(
        &app,
        &update_body(
            "AlwaysOverwrite",
            "pi-rw-1",
            None,
            &format!(
                "{}{}",
                set_field("message:IsRead", "Message", "<t:IsRead>true</t:IsRead>"),
                set_field(
                    "item:Flag",
                    "Item",
                    "<t:Flag><t:FlagStatus>Flagged</t:FlagStatus></t:Flag>"
                )
            ),
        ),
    )
    .await;
    assert_eq!(code(&out), "NoError", "{out}");
    assert!(
        out.contains("<m:UpdateItemResponseMessage ResponseClass=\"Success\">"),
        "{out}"
    );
    let after = item_key(&out, "pi-rw-1");
    assert_ne!(before, after);

    let read = ews(&app, &get_item_body("pi-rw-1")).await;
    assert!(read.contains("<t:IsRead>true</t:IsRead>"), "{read}");
    assert!(
        read.contains("<t:FlagStatus>Flagged</t:FlagStatus>"),
        "{read}"
    );
    assert_eq!(item_key(&read, "pi-rw-1"), after);

    let list = ews(
        &app,
        "<m:FindItem Traversal=\"Shallow\"><m:ItemShape><t:BaseShape>AllProperties</t:BaseShape>\
</m:ItemShape><m:ParentFolderIds><t:FolderId Id=\"pf-rw\"/></m:ParentFolderIds></m:FindItem>",
    )
    .await;
    assert!(list.contains("<t:IsRead>true</t:IsRead>"), "{list}");

    // A write that changes nothing keeps the key.
    let out = ews(
        &app,
        &update_body(
            "AlwaysOverwrite",
            "pi-rw-1",
            None,
            &set_field("message:IsRead", "Message", "<t:IsRead>true</t:IsRead>"),
        ),
    )
    .await;
    assert_eq!(item_key(&out, "pi-rw-1"), after);
}

/// The guarded category path: observe, then NeverOverwrite with the
/// observed key. A stale key is a conflict, a missing one is refused,
/// and an A to B to A edit still moves the key.
#[tokio::test]
async fn category_writes_are_guarded_by_the_change_key() {
    let (_, app) = writes_app();
    let observed = ews(&app, &get_item_body("pi-rw-1")).await;
    assert!(
        observed.contains("<t:Categories><t:String>Blue &amp; Green</t:String></t:Categories>"),
        "{observed}"
    );
    let k0 = item_key(&observed, "pi-rw-1");
    let set_cats = |values: &[&str]| {
        let strings: String = values
            .iter()
            .map(|v| format!("<t:String>{v}</t:String>"))
            .collect();
        set_field(
            "item:Categories",
            "Item",
            &format!("<t:Categories>{strings}</t:Categories>"),
        )
    };

    let out = ews(
        &app,
        &update_body(
            "NeverOverwrite",
            "pi-rw-1",
            Some(&k0),
            &set_cats(&["Blue &amp; Green", " R&amp;D "]),
        ),
    )
    .await;
    assert_eq!(code(&out), "NoError", "{out}");
    let k1 = item_key(&out, "pi-rw-1");
    let read = ews(&app, &get_item_body("pi-rw-1")).await;
    assert!(
        read.contains("<t:String>Blue &amp; Green</t:String><t:String> R&amp;D </t:String>"),
        "category text is decoded once and kept untrimmed: {read}"
    );

    // The stale key k0 no longer applies.
    let out = ews(
        &app,
        &update_body("NeverOverwrite", "pi-rw-1", Some(&k0), &set_cats(&["Red"])),
    )
    .await;
    assert_eq!(code(&out), "ErrorIrresolvableConflict", "{out}");
    assert!(out.contains("<m:Items/>"), "{out}");

    // No key at all on the guarded path.
    let out = ews(
        &app,
        &update_body("NeverOverwrite", "pi-rw-1", None, &set_cats(&["Red"])),
    )
    .await;
    assert_eq!(
        code(&out),
        "ErrorChangeKeyRequiredForWriteOperations",
        "{out}"
    );

    // Remove the categories, then put the original value back: the
    // content is what it was at k0, the key is not.
    let out = ews(
        &app,
        &update_body(
            "NeverOverwrite",
            "pi-rw-1",
            Some(&k1),
            "<t:DeleteItemField><t:FieldURI FieldURI=\"item:Categories\"/></t:DeleteItemField>",
        ),
    )
    .await;
    let k2 = item_key(&out, "pi-rw-1");
    assert!(
        !ews(&app, &get_item_body("pi-rw-1"))
            .await
            .contains("<t:Categories>")
    );
    let out = ews(
        &app,
        &update_body(
            "NeverOverwrite",
            "pi-rw-1",
            Some(&k2),
            &set_cats(&["Blue &amp; Green"]),
        ),
    )
    .await;
    let k3 = item_key(&out, "pi-rw-1");
    assert_ne!(k3, k0, "an A to B to A edit must not revive the old key");
    let out = ews(
        &app,
        &update_body("NeverOverwrite", "pi-rw-1", Some(&k0), &set_cats(&["Red"])),
    )
    .await;
    assert_eq!(code(&out), "ErrorIrresolvableConflict", "{out}");
}

#[tokio::test]
async fn unknown_update_actions_refuse_only_their_item_change() {
    let (_, app) = writes_app();
    let before = ews(&app, &get_item_body("pi-rw-1")).await;
    let read = set_field("message:IsRead", "Message", "<t:IsRead>true</t:IsRead>");
    let unread = set_field("message:IsRead", "Message", "<t:IsRead>false</t:IsRead>");
    let body = format!(
        r#"<m:UpdateItem><m:ItemChanges>
        <t:ItemChange><t:ItemId Id="pi-rw-1"/><t:Updates>{read}<t:Unknown/></t:Updates></t:ItemChange>
        <t:ItemChange><t:ItemId Id="a&amp;b"/><t:Updates>{unread}</t:Updates></t:ItemChange>
        <t:ItemChange><t:ItemId Id="pi-rw-1"/><t:Updates><t:Other>{read}</t:Other></t:Updates></t:ItemChange>
    </m:ItemChanges></m:UpdateItem>"#
    );
    let response = ews(&app, &body).await;
    assert_eq!(
        response_codes(&response).collect::<Vec<_>>(),
        [
            "ErrorInvalidPropertySet",
            "NoError",
            "ErrorInvalidPropertySet"
        ],
        "{response}"
    );
    assert_eq!(ews(&app, &get_item_body("pi-rw-1")).await, before);
    let changed = ews(&app, &get_item_body("a&amp;b")).await;
    assert!(changed.contains("<t:IsRead>false</t:IsRead>"), "{changed}");
}

#[tokio::test]
async fn update_item_requires_one_nonempty_item_changes() {
    let (_, app) = writes_app();
    let before = ews(&app, &get_item_body("pi-rw-1")).await;
    let read = set_field("message:IsRead", "Message", "<t:IsRead>true</t:IsRead>");
    let update = update_body("AlwaysOverwrite", "pi-rw-1", None, &read);
    for body in [
        "<m:UpdateItem/>".to_string(),
        "<m:UpdateItem><m:ItemChanges/></m:UpdateItem>".to_string(),
        update.replace("</m:ItemChanges>", "</m:ItemChanges><m:ItemChanges/>"),
    ] {
        let response = ews(&app, &body).await;
        assert_eq!(code(&response), "ErrorInvalidRequest", "{response}");
    }
    assert_eq!(ews(&app, &get_item_body("pi-rw-1")).await, before);
}

/// Each refusal is its own code, and none changes the item.
#[tokio::test]
async fn writes_enforce_rights_scope_and_shape() {
    let (handle, app) = writes_app();
    let snapshot = || handle.read().unwrap().public_items.clone();
    let start = snapshot();
    let read_true = set_field("message:IsRead", "Message", "<t:IsRead>true</t:IsRead>");

    // Read-only folder: Modify / Delete not held.
    let out = ews(
        &app,
        &update_body("AlwaysOverwrite", "pubitem-5", None, &read_true),
    )
    .await;
    assert_eq!(code(&out), "ErrorAccessDenied", "{out}");
    let out = ews(&app, &delete_body("pubitem-5")).await;
    assert_eq!(code(&out), "ErrorAccessDenied", "{out}");
    // Move needs Delete on the source...
    let out = ews(&app, &move_body("pubitem-5", "pf-rw")).await;
    assert_eq!(code(&out), "ErrorAccessDenied", "{out}");
    // ...and CreateContents on the destination.
    let out = ews(&app, &move_body("pi-rw-1", "pf-nodrop")).await;
    assert_eq!(code(&out), "ErrorAccessDenied", "{out}");

    // Non-mail items are outside the write scope, even with every right.
    let out = ews(
        &app,
        &update_body("AlwaysOverwrite", "pi-cal-1", None, &read_true),
    )
    .await;
    assert_eq!(code(&out), "ErrorInvalidOperation", "{out}");
    // A move that would re-class the item.
    let out = ews(&app, &move_body("pi-rw-1", "pf-cal")).await;
    assert_eq!(code(&out), "ErrorMoveCopyFailed", "{out}");
    // A destination that is not a public folder.
    let out = ews(&app, &move_body("pi-rw-1", "inbox")).await;
    assert_eq!(code(&out), "ErrorFolderNotFound", "{out}");

    // Shapes outside the supported write set are refused whole.
    for updates in [
        "<t:AppendToItemField><t:FieldURI FieldURI=\"item:Categories\"/></t:AppendToItemField>"
            .to_string(),
        "<t:DeleteItemField><t:FieldURI FieldURI=\"message:IsRead\"/></t:DeleteItemField>"
            .to_string(),
        set_field("item:Flag", "Item", "<t:Flag/>"),
        set_field("item:Subject", "Item", "<t:Subject>x</t:Subject>"),
        format!("{read_true}<t:DeleteItemField/>"),
        format!("<t:Unknown></t:Unknown>{read_true}"),
        read_true.replace("t:SetItemField", "m:SetItemField"),
        set_field(
            "item:Categories",
            "Item",
            "<t:Categories>unwrapped</t:Categories>",
        ),
    ] {
        let out = ews(
            &app,
            &update_body("AlwaysOverwrite", "pi-rw-1", None, &updates),
        )
        .await;
        assert_eq!(code(&out), "ErrorInvalidPropertySet", "{updates}: {out}");
    }

    // Unknown ids.
    let out = ews(
        &app,
        &update_body("AlwaysOverwrite", "ghost", None, &read_true),
    )
    .await;
    assert_eq!(code(&out), "ErrorItemNotFound", "{out}");
    let out = ews(&app, &delete_body("ghost")).await;
    assert_eq!(code(&out), "ErrorItemNotFound", "{out}");
    assert!(
        !out.contains("<m:Items"),
        "DeleteItem carries no Items: {out}"
    );

    assert_eq!(snapshot(), start);
}

/// An authored id holding `&` round-trips through every operation, and a
/// delete removes the item from every read path while its id stays
/// reserved.
#[tokio::test]
async fn delete_item_retires_and_escaped_ids_resolve() {
    let (handle, app) = writes_app();
    let read = ews(&app, &get_item_body("a&amp;b")).await;
    assert!(
        read.contains("<t:FlagStatus>Flagged</t:FlagStatus>"),
        "{read}"
    );

    let out = ews(&app, &delete_body("a&amp;b")).await;
    assert_eq!(code(&out), "NoError", "{out}");
    assert!(!out.contains("<m:Items"), "{out}");
    let read = ews(&app, &get_item_body("a&amp;b")).await;
    assert_eq!(code(&read), "ErrorItemNotFound", "{read}");
    let out = ews(&app, &delete_body("a&amp;b")).await;
    assert_eq!(code(&out), "ErrorItemNotFound", "{out}");
    let fixture = handle.read().unwrap();
    assert!(
        fixture
            .public_items
            .iter()
            .any(|i| i.id == "a&b" && i.retired)
    );
}

/// A move mints a never-issued id (skipping the authored `pubitem-5`),
/// returns it, carries the item and its attachment to the destination,
/// and retires the source id for good. A same-folder move keeps the id.
#[tokio::test]
async fn move_item_mints_a_fresh_id_and_never_reissues() {
    let (handle, app) = writes_app();
    let out = ews(&app, &move_body("pi-rw-1", "pf-rw2")).await;
    assert_eq!(code(&out), "NoError", "{out}");
    assert!(
        out.contains("<m:Items><t:Message><t:ItemId Id=\"pubitem-6\""),
        "{out}"
    );

    assert_eq!(
        code(&ews(&app, &get_item_body("pi-rw-1")).await),
        "ErrorItemNotFound"
    );
    let (moved_id, key) = change_keys(&out).into_iter().next().unwrap();
    let page = ews(&app, &indexed_public_find("pf-rw2", 0, "", "")).await;
    assert_eq!(item_key(&page, &moved_id), key);
    let read = ews(&app, &get_item_body(&moved_id)).await;
    assert_eq!(item_key(&read, &moved_id), key);
    assert!(read.contains("<t:ParentFolderId Id=\"pf-rw2\""), "{read}");
    assert!(
        read.contains("<t:Subject>Quarterly numbers</t:Subject>"),
        "{read}"
    );
    let att = ews(
        &app,
        "<m:GetAttachment><m:AttachmentIds><t:AttachmentId Id=\"att-rw-1\"/></m:AttachmentIds></m:GetAttachment>",
    )
    .await;
    assert_eq!(code(&att), "NoError", "{att}");

    // Back again: a third id, never the first.
    let out = ews(&app, &move_body(&moved_id, "pf-rw")).await;
    assert!(out.contains("<t:ItemId Id=\"pubitem-7\""), "{out}");
    // Same folder: no mint, same id.
    let out = ews(&app, &move_body("pubitem-7", "pf-rw")).await;
    assert!(out.contains("<t:ItemId Id=\"pubitem-7\""), "{out}");

    // Without ReturnNewItemIds the reply names no replacement.
    let out = ews(
        &app,
        "<m:MoveItem><m:ToFolderId><t:FolderId Id=\"pf-rw2\"/></m:ToFolderId><m:ItemIds>\
<t:ItemId Id=\"pubitem-7\"/></m:ItemIds></m:MoveItem>",
    )
    .await;
    assert_eq!(code(&out), "NoError", "{out}");
    assert!(out.contains("<m:Items/>"), "{out}");

    // Deleting the last live owner of the attachment invalidates it.
    let live: Vec<String> = handle
        .read()
        .unwrap()
        .public_items
        .iter()
        .filter(|i| !i.retired)
        .map(|i| i.id.clone())
        .collect();
    let moved = live
        .iter()
        .find(|id| id.starts_with("pubitem-") && *id != "pubitem-5")
        .unwrap();
    assert_eq!(code(&ews(&app, &delete_body(moved)).await), "NoError");
    let att = ews(
        &app,
        "<m:GetAttachment><m:AttachmentIds><t:AttachmentId Id=\"att-rw-1\"/></m:AttachmentIds></m:GetAttachment>",
    )
    .await;
    assert_eq!(code(&att), "ErrorInvalidAttachmentId", "{att}");
}

#[test]
fn public_calendar_and_contact_builders_match_toml() {
    let load = |path| {
        let mut fixture = saehrimnir::fixture::load(std::path::Path::new(path)).unwrap();
        fixture.identity = saehrimnir::fixture::FixtureIdentity::default();
        fixture
    };
    assert_eq!(
        load("fixtures/ews-public-pim.toml"),
        load("fixtures/ews-public-pim.lua")
    );
}

async fn public_pim_request(app: &saehrimnir::web::Router, body: &str) -> String {
    let (status, response) = post(app.clone(), "/EWS/Exchange.asmx", &envelope(body)).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    response
}

#[tokio::test]
async fn public_calendar_view_slices_instances_and_hydrates_in_request_order() {
    let app = graph_mounted_router(handle_for("fixtures/ews-public-pim.toml"));
    let view = |start, end, cap| {
        format!(
            r#"<m:FindItem Traversal="Shallow"><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape>
<t:AdditionalProperties><t:FieldURI FieldURI="item:ItemClass"/><t:FieldURI FieldURI="calendar:CalendarItemType"/></t:AdditionalProperties></m:ItemShape>
<m:CalendarView StartDate="{start}" EndDate="{end}" MaxEntriesReturned="{cap}"/>
<m:ParentFolderIds><t:FolderId Id="calendar"/></m:ParentFolderIds></m:FindItem>"#
        )
    };
    let page = public_pim_request(
        &app,
        &view("2026-06-01T09:30:00Z", "2026-06-03T00:00:00Z", 1),
    )
    .await;
    assert!(
        page.contains(r#"TotalItemsInView="3" IncludesLastItemInRange="false""#),
        "{page}"
    );
    assert!(page.contains(r#"Id="occ&amp;1""#), "{page}");
    assert!(
        page.contains("<t:ItemClass>IPM.Appointment.Team</t:ItemClass>"),
        "{page}"
    );
    assert!(
        page.contains("<t:CalendarItemType>Occurrence</t:CalendarItemType>"),
        "{page}"
    );
    assert!(!page.contains("<t:Subject>"), "{page}");

    let first_end = public_pim_request(
        &app,
        &view("2026-06-01T10:00:00Z", "2026-06-02T04:00:00Z", 10),
    )
    .await;
    assert!(
        first_end.contains(r#"TotalItemsInView="0" IncludesLastItemInRange="true""#),
        "{first_end}"
    );

    let rows = public_pim_request(
        &app,
        r#"<m:GetItem><m:ItemShape><t:BaseShape>AllProperties</t:BaseShape></m:ItemShape>
<m:ItemIds><t:ItemId Id="exc"/><t:RecurringMasterItemId OccurrenceId="occ&amp;1"/>
<t:RecurringMasterItemId OccurrenceId="master"/><t:ItemId Id="all-day"/></m:ItemIds></m:GetItem>"#,
    )
    .await;
    let exception = rows.find(r#"Id="exc""#).unwrap();
    let master = rows.find(r#"Id="master""#).unwrap();
    let missing = rows.find("ErrorItemNotFound").unwrap();
    let all_day = rows.find(r#"Id="all-day""#).unwrap();
    assert!(
        exception < master && master < missing && missing < all_day,
        "{rows}"
    );
    assert!(
        rows.contains("<t:OriginalStart>2026-06-02T09:00:00Z</t:OriginalStart>"),
        "{rows}"
    );
    assert!(
        rows.contains("<t:NumberOfOccurrences>2</t:NumberOfOccurrences>"),
        "{rows}"
    );
    assert!(
        rows.contains("<t:Start>2026-06-02T04:00:00Z</t:Start>"),
        "{rows}"
    );
    assert!(
        rows.contains(r#"<t:StartTimeZone Id="America/New_York"/>"#),
        "{rows}"
    );
}

fn indexed_public_find(folder: &str, offset: u32, fields: &str, restriction: &str) -> String {
    format!(
        r#"<m:FindItem Traversal="Shallow"><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape>
<t:AdditionalProperties><t:FieldURI FieldURI="item:ItemClass"/>{fields}</t:AdditionalProperties></m:ItemShape>
<m:IndexedPageItemView MaxEntriesReturned="1" Offset="{offset}" BasePoint="Beginning"/>
{restriction}<m:ParentFolderIds><t:FolderId Id="{folder}"/></m:ParentFolderIds></m:FindItem>"#
    )
}

#[tokio::test]
async fn public_item_search_filters_before_paging_and_projects_contact_fields() {
    let app = ews::router(ews::AppState::for_test(handle_for(
        "fixtures/ews-public-pim.toml",
    )));
    let contact_fields = r#"<t:FieldURI FieldURI="contacts:DisplayName"/><t:FieldURI FieldURI="contacts:EmailAddresses"/>
<t:FieldURI FieldURI="contacts:PhoneNumbers"/><t:FieldURI FieldURI="contacts:PhysicalAddresses"/>"#;
    let query = r#"<m:Restriction><t:Or>
<t:Contains ContainmentMode="Substring" ContainmentComparison="IgnoreCase"><t:FieldURI FieldURI="contacts:DisplayName"/><t:Constant Value="ADA &amp; G"/></t:Contains>
<t:Contains ContainmentMode="Substring" ContainmentComparison="IgnoreCase"><t:IndexedFieldURI FieldURI="contacts:EmailAddress" FieldIndex="EmailAddress1"/><t:Constant Value="GRACE@"/></t:Contains>
</t:Or></m:Restriction>"#;
    let first = public_pim_request(
        &app,
        &indexed_public_find("contacts", 0, contact_fields, query),
    )
    .await;
    assert!(
        first.contains(
            r#"TotalItemsInView="2" IncludesLastItemInRange="false" IndexedPagingOffset="1""#
        ),
        "{first}"
    );
    assert!(
        first.contains("<t:DisplayName>Ada &amp; Grace</t:DisplayName>"),
        "{first}"
    );
    assert!(
        first.contains(r#"Key="EmailAddress1" RoutingType="EX""#),
        "{first}"
    );
    assert!(
        first.contains("<t:Street>First &amp; Main</t:Street>"),
        "{first}"
    );
    assert!(first.contains(r#"Key="BusinessPhone""#), "{first}");
    assert!(!first.contains("Call after 10."), "{first}");
    let next = public_pim_request(
        &app,
        &indexed_public_find("contacts", 1, contact_fields, query),
    )
    .await;
    assert!(
        next.contains(r#"TotalItemsInView="2" IncludesLastItemInRange="true""#),
        "{next}"
    );
    assert!(next.contains(r#"Id="grace""#), "{next}");
    assert!(!next.contains("IndexedPagingOffset"), "{next}");
    let list = public_pim_request(
        &app,
        &indexed_public_find("contacts", 2, contact_fields, ""),
    )
    .await;
    assert!(
        list.contains("<t:ItemClass>IPM.DistList</t:ItemClass>"),
        "{list}"
    );
    assert!(list.contains("<t:DistributionList>"), "{list}");

    let get = public_pim_request(&app, r#"<m:GetItem><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape>
<t:AdditionalProperties><t:FieldURI FieldURI="item:Body"/><t:FieldURI FieldURI="item:ItemClass"/></t:AdditionalProperties>
</m:ItemShape><m:ItemIds><t:ItemId Id="ada"/></m:ItemIds></m:GetItem>"#).await;
    assert!(
        get.contains(r#"<t:Body BodyType="Text">Call after 10.</t:Body>"#),
        "{get}"
    );
    assert!(!get.contains("<t:EmailAddresses>"), "{get}");

    let search = r#"<m:Restriction><t:Contains ContainmentMode="Substring" ContainmentComparison="IgnoreCase">
<t:FieldURI FieldURI="calendar:Location"/><t:Constant Value="MEETING"/></t:Contains></m:Restriction>"#;
    let rows = public_pim_request(
        &app,
        &indexed_public_find(
            "calendar",
            0,
            r#"<t:FieldURI FieldURI="calendar:CalendarItemType"/>"#,
            search,
        ),
    )
    .await;
    assert!(
        rows.contains(r#"TotalItemsInView="1" IncludesLastItemInRange="true""#),
        "{rows}"
    );
    assert!(
        rows.contains("<t:CalendarItemType>RecurringMaster</t:CalendarItemType>"),
        "{rows}"
    );
}

#[tokio::test]
async fn public_mail_find_item_walks_timestamp_and_article_windows() {
    let app = ews::router(ews::AppState::for_test(handle_for(
        "fixtures/ews-public-walk.toml",
    )));
    let received = r#"<t:FieldURI FieldURI="item:DateTimeReceived"/>"#;
    let created = r#"<t:FieldURI FieldURI="item:DateTimeCreated"/>"#;
    let article = r#"<t:ExtendedFieldURI PropertyTag="0x0e23" PropertyType="Integer"/>"#;
    let exists = |uri: &str| format!("<t:Exists>{uri}</t:Exists>");
    let at_least = |uri: &str, value: &str| {
        format!(
            r#"<t:IsGreaterThanOrEqualTo>{uri}<t:FieldURIOrConstant><t:Constant Value="{value}"/></t:FieldURIOrConstant></t:IsGreaterThanOrEqualTo>"#
        )
    };
    let find = |offset, cap, restriction: &str, sort: &str| {
        format!(
            r#"<m:FindItem Traversal="Shallow"><m:ItemShape><t:BaseShape>Default</t:BaseShape>
<t:AdditionalProperties>{received}{created}{article}<t:FieldURI FieldURI="item:Preview"/>
<t:ExtendedFieldURI PropertyTag="0x1035" PropertyType="String"/></t:AdditionalProperties></m:ItemShape>
<m:IndexedPageItemView MaxEntriesReturned="{cap}" Offset="{offset}" BasePoint="Beginning"/>
<m:Restriction>{restriction}</m:Restriction>
<m:SortOrder><t:FieldOrder Order="Ascending">{sort}</t:FieldOrder></m:SortOrder>
<m:ParentFolderIds><t:FolderId Id="poll"/></m:ParentFolderIds></m:FindItem>"#
        )
    };
    let ids = |out: &str| {
        change_keys(out)
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>()
    };

    let received_since = format!(
        "<t:And>{}{}</t:And>",
        exists(received),
        at_least(received, "2026-03-01T11:00:01.5+01:00")
    );
    let first = ews(&app, &find(0, 2, &received_since, received)).await;
    assert_eq!(ids(&first), ["ten", "unnumbered"], "{first}");
    assert!(
        first.contains(
            r#"TotalItemsInView="3" IncludesLastItemInRange="false" IndexedPagingOffset="2""#
        ),
        "{first}"
    );
    let last = ews(&app, &find(2, 2, &received_since, received)).await;
    assert_eq!(ids(&last), ["edge"], "{last}");
    assert!(
        last.contains(r#"TotalItemsInView="3" IncludesLastItemInRange="true""#),
        "{last}"
    );
    assert!(!last.contains("IndexedPagingOffset"), "{last}");
    let beyond = ews(&app, &find(5, 2, &received_since, received)).await;
    assert!(ids(&beyond).is_empty(), "{beyond}");
    assert!(
        beyond.contains(r#"TotalItemsInView="3" IncludesLastItemInRange="true""#),
        "{beyond}"
    );

    let created_since = format!(
        "<t:And><t:Not>{}</t:Not>{}{}</t:And>",
        exists(received),
        exists(created),
        at_least(created, "2026-03-01T10:00:02Z")
    );
    let creation_page = ews(&app, &find(0, 1, &created_since, created)).await;
    assert_eq!(ids(&creation_page), ["created"], "{creation_page}");
    let hydrated = ews(&app, &get_item_body("created")).await;
    for out in [&creation_page, &hydrated] {
        assert!(
            out.contains("<t:DateTimeCreated>2026-03-01T10:00:02Z</t:DateTimeCreated>"),
            "{out}"
        );
        assert!(!out.contains("<t:DateTimeReceived>"), "{out}");
    }

    let window = format!(
        "{}{}<t:Not>{}</t:Not>",
        exists(received),
        at_least(received, "2026-03-01T10:00:01Z"),
        at_least(received, "2026-03-01T10:00:03Z")
    );
    let numbered = format!("<t:And>{window}{}</t:And>", exists(article));
    let numbered_first = ews(&app, &find(0, 1, &numbered, article)).await;
    assert_eq!(ids(&numbered_first), ["two"], "{numbered_first}");
    assert!(numbered_first.contains(r#"<t:ExtendedProperty><t:ExtendedFieldURI PropertyTag="0x0E23" PropertyType="Integer"/><t:Value>2</t:Value></t:ExtendedProperty>"#),
        "{numbered_first}");
    assert!(
        numbered_first.contains(
            r#"TotalItemsInView="2" IncludesLastItemInRange="false" IndexedPagingOffset="1""#
        ),
        "{numbered_first}"
    );
    let after = format!(
        "<t:And>{window}{}{}</t:And>",
        exists(article),
        at_least(article, "10")
    );
    let numbered_last = ews(&app, &find(0, 1, &after, article)).await;
    assert_eq!(ids(&numbered_last), ["ten"], "{numbered_last}");
    assert!(
        numbered_last.contains(r#"TotalItemsInView="1" IncludesLastItemInRange="true""#),
        "{numbered_last}"
    );
    let unnumbered = format!("<t:And>{window}<t:Not>{}</t:Not></t:And>", exists(article));
    let unnumbered_page = ews(&app, &find(0, 1, &unnumbered, received)).await;
    assert_eq!(ids(&unnumbered_page), ["unnumbered"], "{unnumbered_page}");
    assert!(
        !unnumbered_page.contains("ExtendedProperty"),
        "{unnumbered_page}"
    );

    // A missing value compares false, so negating the upper bound without
    // an Exists guard keeps the creation-only item and sorts it last.
    let before = format!(
        "<t:Not>{}</t:Not>",
        at_least(received, "2026-03-01T10:00:03Z")
    );
    let before_page = ews(&app, &find(0, 5, &before, received)).await;
    assert_eq!(
        ids(&before_page),
        ["two", "ten", "unnumbered", "created"],
        "{before_page}"
    );

    let id_only = find(0, 1, &created_since, created).replace("Default", "IdOnly");
    let selected = ews(&app, &id_only).await;
    assert_eq!(ids(&selected), ["created"], "{selected}");
    assert!(selected.contains("<t:DateTimeCreated>"), "{selected}");
    assert!(selected.contains("<t:Value>20</t:Value>"), "{selected}");
    assert!(!selected.contains("<t:Subject>"), "{selected}");

    for request in [
        find(0, 0, &received_since, received),
        find(0, 1, "<t:And/>", received),
        find(0, 1, &at_least(received, "2026-03-01T10:00:02"), received),
        find(0, 1, &received_since, created).replace("Ascending", "Descending"),
    ] {
        assert_eq!(
            code(&ews(&app, &request).await),
            "ErrorInvalidRequest",
            "{request}"
        );
    }
}

#[test]
fn public_mail_walk_builders_match_toml() {
    let load = |path| {
        let mut fixture = saehrimnir::fixture::load(std::path::Path::new(path)).unwrap();
        fixture.identity = saehrimnir::fixture::FixtureIdentity::default();
        fixture
    };
    assert_eq!(
        load("fixtures/ews-public-walk.toml"),
        load("fixtures/ews-public-walk.lua")
    );
}

#[tokio::test]
async fn partial_update_item_skips_only_unknown_types_actions_alongside_valid_edits() {
    let read = set_field("message:IsRead", "Message", "<t:IsRead>true</t:IsRead>");
    let append = r#"<t:AppendToItemField><t:FieldURI FieldURI="item:Categories"/>
        <t:Item><t:Categories><t:String>Lost</t:String></t:Categories></t:Item></t:AppendToItemField>"#;
    for enabled in [false, true] {
        let mut fixture =
            saehrimnir::fixture::load(std::path::Path::new("fixtures/ews-public-writes.toml"))
                .unwrap();
        fixture.quirks.ews.partial_update_item = enabled;
        let app = ews::router(ews::AppState::for_test(SharedHandles::for_test(fixture)));
        let before = ews(&app, &get_item_body("pi-rw-1")).await;
        let key = item_key(&before, "pi-rw-1");
        for edits in [
            append.to_string(),
            format!("<t:Unknown>{read}</t:Unknown>"),
            format!("{read}<m:Unknown/>"),
            format!("{read}<t:DeleteItemField/>"),
            format!(
                "{read}{}",
                set_field("message:IsRead", "Message", "<t:IsRead>maybe</t:IsRead>")
            ),
        ] {
            let out = ews(
                &app,
                &update_body("AlwaysOverwrite", "pi-rw-1", None, &edits),
            )
            .await;
            assert_eq!(code(&out), "ErrorInvalidPropertySet", "{edits}");
        }
        let mixed = format!("{append}{read}");
        if enabled {
            for (id, expected) in [
                ("pi-rw-1", "ErrorIrresolvableConflict"),
                ("pubitem-5", "ErrorAccessDenied"),
                ("pi-cal-1", "ErrorInvalidOperation"),
            ] {
                let out = ews(
                    &app,
                    &update_body("NeverOverwrite", id, Some("stale"), &mixed),
                )
                .await;
                assert_eq!(code(&out), expected, "{out}");
            }
        }
        assert_eq!(ews(&app, &get_item_body("pi-rw-1")).await, before);
        let out = ews(
            &app,
            &update_body("NeverOverwrite", "pi-rw-1", Some(&key), &mixed),
        )
        .await;
        let after = ews(&app, &get_item_body("pi-rw-1")).await;
        if enabled {
            assert_eq!(code(&out), "NoError");
            assert_ne!(item_key(&after, "pi-rw-1"), key);
            assert!(after.contains("<t:IsRead>true</t:IsRead>"));
            assert!(after.contains("<t:String>Blue &amp; Green</t:String>"));
            assert!(!after.contains("Lost"));
        } else {
            assert_eq!(code(&out), "ErrorInvalidPropertySet");
            assert_eq!(after, before);
        }
    }
}
