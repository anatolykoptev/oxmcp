use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::mcp::Recording;
use crate::report;

const FORMAT: u32 = 1;
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// A cache key: the hex SHA-256 of the server's identity. Never the identity itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Key(String);

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn hash_part(hash: &mut Sha256, bytes: &[u8]) {
    hash.update(bytes.len().to_string().as_bytes());
    hash.update([0]);
    hash.update(bytes);
}

#[cfg(unix)]
fn hash_os_str(hash: &mut Sha256, s: &OsStr) {
    use std::os::unix::ffi::OsStrExt;
    hash_part(hash, s.as_bytes());
}

#[cfg(windows)]
fn hash_os_str(hash: &mut Sha256, s: &OsStr) {
    use std::os::windows::ffi::OsStrExt;
    let bytes: Vec<u8> = s.encode_wide().flat_map(u16::to_le_bytes).collect();
    hash_part(hash, &bytes);
}

pub(crate) fn key(uri: &str, command: &[OsString], cwd: Option<&Path>) -> Key {
    let mut hash = Sha256::new();
    hash_part(&mut hash, FORMAT.to_string().as_bytes());
    hash_part(&mut hash, uri.as_bytes());
    // The argument count keeps `["server", "/srv"]` without a working directory
    // apart from `["server"]` in `/srv`.
    hash_part(&mut hash, command.len().to_string().as_bytes());
    for argument in command {
        hash_os_str(&mut hash, argument.as_os_str());
    }
    if let Some(cwd) = cwd {
        hash_os_str(&mut hash, cwd.as_os_str());
    }
    Key(format!("{:x}", hash.finalize()))
}

#[cfg(target_os = "macos")]
pub(crate) fn default_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| {
        PathBuf::from(home)
            .join("Library")
            .join("Caches")
            .join("oxmcp")
            .join("catalog")
    })
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn default_dir() -> Option<PathBuf> {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?;
    Some(cache.join("oxmcp").join("catalog"))
}

#[cfg(windows)]
pub(crate) fn default_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|local| PathBuf::from(local).join("oxmcp").join("catalog"))
}

fn file_path(dir: &Path, key: &Key) -> PathBuf {
    dir.join(format!("{key}.json"))
}

#[derive(Serialize)]
struct Stored<'a> {
    format: u32,
    recording: &'a Recording,
}

#[derive(Deserialize)]
struct FormatProbe {
    format: u32,
}

pub(crate) fn store(dir: &Path, key: &Key, recording: &Recording) -> Result<()> {
    create_dir(dir).with_context(|| format!("could not create {}", dir.display()))?;
    let data = serde_json::to_vec(&Stored {
        format: FORMAT,
        recording,
    })
    .context("could not serialize the recording")?;
    // NamedTempFile drops the file when it is not persisted, so a failure never leaves a temp file.
    let mut temp = NamedTempFile::new_in(dir).context("could not create a temporary cache file")?;
    temp.write_all(&data)
        .context("could not write the temporary cache file")?;
    temp.as_file()
        .sync_all()
        .context("could not sync the temporary cache file")?;
    temp.persist(file_path(dir, key))
        .context("could not rename the cache file")?;
    Ok(())
}

#[cfg(unix)]
fn create_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder.recursive(true);
    builder
        .create(dir)
        .with_context(|| format!("could not create {}", dir.display()))
}

#[cfg(not(unix))]
fn create_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))
}

pub(crate) fn load(dir: &Path, key: &Key) -> Option<Recording> {
    let path = file_path(dir, key);
    // One handle, one bounded read: a file replaced between a size check and
    // the read cannot push the allocation past the cap.
    let mut text = String::new();
    let file = fs::File::open(&path).ok()?;
    if file.metadata().ok()?.len() > MAX_FILE_BYTES {
        return None;
    }
    let read = file
        .take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    if read as u64 > MAX_FILE_BYTES {
        return None;
    }
    parse(&text).or_else(|| match serde_json::from_str::<FormatProbe>(&text) {
        Ok(probe) if probe.format != FORMAT => {
            report(format_args!(
                "catalog cache: unsupported format {} in {}",
                probe.format,
                path.display()
            ));
            None
        }
        _ => {
            report(format_args!(
                "catalog cache: unparsable file {}",
                path.display()
            ));
            None
        }
    })
}

