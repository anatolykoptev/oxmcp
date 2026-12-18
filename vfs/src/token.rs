//! Bearer tokens read from a file, so the secret never sits in the daemon's environment.

use std::fs::{Metadata, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use zeroize::Zeroizing;

/// A token file is a few dozen bytes; anything larger is a wrong path, not a token.
const MAX_TOKEN_FILE: u64 = 16 * 1024;

/// Refuse a secret file that is not a regular file, is not owned by the running user, or is
/// accessible to the group or to others. `what` names the file in the error.
pub(crate) fn ensure_private(meta: &Metadata, what: std::fmt::Arguments<'_>) -> Result<()> {
    ensure!(meta.is_file(), "{what} is not a regular file");
    let owner = nix::unistd::geteuid().as_raw();
    ensure!(
        meta.uid() == owner,
        "{what} is owned by uid {}, not the running uid {owner}",
        meta.uid()
    );
    let mode = meta.mode() & 0o777;
    ensure!(
        mode & 0o077 == 0,
        "{what} has mode {mode:04o}: group- or world-accessible (want 0600)"
    );
    Ok(())
}

/// Where a bearer token lives. The file is read on every request, so a rotated
/// token is picked up without a remount, and nothing but the path is kept in memory.
#[derive(Clone, Debug)]
pub(crate) struct TokenFile {
    path: PathBuf,
}

impl TokenFile {
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Read the token. Refuses a file that is not a regular file, is not owned by the running
    /// user, or is accessible to the group or to others. Errors name the path, never the contents.
    pub(crate) fn read(&self) -> Result<Zeroizing<String>> {
        let path = self.path.display();
        // O_NONBLOCK: opening a FIFO with no writer must fail the type check below, not block
        // forever in a thread nothing can cancel. It has no effect on a regular file.
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&self.path)
            .with_context(|| format!("opening bearer token file {path}"))?;
        // Check the opened descriptor, not the path: the file cannot change between check and read.
        let meta = file
            .metadata()
            .with_context(|| format!("reading bearer token file {path}"))?;
        ensure_private(&meta, format_args!("bearer token file {path}"))?;
        ensure!(
            meta.len() <= MAX_TOKEN_FILE,
            "bearer token file {path} is larger than {MAX_TOKEN_FILE} bytes"
        );
        // Reserve the cap up front and never read past it, so a file that grows after the
        // fstat cannot make the Vec reallocate and leave an unzeroed copy behind.
        let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_TOKEN_FILE as usize + 1));
        file.by_ref()
            .take(MAX_TOKEN_FILE + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("reading bearer token file {path}"))?;
        if bytes.len() as u64 > MAX_TOKEN_FILE {
            bail!("bearer token file {path} is larger than {MAX_TOKEN_FILE} bytes");
        }
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
        }
        ensure!(
            !bytes.is_empty() && bytes.iter().all(u8::is_ascii_graphic),
            "bearer token file {path} does not hold a single-line token"
        );
        // ASCII was just checked, so this moves the buffer without copying it.
        let token = String::from_utf8(std::mem::take(&mut *bytes)).expect("ASCII token");
        Ok(Zeroizing::new(token))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::*;

    fn write(dir: &Path, name: &str, body: &[u8], mode: u32) -> TokenFile {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        TokenFile::new(path)
    }

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn reads_the_token_and_trims_one_trailing_newline() {
        let d = dir();
        assert_eq!(
            &**write(d.path(), "a", b"s3cr3t\n", 0o600).read().unwrap(),
            "s3cr3t"
        );
        assert_eq!(
            &**write(d.path(), "b", b"s3cr3t", 0o400).read().unwrap(),
            "s3cr3t"
        );
        // Only one newline goes: a second one is not a single-line token.
        assert!(write(d.path(), "c", b"s3cr3t\n\n", 0o600).read().is_err());
    }

    #[test]
    fn refuses_group_or_world_access_and_never_prints_the_value() {
        let d = dir();
        for mode in [0o640, 0o604, 0o660, 0o644, 0o770] {
            let file = write(d.path(), &format!("m{mode:o}"), b"hunter2hunter2\n", mode);
            let error = format!("{:#}", file.read().unwrap_err());
            assert!(
                error.contains(&file.path().display().to_string()),
                "{error}"
            );
            assert!(error.contains("group- or world-accessible"), "{error}");
            assert!(!error.contains("hunter2"), "{error}");
        }
    }

    #[test]
    fn refuses_a_file_owned_by_someone_else() {
        // /etc/hosts is root-owned (and present on Linux and macOS), so anyone else must be refused on ownership first.
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let error = TokenFile::new("/etc/hosts").read().unwrap_err();
        assert!(format!("{error:#}").contains("owned by uid"), "{error:#}");
    }

    #[test]
    fn rejects_empty_multiline_and_missing_files_without_leaking() {
        let d = dir();
        for (name, body) in [
            ("empty", &b""[..]),
            ("blank", b"\n"),
            ("two", b"a b\n"),
            ("nul", b"ab\0c"),
        ] {
            let file = write(d.path(), name, body, 0o600);
            let error = format!("{:#}", file.read().unwrap_err());
            assert!(error.contains("single-line token"), "{error}");
        }
        let error = format!(
            "{:#}",
            TokenFile::new(d.path().join("missing")).read().unwrap_err()
        );
        assert!(error.contains("opening bearer token file"), "{error}");
        fs::create_dir(d.path().join("sub")).unwrap();
        assert!(TokenFile::new(d.path().join("sub")).read().is_err());
    }

    #[test]
    fn rereads_after_rotation() {
        let d = dir();
        let file = write(d.path(), "t", b"old\n", 0o600);
        assert_eq!(&**file.read().unwrap(), "old");
        write(d.path(), "t", b"new\n", 0o600);
        assert_eq!(&**file.read().unwrap(), "new");
    }

    #[test]
    fn a_fifo_without_a_writer_is_refused_fast_naming_the_path() {
        let d = dir();
        let path = d.path().join("fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let (send, receive) = std::sync::mpsc::channel();
        let file = TokenFile::new(&path);
        std::thread::spawn(move || {
            let _ = send.send(file.read().map(drop).map_err(|e| format!("{e:#}")));
        });
        let error = receive
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("reading a FIFO token file blocked")
            .unwrap_err();
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    fn a_file_over_the_cap_is_refused() {
        let d = dir();
        let big = vec![b'a'; MAX_TOKEN_FILE as usize + 1];
        let error = format!(
            "{:#}",
            write(d.path(), "big", &big, 0o600).read().unwrap_err()
        );
        assert!(error.contains("larger than"), "{error}");
    }
}
