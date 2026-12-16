//! C12 reflection-index tests (kept out of oversize `memory.rs`).

use crate::commands::memory::reflection_index_arg;

#[test]
fn junk_index_is_an_error_not_index_zero() {
    // C12 audit: `reflect show bogus` used to parse-fail into
    // index 0 and print the newest reflection as if asked.
    assert_eq!(reflection_index_arg(None), Ok(0));
    assert_eq!(reflection_index_arg(Some("2")), Ok(2));
    let err = reflection_index_arg(Some("bogus")).expect_err("junk index");
    assert!(err.contains("bogus"), "{err}");
    assert!(reflection_index_arg(Some("-1")).is_err());
}
