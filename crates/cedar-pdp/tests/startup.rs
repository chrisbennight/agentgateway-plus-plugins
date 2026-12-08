//! Runs the built binary to check that bad policies stop startup with a clear message.

use std::path::{Path, PathBuf};
use std::process::Command;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn run(policies: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cedar-pdp"))
        .arg("--schema")
        .arg(fixtures().join("schema.cedarschema"))
        .arg("--policies")
        .arg(policies)
        .args(["--pdp-url", "https://pdp.example.com", "--check"])
        .env_remove("CEDAR_PDP_LISTEN")
        .env_remove("CEDAR_PDP_LOG_LEVEL")
        .output()
        .expect("binary runs")
}

#[test]
fn valid_policies_pass_the_check_and_print_the_version() {
    let output = run(&fixtures().join("policies"));
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).expect("UTF-8");
    assert!(stdout.trim().starts_with("sha256:"), "{stdout}");
}

#[test]
fn invalid_policy_stops_startup_naming_file_and_policy() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("invalid-policy");
    std::fs::create_dir_all(&dir).expect("temporary directory");
    let file = dir.join("broken.cedar");
    std::fs::write(
        &file,
        "@id(\"needs-a-has-check\")\npermit (principal, action, resource)\n  when { resource.server == \"a\" };\n",
    )
    .expect("write policy");

    let output = run(&dir);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8(output.stderr).expect("UTF-8");
    assert!(
        stderr.contains("cannot load the Cedar schema and policies"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "{}:3:10: policy needs-a-has-check:",
            file.display()
        )),
        "{stderr}"
    );
    assert!(stderr.contains("optional attribute `server`"), "{stderr}");
}

#[test]
fn the_check_does_not_need_a_pdp_url() {
    let output = Command::new(env!("CARGO_BIN_EXE_cedar-pdp"))
        .arg("--schema")
        .arg(fixtures().join("schema.cedarschema"))
        .arg("--policies")
        .arg(fixtures().join("policies"))
        .arg("--check")
        .env_remove("CEDAR_PDP_URL")
        .output()
        .expect("binary runs");
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn serving_without_a_pdp_url_is_refused() {
    let output = Command::new(env!("CARGO_BIN_EXE_cedar-pdp"))
        .arg("--schema")
        .arg(fixtures().join("schema.cedarschema"))
        .arg("--policies")
        .arg(fixtures().join("policies"))
        .env_remove("CEDAR_PDP_URL")
        .output()
        .expect("binary runs");
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--pdp-url"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn unreadable_policy_entry_stops_startup_naming_the_path() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("dangling-policy-link");
    // Start from an empty directory so earlier runs leave nothing behind.
    if dir.exists() {
        std::fs::remove_dir_all(&dir).expect("clear temporary directory");
    }
    std::fs::create_dir_all(&dir).expect("temporary directory");
    std::fs::copy(
        fixtures().join("policies/general.cedar"),
        dir.join("general.cedar"),
    )
    .expect("copy policy");
    let link = dir.join("missing.cedar");
    std::os::unix::fs::symlink(dir.join("does-not-exist.cedar"), &link).expect("symlink");

    let output = run(&dir);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8(output.stderr).expect("UTF-8");
    assert!(
        stderr.contains(&format!("{}: cannot read", link.display())),
        "{stderr}"
    );
}

#[test]
fn rejected_pdp_url_is_not_logged() {
    let output = Command::new(env!("CARGO_BIN_EXE_cedar-pdp"))
        .arg("--schema")
        .arg(fixtures().join("schema.cedarschema"))
        .arg("--policies")
        .arg(fixtures().join("policies"))
        .args(["--pdp-url", "https://pdp.example.com/?token=s3cr3t-value"])
        .output()
        .expect("binary runs");
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("must not have a query or fragment"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("s3cr3t") && !stderr.contains("example"),
        "{stderr}"
    );
}
