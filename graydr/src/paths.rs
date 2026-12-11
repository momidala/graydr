//! Containment for author-supplied paths.
//!
//! Two places let a `.gtpl` / `.gmod` author name a file to load: a resource's
//! `module = "..."` and a fragment `include "..."`. Both used to join the name
//! onto an include root with no checking, which meant:
//!
//! * `module = "/etc/shadow"` — `PathBuf::join` REPLACES the base when the
//!   argument is absolute, so the include root was simply discarded.
//! * `include "../../../secrets/prod.env"` — ordinary traversal, and with no
//!   extension check any file at all could be inlined into the emitted IaC.
//!
//! Neither was bounded by "the file must parse", because a parse failure
//! reports the offending source line verbatim — so a file that is not valid
//! HCL discloses its contents one line at a time through the error message.
//! Containment is therefore the fix that matters: a path that cannot escape the
//! include root cannot address anything the caller did not already offer.
//!
//! Canonicalization is what enforces containment, so a symlink inside the root
//! pointing outside it is caught too.

use std::path::{Component, Path, PathBuf};

/// Why an author-supplied path was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    /// An absolute path, which would discard the include root entirely.
    #[error("'{requested}' is an absolute path; only paths relative to an include directory are allowed")]
    Absolute { requested: String },
    /// Contains a `..` component.
    #[error("'{requested}' contains a '..' component; it must stay inside an include directory")]
    ParentTraversal { requested: String },
    /// Resolves (after following symlinks) outside the include root.
    #[error("'{requested}' resolves outside the include directory '{root}'")]
    EscapesRoot { requested: String, root: String },
    /// Does not have the extension this kind of include requires.
    #[error("'{requested}' must have the '{expected}' extension")]
    BadExtension {
        requested: String,
        expected: &'static str,
    },
}

/// Lexical checks that do not need the file to exist.
///
/// Run before touching the filesystem so a hostile path is refused whether or
/// not it happens to resolve to anything.
fn check_lexical(requested: &str) -> Result<(), PathError> {
    let path = Path::new(requested);
    if path.is_absolute() {
        return Err(PathError::Absolute {
            requested: requested.to_string(),
        });
    }
    for component in path.components() {
        match component {
            Component::ParentDir => {
                return Err(PathError::ParentTraversal {
                    requested: requested.to_string(),
                });
            }
            // A Windows drive prefix or a root component is absolute by another
            // name; `is_absolute` misses `C:foo` style paths on some platforms.
            Component::Prefix(_) | Component::RootDir => {
                return Err(PathError::Absolute {
                    requested: requested.to_string(),
                });
            }
            _ => {}
        }
    }
    Ok(())
}

/// Join `requested` onto `root` and confirm the result stays inside `root`.
///
/// Returns the joined (non-canonical) path so the caller's own error reporting
/// keeps using the path the user would recognize. `Ok` for a path that does not
/// exist — reporting "not found" is the caller's job, and a nonexistent path
/// discloses nothing.
///
/// `required_extension` is checked when `Some`, restricting what an include can
/// name at all.
pub fn resolve_within(
    root: &Path,
    requested: &str,
    required_extension: Option<&'static str>,
) -> Result<PathBuf, PathError> {
    check_lexical(requested)?;

    if let Some(expected) = required_extension {
        let has = Path::new(requested)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case(expected));
        if !has {
            return Err(PathError::BadExtension {
                requested: requested.to_string(),
                expected,
            });
        }
    }

    let candidate = root.join(requested);

    // Containment is only checkable against real paths — canonicalize resolves
    // `.` segments and follows symlinks, which is the point.
    if let (Ok(canonical_root), Ok(canonical_candidate)) =
        (root.canonicalize(), candidate.canonicalize())
    {
        if !canonical_candidate.starts_with(&canonical_root) {
            return Err(PathError::EscapesRoot {
                requested: requested.to_string(),
                root: root.display().to_string(),
            });
        }
    }

    Ok(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root() -> tempfile::TempDir {
        tempfile::tempdir().expect("create temp dir")
    }

    #[test]
    fn accepts_ordinary_relative_paths() {
        let root = tmp_root();
        std::fs::write(root.path().join("net.gmod"), "x").unwrap();
        assert!(resolve_within(root.path(), "net.gmod", Some("gmod")).is_ok());

        std::fs::create_dir(root.path().join("sub")).unwrap();
        std::fs::write(root.path().join("sub/inner.gmod"), "x").unwrap();
        assert!(resolve_within(root.path(), "sub/inner.gmod", Some("gmod")).is_ok());
    }

    #[test]
    fn rejects_absolute_paths() {
        let root = tmp_root();
        // PathBuf::join with an absolute path REPLACES the base — the bug this
        // check exists to stop.
        let err = resolve_within(root.path(), "/etc/passwd", None).unwrap_err();
        assert!(matches!(err, PathError::Absolute { .. }), "got {err:?}");
    }

    #[test]
    fn rejects_parent_traversal() {
        let root = tmp_root();
        let err = resolve_within(root.path(), "../../outside.gmod", Some("gmod")).unwrap_err();
        assert!(
            matches!(err, PathError::ParentTraversal { .. }),
            "got {err:?}"
        );
        let err = resolve_within(root.path(), "sub/../../x.gmod", Some("gmod")).unwrap_err();
        assert!(
            matches!(err, PathError::ParentTraversal { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn rejects_wrong_extension() {
        let root = tmp_root();
        for bad in ["secrets.env", "key.pem", "passwd", "a.gfragx"] {
            let err = resolve_within(root.path(), bad, Some("gfrag")).unwrap_err();
            assert!(
                matches!(err, PathError::BadExtension { .. }),
                "{bad}: got {err:?}"
            );
        }
        std::fs::write(root.path().join("ok.gfrag"), "x").unwrap();
        assert!(resolve_within(root.path(), "ok.gfrag", Some("gfrag")).is_ok());
    }

    #[test]
    fn rejects_symlink_escaping_the_root() {
        let root = tmp_root();
        let outside = tmp_root();
        let secret = outside.path().join("secret.gmod");
        std::fs::write(&secret, "x").unwrap();

        // A name with no `..` and no leading `/` that still leaves the root.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret, root.path().join("link.gmod")).unwrap();
            let err = resolve_within(root.path(), "link.gmod", Some("gmod")).unwrap_err();
            assert!(matches!(err, PathError::EscapesRoot { .. }), "got {err:?}");
        }
    }

    #[test]
    fn nonexistent_path_is_not_an_error_here() {
        // "Not found" is the caller's error to report, and a path that resolves
        // to nothing leaks nothing.
        let root = tmp_root();
        assert!(resolve_within(root.path(), "missing.gmod", Some("gmod")).is_ok());
    }
}
