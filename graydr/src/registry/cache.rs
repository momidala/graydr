use super::checksum::sha256_hex;
use super::coord::ModuleCoord;
use std::path::PathBuf;

/// Root directory for the module cache.
///
/// Honors `GRAYDR_CACHE_DIR` when set (used exclusively by tests to avoid
/// touching the real user cache directory); otherwise falls back to
/// `dirs::cache_dir()`.
fn cache_root() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("GRAYDR_CACHE_DIR") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    dirs::cache_dir()
}

/// Returns the local cache path for a module coordinate.
/// Uses the cache root, joins `graydr/modules/{org}/{name}/{version}.gmod`.
pub fn cache_path(coord: &ModuleCoord) -> Option<PathBuf> {
    let base = cache_root()?;
    Some(
        base.join("graydr")
            .join("modules")
            .join(&coord.org)
            .join(&coord.name)
            .join(format!("{}.gmod", coord.version)),
    )
}

/// Sidecar file holding the SHA-256 digest that was verified when the cache
/// entry was written. Checked again on every read (S3) so that a corrupted or
/// tampered cache entry is never silently trusted.
fn checksum_path(coord: &ModuleCoord) -> Option<PathBuf> {
    cache_path(coord).map(|p| {
        let mut s = p.into_os_string();
        s.push(".sha256");
        PathBuf::from(s)
    })
}

/// Read the cached content for a module coordinate, if present AND if its
/// on-disk SHA-256 still matches the digest recorded at write time.
///
/// A mismatch (or a missing/corrupt sidecar) is treated as a cache miss: the
/// stale/corrupt entry is removed so the next `fetch_module` re-downloads and
/// re-verifies from the registry (S3 — never trust the cache blindly).
pub fn read_cached(coord: &ModuleCoord) -> Option<String> {
    let path = cache_path(coord)?;
    let checksum_file = checksum_path(coord)?;

    let content = std::fs::read_to_string(&path).ok()?;
    let expected = std::fs::read_to_string(&checksum_file).ok()?;
    let expected = expected.trim();

    let actual = sha256_hex(content.as_bytes());
    if actual.eq_ignore_ascii_case(expected) {
        Some(content)
    } else {
        // Corrupted or tampered cache entry — drop it so callers fall back to
        // a fresh, verified download instead of looping on bad bytes forever.
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&checksum_file);
        None
    }
}

/// Write content and its verified SHA-256 digest to the local cache for a
/// module coordinate.
///
/// Both files are written via temp-then-rename (S7) so a concurrent compile
/// can never observe a torn/partial cache entry.
pub fn write_cache(
    coord: &ModuleCoord,
    content: &str,
    checksum_sha256: &str,
) -> Result<(), std::io::Error> {
    let (Some(path), Some(checksum_file)) = (cache_path(coord), checksum_path(coord)) else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    atomic_write(&path, content.as_bytes())?;
    atomic_write(&checksum_file, checksum_sha256.trim().as_bytes())?;
    Ok(())
}

/// Write `bytes` to `path` via a uniquely-named temp file in the same
/// directory, then rename into place — readers never see a partial file.
fn atomic_write(path: &std::path::Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(format!(".tmp.{}.{}", std::process::id(), tmp_nonce()));
    let tmp_path = PathBuf::from(tmp_name);
    std::fs::write(&tmp_path, bytes)?;
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

/// Cheap per-call uniqueness source for temp file names (avoids collisions
/// between concurrent writers in the same process without pulling in a UUID
/// dependency).
fn tmp_nonce() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Test support: isolate tests from the real user cache directory.
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) static CACHE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// RAII guard that points the module cache at a fresh tempdir for the
/// duration of a test, and serializes with any other test doing the same
/// (since `GRAYDR_CACHE_DIR` is process-global). Restores the previous state
/// on drop.
#[cfg(test)]
pub(crate) struct TempCacheDir {
    _guard: std::sync::MutexGuard<'static, ()>,
    // Held only to keep the tempdir alive for the guard's lifetime; never
    // read directly (tests go through `cache_path`/`read_cached`/`write_cache`).
    _dir: tempfile::TempDir,
}

