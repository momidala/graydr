use super::RegistryError;
use semver::Version;

/// A fully-qualified module coordinate of the form `org/name@version`.
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleCoord {
    pub org: String,
    pub name: String,
    pub version: Version,
}

/// Strict allowlist for `org` and `name` path segments: ASCII alphanumerics,
/// underscore, and hyphen only. This is a security boundary (S1): both
/// segments are joined directly into filesystem paths by `cache.rs` (client)
/// and `graydr-registry`'s `FilesystemStore` (server). Anything outside this
/// set — in particular `/`, `\`, and `.` (which rules out `..`) — must be
/// rejected here so a malicious coordinate can never escape the module cache
/// or the server's storage directory.
fn is_valid_segment(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

impl ModuleCoord {
    /// Parse a coordinate string of the form `org/name@semver`.
    pub fn parse(s: &str) -> Result<Self, RegistryError> {
        let (org_name, version_str) = s
            .split_once('@')
            .ok_or_else(|| RegistryError::MalformedCoordinate { raw: s.to_string() })?;
        let (org, name) = org_name
            .split_once('/')
            .ok_or_else(|| RegistryError::MalformedCoordinate { raw: s.to_string() })?;

        if !is_valid_segment(org) {
            return Err(RegistryError::InvalidCoordinateSegment {
                raw: s.to_string(),
                field: "org",
                value: org.to_string(),
            });
        }
        if !is_valid_segment(name) {
            return Err(RegistryError::InvalidCoordinateSegment {
                raw: s.to_string(),
                field: "name",
                value: name.to_string(),
            });
        }

        let version = Version::parse(version_str).map_err(|_| RegistryError::InvalidSemVer {
            coordinate: s.to_string(),
            version: version_str.to_string(),
        })?;
        Ok(ModuleCoord {
            org: org.to_string(),
            name: name.to_string(),
            version,
        })
    }
}

impl std::fmt::Display for ModuleCoord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // C1: round-trip with parse — must include the version, otherwise
        // "module not found" errors omit which version failed.
        write!(f, "{}/{}@{}", self.org, self.name, self.version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_coordinate_parses() {
        let coord = ModuleCoord::parse("myorg/mymodule@1.2.3").unwrap();
        assert_eq!(coord.org, "myorg");
        assert_eq!(coord.name, "mymodule");
        assert_eq!(coord.version, Version::new(1, 2, 3));
    }

    #[test]
    fn test_prerelease_coordinate_parses() {
        let coord = ModuleCoord::parse("org/name@1.0.0-beta.1").unwrap();
        assert_eq!(coord.org, "org");
        assert_eq!(coord.name, "name");
        assert_eq!(coord.version.pre.as_str(), "beta.1");
    }

    #[test]
    fn test_missing_at_sign_is_error() {
        let result = ModuleCoord::parse("org/name");
        assert!(matches!(
            result,
            Err(RegistryError::MalformedCoordinate { .. })
        ));
    }

    #[test]
    fn test_missing_slash_is_error() {
        let result = ModuleCoord::parse("orgname@1.0.0");
        assert!(matches!(
            result,
            Err(RegistryError::MalformedCoordinate { .. })
        ));
    }

    #[test]
    fn test_bad_semver_is_error() {
        let result = ModuleCoord::parse("org/name@not-semver");
        assert!(matches!(result, Err(RegistryError::InvalidSemVer { .. })));
    }

    #[test]
    fn test_display_roundtrips_with_parse() {
        // C1: Display must include the version so error messages are actionable.
        let coord = ModuleCoord::parse("myorg/mymodule@1.2.3").unwrap();
        assert_eq!(coord.to_string(), "myorg/mymodule@1.2.3");
        let reparsed = ModuleCoord::parse(&coord.to_string()).unwrap();
        assert_eq!(coord, reparsed);
    }

    // --- S1: path traversal rejections -------------------------------------

    #[test]
    fn test_dotdot_in_name_is_rejected() {
        let result = ModuleCoord::parse("a/../../../../home/victim/x@1.0.0");
        assert!(
            matches!(result, Err(RegistryError::InvalidCoordinateSegment { .. })),
            "traversal in name must be rejected; got: {:?}",
            result
        );
    }

    #[test]
    fn test_slash_in_name_is_rejected() {
        // split_once('/') on org_name puts everything after the first '/' into
        // `name`, so a second '/' here lands inside `name`, not `org`.
        let result = ModuleCoord::parse("org/sub/dir@1.0.0");
        assert!(
            matches!(result, Err(RegistryError::InvalidCoordinateSegment { .. })),
            "extra '/' in name must be rejected; got: {:?}",
            result
        );
    }

    #[test]
    fn test_dotdot_in_org_is_rejected() {
        let result = ModuleCoord::parse("../etc/passwd@1.0.0");
        assert!(
            matches!(result, Err(RegistryError::InvalidCoordinateSegment { .. })),
            "traversal in org must be rejected; got: {:?}",
            result
        );
    }

    #[test]
    fn test_backslash_in_name_is_rejected() {
        let result = ModuleCoord::parse(r"org\..\name@1.0.0");
        // No '/' present at all here so this actually fails at the org/name
        // split step (MalformedCoordinate) — verify it is rejected one way or
        // another, never accepted.
        assert!(result.is_err());
    }

    #[test]
    fn test_empty_org_is_rejected() {
        let result = ModuleCoord::parse("/name@1.0.0");
        assert!(matches!(
            result,
            Err(RegistryError::InvalidCoordinateSegment { .. })
        ));
    }

    #[test]
    fn test_valid_segments_with_underscore_and_hyphen_parse() {
        let coord = ModuleCoord::parse("my_org/my-module@1.0.0").unwrap();
        assert_eq!(coord.org, "my_org");
        assert_eq!(coord.name, "my-module");
    }
}
