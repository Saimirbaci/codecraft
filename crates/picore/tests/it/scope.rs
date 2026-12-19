use codecraft_picore::scope::{GateEntry, GateMode, GateScope, Policy};
use serde_json::json;

#[test]
fn auto_mode_never_blocks() {
    let mut s = GateScope::review_everything();
    s.mode = GateMode::Auto;
    for kind in codecraft_picore::scope::ACTION_KINDS {
        assert_eq!(s.policy_for(kind, Some("bash")), Policy::Auto, "{kind}");
    }
}

#[test]
fn review_everything_blocks_every_kind() {
    let s = GateScope::review_everything();
    for kind in codecraft_picore::scope::ACTION_KINDS {
        assert_eq!(s.policy_for(kind, Some("bash")), Policy::Block, "{kind}");
    }
}

#[test]
fn review_tools_lets_llm_calls_through_but_blocks_tools_and_children() {
    let s = GateScope::review_tools();
    assert_eq!(s.policy_for("llm_call", None), Policy::Auto);
    assert_eq!(s.policy_for("compaction", None), Policy::Auto);
    assert_eq!(s.policy_for("tool_call", Some("read")), Policy::Block);
    assert_eq!(s.policy_for("child_spawn", Some("spawn")), Policy::Block);
}

#[test]
fn exact_tool_rule_beats_the_longest_prefix_which_beats_the_default() {
    let mut s = GateScope::review_everything();
    s.default_tool_policy = Policy::Auto;
    s.set_tool_rule("mcp__*", Policy::Block);
    s.set_tool_rule("mcp__linear__*", Policy::Auto);
    s.set_tool_rule("mcp__linear__delete", Policy::Block);
    assert_eq!(s.policy_for("tool_call", Some("mcp__github__push")), Policy::Block);
    assert_eq!(s.policy_for("tool_call", Some("mcp__linear__list")), Policy::Auto);
    assert_eq!(s.policy_for("tool_call", Some("mcp__linear__delete")), Policy::Block);
    assert_eq!(s.policy_for("tool_call", Some("read")), Policy::Auto);
    assert_eq!(s.policy_for("tool_call", None), Policy::Auto);
    assert!(s.remove_tool_rule("mcp__linear__delete"));
    assert!(!s.remove_tool_rule("mcp__linear__delete"));
    assert_eq!(s.policy_for("tool_call", Some("mcp__linear__delete")), Policy::Auto);
}

#[test]
fn setting_tool_call_kind_changes_the_default_and_keeps_rules() {
    let mut s = GateScope::review_everything();
    s.set_tool_rule("bash", Policy::Block);
    s.set_kind("tool_call", Policy::Auto);
    assert_eq!(s.kind_policy("tool_call"), Policy::Auto);
    assert_eq!(s.policy_for("tool_call", Some("read")), Policy::Auto);
    assert_eq!(s.policy_for("tool_call", Some("bash")), Policy::Block);
    assert_eq!(s.tool_rules(), vec![("bash".to_string(), Policy::Block)]);
}

#[test]
fn serializes_in_pi_core_wire_shape() {
    let mut s = GateScope::review_everything();
    s.set_kind("llm_call", Policy::Auto);
    s.set_tool_rule("list", Policy::Auto);
    let v = serde_json::to_value(&s).unwrap();
    assert_eq!(
        v,
        json!({"mode":"manual","gate":{"llm_call":"auto","tool_call":{"list":"auto"}},"capture_full_context":true,
               "default_tool_policy":"block","default_action_policy":"block"})
    );
    // What the daemon sends back in a snapshot parses into the same scope.
    let back: GateScope = serde_json::from_value(v).unwrap();
    assert_eq!(back, s);
    assert!(matches!(back.gate.get("tool_call"), Some(GateEntry::PerTool(_))));
}

#[test]
fn missing_fields_take_pi_core_defaults() {
    let s: GateScope = serde_json::from_value(json!({})).unwrap();
    assert_eq!(s.mode, GateMode::Auto);
    assert!(s.capture_full_context);
    assert_eq!(s.default_tool_policy, Policy::Auto);
}
