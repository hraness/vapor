//! Actual HTTP router, subprocess compiler, signed install and paired RPC allowlist.
use serde_json::{Value, json};
use vapor_core::RoutingPolicy;
use vapor_proto::PluginPermissions;
use vapor_store::{SignedPackage, generate_ed25519_keypair, sign_plugin_bundle};
use vapord::DaemonState;

mod support;
use support::rerun_in_installed_layout;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approved_plugin_page_is_discoverable_over_host_rpc_and_renders_on_demand() {
    if rerun_in_installed_layout(
        "approved_plugin_page_is_discoverable_over_host_rpc_and_renders_on_demand",
    ) {
        return;
    }
    let state = DaemonState::new(RoutingPolicy::default(), None, None);
    let db = state.vapor_store().unwrap();
    let app = vapord::http::router(state);
    let page = "/v1/ui/pages/schedule";
    let (key, public) = generate_ed25519_keypair().unwrap();
    let id = "example/planner";
    let source = r#"export default definePlugin({
        id:"example/planner",
        pages:{
            schedule:{title:"Schedule",render(ctx){return {kind:"badge_pill",label:Object.keys(ctx).sort().join(",")+":"+ctx.page_id,accent_hex:"00bb77"};}},
            broken:{title:"Broken",render(){return {kind:"unknown_node"};}}
        },
        slots:{"session.row.leading_visual":{mode:"replace",render(task){
            if (task.id === "invalid") return {kind:"unknown_node"};
            return {kind:"badge_pill",label:task.id,accent_hex:"00bb77"};
        }}}
    });"#;
    let install = |granted: bool, version: &str| {
        let permissions = PluginPermissions {
            ui_slots: if granted {
                vec![
                    "workspace.pages".into(),
                    "session.row.leading_visual".into(),
                ]
            } else {
                vec![]
            },
            ..Default::default()
        };
        let signature =
            sign_plugin_bundle(&key, id, version, source.as_bytes(), &permissions).unwrap();
        let raw = serde_json::to_vec(&SignedPackage {
            id: id.into(),
            version: version.into(),
            source: source.into(),
            signature,
            permissions,
        })
        .unwrap();
        db.install_signed_package(&raw, &public, true, 100).unwrap();
    };
    install(false, "1.0.0");
    let (status, catalog) = vapord::relay::execute_rpc(&app, "GET", "/v1/ui/pages", None).await;
    assert_eq!(status, 200, "{catalog}");
    assert!(
        !catalog
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "schedule")
    );
    assert_eq!(
        vapord::relay::execute_rpc(&app, "GET", page, None).await.0,
        404
    );
    for id in ["one", "invalid", "two"] {
        db.upsert_task(&serde_json::from_value(json!({
            "id":id, "prompt":"", "title":id, "provider":"claude", "cwd":"", "project":"",
            "rex_session":"", "state":"idle", "headline":"", "created_at_secs":1, "updated_at_secs":1
        })).unwrap()).unwrap();
    }
    let (status, prior) = vapord::relay::execute_rpc(
        &app,
        "POST",
        "/v1/ui/session-visuals",
        Some(json!(["invalid"])),
    )
    .await;
    assert_eq!(status, 200, "{prior}");
    assert_eq!(prior["invalid"]["child"], json!({"kind":"default_slot"}));
    install(true, "1.1.0");
    let (_, catalog) = vapord::relay::execute_rpc(&app, "GET", "/v1/ui/pages", None).await;
    assert!(
        catalog
            .as_array()
            .unwrap()
            .contains(&json!({"id":"schedule","title":"Schedule","plugin_id":"example/planner"}))
    );
    assert_eq!(
        vapord::relay::execute_rpc(&app, "GET", &format!("{page}?plugin_id=other"), None)
            .await
            .0,
        409
    );
    let pinned = format!("{page}?plugin_id=example%2Fplanner");
    let (status, node) = vapord::relay::execute_rpc(&app, "GET", &pinned, None).await;
    assert_eq!(status, 200, "{node}");
    assert_eq!(
        node,
        json!({"kind":"badge_pill", "label":"page_id:schedule", "accent_hex":"00bb77"})
    );
    let (status, _) = vapord::relay::execute_rpc(
        &app,
        "GET",
        "/v1/ui/pages/broken?plugin_id=example%2Fplanner",
        None,
    )
    .await;
    assert_eq!(status, 500);
    let (status, nodes) = vapord::relay::execute_rpc(
        &app,
        "POST",
        "/v1/ui/session-visuals",
        Some(json!(["two", "missing", "invalid", "one"])),
    )
    .await;
    assert_eq!(status, 200, "{nodes}");
    assert_eq!(
        nodes,
        json!({
            "two":{"kind":"badge_pill", "label":"two", "accent_hex":"00bb77"},
            "invalid":prior["invalid"],
            "one":{"kind":"badge_pill", "label":"one", "accent_hex":"00bb77"}
        })
    );
    assert_ne!(
        vapord::relay::execute_rpc(&app, "POST", page, Some(Value::Null))
            .await
            .0,
        200
    );
    assert_eq!(
        vapord::relay::execute_rpc(&app, "GET", "/v1/ui/pages?host_id=wrong", None)
            .await
            .0,
        404
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_pinned_and_locally_granted_forum_owner_receives_the_snapshot() {
    if rerun_in_installed_layout(
        "only_the_pinned_and_locally_granted_forum_owner_receives_the_snapshot",
    ) {
        return;
    }
    let state = DaemonState::new(RoutingPolicy::default(), None, None);
    let db = state.vapor_store().unwrap();
    db.forum_post(
        "synthetic",
        None,
        "fixture",
        "fixture",
        "host-only fixture",
        1,
    )
    .unwrap();
    let app = vapord::http::router(state);
    let (key, publisher) = generate_ed25519_keypair().unwrap();
    let id = format!("local/{publisher}-forum");
    let source = format!(
        r##"export default definePlugin({{id:"{id}",pages:{{forum:{{title:"Personal forum",render(s){{return {{kind:"badge_pill",label:s.posts?s.posts[0].body:"minimal",accent_hex:"#ffffff"}}}}}}}}}})"##
    );
    let grant = |read: bool, version: &str| {
        let permissions = PluginPermissions {
            ui_slots: vec!["workspace.pages".into()],
            facets_read: if read {
                vec!["@vapor/forum".into()]
            } else {
                vec![]
            },
            ..Default::default()
        };
        let bytes = serde_json::to_vec(&SignedPackage {
            id: id.clone(),
            version: version.into(),
            source: source.clone(),
            signature: sign_plugin_bundle(&key, &id, version, source.as_bytes(), &permissions)
                .unwrap(),
            permissions,
        })
        .unwrap();
        db.install_signed_package(&bytes, &publisher, true, 1)
            .unwrap();
    };
    let pinned = format!("/v1/ui/pages/forum?plugin_id=local%2F{publisher}-forum");
    grant(false, "1");
    assert_eq!(
        vapord::relay::execute_rpc(&app, "GET", &pinned, None)
            .await
            .0,
        409
    );
    grant(true, "2");
    let (status, node) = vapord::relay::execute_rpc(&app, "GET", &pinned, None).await;
    assert_eq!(status, 200, "{node}");
    assert_eq!(node["label"], "host-only fixture");
    let (_, unscoped) = vapord::relay::execute_rpc(&app, "GET", "/v1/ui/pages/forum", None).await;
    assert_eq!(unscoped["label"], "minimal");
}
