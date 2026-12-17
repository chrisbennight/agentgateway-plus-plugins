//! The approved copy: the check writes exactly the file it approved, atomically, and no outcome
//! but approval leaves a copy behind, so agentgateway can only load a file the check passed.
//! Writing a copy is supported on Unix only.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use gateway_config_check::approved;

/// A new, empty directory for one test.
fn directory(name: &str) -> PathBuf {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("approved-copy")
        .join(name);
    // Only an earlier run's test files live there.
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).expect("test directory");
    directory
}

/// A file in the repository.
fn repository_file(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path)
}

#[test]
fn approve_the_mcp_example_with_the_shared_companion_settings() {
    let dir = directory("mcp");
    let shared = dir.join("companion.toml");
    let companion = fs::read_to_string(repository_file("examples/companion/companion.toml"))
        .expect("companion settings")
        .replace("# mcp_resource =", "mcp_resource =")
        .replace("# [[sign_in.issuers]]", "[[sign_in.issuers]]")
        .replace(
            "# issuer = \"https://identity.example.test\"",
            "issuer = \"https://identity.example.test\"",
        );
    fs::write(&shared, &companion).expect("enable MCP");
    let gateway = repository_file("examples/agentgateway/mcp.yaml");
    let approved = dir.join("approved.yaml");
    let mut command = Command::new(env!("CARGO_BIN_EXE_gateway-config-check"));
    command
        .arg("--companion-config")
        .arg(&shared)
        .args([
            "--internal-mcp-target",
            "docs",
            "--token-endpoint",
            "https://identity.example.test",
            "https://identity.example.test/token",
        ])
        .arg("--output")
        .arg(&approved)
        .arg(&gateway);
    let output = command.output().expect("checker");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&approved).unwrap(), fs::read(&gateway).unwrap());
    fs::write(
        &shared,
        companion.replace(
            "https://mcp.example.test/mcp",
            "https://other.example.test/mcp",
        ),
    )
    .unwrap();
    assert!(
        !command
            .output()
            .expect("mismatched resource")
            .status
            .success()
    );
    assert!(!approved.exists());
}

/// The names of the files in `directory`, sorted.
fn names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .expect("listing")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort_unstable();
    names
}

/// Runs the built check with the example price list on `config`, writing the copy to `output`.
fn check(config: &Path, output: &Path) -> Output {
    check_command(config, output)
        .output()
        .expect("the check runs")
}

/// The command [`check`] runs, not yet started.
fn check_command(config: &Path, output: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gateway-config-check"));
    command
        .args([
            "--token-endpoint",
            "http://keycloak:8080/realms/agw-plus",
            "http://keycloak:8080/realms/agw-plus/protocol/openid-connect/token",
        ])
        .arg("--prices")
        .arg(repository_file("examples/companion/prices.toml"))
        .arg("--output")
        .arg(output)
        .arg(config)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// The example configuration, which keeps every rule.
fn example() -> Vec<u8> {
    fs::read(repository_file("examples/agentgateway/config.yaml")).expect("the example")
}

/// The example with its first failure mode set to `allow`, which the check refuses.
fn forbidden() -> Vec<u8> {
    let example = String::from_utf8(example()).expect("UTF-8");
    assert!(example.contains("failureMode: deny"));
    example
        .replacen("failureMode: deny", "failureMode: allow", 1)
        .into_bytes()
}

/// The lock file every run on the copy `config.yaml` takes.
const LOCK: &str = ".config.yaml.lock";

#[test]
fn an_approved_file_is_copied_byte_for_byte_and_readable_by_all() {
    let directory = directory("approved");
    let config = directory.join("config.yaml");
    // The example, with the editor's `$schema` comment and carriage returns: the copy keeps both
    // exactly. (Environment references, which agentgateway would expand, are refused.)
    let mut contents = example();
    contents.extend_from_slice(b"# yaml-language-server: $schema=https://example.test/s.json\r\n");
    fs::write(&config, &contents).expect("configuration");
    let copies = directory.join("approved");
    fs::create_dir(&copies).expect("copy directory");
    let output = copies.join("config.yaml");
    fs::write(&output, b"an earlier copy").expect("earlier copy");

    let run = check(&config, &output);
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    assert_eq!(fs::read(&output).expect("the copy"), contents);
    let mode = fs::metadata(&output)
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o644);
    assert_eq!(
        names(&copies),
        [LOCK, "config.yaml"],
        "no temporary file is left"
    );
}

