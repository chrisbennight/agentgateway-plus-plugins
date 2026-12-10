//! The approved copy: the check writes exactly the file it approved, atomically, and no outcome
//! but approval leaves a copy behind, so agentgateway can only load a file the check passed.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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
    Command::new(env!("CARGO_BIN_EXE_gateway-config-check"))
        .arg("--prices")
        .arg(repository_file("examples/companion/prices.toml"))
        .arg("--output")
        .arg(output)
        .arg(config)
        .output()
        .expect("the check runs")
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

#[test]
fn an_approved_file_is_copied_byte_for_byte_and_readable_by_all() {
    let directory = directory("approved");
    let config = directory.join("config.yaml");
    // The example, with a variable reference agentgateway expands when it loads the file and
    // carriage returns: the copy keeps both exactly.
    let mut contents = example();
    contents.extend_from_slice(b"# ${NOT_EXPANDED_BY_THE_CHECK}\r\n");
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
    assert_eq!(names(&copies), ["config.yaml"], "no temporary file is left");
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
        String::from_utf8_lossy(&run.stderr).contains("gateways.default.extAuthz.failureMode"),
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

#[test]
fn a_temporary_file_left_by_a_stopped_run_is_replaced() {
    let directory = directory("leftover");
    let path = directory.join("config.yaml");
    fs::write(directory.join(".config.yaml.partial"), b"half a fi").expect("leftover");
    approved::write(&path, b"whole").expect("written");
    assert_eq!(fs::read(&path).expect("copy"), b"whole");
    assert_eq!(names(&directory), ["config.yaml"]);
}

#[test]
fn a_failed_write_leaves_no_temporary_file() {
    let directory = directory("failed");
    // A directory where the copy should go, so the rename fails.
    let path = directory.join("config.yaml");
    fs::create_dir(&path).expect("a directory in the way");
    assert!(approved::write(&path, b"contents").is_err());
    assert!(path.is_dir());
    assert_eq!(names(&directory), ["config.yaml"]);
}

#[test]
fn removing_a_copy_that_is_not_there_succeeds() {
    let directory = directory("remove");
    let path = directory.join("config.yaml");
    approved::remove(&path).expect("nothing to remove");
    fs::write(&path, b"copy").expect("copy");
    approved::remove(&path).expect("removed");
    assert!(!path.exists());
}
