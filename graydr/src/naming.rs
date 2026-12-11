//! Identifier rules: what a graydr resource may be named, and how that name
//! becomes a legal identifier in each target dialect.
//!
//! One place owns this because the three dialects disagree about what an
//! identifier may contain, and the disagreement used to be resolved by accident:
//! a resource name was pasted verbatim into whatever position the module author
//! chose, so `my-net` emitted the Bicep symbolic name `vnet_my-net` (a hyphen is
//! illegal there) and `net.dot` emitted the Terraform label `"net.dot"` — both at
//! exit 0, both rejected only later by the provider's own tooling.
//!
//! The rules:
//!
//! * [`RESOURCE_NAME_MAX`] / [`validate_resource_name`] — a resource name is
//!   restricted to the INTERSECTION of what Terraform labels and Bicep symbolic
//!   names accept, so `${resource_name}` can be substituted into an identifier
//!   position in those dialects without transformation.
//! * [`resource_id`] — CloudFormation logical IDs are alphanumeric only (no
//!   underscore), so they cannot use the raw name. `${resource_id}` is the
//!   CamelCased alphanumeric form, which is simultaneously a legal
//!   CloudFormation logical ID, Terraform label, and Bicep symbolic name.

/// Longest permitted resource name.
///
/// CloudFormation caps a logical ID at 255 characters, and [`resource_id`] can
/// only shrink a name, never grow it. 64 is well inside every dialect's limit
/// and keeps emitted identifiers readable.
pub const RESOURCE_NAME_MAX: usize = 64;

/// Why a resource name was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameError {
    Empty,
    TooLong { len: usize },
    LeadingChar { found: char },
    IllegalChar { found: char },
}

impl std::fmt::Display for NameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NameError::Empty => write!(f, "a resource name must not be empty"),
            NameError::TooLong { len } => write!(
                f,
                "a resource name may be at most {RESOURCE_NAME_MAX} characters (got {len})"
            ),
            NameError::LeadingChar { found } => write!(
                f,
                "a resource name must start with an ASCII letter (got '{found}')"
            ),
            NameError::IllegalChar { found } => write!(
                f,
                "a resource name may contain only ASCII letters, digits, and '_' (got '{found}')"
            ),
        }
    }
}

/// Check `name` against the graydr resource-name grammar:
/// `[A-Za-z][A-Za-z0-9_]{0,63}`.
///
/// Deliberately narrower than the HCL label grammar the parser accepts. A name
/// that clears this is substitutable into an identifier position in Terraform
/// and Bicep as-is, and convertible to a CloudFormation logical ID by
/// [`resource_id`]. Non-ASCII is excluded for a second reason: the
/// cross-resource reference regex is ASCII-only, so a `${réseau.vpc_id}`
/// reference silently failed to match and was emitted verbatim.
pub fn validate_resource_name(name: &str) -> Result<(), NameError> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err(NameError::Empty);
    };
    if name.chars().count() > RESOURCE_NAME_MAX {
        return Err(NameError::TooLong {
            len: name.chars().count(),
        });
    }
    if !first.is_ascii_alphabetic() {
        return Err(NameError::LeadingChar { found: first });
    }
    for c in chars {
        if !(c.is_ascii_alphanumeric() || c == '_') {
            return Err(NameError::IllegalChar { found: c });
        }
    }
    Ok(())
}

/// The dialect-safe identifier form of a resource name, for `${resource_id}`.
///
/// Underscores are dropped and the following letter is upper-cased, so
/// `main_network` becomes `MainNetwork` — alphanumeric, so it is a legal
/// CloudFormation logical ID, and still legal as a Terraform label or Bicep
/// symbolic name.
///
/// Assumes `name` has passed [`validate_resource_name`]; anything outside the
/// grammar is filtered out rather than trusted, so this can never widen the
/// output character set.
///
/// Not injective — `a_b` and `ab` both yield `Ab`. That collision is caught at
/// assembly time by the emitted-identifier check, which compares what the
/// blocks actually emit rather than trusting this transform to keep names
/// apart.
pub fn resource_id(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut upper_next = true;
    for c in name.chars() {
        if c == '_' {
            upper_next = true;
            continue;
        }
        if !c.is_ascii_alphanumeric() {
            continue;
        }
        if upper_next {
            out.extend(c.to_uppercase());
            upper_next = false;
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_ordinary_names() {
        for name in ["net", "main_network", "db2", "a", "A_b_C9"] {
            assert!(
                validate_resource_name(name).is_ok(),
                "{name} must be accepted"
            );
        }
    }

    #[test]
    fn rejects_names_illegal_in_a_target_dialect() {
        // Hyphen: illegal as a Bicep symbolic name.
        assert_eq!(
            validate_resource_name("my-net"),
            Err(NameError::IllegalChar { found: '-' })
        );
        // Dot: illegal as a Terraform label, and ambiguous against `${a.b}`.
        assert_eq!(
            validate_resource_name("net.dot"),
            Err(NameError::IllegalChar { found: '.' })
        );
        // Leading digit: illegal in all three.
        assert_eq!(
            validate_resource_name("1net"),
            Err(NameError::LeadingChar { found: '1' })
        );
        // Non-ASCII: unmatchable by the cross-resource reference regex.
        assert_eq!(
            validate_resource_name("réseau"),
            Err(NameError::IllegalChar { found: 'é' })
        );
        assert_eq!(validate_resource_name(""), Err(NameError::Empty));
    }

    #[test]
    fn rejects_over_long_names() {
        let long = "a".repeat(RESOURCE_NAME_MAX + 1);
        assert_eq!(
            validate_resource_name(&long),
            Err(NameError::TooLong {
                len: RESOURCE_NAME_MAX + 1
            })
        );
        assert!(validate_resource_name(&"a".repeat(RESOURCE_NAME_MAX)).is_ok());
    }

    #[test]
    fn resource_id_is_camelcased_alphanumeric() {
        assert_eq!(resource_id("main_network"), "MainNetwork");
        assert_eq!(resource_id("net"), "Net");
        assert_eq!(resource_id("a_b_c"), "ABC");
        assert_eq!(resource_id("db2_primary"), "Db2Primary");
    }

    #[test]
    fn resource_id_output_is_a_valid_cfn_logical_id() {
        // CloudFormation logical IDs are alphanumeric only.
        for name in ["main_network", "net", "a_b_c", "db2_primary"] {
            let id = resource_id(name);
            assert!(
                id.chars().all(|c| c.is_ascii_alphanumeric()),
                "{id} must be alphanumeric"
            );
            assert!(
                id.chars().next().is_some_and(|c| c.is_ascii_alphabetic()),
                "{id} must start with a letter"
            );
        }
    }

    #[test]
    fn resource_id_is_not_injective() {
        // Underscores are dropped, so names differing only in underscore
        // placement can converge. `a_b` and `ab` do NOT collide (the underscore
        // capitalizes the next letter: `AB` vs `Ab`), but a trailing or doubled
        // underscore has nothing to capitalize and does:
        assert_eq!(resource_id("net"), resource_id("net_"));
        assert_eq!(resource_id("a_b"), resource_id("a__b"));
        assert_ne!(resource_id("a_b"), resource_id("ab"));
        // Hence the assembly-time emitted-identifier check, which compares what
        // the blocks actually emit rather than trusting this transform.
    }
}
