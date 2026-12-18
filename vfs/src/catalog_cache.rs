use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest as _, Sha256};
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

use crate::mcp::Recording;
use crate::report;

const FORMAT: u32 = 2;
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
#[cfg(unix)]
const KEY_FILE: &str = "credential.key";
const KEY_BYTES: usize = 32;
const HMAC_BLOCK: usize = 64;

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

/// A bearer token as the cache sees it: HMAC-SHA256 under a key that never leaves the cache
/// directory, so a copied cache file does not let anyone test guesses of a token offline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Digest([u8; KEY_BYTES]);

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(self.0))
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD
            .decode(text)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .map(Self)
            .ok_or_else(|| D::Error::custom("invalid credential digest"))
    }
}

/// The secret that keys [`Digest`]s, stored 0600 next to the cache entries.
pub(crate) struct DigestKey(Zeroizing<[u8; KEY_BYTES]>);

impl DigestKey {
    pub(crate) fn digest(&self, token: &str) -> Digest {
        Digest(hmac_sha256(&*self.0, token.as_bytes()))
    }

    /// Read the key in `dir`, creating it on first use. Refuses a key that is not a regular
    /// file, is owned by someone else, is group- or world-accessible or has the wrong size.
    #[cfg(unix)]
    pub(crate) fn open(dir: &Path) -> Result<Self> {
        let path = dir.join(KEY_FILE);
        if let Some(key) = read_key(&path)? {
            return Ok(key);
        }
        create_dir(dir)?;
        let mut key = Zeroizing::new([0u8; KEY_BYTES]);
        fs::File::open("/dev/urandom")
            .and_then(|mut random| random.read_exact(&mut *key))
            .context("could not read random bytes for the credential key")?;
        let mut temp =
            NamedTempFile::new_in(dir).context("could not create a temporary credential key")?;
        temp.write_all(&*key)
            .and_then(|()| temp.as_file().sync_all())
            .context("could not write the credential key")?;
        match temp.persist_noclobber(&path) {
            Ok(_) => {}
            // Another mount created the key first; read what it wrote.
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error.error).with_context(|| {
                    format!("could not store the credential key {}", path.display())
                });
            }
        }
        read_key(&path)?.with_context(|| format!("the credential key {} vanished", path.display()))
    }

    #[cfg(not(unix))]
    pub(crate) fn open(_: &Path) -> Result<Self> {
        anyhow::bail!("this platform has no way to keep the credential key private")
    }
}

#[cfg(unix)]
fn read_key(path: &Path) -> Result<Option<DigestKey>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let shown = path.display();
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("could not open the credential key {shown}"));
        }
    };
    // Check the opened descriptor, not the path.
    let meta = file
        .metadata()
        .with_context(|| format!("could not read the credential key {shown}"))?;
    anyhow::ensure!(
        meta.is_file(),
        "the credential key {shown} is not a regular file"
    );
    let owner = nix::unistd::geteuid().as_raw();
    anyhow::ensure!(
        meta.uid() == owner,
        "the credential key {shown} is owned by uid {}, not the running uid {owner}",
        meta.uid()
    );
    let mode = meta.mode() & 0o777;
    anyhow::ensure!(
        mode & 0o077 == 0,
        "the credential key {shown} has mode {mode:04o}: group- or world-accessible (want 0600)"
    );
    anyhow::ensure!(
        meta.len() == KEY_BYTES as u64,
        "the credential key {shown} is not {KEY_BYTES} bytes"
    );
    let mut key = Zeroizing::new([0u8; KEY_BYTES]);
    file.read_exact(&mut *key)
        .with_context(|| format!("could not read the credential key {shown}"))?;
    Ok(Some(DigestKey(key)))
}

// HMAC-SHA256 (RFC 2104) for a key of at most one block.
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    assert!(key.len() <= HMAC_BLOCK, "the credential key fits one block");
    let mut inner = Zeroizing::new([0x36u8; HMAC_BLOCK]);
    let mut outer = Zeroizing::new([0x5cu8; HMAC_BLOCK]);
    for (index, byte) in key.iter().enumerate() {
        inner[index] ^= byte;
        outer[index] ^= byte;
    }
    let mut hash = Sha256::new();
    hash.update(&inner[..]);
    hash.update(message);
    let inner_digest = hash.finalize();
    let mut hash = Sha256::new();
    hash.update(&outer[..]);
    hash.update(inner_digest);
    hash.finalize().into()
}

#[derive(Serialize)]
struct Stored<'a> {
    format: u32,
    credential: Option<Digest>,
    recording: &'a Recording,
}

#[derive(Deserialize)]
struct FormatProbe {
    format: u32,
}

