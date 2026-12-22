//! Strict POSIX username validation (ungated, zero async dependencies).

use crate::error::RuntimeError;

/// Maximum accepted POSIX username length for privilege configuration.
pub const MAX_POSIX_USERNAME_LEN: usize = 64;

/// Validates a target username against strict POSIX rules, rejecting leading dashes,
/// traversal segments, whitespace, NUL bytes, and non-ASCII/shell metacharacters.
pub fn validate_posix_username(username: &str) -> Result<(), RuntimeError> {
    if username.is_empty() || username.len() > MAX_POSIX_USERNAME_LEN {
        return Err(RuntimeError::InvalidConfig {
            reason: format!(
                "invalid target_user length: must be 1..={MAX_POSIX_USERNAME_LEN} bytes"
            ),
        });
    }
    if username.contains("..") {
        return Err(RuntimeError::InvalidConfig {
            reason: "invalid target_user: path traversal sequence '..' is forbidden".to_owned(),
        });
    }
    let mut chars = username.chars();
    if !chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
    {
        return Err(RuntimeError::InvalidConfig {
            reason: "invalid target_user: must begin with an ASCII letter or '_'".to_owned(),
        });
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')) {
        return Err(RuntimeError::InvalidConfig {
            reason: "invalid target_user: contains forbidden characters".to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_posix_username_accepts_valid_and_rejects_invalid_names() {
        for valid in ["foreman-lane", "_foreman_1", "lane.worker", "Alice_01"] {
            assert!(
                validate_posix_username(valid).is_ok(),
                "expected {valid:?} to be accepted"
            );
        }
        let max_len = "a".repeat(MAX_POSIX_USERNAME_LEN);
        assert!(validate_posix_username(&max_len).is_ok());

        for invalid in [
            "",
            "-u",
            "--help",
            ".hidden",
            "../etc",
            "a..b",
            "lane/1",
            "lane\\1",
            "lane 1",
            "lane\t1",
            "lane\n1",
            "lane:0",
            "lane\0x",
            "1numericstart",
        ] {
            assert!(
                matches!(
                    validate_posix_username(invalid),
                    Err(RuntimeError::InvalidConfig { .. })
                ),
                "expected {invalid:?} to be rejected"
            );
        }

        let too_long = "a".repeat(MAX_POSIX_USERNAME_LEN + 1);
        assert!(matches!(
            validate_posix_username(&too_long),
            Err(RuntimeError::InvalidConfig { .. })
        ));
    }
}
