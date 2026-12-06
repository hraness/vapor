//! Probe the installed helper protocol with a real interpreted, scoped TypeScript lens.
use serde_json::{Value, json};
use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn a_batch_preserves_row_identity_and_enforces_each_slot_grant() {
    let source = r##"export default definePlugin({id:"demo/lens", slots:{
        "session.row.badges":{mode:"replace",render(task){return {kind:"badge_pill",label:task.id,accent_hex:"#ffffff"}}},
        "session.row.title":{mode:"replace",render(){return {kind:"badge_pill",label:"hidden",accent_hex:"#ffffff"}}},
        "composer.chips":{mode:"replace",render(task){return {kind:"badge_pill",label:task.new_draft?"New":"Existing",accent_hex:"#ffffff"}}}
    }})"##;
    let permissions = json!({"ui_slots":["session.row.badges","composer.chips"]});
    let input = json!({"action":{"kind":"session_slots", "slots":["session.row.badges","session.row.title","composer.chips"],
        "rows":[["a",{"id":"a"}],["b",{"id":"b"}],["",{"new_draft":true}]]},
        "plugins":[{"plugin_id":"demo/lens","version":"1","signer_pubkey_hex":"","signature_hex":"",
            "permissions":permissions,"approved_permissions":permissions,"source_ts":source,"enabled":true,"installed_at_secs":0}]});
    let mut child = Command::new(env!("CARGO_BIN_EXE_vapor-plugin-host"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&input).unwrap())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rows: Value = serde_json::from_slice(&output.stdout).unwrap();
    for id in ["a", "b"] {
        assert_eq!(rows[id]["session.row.badges"]["label"], id);
        assert!(rows[id].get("session.row.title").is_none());
    }
    assert_eq!(rows[""]["composer.chips"]["label"], "New");
    assert!(rows[""].get("session.row.badges").is_none());
}
