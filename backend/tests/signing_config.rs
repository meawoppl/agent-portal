//! Boot through the real CLI with a clean environment and no reachable DB.
use std::process::Command;

#[test]
fn missing_production_signing_key_stops_boot_before_database_setup() {
    let directory = tempfile::tempdir().unwrap();
    let boot = |dev_mode: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_backend"));
        command.current_dir(directory.path()).env_clear();
        if dev_mode {
            command.arg("--dev-mode");
        }
        let output = command.output().unwrap();
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap()
    };
    assert!(boot(false).contains("set SESSION_SECRET or SESSION_SECRET_FILE"));
    // Only dev mode may proceed past signing configuration without a key.
    assert!(boot(true).contains("DATABASE_URL must be set"));
}
