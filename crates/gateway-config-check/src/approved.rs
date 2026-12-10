//! The approved copy: the exact bytes of a configuration file that passed the check, written
//! where agentgateway reads its configuration, so agentgateway never loads a file the check has
//! not seen. The Compose stack writes it into a volume that agentgateway mounts read-only.
//!
//! A run that writes a copy first takes [`Output::lock`], an exclusive lock held until the run
//! ends, so runs on the same copy happen one after another: a run that approves a file cannot
//! publish its copy after a later run has refused one. Holding the lock, the run removes the copy
//! an earlier run approved ([`Output::remove_previous`]) and publishes a new one
//! ([`Output::publish`]) only once every rule passes. So a file that is refused, cannot be read,
//! or whose check stops part-way leaves no approved copy behind, and agentgateway cannot be
//! started, or restarted, with an older one.
//!
//! Writing a copy is supported on Unix only, where agentgateway runs.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

/// The approved copy's permissions: readable by everyone, so agentgateway can read it whatever
/// user it runs as, and writable only by the check. The file holds no secret: agentgateway reads
/// secrets from files of their own, and API keys only as hashes.
#[cfg(unix)]
const MODE: u32 = 0o644;

/// How many temporary names to try before giving up; each is random, so a second try is
/// already only needed if a file of that name was left by another run.
const TEMPORARY_ATTEMPTS: usize = 16;

/// Where one run writes the approved copy, locked for that run.
#[derive(Debug)]
pub struct Output {
    path: PathBuf,
    /// The directory holding the copy, opened before anything is changed so that the rename
    /// that publishes the copy can be made durable.
    directory: File,
    /// Held, and locked, for as long as the run lasts; the lock is released when it is dropped.
    _lock: File,
}

impl Output {
    /// Opens the copy's directory and takes the exclusive lock on the copy, waiting for a run
    /// that holds it to finish. The lock is on `.NAME.lock` next to `path` (whose file name is
    /// `NAME`): that file is created if needed, never written, truncated, or removed, so every
    /// run locks the same file. Nothing is changed if this fails.
    pub fn lock(path: &Path) -> io::Result<Self> {
        let name = file_name(path)?;
        let directory = open_directory(path)?;
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_file_name(sibling(name, "lock")))?;
        lock.lock()?;
        Ok(Self {
            path: path.to_owned(),
            directory,
            _lock: lock,
        })
    }

    /// Removes the approved copy an earlier run wrote, and makes the removal durable, so a
    /// crash after a refusal cannot bring the earlier copy back. A copy that is not there is
    /// already removed.
    pub fn remove_previous(&self) -> io::Result<()> {
        remove_if_present(&self.path)?;
        self.directory.sync_all()
    }

    /// Writes `contents` as the approved copy, byte for byte. The bytes go to a temporary file
    /// of this run's own in the same directory first, which is then renamed over the copy: a
    /// rename within one directory replaces the file in a single step, so agentgateway, which
    /// reloads the file when it changes, sees either no copy or the whole new one, never a partial
    /// file. If any step fails, no copy is left, not even one already renamed into place.
    pub fn publish(&self, contents: &[u8]) -> io::Result<()> {
        // The temporary file is closed at the end of this block, before the rename.
        let (temporary, written) = {
            let (temporary, mut file) = create_temporary(&self.path)?;
            let written = write_and_sync(&mut file, contents);
            (temporary, written)
        };
        if let Err(error) = written.and_then(|()| fs::rename(&temporary, &self.path)) {
            // Only the error that stopped the write is reported. If this removal fails too, a
            // temporary file of this run's is left, which nothing reads.
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        // Make the rename itself durable, so a crash right after the check cannot bring back an
        // earlier state of the directory.
        if let Err(error) = self.directory.sync_all() {
            // The error that matters is reported. If the copy cannot be removed either, the
            // run still fails, so Compose does not start agentgateway.
            let _ = fs::remove_file(&self.path);
            return Err(error);
        }
        Ok(())
    }
}

/// The file name of the copy's path.
fn file_name(path: &Path) -> io::Result<&std::ffi::OsStr> {
    path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the approved copy's path does not end in a file name",
        )
    })
}

/// `.NAME.SUFFIX`, for the file name `NAME`.
fn sibling(name: &std::ffi::OsStr, suffix: &str) -> std::ffi::OsString {
    let mut sibling = std::ffi::OsString::from(".");
    sibling.push(name);
    sibling.push(".");
    sibling.push(suffix);
    sibling
}

/// Opens the directory holding `path`, for syncing it.
#[cfg(unix)]
fn open_directory(path: &Path) -> io::Result<File> {
    let directory = match path.parent() {
        Some(directory) if !directory.as_os_str().is_empty() => directory,
        _ => Path::new("."),
    };
    File::open(directory)
}

#[cfg(not(unix))]
fn open_directory(_path: &Path) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "writing the approved copy is supported on Unix only",
    ))
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// A temporary name for this run: `.NAME.PROCESS-RANDOM.partial`, for the file name `NAME`.
/// The process id alone is not enough: in a container it is the same for every run.
fn temporary_path(path: &Path) -> io::Result<PathBuf> {
    use std::hash::{BuildHasher, RandomState};
    let name = file_name(path)?;
    // The standard library's randomly keyed hasher: random enough to keep names apart, which is
    // all it is used for.
    let random = RandomState::new().hash_one(std::time::SystemTime::now());
    let suffix = format!("{}-{random:016x}.partial", std::process::id());
    Ok(path.with_file_name(sibling(name, &suffix)))
}

/// Creates a new temporary file of this run's own next to `path`. `create_new` never opens a
/// file that is already there, including a link to another file, so no other file is written
/// through or later removed.
fn create_temporary(path: &Path) -> io::Result<(PathBuf, File)> {
    let mut last = None;
    for _ in 0..TEMPORARY_ATTEMPTS {
        let temporary = temporary_path(path)?;
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => return Ok((temporary, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => last = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("no temporary name was tried")))
}

fn write_and_sync(file: &mut File, contents: &[u8]) -> io::Result<()> {
    use std::io::Write;
    // Set after creation so the process's file creation mask cannot narrow it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(MODE))?;
    }
    file.write_all(contents)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporary_names_are_unique_and_never_the_old_fixed_name() {
        let path = Path::new("/approved/config.yaml");
        let names: std::collections::HashSet<PathBuf> = (0..1000)
            .map(|_| temporary_path(path).expect("a name"))
            .collect();
        assert_eq!(names.len(), 1000);
        for name in &names {
            assert_eq!(name.parent(), Some(Path::new("/approved")));
            let file = name.file_name().expect("a file name").to_string_lossy();
            assert!(file.starts_with(".config.yaml."), "{file}");
            assert!(file.ends_with(".partial"), "{file}");
            assert_ne!(file, ".config.yaml.partial");
        }
    }
}