#[test]
fn invalid_endpoint_mappings_leave_no_approved_copy() {
    let directory = directory("bad-endpoint");
    let config = directory.join("config.yaml");
    fs::write(&config, example()).expect("configuration");
    let output = directory.join("approved.yaml");
    for urls in [
        vec!["/relative"],
        vec!["https://login.example/token", "https://other.example/token"],
    ] {
        fs::write(&output, b"an earlier copy").expect("earlier copy");
        let mut command = Command::new(env!("CARGO_BIN_EXE_gateway-config-check"));
        for url in urls {
            command.args([
                "--token-endpoint",
                "http://keycloak:8080/realms/agw-plus",
                url,
            ]);
        }
        let run = command
            .arg("--output")
            .arg(&output)
            .arg(&config)
            .output()
            .expect("check runs");
        assert_eq!(run.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&run.stderr).contains("--token-endpoint"));
        assert!(!output.exists());
    }
}

#[test]
fn a_refused_file_leaves_no_approved_copy() {
    let directory = directory("refused");
    let config = directory.join("config.yaml");
    let output = directory.join("approved.yaml");
    fs::write(&config, example()).expect("configuration");
    assert_eq!(check(&config, &output).status.code(), Some(0));
    assert!(output.exists());

    fs::write(&config, forbidden()).expect("forbidden configuration");
    let run = check(&config, &output);
    assert_eq!(run.status.code(), Some(1), "{run:?}");
    assert!(
        String::from_utf8_lossy(&run.stderr)
            .contains("gateways.default.extAuthz.conditional[0].failureMode"),
        "{run:?}"
    );
    assert!(!output.exists(), "the earlier approved copy is removed");
}

#[test]
fn a_file_that_cannot_be_read_leaves_no_approved_copy() {
    let directory = directory("unreadable");
    let output = directory.join("approved.yaml");
    fs::write(&output, example()).expect("earlier copy");
    let run = check(&directory.join("missing.yaml"), &output);
    assert_eq!(run.status.code(), Some(2), "{run:?}");
    assert!(!output.exists(), "the earlier approved copy is removed");

    fs::write(&output, example()).expect("earlier copy");
    let config = directory.join("latin1.yaml");
    fs::write(&config, b"config: {}\n# caf\xe9\n").expect("not UTF-8");
    let run = check(&config, &output);
    assert_eq!(run.status.code(), Some(2), "{run:?}");
    assert!(!output.exists(), "the earlier approved copy is removed");
}

#[test]
fn the_copy_cannot_replace_a_file_the_check_reads() {
    let directory = directory("same-file");
    let config = directory.join("config.yaml");
    fs::write(&config, example()).expect("configuration");
    let run = check(&config, &config);
    assert_eq!(run.status.code(), Some(2), "{run:?}");
    assert_eq!(fs::read(&config).expect("configuration"), example());

    let prices = repository_file("examples/companion/prices.toml");
    let before = fs::read(&prices).expect("price list");
    let run = check(&config, &prices);
    assert_eq!(run.status.code(), Some(2), "{run:?}");
    assert_eq!(fs::read(&prices).expect("price list"), before);
}

