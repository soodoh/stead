//! Running a test again with a Harness's variables in the environment.

/// Runs `test_name` in a child copy of this test binary with ambient `CLAUDE_CONFIG_DIR` and
/// `PI_CODING_AGENT_DIR` set, returning `true` when already inside that child.
pub fn in_ambient_harness_env(test_name: &str) -> bool {
    const SENTINEL: &str = "STEAD_TEST_AMBIENT_HARNESS_ENV";
    if std::env::var_os(SENTINEL).is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--nocapture"])
        .env(SENTINEL, "1")
        .env("CLAUDE_CONFIG_DIR", "/ambient/claude")
        .env("PI_CODING_AGENT_DIR", "/ambient/pi")
        .output()
        .expect("re-exec test with ambient harness env vars");
    assert!(
        output.status.success(),
        "ambient-env child for {test_name} failed ({}):\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    false
}
