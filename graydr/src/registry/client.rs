use super::cache;
use super::checksum::sha256_hex;
use super::coord::ModuleCoord;
use super::lifecycle::LifecycleState;
use super::{RegistryConfig, RegistryError};

/// HTTP client for interacting with the graydr community registry.
pub struct RegistryClient {
    config: RegistryConfig,
    http: reqwest::blocking::Client,
}

impl RegistryClient {
    /// Create a new registry client with the given configuration.
    pub fn new(config: RegistryConfig) -> Self {
        // C4: a trailing slash in the base URL produces `//api/v1/...` which
        // 404s in a way that looks like ModuleNotFound. Normalize once, here,
        // so every caller (env-derived config, --registry flag, tests) gets
        // the fix regardless of how RegistryConfig was constructed.
        let mut config = config;
        config.base_url = config.base_url.trim_end_matches('/').to_string();

        RegistryClient {
            config,
            http: reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("HTTP client construction should not fail"),
        }
    }

    /// Build the URL for a module coordinate, optionally with a path suffix
    /// (e.g. "/content", "/meta", "/lifecycle", or "" for the publish route).
    ///
    /// Centralizes what was previously 3x-duplicated URL construction.
    fn module_url(&self, coord: &ModuleCoord, suffix: &str) -> String {
        format!(
            "{}/api/v1/modules/{}/{}/{}{}",
            self.config.base_url, coord.org, coord.name, coord.version, suffix
        )
    }

    /// Warn when a bearer token would be sent over a plaintext `http://` base
    /// URL — the token would be trivially sniffable in transit.
    fn warn_if_insecure_token_transport(&self) {
        if self.config.token.is_some() && self.config.base_url.starts_with("http://") {
            eprintln!(
                "warning: sending a registry bearer token over plaintext HTTP ({}); \
                 use an https:// registry URL to avoid leaking credentials in transit",
                self.config.base_url
            );
        }
    }

    /// Turn a non-2xx response into the appropriate `RegistryError`, reading
    /// the response body so the server's helpful message (e.g. a 409's "bump
    /// the version" hint) is preserved instead of discarded.
    fn error_response(
        status: reqwest::StatusCode,
        body: String,
        coord: &ModuleCoord,
    ) -> RegistryError {
        match status {
            reqwest::StatusCode::NOT_FOUND => RegistryError::ModuleNotFound {
                coordinate: coord.to_string(),
            },
            reqwest::StatusCode::GONE => RegistryError::RetiredModule {
                coordinate: coord.to_string(),
            },
            reqwest::StatusCode::CONFLICT => RegistryError::AlreadyExists {
                coordinate: coord.to_string(),
                message: body,
            },
            reqwest::StatusCode::UNAUTHORIZED => RegistryError::AuthRequired,
            _ => RegistryError::NetworkError {
                message: if body.is_empty() {
                    format!("HTTP {}", status)
                } else {
                    format!("HTTP {}: {}", status, body)
                },
            },
        }
    }

    /// Send `req`, and on a non-2xx response, consume the body and map it to
    /// a `RegistryError` (see `error_response`). On success, returns the
    /// still-readable response for the caller to consume further.
    fn send(
        &self,
        req: reqwest::blocking::RequestBuilder,
        coord: &ModuleCoord,
    ) -> Result<reqwest::blocking::Response, RegistryError> {
        let response = req.send().map_err(|e| RegistryError::NetworkError {
            message: e.to_string(),
        })?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body = response.text().unwrap_or_default();
        Err(Self::error_response(status, body, coord))
    }

    /// Publish a .gmod file to the registry.
    pub fn publish_module(
        &self,
        coord: &ModuleCoord,
        gmod_path: &std::path::Path,
    ) -> Result<(), RegistryError> {
        self.warn_if_insecure_token_transport();

        let url = self.module_url(coord, "");
        let form = reqwest::blocking::multipart::Form::new()
            .file("module", gmod_path)
            .map_err(|e| RegistryError::NetworkError {
                message: e.to_string(),
            })?;

        // Build request — add auth header only when token is configured.
        // Do NOT error on missing token: no-auth servers are valid (CLNT-01).
        let mut req = self.http.put(&url).multipart(form);
        if let Some(token) = self.config.token.as_deref() {
            req = req.header("Authorization", format!("Bearer {}", token));
        }

        self.send(req, coord)?;
        Ok(())
    }