#[cfg(test)]
pub(crate) fn temp_cache_dir() -> TempCacheDir {
    let guard = CACHE_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("failed to create tempdir for cache test");
    std::env::set_var("GRAYDR_CACHE_DIR", dir.path());
    TempCacheDir {
        _guard: guard,
        _dir: dir,
    }
}

#[cfg(test)]
impl Drop for TempCacheDir {
    fn drop(&mut self) {
        std::env::remove_var("GRAYDR_CACHE_DIR");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cache_path_structure() {
        // cache_path returns Some(path) where path ends with myorg/mymodule/1.2.3.gmod
        use semver::Version;
        let _cache = temp_cache_dir();
        let coord = ModuleCoord {
            org: "myorg".to_string(),
            name: "mymodule".to_string(),
            version: Version::new(1, 2, 3),
        };
        let path = cache_path(&coord).expect("cache_path should return Some");
        // Compared as PATH COMPONENTS, not as a string with separators: the
        // separator is `\` on Windows, so a literal "myorg/mymodule/..." check
        // failed there while `cache_path` itself (which uses `join`) was
        // correct. The product code was fine; only this assertion was
        // Unix-shaped.
        let tail: Vec<String> = path
            .components()
            .rev()
            .take(3)
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        assert_eq!(tail, vec!["myorg", "mymodule", "1.2.3.gmod"]);
    }

    #[test]
    fn test_write_and_read_cache() {
        let _cache = temp_cache_dir();
        let coord = ModuleCoord::parse("testorg/testmod@99.0.0").unwrap();
        let digest = sha256_hex(b"module content");
        write_cache(&coord, "module content", &digest).expect("write_cache should not fail");
        let retrieved = read_cached(&coord).expect("read_cached should return content");
        assert_eq!(retrieved, "module content");
    }

    #[test]
    fn test_read_cached_rejects_checksum_mismatch() {
        // S3: a cache entry whose stored digest no longer matches its content
        // (corruption, tampering, or a caller passing the wrong digest) must
        // never be trusted — read_cached must return None and clean it up.
        let _cache = temp_cache_dir();
        let coord = ModuleCoord::parse("badorg/badmod@1.0.0").unwrap();
        write_cache(
            &coord,
            "module content",
            "0000000000000000000000000000000000000000000000000000000000000",
        )
        .unwrap();
        assert!(
            read_cached(&coord).is_none(),
            "mismatched checksum must not be trusted"
        );
        // The corrupt entry must be removed so the caller can re-fetch cleanly.
        assert!(!cache_path(&coord).unwrap().exists());
    }

    #[test]
    fn test_read_cached_missing_sidecar_is_treated_as_miss() {
        // A cache written before this feature existed (or corrupted such that
        // only the content file survives) has no sidecar — must be a miss,
        // not a panic or a trust-by-default.
        let _cache = temp_cache_dir();
        let coord = ModuleCoord::parse("legacyorg/legacymod@1.0.0").unwrap();
        let path = cache_path(&coord).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "legacy content").unwrap();
        assert!(read_cached(&coord).is_none());
    }

    #[test]
    fn test_write_cache_is_atomic_no_temp_files_left_behind() {
        let _cache = temp_cache_dir();
        let coord = ModuleCoord::parse("atomicorg/atomicmod@1.0.0").unwrap();
        let digest = sha256_hex(b"content");
        write_cache(&coord, "content", &digest).unwrap();
        let dir = cache_path(&coord).unwrap().parent().unwrap().to_path_buf();
        let leftover: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(
            leftover.is_empty(),
            "temp files must not survive a successful write: {:?}",
            leftover
        );
    }
}
