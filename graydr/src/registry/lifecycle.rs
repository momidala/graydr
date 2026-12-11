use std::str::FromStr;

/// Lifecycle state of a published module.
///
/// `Unknown` is a fail-closed sentinel (S6): any lifecycle string this client
/// doesn't recognize — including a missing field entirely — is treated as
/// blocking, not as `Active`. This matters because the registry may one day
/// add a new blocking state (e.g. `yanked`, `quarantined`) that an
/// un-upgraded client has never heard of; silently defaulting an unknown
/// state to "safe to use" would defeat the whole point of a lifecycle gate.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LifecycleState {
    Beta,
    Active,
    Deprecated,
    Retired,
    /// Anything the client doesn't recognize (including a missing field).
    /// Never sent by this client; only ever produced by parsing.
    #[serde(rename = "unknown")]
    Unknown,
}

impl LifecycleState {
    /// Returns true if this lifecycle state blocks new use of the module.
    pub fn blocks_new_use(&self) -> bool {
        matches!(self, LifecycleState::Retired | LifecycleState::Unknown)
    }
}

impl FromStr for LifecycleState {
    type Err = std::convert::Infallible;

    /// Parse a lifecycle state from a string. Unrecognized values map to
    /// `Unknown`, which fails CLOSED (see `blocks_new_use`) — this call can
    /// never fail outright, but it can refuse to treat unfamiliar input as
    /// safe.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "beta" => Self::Beta,
            "active" => Self::Active,
            "deprecated" => Self::Deprecated,
            "retired" => Self::Retired,
            _ => Self::Unknown,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_retired_blocks_new_use() {
        assert!(LifecycleState::Retired.blocks_new_use());
    }

    #[test]
    fn test_deprecated_does_not_block() {
        assert!(!LifecycleState::Deprecated.blocks_new_use());
    }

    #[test]
    fn test_active_does_not_block() {
        assert!(!LifecycleState::Active.blocks_new_use());
    }

    #[test]
    fn test_from_str_retired() {
        assert_eq!(
            "retired".parse::<LifecycleState>().unwrap(),
            LifecycleState::Retired
        );
    }

    #[test]
    fn test_from_str_unknown_fails_closed() {
        // S6: an unrecognized lifecycle string must NOT default to Active.
        let state: LifecycleState = "quarantined".parse().unwrap();
        assert_eq!(state, LifecycleState::Unknown);
        assert!(
            state.blocks_new_use(),
            "unknown lifecycle states must block by default"
        );
    }

    #[test]
    fn test_serialize_lowercase() {
        assert_eq!(
            serde_json::to_string(&LifecycleState::Deprecated).unwrap(),
            "\"deprecated\""
        );
    }
}