#[derive(Deserialize)]
struct Loaded {
    format: u32,
    recording: Recording,
}

fn parse(text: &str) -> Option<Recording> {
    match serde_json::from_str::<Loaded>(text) {
        Ok(stored) if stored.format == FORMAT => Some(stored.recording),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;
    use serde_json::json;

    fn recording() -> Recording {
        serde_json::from_value(json!({
            "capabilities": {"resources": true, "tools": true, "skills": null},
            "pages": [{"method": "tools/list", "directory": null, "answers": [{"name": "echo"}]}]
        }))
        .unwrap()
    }

    fn stored(recording: &Recording) -> serde_json::Value {
        serde_json::to_value(recording).unwrap()
    }

    #[test]
    fn store_then_load_returns_an_equal_recording() {
        let dir = tempfile::tempdir().unwrap();
        let key = key("stdio://", &[OsString::from("server")], None);
        store(dir.path(), &key, &recording()).unwrap();
        assert_eq!(
            load(dir.path(), &key).map(|r| stored(&r)),
            Some(stored(&recording()))
        );
    }

    #[test]
    fn a_stored_recording_keeps_its_digest_whatever_order_its_pages_were_fetched_in() {
        let dir = tempfile::tempdir().unwrap();
        let key = key("stdio://", &[OsString::from("server")], None);
        let pages = |order: [&str; 2]| -> Recording {
            let page = |method: &str| json!({"method": method, "directory": null, "answers": [{}]});
            serde_json::from_value(json!({
                "capabilities": {"resources": true, "tools": true, "skills": null},
                "pages": [page(order[0]), page(order[1])]
            }))
            .unwrap()
        };
        let fetched = pages(["tools/list", "resources/list"]);
        store(dir.path(), &key, &fetched).unwrap();
        let loaded = load(dir.path(), &key).unwrap();
        assert_eq!(loaded.digest(), fetched.digest());
        assert_eq!(
            pages(["resources/list", "tools/list"]).digest(),
            fetched.digest()
        );
        assert_ne!(recording().digest(), fetched.digest());
    }

    #[test]
    fn pagination_cursors_and_page_boundaries_do_not_change_the_digest() {
        let listed = |answers: serde_json::Value| -> Recording {
            serde_json::from_value(json!({
                "capabilities": {"resources": true, "tools": true, "skills": null},
                "pages": [{"method": "tools/list", "directory": null, "answers": answers}]
            }))
            .unwrap()
        };
        let paged = listed(json!([{"tools": [1, 2], "nextCursor": "a"}, {"tools": [3]}]));
        let recut = listed(json!([{"tools": [1], "nextCursor": "x"}, {"tools": [2, 3]}]));
        let one_page = listed(json!([{"tools": [1, 2, 3]}]));
        assert_eq!(paged.digest(), recut.digest());
        assert_eq!(paged.digest(), one_page.digest());
        let changed = listed(json!([{"tools": [1, 2], "nextCursor": "a"}, {"tools": [4]}]));
        assert_ne!(paged.digest(), changed.digest());
    }

    #[test]
    fn no_temp_file_is_left_in_the_directory_after_a_store() {
        let dir = tempfile::tempdir().unwrap();
        let key = key("stdio://", &[OsString::from("server")], None);
        store(dir.path(), &key, &recording()).unwrap();
        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![OsString::from(format!("{key}.json"))]);
    }

    #[test]
    fn a_changed_uri_argument_or_cwd_gives_a_different_key() {
        let command = [OsString::from("server"), OsString::from("--modern")];
        let base = key("stdio://", &command, Some(Path::new("/srv")));
        assert_ne!(
            base,
            key("https://example.test", &command, Some(Path::new("/srv")))
        );
        assert_ne!(
            base,
            key(
                "stdio://",
                &[OsString::from("server")],
                Some(Path::new("/srv"))
            )
        );
        assert_ne!(
            base,
            key(
                "stdio://",
                &[OsString::from("server"), OsString::from("--old")],
                Some(Path::new("/srv"))
            )
        );
        assert_ne!(base, key("stdio://", &command, Some(Path::new("/other"))));
    }

    // Mutation: drop the argument count in `key` -> this test goes RED.
    #[test]
    fn an_argument_and_a_working_directory_do_not_collide() {
        let argument = key(
            "stdio://",
            &[OsString::from("server"), OsString::from("/srv")],
            None,
        );
        let cwd = key(
            "stdio://",
            &[OsString::from("server")],
            Some(Path::new("/srv")),
        );
        assert_ne!(argument, cwd);
    }

    // UTF-16LE arguments (Windows) carry NUL bytes, so the delimiter alone is
    // not a boundary: only the length prefix tells these two apart.
    // Mutation: drop the length digits in `hash_part` -> this test goes RED.
    #[test]
    fn the_length_prefix_separates_parts_that_contain_nul_bytes() {
        let digest = |parts: &[&[u8]]| {
            let mut hash = Sha256::new();
            for part in parts {
                hash_part(&mut hash, part);
            }
            hash.finalize()
        };
        let left = digest(&[b"a\0", b"b\0c\0"]);
        let right = digest(&[b"a\0\0b", b"c\0"]);
        assert_ne!(left, right);
    }

    #[test]
    fn argument_boundaries_give_different_keys() {
        let left = key(
            "stdio://",
            &[OsString::from("a"), OsString::from("bc")],
            None,
        );
        let right = key(
            "stdio://",
            &[OsString::from("ab"), OsString::from("c")],
            None,
        );
        assert_ne!(left, right);
    }

    #[test]
    fn a_corrupt_file_and_a_wrong_format_load_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let key = key("stdio://", &[], None);
        let path = file_path(dir.path(), &key);
        fs::write(&path, b"not json").unwrap();
        assert!(load(dir.path(), &key).is_none());
        fs::write(&path, json!({"format": 2, "recording": null}).to_string()).unwrap();
        assert!(load(dir.path(), &key).is_none());
    }

    // Mutation: remove both size gates in `load` (the `metadata().len()` check
    // and the `read as u64 > MAX_FILE_BYTES` check) and this test goes RED at
    // the oversize assertion: spaces are valid JSON whitespace, so `parse`
    // accepts the padded content.
    #[test]
    fn an_oversize_file_is_refused_by_its_size_alone() {
        let dir = tempfile::tempdir().unwrap();
        let key = key("stdio://", &[], None);
        store(dir.path(), &key, &recording()).unwrap();
        let path = file_path(dir.path(), &key);
        let content = fs::read(&path).unwrap();
        assert!(load(dir.path(), &key).is_some());
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        let chunk = vec![b' '; 4 * 1024 * 1024];
        let mut pad = |bytes: u64| {
            let mut remaining = bytes;
            while remaining > 0 {
                let size = std::cmp::min(remaining as usize, chunk.len());
                file.write_all(&chunk[..size]).unwrap();
                remaining -= size as u64;
            }
        };
        pad(MAX_FILE_BYTES - content.len() as u64);
        assert!(load(dir.path(), &key).is_some());
        pad(1);
        assert_eq!(fs::metadata(&path).unwrap().len(), MAX_FILE_BYTES + 1);
        assert!(load(dir.path(), &key).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn the_directory_is_0700_and_the_file_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("catalog");
        let key = key("stdio://", &[], None);
        store(&nested, &key, &recording()).unwrap();
        let dir_mode = fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(file_path(&nested, &key))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }
}
