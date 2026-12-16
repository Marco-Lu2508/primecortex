use crate::audit::audit_text;
use crate::format::validate_skill_name;
use crate::registry::scan_skill_for_secrets;

#[test]
fn audited_sites_survive_multibyte_text() {
    let text = "ä♣😀 http://1.2.3.4/x bearer ä♣😀 token password = ä♣😀すぎ 中";
    let _ = scan_skill_for_secrets(text);
    let _ = audit_text("SKILL.md", text);
    assert!(validate_skill_name("Com1").is_err());
    assert!(validate_skill_name("ä♣😀").is_err());
    assert!(validate_skill_name("fine-name").is_ok());
}
