//! How `[providers.<name>]` entries combine with the built-in ACP presets.

use super::*;
use crate::acp::AcpBilling;

/// An entry with its own `command` replaces the preset entirely, arguments
/// included.
#[test]
fn an_entry_with_a_command_replaces_the_preset_args_included() {
    let fc: FileConfig = toml::from_str(
        r#"
[providers.claude-acp]
kind = "acp"
command = "/opt/claude-acp"
args = ["--profile=work"]
billing = "metered"
"#,
    )
    .unwrap();
    assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
    let mut cfg = AgentConfig::default();
    cfg.apply_file(fc);

    let resolved = cfg.resolve_provider("claude-acp").expect("resolves");
    assert_eq!(resolved.kind, ResolvedProviderKind::Custom);
    let listed = cfg.acp_server_specs_in_path(None);
    assert_eq!(listed.len(), 1, "{listed:?}");
    for spec in [resolved.acp.as_ref().expect("ACP spec"), &listed[0]] {
        assert_eq!(spec.command, "/opt/claude-acp");
        assert_eq!(spec.args, ["--profile=work"]);
        assert_eq!(spec.billing, AcpBilling::Metered);
        assert!(spec.billing_configured);
    }
}
