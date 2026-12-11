// Phase 9: Community Registry integration tests

use std::sync::Mutex;

/// `GRAYDR_CACHE_DIR` is process-global, and cargo runs the `#[test]`
/// functions in this file's binary on multiple threads by default. Any test
/// that points the cache at a tempdir must hold this lock for its duration
/// so two such tests can't stomp on each other's env var.
static CACHE_ENV_LOCK: Mutex<()> = Mutex::new(());

/// RAII guard: points the module cache at a fresh tempdir (never the real
/// user cache dir) for the life of the test, and restores on drop.
struct TempCacheDir {
    _guard: std::sync::MutexGuard<'static, ()>,
    _dir: tempfile::TempDir,
}

fn temp_cache_dir() -> TempCacheDir {
    let guard = CACHE_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("failed to create tempdir for cache test");
    std::env::set_var("GRAYDR_CACHE_DIR", dir.path());
    TempCacheDir {
        _guard: guard,
        _dir: dir,
    }
}

impl Drop for TempCacheDir {
    fn drop(&mut self) {
        std::env::remove_var("GRAYDR_CACHE_DIR");
    }
}

/// The community edition must NOT expose `publish`. The module registry is an
/// EE component, and a CE binary carrying a command that can only talk to a
/// server CE users do not have is a half-wired feature — the kind that reads
/// as supported until someone tries it.
#[test]
fn publish_is_not_a_community_subcommand() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_graydr"))
        .args(["publish", "--help"])
        .output()
        .expect("failed to run graydr");
    assert!(
        !output.status.success(),
        "`graydr publish` must not exist in the community edition"
    );

    let help = std::process::Command::new(env!("CARGO_BIN_EXE_graydr"))
        .arg("--help")
        .output()
        .expect("failed to run graydr");
    let listed = String::from_utf8_lossy(&help.stdout);
    assert!(
        !listed.contains("publish"),
        "`publish` must not be advertised in CE help; got:\n{listed}"
    );
}

#[test]
fn test_compile_with_registry_coordinate_fetches_module() {
    // SRV-03: RegistryClient can publish then fetch a module via the real server
    // Uses mockito to simulate the registry server response (client-side test).
    // The actual server round-trip is covered by graydr-registry's own integration tests.
    // This test verifies the CLIENT SIDE of SRV-03:
    // fetch_module calls GET /api/v1/modules/{org}/{name}/{version}/content and returns content.

    use graydr::registry::{ModuleCoord, RegistryClient, RegistryConfig};

    let _cache = temp_cache_dir();

    let mut server = mockito::Server::new();
    let content = "module \"testmod\" { metadata { version = \"1.0.0\" } }";

    let _m = server
        .mock("GET", "/api/v1/modules/fetchorg/testmod/1.0.0/content")
        .with_status(200)
        .with_header(
            "x-module-sha256",
            &graydr::registry::checksum::sha256_hex(content.as_bytes()),
        )
        .with_body(content)
        .create();

    let coord = ModuleCoord::parse("fetchorg/testmod@1.0.0").unwrap();

    let config = RegistryConfig {
        base_url: server.url(),
        token: None,
    };
    let client = RegistryClient::new(config);
    let result = client.fetch_module(&coord).unwrap();
    assert_eq!(result, content, "fetch_module must return server content");
}

#[test]
fn test_compile_with_retired_module_errors() {
    // LCL-03: fetch_module receiving 410 must surface RegistryError::RetiredModule
    use graydr::registry::{ModuleCoord, RegistryClient, RegistryConfig};

    let _cache = temp_cache_dir();

    let mut server = mockito::Server::new();
    let _m = server
        .mock("GET", "/api/v1/modules/retiredorg/retiredmod/1.0.0/content")
        .with_status(410)
        .with_body("module is retired and cannot be downloaded")
        .create();

    let coord = ModuleCoord::parse("retiredorg/retiredmod@1.0.0").unwrap();

    let config = RegistryConfig {
        base_url: server.url(),
        token: None,
    };
    let client = RegistryClient::new(config);
    let result = client.fetch_module(&coord);
    assert!(
        matches!(
            result,
            Err(graydr::registry::RegistryError::RetiredModule { .. })
        ),
        "HTTP 410 must return RetiredModule error; got: {:?}",
        result
    );
}

#[test]
fn test_fetch_retired_module_returns_error() {
    // LCL-03 unit: fetch_module maps HTTP 410 → RegistryError::RetiredModule (not NetworkError)
    use graydr::registry::{ModuleCoord, RegistryClient, RegistryConfig};

    let _cache = temp_cache_dir();

    let mut server = mockito::Server::new();
    let coord = ModuleCoord::parse("goneorg/gonemod@5.0.0").unwrap();
    let _m = server
        .mock("GET", "/api/v1/modules/goneorg/gonemod/5.0.0/content")
        .with_status(410)
        .create();

    let config = RegistryConfig {
        base_url: server.url(),
        token: None,
    };
    let client = RegistryClient::new(config);
    let result = client.fetch_module(&coord);
    assert!(
        matches!(
            result,
            Err(graydr::registry::RegistryError::RetiredModule { .. })
        ),
        "HTTP 410 must map to RetiredModule; got: {:?}",
        result
    );
}

#[test]
fn test_cached_module_used_on_second_compile() {
    // Flagship cache-reuse path: a second `fetch_module` call for the same
    // coordinate must be served entirely from the local, integrity-verified
    // cache — no second network call. This was previously an `#[ignore]
    // todo!()` stub (Wave 0 RED); now fully implemented against S3's
    // checksum verification and a tempdir cache root (never the real user
    // cache dir).
    use graydr::registry::{ModuleCoord, RegistryClient, RegistryConfig};

    let _cache = temp_cache_dir();

    let mut server = mockito::Server::new();
    let content = "module \"reused\" { metadata { version = \"1.0.0\" } }";
    let mock = server
        .mock("GET", "/api/v1/modules/reuseorg/reusemod/1.0.0/content")
        .with_status(200)
        .with_header(
            "x-module-sha256",
            &graydr::registry::checksum::sha256_hex(content.as_bytes()),
        )
        .with_body(content)
        .expect(1) // second compile must NOT hit the network again
        .create();

    let coord = ModuleCoord::parse("reuseorg/reusemod@1.0.0").unwrap();
    let config = RegistryConfig {
        base_url: server.url(),
        token: None,
    };
    let client = RegistryClient::new(config);

    let first_compile = client.fetch_module(&coord).unwrap();
    assert_eq!(first_compile, content);

    let second_compile = client.fetch_module(&coord).unwrap();
    assert_eq!(
        second_compile, content,
        "second compile must see the same content from cache"
    );

    mock.assert(); // fails the test if the mock was hit more than once
}

// ─── S1: path traversal rejected on the client ─────────────────────────────

#[test]
fn test_module_coord_rejects_traversal_in_name() {
    use graydr::registry::{ModuleCoord, RegistryError};
    let result = ModuleCoord::parse("a/../../../../home/victim/x@1.0.0");
    assert!(
        matches!(result, Err(RegistryError::InvalidCoordinateSegment { .. })),
        "path traversal in a module coordinate must be rejected; got: {:?}",
        result
    );
}

#[test]
fn test_module_coord_rejects_slash_in_name() {
    use graydr::registry::{ModuleCoord, RegistryError};
    let result = ModuleCoord::parse("org/nested/name@1.0.0");
    assert!(
        matches!(result, Err(RegistryError::InvalidCoordinateSegment { .. })),
        "extra '/' in a module coordinate must be rejected; got: {:?}",
        result
    );
}
