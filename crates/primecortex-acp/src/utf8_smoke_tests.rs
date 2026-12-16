#[test]
fn session_prefix_strip_is_boundary_safe() {
    let sid = "pc-session-550e8400-e29b-41d4-a716-446655440000";
    let tail = sid.strip_prefix("pc-session-").unwrap_or("");
    assert!(tail.parse::<uuid::Uuid>().is_ok());
    assert_eq!(sid.strip_prefix("pc-session-").unwrap_or(""), tail);
}