    /// Fetch module content from the registry.
    /// Checks local cache first; on cache miss performs
    /// GET /api/v1/modules/{org}/{name}/{version}/content.
    ///
    /// S3: the response's `X-Module-Sha256` header (set by the server from
    /// the digest it recorded at publish time) is verified against a
    /// locally-recomputed digest of the downloaded bytes before the content
    /// is trusted or cached. A mismatch is a hard error — the bytes are never
    /// inlined into compile output.
    pub fn fetch_module(&self, coord: &ModuleCoord) -> Result<String, RegistryError> {
        // Cache-first: if already downloaded and integrity-verified, return
        // immediately (cache::read_cached re-verifies its own checksum sidecar
        // on every read, so a corrupted/tampered entry is never returned here).
        if let Some(content) = cache::read_cached(coord) {
            return Ok(content);
        }

        let url = self.module_url(coord, "/content");
        let response = self.send(self.http.get(&url), coord)?;

        let expected_checksum = response
            .headers()
            .get("x-module-sha256")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        let content = response.text().map_err(|e| RegistryError::NetworkError {
            message: e.to_string(),
        })?;

        let actual_checksum = sha256_hex(content.as_bytes());
        let checksum_to_cache = match &expected_checksum {
            Some(expected) => {
                if !actual_checksum.eq_ignore_ascii_case(expected) {
                    return Err(RegistryError::ChecksumMismatch {
                        coordinate: coord.to_string(),
                        expected: expected.clone(),
                        actual: actual_checksum,
                    });
                }
                expected.clone()
            }
            // No checksum header — e.g. a self-hosted server predating S3.
            // We can't verify against the server, but we still record a
            // digest so subsequent cache reads can detect local corruption.
            None => actual_checksum,
        };

        // Write to cache (ignore cache write errors — non-fatal)
        let _ = cache::write_cache(coord, &content, &checksum_to_cache);
        Ok(content)
    }

    /// Fetch and parse the `/meta` JSON document for a coordinate.
    fn fetch_meta(&self, coord: &ModuleCoord) -> Result<serde_json::Value, RegistryError> {
        let url = self.module_url(coord, "/meta");
        let response = self.send(self.http.get(&url), coord)?;
        response.json().map_err(|e| RegistryError::NetworkError {
            message: e.to_string(),
        })
    }

    /// Retrieve the lifecycle state of a module.
    /// Performs GET /api/v1/modules/{org}/{name}/{version}/meta and
    /// parses the "lifecycle" JSON field.
    ///
    /// S6: a missing or unrecognized lifecycle value fails CLOSED (maps to
    /// `LifecycleState::Unknown`, which blocks new use) rather than
    /// defaulting to `Active`.
    pub fn get_lifecycle(&self, coord: &ModuleCoord) -> Result<LifecycleState, RegistryError> {
        let meta = self.fetch_meta(coord)?;
        let raw = meta["lifecycle"].as_str().unwrap_or("__missing__");
        Ok(raw.parse().expect("LifecycleState::from_str is infallible"))
    }

