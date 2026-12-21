//! Integration tests for the `magnetize` CLI surface: `--generate-secret`
//! prints exactly one 64-char lowercase hex secret with no config file in
//! sight, and `--version` reports the compiled package version.

use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_magnetize"))
}

#[test]
fn generate_secret_prints_one_hex_line_without_touching_config() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Point the config at a path that does not exist: neither flag may read
    // any configuration file.
    let mut cmd = bin();
    cmd.arg("--generate-secret")
        .current_dir(dir.path())
        .env("MAGNETIZE_CONFIG", dir.path().join("absent.toml"));
    let out = cmd.output().expect("spawn --generate-secret");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stderr, b"", "stderr must stay empty on success");
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "expected exactly one line, got {lines:?}");
    let secret = lines[0];
    assert_eq!(secret.len(), 64);
    assert!(
        secret
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
}

#[test]
fn generate_secret_differs_across_runs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let first = bin()
        .arg("--generate-secret")
        .current_dir(dir.path())
        .output()
        .expect("spawn first");
    let second = bin()
        .arg("--generate-secret")
        .current_dir(dir.path())
        .output()
        .expect("spawn second");
    assert!(first.status.success() && second.status.success());
    assert_ne!(first.stdout, second.stdout);
}

#[test]
fn version_flag_reports_the_package_version() {
    let out = bin().arg("--version").output().expect("spawn --version");
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    assert!(
        stdout.contains(env!("CARGO_PKG_VERSION")),
        "missing version in {stdout}"
    );
}
