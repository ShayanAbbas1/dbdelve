// Cargo builds the actual application for integration tests. The GPUI
// fixture in workspace::e2e launches it from the same target directory.
#[cfg(windows)]
#[test]
fn windows_mcp_has_a_real_executable() {
    assert!(std::path::Path::new(env!("CARGO_BIN_EXE_dbdelve")).is_file());
}