    /// Request a lifecycle transition (e.g. active -> deprecated -> retired).
    /// Performs PATCH /api/v1/modules/{org}/{name}/{version}/lifecycle.
    ///
    /// S4: sends the same bearer token as `publish_module` when configured —
    /// lifecycle transitions are a mutating, security-relevant operation
    /// (retiring a coordinate blocks every consumer's compile) and must be
    /// gated the same way publish is.
    pub fn set_lifecycle(
        &self,
        coord: &ModuleCoord,
        state: LifecycleState,
    ) -> Result<(), RegistryError> {
        self.warn_if_insecure_token_transport();

        let url = self.module_url(coord, "/lifecycle");
        let mut req = self
            .http
            .patch(&url)
            .json(&serde_json::json!({ "lifecycle": state }));
        if let Some(token) = self.config.token.as_deref() {
            req = req.header("Authorization", format!("Bearer {}", token));
        }

        self.send(req, coord)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::cache::temp_cache_dir;
    use super::*;

    #[test]
    fn test_publish_without_token_reaches_server() {
        // CLNT-01: publish without token must make an HTTP call, not fail early
        let mut server = mockito::Server::new();
        let coord = ModuleCoord::parse("org/name@1.0.0").unwrap();
        let _m = server
            .mock("PUT", "/api/v1/modules/org/name/1.0.0")
            .with_status(200)
            .create();
        let config = RegistryConfig {
            base_url: server.url(),
            token: None,
        };
        let client = RegistryClient::new(config);
        // Create a temp file with minimal content
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), b"module content").unwrap();
        let result = client.publish_module(&coord, tmp.path());
        assert!(
            result.is_ok(),
            "publish without token must succeed against no-auth server; got: {:?}",
            result
        );
    }

    #[test]
    fn test_publish_401_returns_auth_required() {
        // CLNT-02: server returning 401 must surface RegistryError::AuthRequired
        let mut server = mockito::Server::new();
        let coord = ModuleCoord::parse("org/name@2.0.0").unwrap();
        let _m = server
            .mock("PUT", "/api/v1/modules/org/name/2.0.0")
            .with_status(401)
            .create();
        let config = RegistryConfig {
            base_url: server.url(),
            token: None,
        };
        let client = RegistryClient::new(config);
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), b"module content").unwrap();
        let result = client.publish_module(&coord, tmp.path());
        assert!(
            matches!(result, Err(RegistryError::AuthRequired)),
            "HTTP 401 must return AuthRequired; got: {:?}",
            result
        );
    }

    #[test]
    fn test_publish_with_token_sends_auth_header() {
        // Token present: Authorization header must be sent
        let mut server = mockito::Server::new();
        let coord = ModuleCoord::parse("org/name@3.0.0").unwrap();
        let _m = server
            .mock("PUT", "/api/v1/modules/org/name/3.0.0")
            .match_header("authorization", "Bearer mytoken")
            .with_status(200)
            .create();
        let config = RegistryConfig {
            base_url: server.url(),
            token: Some("mytoken".to_string()),
        };
        let client = RegistryClient::new(config);
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), b"module content").unwrap();
        let result = client.publish_module(&coord, tmp.path());
        assert!(
            result.is_ok(),
            "publish with token must succeed; got: {:?}",
            result
        );
    }

    #[test]
    fn test_publish_409_returns_already_exists_with_server_message() {
        // Error UX: the server's helpful 409 body ("bump the version...") must
        // survive into the error instead of being discarded by error_for_status().
        let mut server = mockito::Server::new();
        let coord = ModuleCoord::parse("org/name@4.0.0").unwrap();
        let _m = server
            .mock("PUT", "/api/v1/modules/org/name/4.0.0")
            .with_status(409)
            .with_body("module already published; bump the version to publish a new release")
            .create();
        let config = RegistryConfig {
            base_url: server.url(),
            token: None,
        };
        let client = RegistryClient::new(config);
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), b"module content").unwrap();
        let result = client.publish_module(&coord, tmp.path());
        match result {
            Err(RegistryError::AlreadyExists { message, .. }) => {
                assert!(
                    message.contains("bump the version"),
                    "server's 409 body must be preserved; got: {}",
                    message
                );
            }
            other => panic!("expected AlreadyExists, got: {:?}", other),
        }
    }

    #[test]
    fn test_fetch_module_uses_cache() {
        // Pre-populate cache then call fetch_module with a URL that would 404
        let _cache = temp_cache_dir();
        let coord = ModuleCoord::parse("cachetest/mod@55.0.0").unwrap();
        let digest = sha256_hex(b"cached content");
        cache::write_cache(&coord, "cached content", &digest).unwrap();
        let config = RegistryConfig {
            base_url: "http://127.0.0.1:1".to_string(),
            token: None,
        };
        let client = RegistryClient::new(config);
        let result = client.fetch_module(&coord).unwrap();
        assert_eq!(result, "cached content");
    }

    #[test]
    fn test_cached_module_used_on_second_compile() {
        // Flagship cache-reuse path: the first fetch hits the network exactly
        // once; a second fetch for the same coordinate must be served entirely
        // from the (integrity-verified) cache with no further network calls.
        let _cache = temp_cache_dir();
        let mut server = mockito::Server::new();
        let content = "module \"cached\" { metadata { version = \"1.0.0\" } }";
        let mock = server
            .mock("GET", "/api/v1/modules/reuseorg/reusemod/1.0.0/content")
            .with_status(200)
            .with_header("x-module-sha256", &sha256_hex(content.as_bytes()))
            .with_body(content)
            .expect(1)
            .create();

        let coord = ModuleCoord::parse("reuseorg/reusemod@1.0.0").unwrap();
        let config = RegistryConfig {
            base_url: server.url(),
            token: None,
        };
        let client = RegistryClient::new(config);

        let first = client.fetch_module(&coord).unwrap();
        assert_eq!(first, content);

        let second = client.fetch_module(&coord).unwrap();
        assert_eq!(second, content, "second compile must see identical content");

        mock.assert();
    }

    #[test]
    fn test_retired_module_blocks_compile() {
        // get_lifecycle returning Retired should lead to a RetiredModule error
        // when the caller checks blocks_new_use().
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/api/v1/modules/retorg/retmod/3.0.0/meta")
            .with_status(200)
            .with_body(r#"{"lifecycle":"retired"}"#)
            .create();
        let config = RegistryConfig {
            base_url: server.url(),
            token: None,
        };
        let client = RegistryClient::new(config);
        let coord = ModuleCoord::parse("retorg/retmod@3.0.0").unwrap();
        let state = client.get_lifecycle(&coord).unwrap();
        assert!(
            state.blocks_new_use(),
            "Retired lifecycle must block new use"
        );
    }

    #[test]
    fn test_get_lifecycle_parses_json() {
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/api/v1/modules/org/name/1.0.0/meta")
            .with_status(200)
            .with_body(r#"{"lifecycle":"retired"}"#)
            .create();
        let config = RegistryConfig {
            base_url: server.url(),
            token: None,
        };
        let client = RegistryClient::new(config);
        let coord = ModuleCoord::parse("org/name@1.0.0").unwrap();
        let state = client.get_lifecycle(&coord).unwrap();
        assert_eq!(state, LifecycleState::Retired);
    }

    #[test]
    fn test_get_lifecycle_unknown_field_fails_closed() {
        // S6: unknown lifecycle strings must NOT default to Active.
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/api/v1/modules/org/name/1.0.0/meta")
            .with_status(200)
            .with_body(r#"{"lifecycle":"unknown"}"#)
            .create();
        let config = RegistryConfig {
            base_url: server.url(),
            token: None,
        };
        let client = RegistryClient::new(config);
        let coord = ModuleCoord::parse("org/name@1.0.0").unwrap();
        let state = client.get_lifecycle(&coord).unwrap();
        assert_eq!(state, LifecycleState::Unknown);
        assert!(state.blocks_new_use());
    }

    #[test]
    fn test_get_lifecycle_missing_field_fails_closed() {
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/api/v1/modules/org/name/1.0.0/meta")
            .with_status(200)
            .with_body(r#"{}"#)
            .create();
        let config = RegistryConfig {
            base_url: server.url(),
            token: None,
        };
        let client = RegistryClient::new(config);
        let coord = ModuleCoord::parse("org/name@1.0.0").unwrap();
        let state = client.get_lifecycle(&coord).unwrap();
        assert!(
            state.blocks_new_use(),
            "a missing lifecycle field must fail closed"
        );
    }

    #[test]
    fn test_get_lifecycle_404_maps_to_module_not_found() {
        // C5: previously mapped to NetworkError, which reads as a confusing
        // "network error" for what is really a typo'd/unpublished coordinate.
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/api/v1/modules/nope/nope/1.0.0/meta")
            .with_status(404)
            .create();
        let config = RegistryConfig {
            base_url: server.url(),
            token: None,
        };
        let client = RegistryClient::new(config);
        let coord = ModuleCoord::parse("nope/nope@1.0.0").unwrap();
        let result = client.get_lifecycle(&coord);
        assert!(
            matches!(result, Err(RegistryError::ModuleNotFound { .. })),
            "expected ModuleNotFound, got: {:?}",
            result
        );
    }

    #[test]
    fn test_fetch_module_writes_to_cache_after_download() {
        let _cache = temp_cache_dir();
        let mut server = mockito::Server::new();
        let content = "module content from server";
        let _m = server
            .mock("GET", "/api/v1/modules/dlorg/dlmod/2.0.0/content")
            .with_status(200)
            .with_header("x-module-sha256", &sha256_hex(content.as_bytes()))
            .with_body(content)
            .create();
        let coord = ModuleCoord::parse("dlorg/dlmod@2.0.0").unwrap();
        let config = RegistryConfig {
            base_url: server.url(),
            token: None,
        };
        let client = RegistryClient::new(config);
        let fetched = client.fetch_module(&coord).unwrap();
        assert_eq!(fetched, content);
        let cached = cache::read_cached(&coord).expect("should be cached after download");
        assert_eq!(cached, content);
    }

    #[test]
    fn test_fetch_module_rejects_checksum_mismatch() {
        // S3: a wrong/tampered digest header must be rejected, not silently
        // inlined into compile output.
        let _cache = temp_cache_dir();
        let mut server = mockito::Server::new();
        let content = "module content";
        let _m = server
            .mock("GET", "/api/v1/modules/evilorg/evilmod/1.0.0/content")
            .with_status(200)
            .with_header(
                "x-module-sha256",
                "0000000000000000000000000000000000000000000000000000000000000",
            )
            .with_body(content)
            .create();
        let coord = ModuleCoord::parse("evilorg/evilmod@1.0.0").unwrap();
        let config = RegistryConfig {
            base_url: server.url(),
            token: None,
        };
        let client = RegistryClient::new(config);
        let result = client.fetch_module(&coord);
        assert!(
            matches!(result, Err(RegistryError::ChecksumMismatch { .. })),
            "expected ChecksumMismatch, got: {:?}",
            result
        );
        // A rejected download must not be cached.
        assert!(cache::read_cached(&coord).is_none());
    }

    #[test]
    fn test_set_lifecycle_sends_auth_header() {
        let mut server = mockito::Server::new();
        let coord = ModuleCoord::parse("org/name@1.0.0").unwrap();
        let _m = server
            .mock("PATCH", "/api/v1/modules/org/name/1.0.0/lifecycle")
            .match_header("authorization", "Bearer secrettoken")
            .with_status(200)
            .create();
        let config = RegistryConfig {
            base_url: server.url(),
            token: Some("secrettoken".to_string()),
        };
        let client = RegistryClient::new(config);
        let result = client.set_lifecycle(&coord, LifecycleState::Deprecated);
        assert!(
            result.is_ok(),
            "set_lifecycle with token must succeed; got: {:?}",
            result
        );
    }

    #[test]
    fn test_trailing_slash_base_url_is_trimmed() {
        // C4: a trailing slash must not produce `//api/v1/...`.
        let mut server = mockito::Server::new();
        let coord = ModuleCoord::parse("org/name@1.0.0").unwrap();
        let _m = server
            .mock("GET", "/api/v1/modules/org/name/1.0.0/meta")
            .with_status(200)
            .with_body(r#"{"lifecycle":"active"}"#)
            .create();
        let mut base_url = server.url();
        base_url.push('/');
        let config = RegistryConfig {
            base_url,
            token: None,
        };
        let client = RegistryClient::new(config);
        let result = client.get_lifecycle(&coord);
        assert!(
            result.is_ok(),
            "trailing slash in base_url must still resolve routes; got: {:?}",
            result
        );
    }
}