/// An allowed run and a refused run started while it is still going: the refused one waits for
/// the allowed one, finishes last, and leaves no copy. The allowed run reads its file from a
/// named pipe, so it holds its turn until the test writes the file; without the turns, the
/// refused run would finish first and the allowed run would then publish its copy.
#[test]
fn a_refusal_that_finishes_last_leaves_no_copy_from_an_earlier_allowed_run() {
    let directory = directory("concurrent");
    let output = directory.join("config.yaml");
    let pipe = directory.join("allowed.yaml");
    let made = Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .expect("mkfifo runs");
    assert!(made.success(), "the named pipe is made");
    let refused_config = directory.join("refused.yaml");
    fs::write(&refused_config, forbidden()).expect("forbidden configuration");

    let allowed = check_command(&pipe, &output)
        .spawn()
        .expect("the allowed run starts");
    // The allowed run takes its turn and then waits for its file, which the pipe holds back.
    wait_until_locked(&directory.join(LOCK));
    let mut refused = check_command(&refused_config, &output)
        .spawn()
        .expect("the refused run starts");
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        refused
            .try_wait()
            .expect("the refused run's state")
            .is_none(),
        "the refused run waits for the allowed run"
    );

    fs::write(&pipe, example()).expect("the allowed file is sent");
    let allowed = allowed.wait_with_output().expect("the allowed run ends");
    assert_eq!(allowed.status.code(), Some(0), "{allowed:?}");
    let refused = refused.wait_with_output().expect("the refused run ends");
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(
        !output.exists(),
        "no approved copy is left after the refusal"
    );
    assert_eq!(
        names(&directory),
        [LOCK, "allowed.yaml", "refused.yaml"],
        "no temporary file is left"
    );
}

/// Waits until another process holds the lock on `lock`: the test's own attempt to take it
/// without waiting fails. Fails the test if that is not seen within ten seconds.
fn wait_until_locked(lock: &Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        // The run creates the lock file, so it may not be there yet.
        if let Ok(file) = fs::File::open(lock) {
            match file.try_lock() {
                Err(fs::TryLockError::WouldBlock) => return,
                Err(fs::TryLockError::Error(error)) => panic!("trying the lock: {error}"),
                // Not taken yet; the test's lock is released when `file` is dropped.
                Ok(()) => {}
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("no run took the lock on {}", lock.display());
}

#[test]
fn a_directory_that_cannot_be_opened_gets_nothing_written() {
    let directory = directory("unopenable");
    let config = directory.join("config.yaml");
    fs::write(&config, example()).expect("configuration");
    let copies = directory.join("approved");
    fs::create_dir(&copies).expect("copy directory");
    // Files can be created in the directory, but it cannot be opened (listed).
    fs::set_permissions(&copies, fs::Permissions::from_mode(0o300)).expect("permissions");
    let openable = fs::File::open(&copies).is_ok();
    let run = check(&config, &copies.join("config.yaml"));
    fs::set_permissions(&copies, fs::Permissions::from_mode(0o755)).expect("permissions");
    if openable {
        // A superuser opens any directory, so there is nothing to test.
        eprintln!("skipped: this user can open a directory without read permission");
        return;
    }
    assert_eq!(run.status.code(), Some(2), "{run:?}");
    assert!(names(&copies).is_empty(), "nothing is written: {run:?}");
}

#[test]
fn an_input_named_like_a_temporary_file_is_untouched() {
    let directory = directory("temporary-name");
    // The name a temporary file of an earlier version of the check had.
    let config = directory.join(".config.yaml.partial");
    fs::write(&config, example()).expect("configuration");
    let output = directory.join("config.yaml");
    let run = check(&config, &output);
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    assert_eq!(fs::read(&config).expect("configuration"), example());
    assert_eq!(fs::read(&output).expect("the copy"), example());
}

#[test]
fn a_failed_publish_leaves_no_copy_and_no_temporary_file() {
    let directory = directory("failed");
    // A directory where the copy should go, so the rename fails.
    let path = directory.join("config.yaml");
    fs::create_dir(&path).expect("a directory in the way");
    let output = approved::Output::lock(&path).expect("locked");
    assert!(output.publish(b"contents").is_err());
    assert!(path.is_dir());
    assert_eq!(names(&directory), [LOCK, "config.yaml"]);
}

#[test]
fn removing_a_copy_that_is_not_there_succeeds() {
    let directory = directory("remove");
    let path = directory.join("config.yaml");
    let output = approved::Output::lock(&path).expect("locked");
    output.remove_previous().expect("nothing to remove");
    fs::write(&path, b"copy").expect("copy");
    output.remove_previous().expect("removed");
    assert!(!path.exists());
}
