//! Canonical domain enums and process exit codes shared across Foreman crates.

use serde::{Deserialize, Serialize};
use strum::{Display, EnumString, IntoStaticStr};
use thiserror::Error;

/// Process exit code for success.
pub const EXIT_OK: i32 = 0;

/// Process exit code when command succeeded with findings (e.g., lint failures).
pub const EXIT_FINDINGS: i32 = 1;

/// Process exit code for CLI usage or runtime errors.
pub const EXIT_USAGE_OR_ERROR: i32 = 2;

/// Typed process exit code matching Foreman's CLI contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum ExitCode {
    Ok = EXIT_OK,
    Findings = EXIT_FINDINGS,
    UsageOrError = EXIT_USAGE_OR_ERROR,
}

impl ExitCode {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }
}

impl From<ExitCode> for i32 {
    fn from(value: ExitCode) -> Self {
        value.as_i32()
    }
}

impl From<ExitCode> for std::process::ExitCode {
    fn from(value: ExitCode) -> Self {
        Self::from(value.as_i32() as u8)
    }
}

/// Error returned when parsing a canonical enum variant from a string fails.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid {enum_name} value: {value:?}")]
pub struct ParseEnumError {
    pub enum_name: &'static str,
    pub value: String,
}

impl ParseEnumError {
    pub fn new(enum_name: &'static str, value: impl Into<String>) -> Self {
        Self {
            enum_name,
            value: value.into(),
        }
    }

    /// Builds a [`ParseEnumError`] using the unqualified type name of `T` (used by `strum` `parse_err_fn`).
    pub fn for_type<T>(value: &str) -> Self {
        let full = std::any::type_name::<T>();
        let short = full.rsplit("::").next().unwrap_or(full);
        Self::new(short, value)
    }
}

/// Defines a wire enum with matching serde and string representations.
#[macro_export]
macro_rules! wire_enum {
    (
        $(#[$meta:meta])*
        $case:literal,
        pub enum $name:ident { $($variant:ident),+ $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash,
            ::serde::Serialize, ::serde::Deserialize,
            ::strum::Display, ::strum::IntoStaticStr, ::strum::EnumString,
        )]
        #[serde(rename_all = $case)]
        #[strum(
            serialize_all = $case,
            parse_err_ty = $crate::types::ParseEnumError,
            parse_err_fn = $crate::types::ParseEnumError::for_type::<Self>
        )]
        pub enum $name { $($variant,)+ }

        impl $name {
            pub fn as_str(self) -> &'static str {
                self.into()
            }
        }
    };
}

/// Lifecycle state of an implementer lane in local SQLite state.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    IntoStaticStr,
    EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(
    serialize_all = "snake_case",
    parse_err_ty = ParseEnumError,
    parse_err_fn = ParseEnumError::for_type::<Self>
)]
pub enum LaneState {
    Starting,
    Running,
    ParkedArmed,
    Resuming,
    Exited,
    Merged,
    Retired,
}

impl LaneState {
    pub fn as_str(self) -> &'static str {
        self.into()
    }

    pub const fn is_live(self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::Resuming)
    }
}

/// Local git mergeability verdict computed without touching GitHub's async mergeable field.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    IntoStaticStr,
    EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(
    serialize_all = "snake_case",
    parse_err_ty = ParseEnumError,
    parse_err_fn = ParseEnumError::for_type::<Self>
)]
pub enum MergeableLocal {
    Unknown,
    Clean,
    Conflicting,
}

impl MergeableLocal {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Native GitHub issue relationship kind.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    IntoStaticStr,
    EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(
    serialize_all = "snake_case",
    parse_err_ty = ParseEnumError,
    parse_err_fn = ParseEnumError::for_type::<Self>
)]
pub enum IssueRelationKind {
    SubIssue,
    BlockedBy,
}

impl IssueRelationKind {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Reason a pull request requires coordinator or founder attention.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    IntoStaticStr,
    EnumString,
)]
#[serde(rename_all = "kebab-case")]
#[strum(
    serialize_all = "kebab-case",
    parse_err_ty = ParseEnumError,
    parse_err_fn = ParseEnumError::for_type::<Self>
)]
pub enum PrAttentionReason {
    Disarmed,
    CleanDisarmed,
    ReviewRoundsExceeded,
    ReviewBlocked,
    ReviewStalled,
    RequiredCheckMissing,
    Conflicting,
}

impl PrAttentionReason {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Unix-socket peer role resolved from OS credentials (`getpeereid` / `SO_PEERCRED`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    IntoStaticStr,
    EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(
    serialize_all = "snake_case",
    parse_err_ty = ParseEnumError,
    parse_err_fn = ParseEnumError::for_type::<Self>
)]
pub enum PeerRole {
    Founder,
    LanePrimary,
    LaneRouted,
    Relay,
    Broker,
    Reviewer,
    Qa,
    Diagnostic,
}

impl PeerRole {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Identifies whether an output chunk came from stdout or stderr.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    Stdout,
    Stderr,
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    #[test]
    fn strum_enums_preserve_wire_strings_and_parse_enum_error() {
        assert_eq!(LaneState::ParkedArmed.as_str(), "parked_armed");
        assert_eq!(
            LaneState::from_str("parked_armed"),
            Ok(LaneState::ParkedArmed)
        );
        assert_eq!(
            LaneState::from_str("bogus"),
            Err(ParseEnumError::new("LaneState", "bogus"))
        );
        assert_eq!(PrAttentionReason::CleanDisarmed.as_str(), "clean-disarmed");
        assert_eq!(
            PrAttentionReason::from_str("clean-disarmed"),
            Ok(PrAttentionReason::CleanDisarmed)
        );
        assert_eq!(
            PrAttentionReason::from_str("nope"),
            Err(ParseEnumError::new("PrAttentionReason", "nope"))
        );
    }
}