/// `credential` is the digest of the bearer token the recording was fetched with, or `None`
/// for a server that sends none.
pub(crate) fn store(
    dir: &Path,
    key: &Key,
    credential: Option<Digest>,
    recording: &Recording,
) -> Result<()> {
    create_dir(dir).with_context(|| format!("could not create {}", dir.display()))?;
    let data = serde_json::to_vec(&Stored {
        format: FORMAT,
        credential,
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

/// Drop the entry for `key`, if there is one.
pub(crate) fn remove(dir: &Path, key: &Key) -> Result<()> {
    match fs::remove_file(file_path(dir, key)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("could not remove the cache entry {key}"))
        }
        _ => Ok(()),
    }
}

/// A stored recording and the digest of the bearer token it was fetched with.
pub(crate) struct Entry {
    pub(crate) credential: Option<Digest>,
    pub(crate) recording: Recording,
}

pub(crate) fn load(dir: &Path, key: &Key) -> Option<Entry> {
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
    credential: Option<Digest>,
    recording: Recording,
}

fn parse(text: &str) -> Option<Entry> {
    match serde_json::from_str::<Loaded>(text) {
        Ok(stored) if stored.format == FORMAT => Some(Entry {
            credential: stored.credential,
            recording: stored.recording,
        }),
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
        store(dir.path(), &key, None, &recording()).unwrap();
        let entry = load(dir.path(), &key).unwrap();
        assert_eq!(stored(&entry.recording), stored(&recording()));
        assert_eq!(entry.credential, None);
    }

    #[cfg(unix)]
    fn key_in(dir: &Path) -> DigestKey {
        DigestKey::open(dir).unwrap()
    }

    // Mutation: write `None` instead of `credential` in `store` -> this test goes RED.
    #[cfg(unix)]
    #[test]
    fn the_credential_digest_survives_a_store_and_never_holds_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let (key, digest_key) = (key("https://example.test", &[], None), key_in(dir.path()));
        let digest = digest_key.digest("synthetic-token-one");
        store(dir.path(), &key, Some(digest), &recording()).unwrap();
        assert_eq!(load(dir.path(), &key).unwrap().credential, Some(digest));
        let text = fs::read_to_string(file_path(dir.path(), &key)).unwrap();
        assert!(!text.contains("synthetic-token-one"), "{text}");
        assert_ne!(digest, digest_key.digest("synthetic-token-two"));
    }

    // The independent oracle is Python's `hmac` module over the same key bytes.
    #[cfg(unix)]
    #[test]
    fn the_digest_is_hmac_sha256_of_the_token_under_the_key_file() {
        let dir = tempfile::tempdir().unwrap();
        let digest = key_in(dir.path()).digest("synthetic-token-one");
        let key_bytes = fs::read(dir.path().join(KEY_FILE)).unwrap();
        let python = "import base64, hashlib, hmac, sys\n\
            key = open(sys.argv[1], 'rb').read()\n\
            print(base64.b64encode(hmac.new(key, sys.argv[2].encode(), hashlib.sha256).digest()).decode())";
        let output = std::process::Command::new("python3")
            .args(["-I", "-c", python])
            .arg(dir.path().join(KEY_FILE))
            .arg("synthetic-token-one")
            .output()
            .unwrap();
        assert_eq!(key_bytes.len(), KEY_BYTES);
        assert_eq!(
            serde_json::to_string(&digest).unwrap(),
            format!("\"{}\"", String::from_utf8(output.stdout).unwrap().trim())
        );
    }

    // RFC 4231 test case 1.
    #[test]
    fn hmac_sha256_matches_the_rfc_4231_vector() {
        let digest = hmac_sha256(&[0x0b; 20], b"Hi There");
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(
            hex,
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_key_is_created_0600_once_and_read_back_unchanged() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("catalog");
        let first = key_in(&nested).digest("synthetic-token-one");
        let mode = fs::metadata(nested.join(KEY_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(key_in(&nested).digest("synthetic-token-one"), first);
        let entries = fs::read_dir(&nested).unwrap().count();
        assert_eq!(entries, 1, "a temporary key file was left behind");
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_first_uses_agree_on_one_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_owned();
        let digests: Vec<_> = (0..8)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || key_in(&path).digest("synthetic-token-one"))
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        assert!(digests.iter().all(|digest| *digest == digests[0]));
    }

    // Mutation: drop the mode, size or `O_NOFOLLOW` check in `read_key` -> that row goes RED.
    #[cfg(unix)]
    #[test]
    fn an_insecure_or_malformed_key_file_is_refused_naming_the_path() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let write = |name: &str, body: &[u8], mode: u32| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(KEY_FILE);
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            (name.to_owned(), dir)
        };
        for (name, dir) in [
            write("group-readable", &[7; KEY_BYTES], 0o640),
            write("world-readable", &[7; KEY_BYTES], 0o644),
            write("short", &[7; KEY_BYTES - 1], 0o600),
            write("long", &[7; KEY_BYTES + 1], 0o600),
        ] {
            let error = format!("{:#}", DigestKey::open(dir.path()).err().unwrap());
            assert!(error.contains(KEY_FILE), "{name}: {error}");
        }
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere");
        fs::write(&target, [7; KEY_BYTES]).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, dir.path().join(KEY_FILE)).unwrap();
        assert!(DigestKey::open(dir.path()).is_err());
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
        store(dir.path(), &key, None, &fetched).unwrap();
        let loaded = load(dir.path(), &key).unwrap();
        assert_eq!(loaded.recording.digest(), fetched.digest());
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
        store(dir.path(), &key, None, &recording()).unwrap();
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
        fs::write(
            &path,
            json!({"format": FORMAT + 1, "recording": null}).to_string(),
        )
        .unwrap();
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
        store(dir.path(), &key, None, &recording()).unwrap();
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
        store(&nested, &key, None, &recording()).unwrap();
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
