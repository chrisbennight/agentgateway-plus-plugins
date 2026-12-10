//! The approved copy: the exact bytes of a configuration file that passed the check, written
//! where agentgateway reads its configuration, so agentgateway never loads a file the check has
//! not seen. The Compose stack writes it into a volume that agentgateway mounts read-only.
//!
//! A run that checks into a copy first removes the copy an earlier run approved
//! ([`remove`]), and writes a new one ([`write`]) only once every rule passes. So a file that is
//! refused, cannot be read, or whose check stops part-way leaves no approved copy behind, and
//! agentgateway cannot be started, or restarted, with an older one.

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// The approved copy's permissions: readable by everyone, so agentgateway can read it whatever
/// user it runs as, and writable only by the check. The file holds no secret: agentgateway reads
/// secrets from files of their own, and API keys only as hashes.
const MODE: u32 = 0o644;

/// Removes the approved copy at `path`. A copy that is not there is already removed.
pub fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Writes `contents` to `path` as the approved copy, byte for byte. The bytes go to a temporary
/// file in the same directory first, which is then renamed over `path`: a rename within one
/// directory replaces the file in a single step, so agentgateway, which reloads the file when it
/// changes, sees either the old copy or the whole new one, never a partial file.
pub fn write(path: &Path, contents: &[u8]) -> io::Result<()> {
    let temporary = temporary_path(path)?;
    // A temporary file left by a run that was stopped part-way.
    remove(&temporary)?;
    let written = write_and_rename(&temporary, path, contents);
    if written.is_err() {
        // Only the error that stopped the write is reported. If this removal fails too, a
        // temporary file is left that nothing reads and the next run removes.
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// `.NAME.partial` next to `path`, whose file name is `NAME`.
fn temporary_path(path: &Path) -> io::Result<PathBuf> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the approved copy's path does not end in a file name",
        )
    })?;
    let mut temporary = std::ffi::OsString::from(".");
    temporary.push(name);
    temporary.push(".partial");
    Ok(path.with_file_name(temporary))
}

fn write_and_rename(temporary: &Path, path: &Path, contents: &[u8]) -> io::Result<()> {
    // `create_new` refuses a file that appeared since the removal above, including a link to
    // another file, rather than writing through it.
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temporary)?;
    // Set after creation so the process's file creation mask cannot narrow it.
    file.set_permissions(Permissions::from_mode(MODE))?;
    file.write_all(contents)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temporary, path)?;
    // Make the rename itself durable, so a crash right after the check cannot bring back the
    // previous copy.
    let directory = match path.parent() {
        Some(directory) if !directory.as_os_str().is_empty() => directory,
        _ => Path::new("."),
    };
    File::open(directory)?.sync_all()
}
