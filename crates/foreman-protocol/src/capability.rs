//! Per-lane HMAC-SHA256 capability token signing and verification.

use std::cmp::Ordering;
use std::fmt;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use serde::de::value::MapAccessDeserializer;
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::Sha256;
use strum::{Display, EnumString, IntoStaticStr};
use thiserror::Error;
use uuid::Uuid;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::types::ParseEnumError;

type HmacSha256 = Hmac<Sha256>;

/// Environment variable carrying the per-lane capability token.
pub const FOREMAN_LANE_CAP_ENV: &str = "FOREMAN_LANE_CAP";

/// Environment variable carrying the numeric UID of the running `foremand` daemon process.
pub const FOREMAN_DAEMON_UID_ENV: &str = "FOREMAN_DAEMON_UID";

/// Capability token format version prefix.
pub const CAPABILITY_TOKEN_VERSION: &str = "v1";

pub const MAX_CAPABILITY_TTL_SECS: i64 = 86_400;

/// Expected byte length of the symmetric HMAC capability secret.
pub const CAPABILITY_SECRET_LEN: usize = 32;

/// RPC error code for a missing, malformed, expired or mismatched capability token.
pub const ERR_UNAUTHORIZED_CAPABILITY: &str = "unauthorized_capability";

/// RPC error code for a capability token that the broker has revoked.
pub const ERR_CAPABILITY_REVOKED: &str = "capability_revoked";

/// Lane execution account identity encoded in a capability token.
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
pub enum LaneAccount {
    Primary,
    Routed,
}

impl LaneAccount {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Target daemon audience bound into a capability token so tokens cannot be replayed
/// across daemons.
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
pub enum CapabilityAudience {
    Relay,
    Broker,
    Reviewer,
    Qa,
    Diagnostic,
}

impl CapabilityAudience {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Maximum number of workflow files that one lane may be granted.
pub const MAX_WORKFLOW_GRANTS: usize = 16;

/// Publication tier of a granted workflow file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowTier {
    Tier1SafeCi,
    Tier2PrOnly,
}

/// Permission to publish one exact workflow file. Deserializes only from a map, never from a
/// positional sequence.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct WorkflowFileGrant {
    pub path: String,
    pub tier: WorkflowTier,
}

impl<'de> Deserialize<'de> for WorkflowFileGrant {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            path: String,
            tier: WorkflowTier,
        }

        struct GrantVisitor;

        impl<'de> Visitor<'de> for GrantVisitor {
            type Value = WorkflowFileGrant;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a workflow grant object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                let Fields { path, tier } = Fields::deserialize(MapAccessDeserializer::new(map))?;
                Ok(WorkflowFileGrant { path, tier })
            }
        }

        deserializer.deserialize_map(GrantVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WorkflowGrantError {
    #[error("{actual} workflow grants exceed the limit of {MAX_WORKFLOW_GRANTS}")]
    TooMany { actual: usize },

    #[error("{path:?} is not a .yml or .yaml file directly under .github/workflows/")]
    InvalidPath { path: String },

    #[error("workflow path {path:?} is granted more than once")]
    DuplicatePath { path: String },

    #[error("workflow grants are not sorted by path at {path:?}")]
    Unsorted { path: String },
}

/// Returns `true` if `path` is exactly `.github/workflows/<name>.yml` or `.yaml`, without
/// nested directories, `..` or control characters.
pub fn is_workflow_grant_path(path: &str) -> bool {
    path.strip_prefix(".github/workflows/")
        .and_then(|name| {
            name.strip_suffix(".yml")
                .or_else(|| name.strip_suffix(".yaml"))
        })
        .is_some_and(|stem| {
            !stem.is_empty() && !stem.contains('/') && !stem.chars().any(char::is_control)
        })
        && !path.contains("..")
}

/// Accepts only canonical grants: at most [`MAX_WORKFLOW_GRANTS`] valid, unique paths in
/// ascending byte order.
pub fn validate_workflow_grants(grants: &[WorkflowFileGrant]) -> Result<(), WorkflowGrantError> {
    if grants.len() > MAX_WORKFLOW_GRANTS {
        return Err(WorkflowGrantError::TooMany {
            actual: grants.len(),
        });
    }
    if let Some(grant) = grants
        .iter()
        .find(|grant| !is_workflow_grant_path(&grant.path))
    {
        return Err(WorkflowGrantError::InvalidPath {
            path: grant.path.clone(),
        });
    }
    for (previous, next) in grants.iter().zip(grants.iter().skip(1)) {
        let path = || next.path.clone();
        match previous.path.cmp(&next.path) {
            Ordering::Less => {}
            Ordering::Equal => return Err(WorkflowGrantError::DuplicatePath { path: path() }),
            Ordering::Greater => return Err(WorkflowGrantError::Unsorted { path: path() }),
        }
    }
    Ok(())
}

/// Sorts `grants` by path, then applies [`validate_workflow_grants`].
pub fn canonicalize_workflow_grants(
    mut grants: Vec<WorkflowFileGrant>,
) -> Result<Vec<WorkflowFileGrant>, WorkflowGrantError> {
    grants.sort_unstable();
    validate_workflow_grants(&grants)?;
    Ok(grants)
}

/// Claims embedded in a signed per-lane capability token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapClaims {
    pub cap_id: Uuid,
    pub aud: CapabilityAudience,
    pub repo: String,
    pub issue: u64,
    pub attempt_id: Uuid,
    pub account: LaneAccount,
    pub exp_unix: i64,
    /// Omitted when empty so that readers without this field still accept ordinary tokens.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workflow_grants: Vec<WorkflowFileGrant>,
}

/// Required audience, scope, and OS peer-account binding verified against decoded claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectedBinding<'a> {
    /// Require matching daemon audience and OS peer account. Use the verified claims to scope
    /// every operation when the caller supplies no repository.
    Peer {
        aud: CapabilityAudience,
        account: LaneAccount,
    },
    /// Require matching daemon audience, repository, and OS peer lane account.
    Repo {
        aud: CapabilityAudience,
        repo: &'a str,
        account: LaneAccount,
    },
    /// Require matching daemon audience, repository, issue, attempt UUID, and OS peer account.
    Lane {
        aud: CapabilityAudience,
        repo: &'a str,
        issue: u64,
        attempt_id: Uuid,
        account: LaneAccount,
    },
}

/// 256-bit symmetric key used to sign and verify lane capability tokens.
///
/// Key bytes are zeroized on drop and redacted from `Debug` output.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct CapabilitySecret([u8; CAPABILITY_SECRET_LEN]);

impl CapabilitySecret {
    /// Creates a capability secret from a 32-byte key.
    pub const fn new(bytes: [u8; CAPABILITY_SECRET_LEN]) -> Self {
        Self(bytes)
    }

    /// Creates a capability secret from a byte slice, verifying its length is 32 bytes.
    pub fn from_slice(slice: &[u8]) -> Result<Self, CapabilityError> {
        let bytes: [u8; CAPABILITY_SECRET_LEN] =
            slice
                .try_into()
                .map_err(|_| CapabilityError::InvalidSecretLength {
                    expected: CAPABILITY_SECRET_LEN,
                    actual: slice.len(),
                })?;
        Ok(Self(bytes))
    }

    /// Returns the raw key bytes for cryptographic operations.
    pub fn as_bytes(&self) -> &[u8; CAPABILITY_SECRET_LEN] {
        &self.0
    }
}

impl fmt::Debug for CapabilitySecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CapabilitySecret([REDACTED])")
    }
}

/// Errors produced during capability secret creation, signing, or verification.
#[derive(Debug, Error)]
pub enum CapabilityError {
    #[error("invalid capability secret length: expected {expected} bytes, got {actual}")]
    InvalidSecretLength { expected: usize, actual: usize },

    #[error("malformed capability token")]
    MalformedToken,

    #[error("unsupported capability token version")]
    UnsupportedVersion,

    #[error("invalid base64 encoding in capability token")]
    InvalidEncoding,

    #[error("invalid capability token signature")]
    InvalidSignature,

    #[error("invalid capability claims JSON: {0}")]
    InvalidClaims(#[from] serde_json::Error),

    #[error("capability token expired at {exp_unix} (now {now_unix})")]
    Expired { exp_unix: i64, now_unix: i64 },

    #[error("capability token {cap_id} has been revoked")]
    Revoked { cap_id: Uuid },

    #[error("capability token audience mismatch: expected {expected}, got {actual}")]
    AudienceMismatch {
        expected: CapabilityAudience,
        actual: CapabilityAudience,
    },

    #[error("requested repo {expected} does not match capability token repo {actual}")]
    RepoMismatch { expected: String, actual: String },

    #[error("requested issue #{expected} does not match capability token issue #{actual}")]
    IssueMismatch { expected: u64, actual: u64 },

    #[error("requested attempt {expected} does not match capability token attempt {actual}")]
    AttemptMismatch { expected: Uuid, actual: Uuid },

    #[error("peer account {expected} does not match capability token account {actual}")]
    AccountMismatch {
        expected: LaneAccount,
        actual: LaneAccount,
    },
}

/// Signs `claims` into a `v1.<payload_b64>.<hmac_sha256_b64>` capability token.
pub fn sign_capability(
    secret: &CapabilitySecret,
    claims: &CapClaims,
) -> Result<String, CapabilityError> {
    let payload_json = serde_json::to_vec(claims)?;
    let payload_b64 = URL_SAFE_NO_PAD.encode(payload_json);
    let signing_input = format!("{CAPABILITY_TOKEN_VERSION}.{payload_b64}");

    let mac = capability_mac(secret, &signing_input)?;
    let sig_b64 = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());

    Ok(format!("{signing_input}.{sig_b64}"))
}

/// Verifies a capability token using constant-time HMAC-SHA256 verification.
///
/// Enforces version `"v1"`, valid signature, valid JSON claims, `now_unix < exp_unix`,
/// non-revocation via `is_revoked`, and required audience, scope, and peer-account
/// matching against `expected`.
pub fn verify_capability(
    secret: &CapabilitySecret,
    token: &str,
    now_unix: i64,
    expected: ExpectedBinding<'_>,
    is_revoked: impl Fn(Uuid) -> bool,
) -> Result<CapClaims, CapabilityError> {
    let mut parts = token.split('.');
    let version = parts.next().ok_or(CapabilityError::MalformedToken)?;
    let payload_b64 = parts.next().ok_or(CapabilityError::MalformedToken)?;
    let sig_b64 = parts.next().ok_or(CapabilityError::MalformedToken)?;
    if parts.next().is_some() || payload_b64.is_empty() || sig_b64.is_empty() {
        return Err(CapabilityError::MalformedToken);
    }

    if version != CAPABILITY_TOKEN_VERSION {
        return Err(CapabilityError::UnsupportedVersion);
    }

    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| CapabilityError::InvalidEncoding)?;

    let signing_input = format!("{version}.{payload_b64}");
    capability_mac(secret, &signing_input)?
        .verify_slice(&sig_bytes)
        .map_err(|_| CapabilityError::InvalidSignature)?;

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| CapabilityError::InvalidEncoding)?;
    let claims: CapClaims = serde_json::from_slice(&payload_bytes)?;

    if now_unix >= claims.exp_unix {
        return Err(CapabilityError::Expired {
            exp_unix: claims.exp_unix,
            now_unix,
        });
    }

    if is_revoked(claims.cap_id) {
        return Err(CapabilityError::Revoked {
            cap_id: claims.cap_id,
        });
    }

    verify_binding(claims, expected)
}

fn capability_mac(secret: &CapabilitySecret, input: &str) -> Result<HmacSha256, CapabilityError> {
    let key = secret.as_bytes();
    let mut mac =
        HmacSha256::new_from_slice(key).map_err(|_| CapabilityError::InvalidSecretLength {
            expected: CAPABILITY_SECRET_LEN,
            actual: key.len(),
        })?;
    mac.update(input.as_bytes());
    Ok(mac)
}

fn verify_binding(
    claims: CapClaims,
    expected: ExpectedBinding<'_>,
) -> Result<CapClaims, CapabilityError> {
    let (aud, repo, account, lane) = match expected {
        ExpectedBinding::Peer { aud, account } => (aud, None, account, None),
        ExpectedBinding::Repo { aud, repo, account } => (aud, Some(repo), account, None),
        ExpectedBinding::Lane {
            aud,
            repo,
            issue,
            attempt_id,
            account,
        } => (aud, Some(repo), account, Some((issue, attempt_id))),
    };
    if claims.aud != aud {
        return Err(CapabilityError::AudienceMismatch {
            expected: aud,
            actual: claims.aud,
        });
    }
    if let Some(repo) = repo
        && !claims.repo.eq_ignore_ascii_case(repo)
    {
        return Err(CapabilityError::RepoMismatch {
            expected: repo.to_owned(),
            actual: claims.repo,
        });
    }
    if let Some((issue, attempt_id)) = lane {
        if claims.issue != issue {
            return Err(CapabilityError::IssueMismatch {
                expected: issue,
                actual: claims.issue,
            });
        }
        if claims.attempt_id != attempt_id {
            return Err(CapabilityError::AttemptMismatch {
                expected: attempt_id,
                actual: claims.attempt_id,
            });
        }
    }
    if claims.account != account {
        return Err(CapabilityError::AccountMismatch {
            expected: account,
            actual: claims.account,
        });
    }
    Ok(claims)
}

/// Returns `true` if `branch` is `<kind>/<issue>-<slug>`: a lowercase ASCII kind, the exact
/// `issue` and a non-empty slug without `/`. No branch belongs to issue 0.
pub fn is_issue_branch(branch: &str, issue: u64) -> bool {
    let Some((kind, suffix)) = branch.split_once('/') else {
        return false;
    };
    let Some((number, slug)) = suffix.split_once('-') else {
        return false;
    };
    issue != 0
        && !kind.is_empty()
        && kind.bytes().all(|b| b.is_ascii_lowercase())
        && number == issue.to_string()
        && !slug.is_empty()
        && !slug.contains('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_issue_branch_names_its_exact_issue() {
        for (branch, issue, owned) in [
            ("feat/12-relay", 12, true),
            ("fix/12-a-b.c", 12, true),
            ("feat/12-relay", 1, false),
            ("feat/12-relay", 120, false),
            ("feat/012-relay", 12, false),
            ("feat/+12-relay", 12, false),
            ("Feat/12-relay", 12, false),
            ("/12-relay", 12, false),
            ("feat/12-", 12, false),
            ("feat/12", 12, false),
            ("feat/12-a/b", 12, false),
            ("feat/x/12-relay", 12, false),
            ("12-relay", 12, false),
            ("feat/0-relay", 0, false),
            ("", 12, false),
        ] {
            assert_eq!(is_issue_branch(branch, issue), owned, "{branch:?} {issue}");
        }
    }

    fn sample_secret() -> CapabilitySecret {
        CapabilitySecret::new([0x42; CAPABILITY_SECRET_LEN])
    }

    fn sample_claims(account: LaneAccount) -> CapClaims {
        CapClaims {
            cap_id: Uuid::new_v4(),
            aud: CapabilityAudience::Relay,
            repo: "vulcancodehq/foreman".to_owned(),
            issue: 10,
            attempt_id: Uuid::new_v4(),
            account,
            exp_unix: 2_000_000_000,
            workflow_grants: Vec::new(),
        }
    }

    fn grant(path: &str, tier: WorkflowTier) -> WorkflowFileGrant {
        WorkflowFileGrant {
            path: path.to_owned(),
            tier,
        }
    }

    const LEGACY_V1_CLAIMS: &str = concat!(
        r#"{"cap_id":"00000000-0000-0000-0000-000000000001","aud":"relay","#,
        r#""repo":"vulcancodehq/foreman","issue":10,"#,
        r#""attempt_id":"00000000-0000-0000-0000-000000000002","#,
        r#""account":"primary","exp_unix":2000000000}"#,
    );
    const LEGACY_V1_SIGNATURE: &str = "2nRbTSJNpRk2BlKPh0JGI1HZqhyT9cAeZvyLfHAWlZk";

    const RELAY_PEER: ExpectedBinding<'static> = ExpectedBinding::Peer {
        aud: CapabilityAudience::Relay,
        account: LaneAccount::Primary,
    };

    #[test]
    fn claims_without_workflow_grants_keep_the_legacy_v1_wire_bytes() {
        let secret = sample_secret();
        let token = format!(
            "v1.{}.{LEGACY_V1_SIGNATURE}",
            URL_SAFE_NO_PAD.encode(LEGACY_V1_CLAIMS)
        );

        let claims = verify_capability(&secret, &token, 1_000, RELAY_PEER, |_| false).unwrap();

        assert_eq!(claims.workflow_grants, []);
        assert_eq!(serde_json::to_string(&claims).unwrap(), LEGACY_V1_CLAIMS);
        assert_eq!(sign_capability(&secret, &claims).unwrap(), token);
    }

    #[test]
    fn workflow_grants_round_trip_and_reject_malformed_entries() {
        let secret = sample_secret();
        let mut claims = sample_claims(LaneAccount::Primary);
        claims.workflow_grants = vec![
            grant(".github/workflows/ci.yml", WorkflowTier::Tier1SafeCi),
            grant(".github/workflows/tracker.yaml", WorkflowTier::Tier2PrOnly),
        ];
        let token = sign_capability(&secret, &claims).unwrap();
        assert_eq!(
            verify_capability(&secret, &token, 1_000, RELAY_PEER, |_| false).unwrap(),
            claims
        );

        let wire = serde_json::to_value(&claims).unwrap();
        assert_eq!(
            wire["workflow_grants"],
            serde_json::json!([
                {"path": ".github/workflows/ci.yml", "tier": "tier1_safe_ci"},
                {"path": ".github/workflows/tracker.yaml", "tier": "tier2_pr_only"},
            ])
        );
        let path = ".github/workflows/ci.yml";
        let entry = format!(r#"{{"path":"{path}","tier":"tier1_safe_ci"}}"#);
        let with_entry = |entry: &str| {
            let claims = LEGACY_V1_CLAIMS.strip_suffix('}').unwrap();
            serde_json::from_str::<CapClaims>(&format!(r#"{claims},"workflow_grants":[{entry}]}}"#))
        };
        assert_eq!(
            with_entry(&entry).unwrap().workflow_grants,
            [grant(path, WorkflowTier::Tier1SafeCi)]
        );
        for invalid in [
            format!(r#"["{path}","tier1_safe_ci"]"#),
            "[]".to_owned(),
            "{}".to_owned(),
            "null".to_owned(),
            format!(r#""{path}""#),
            format!(r#"{{"path":"{path}"}}"#),
            r#"{"tier":"tier1_safe_ci"}"#.to_owned(),
            format!(r#"{{"path":"{path}","tier":"tier3"}}"#),
            format!(r#"{{"path":"{path}","tier":"tier1_safe_ci","extra":"x"}}"#),
            format!(r#"{{"path":"{path}","path":"{path}","tier":"tier1_safe_ci"}}"#),
        ] {
            assert!(with_entry(&invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn workflow_grant_paths_name_one_workflow_file() {
        for (path, valid) in [
            (".github/workflows/ci.yml", true),
            (".github/workflows/release-binaries.yaml", true),
            ("../foo.yml", false),
            (".github/workflows/../foo.yml", false),
            (".github/workflows/sub/a.yml", false),
            (".github/workflows//a.yml", false),
            (".github/workflows/a.txt", false),
            (".github/workflows/a.yml/", false),
            ("/.github/workflows/a.yml", false),
            (".github/workflows/.yml", false),
            (".github/workflows/a\0.yml", false),
            (".github/workflows/a\n.yml", false),
            (".github/workflows/a.YML", false),
            (".GitHub/workflows/a.yml", false),
            (".github/workflows/", false),
            ("", false),
        ] {
            assert_eq!(is_workflow_grant_path(path), valid, "{path:?}");
            assert_eq!(
                validate_workflow_grants(&[grant(path, WorkflowTier::Tier1SafeCi)]).is_ok(),
                valid,
                "{path:?}"
            );
        }
    }

    #[test]
    fn workflow_grant_lists_are_bounded_unique_and_sorted() {
        let numbered = |count: usize| -> Vec<_> {
            (0..count)
                .map(|n| {
                    grant(
                        &format!(".github/workflows/{n:02}.yml"),
                        WorkflowTier::Tier1SafeCi,
                    )
                })
                .collect()
        };
        let full = numbered(MAX_WORKFLOW_GRANTS);
        assert_eq!(validate_workflow_grants(&[]), Ok(()));
        assert_eq!(validate_workflow_grants(&full), Ok(()));
        assert_eq!(
            canonicalize_workflow_grants(numbered(MAX_WORKFLOW_GRANTS + 1)),
            Err(WorkflowGrantError::TooMany { actual: 17 })
        );

        let reversed: Vec<_> = full.iter().rev().cloned().collect();
        assert!(matches!(
            validate_workflow_grants(&reversed),
            Err(WorkflowGrantError::Unsorted { .. })
        ));
        assert_eq!(canonicalize_workflow_grants(reversed), Ok(full));

        let path = ".github/workflows/ci.yml";
        assert_eq!(
            canonicalize_workflow_grants(vec![
                grant(path, WorkflowTier::Tier2PrOnly),
                grant(path, WorkflowTier::Tier1SafeCi),
            ]),
            Err(WorkflowGrantError::DuplicatePath {
                path: path.to_owned()
            })
        );
    }

    #[test]
    fn signs_and_verifies_valid_token_for_repo_and_lane_bindings() {
        let secret = sample_secret();
        let claims = sample_claims(LaneAccount::Primary);
        let token = sign_capability(&secret, &claims).unwrap();
        assert!(token.starts_with("v1."));
        assert_eq!(token.split('.').count(), 3);

        let verified_repo = verify_capability(
            &secret,
            &token,
            1_999_999_999,
            ExpectedBinding::Repo {
                aud: CapabilityAudience::Relay,
                repo: "vulcancodehq/foreman",
                account: LaneAccount::Primary,
            },
            |_| false,
        )
        .unwrap();
        assert_eq!(verified_repo, claims);

        let verified_lane = verify_capability(
            &secret,
            &token,
            1_999_999_999,
            ExpectedBinding::Lane {
                aud: CapabilityAudience::Relay,
                repo: "vulcancodehq/foreman",
                issue: claims.issue,
                attempt_id: claims.attempt_id,
                account: LaneAccount::Primary,
            },
            |_| false,
        )
        .unwrap();
        assert_eq!(verified_lane, claims);

        let verified_case = verify_capability(
            &secret,
            &token,
            1_999_999_999,
            ExpectedBinding::Repo {
                aud: CapabilityAudience::Relay,
                repo: "VulcanCodeHQ/Foreman",
                account: LaneAccount::Primary,
            },
            |_| false,
        )
        .unwrap();
        assert_eq!(verified_case, claims);
    }

    #[test]
    fn rejects_invalid_tokens_scopes_audiences_accounts_and_unknown_claims() {
        let secret = sample_secret();
        let other = CapabilitySecret::new([0x24; CAPABILITY_SECRET_LEN]);
        let claims = sample_claims(LaneAccount::Primary);
        let token = sign_capability(&secret, &claims).unwrap();
        let repo_binding = ExpectedBinding::Repo {
            aud: CapabilityAudience::Relay,
            repo: "vulcancodehq/foreman",
            account: LaneAccount::Primary,
        };
        let lane_binding = |aud, issue, attempt_id, account| ExpectedBinding::Lane {
            aud,
            repo: "vulcancodehq/foreman",
            issue,
            attempt_id,
            account,
        };

        let parts: Vec<&str> = token.split('.').collect();
        let mut tampered_claims = claims.clone();
        tampered_claims.issue = 999;
        let tampered_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&tampered_claims).unwrap());
        let tampered = format!("{}.{}.{}", parts[0], tampered_b64, parts[2]);

        let mut raw_obj = serde_json::to_value(&claims).unwrap();
        raw_obj
            .as_object_mut()
            .unwrap()
            .insert("allowed_ops".to_owned(), serde_json::json!(["ping"]));
        let unknown_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&raw_obj).unwrap());
        let signing_input = format!("{CAPABILITY_TOKEN_VERSION}.{unknown_b64}");
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(signing_input.as_bytes());
        let unknown_tok = format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
        );

        let other_attempt = Uuid::new_v4();
        type CapCase<'a> = (
            &'a str,
            &'a CapabilitySecret,
            &'a str,
            i64,
            ExpectedBinding<'a>,
            Option<Uuid>,
            fn(&CapabilityError) -> bool,
        );
        let cases: Vec<CapCase<'_>> = vec![
            (
                "wrong_secret",
                &other,
                &token,
                1_000,
                repo_binding,
                None,
                |e| matches!(e, CapabilityError::InvalidSignature),
            ),
            (
                "tampered",
                &secret,
                &tampered,
                1_000,
                repo_binding,
                None,
                |e| matches!(e, CapabilityError::InvalidSignature),
            ),
            (
                "expired_boundary",
                &secret,
                &token,
                claims.exp_unix,
                repo_binding,
                None,
                |e| matches!(e, CapabilityError::Expired { .. }),
            ),
            (
                "revoked",
                &secret,
                &token,
                1_000,
                repo_binding,
                Some(claims.cap_id),
                |e| matches!(e, CapabilityError::Revoked { .. }),
            ),
            (
                "repo_mismatch",
                &secret,
                &token,
                1_000,
                ExpectedBinding::Repo {
                    aud: CapabilityAudience::Relay,
                    repo: "other/repo",
                    account: LaneAccount::Primary,
                },
                None,
                |e| matches!(e, CapabilityError::RepoMismatch { .. }),
            ),
            (
                "issue_mismatch",
                &secret,
                &token,
                1_000,
                lane_binding(
                    CapabilityAudience::Relay,
                    11,
                    claims.attempt_id,
                    LaneAccount::Primary,
                ),
                None,
                |e| {
                    matches!(
                        e,
                        CapabilityError::IssueMismatch {
                            expected: 11,
                            actual: 10
                        }
                    )
                },
            ),
            (
                "malformed_no_dots",
                &secret,
                "not-a-token",
                0,
                repo_binding,
                None,
                |e| matches!(e, CapabilityError::MalformedToken),
            ),
            (
                "wrong_version",
                &secret,
                "v2.abc.def",
                0,
                repo_binding,
                None,
                |e| matches!(e, CapabilityError::UnsupportedVersion),
            ),
            (
                "extra_segment",
                &secret,
                "v1.abc.def.extra",
                0,
                repo_binding,
                None,
                |e| matches!(e, CapabilityError::MalformedToken),
            ),
            (
                "unknown_claim_field",
                &secret,
                &unknown_tok,
                1_000,
                repo_binding,
                None,
                |e| matches!(e, CapabilityError::InvalidClaims(_)),
            ),
        ];
        for (name, sec, tok, now, binding, revoked_id, check) in cases {
            let err =
                verify_capability(sec, tok, now, binding, |id| revoked_id == Some(id)).unwrap_err();
            assert!(check(&err), "case {name}: unexpected error {err:?}");
        }
        assert!(matches!(
            verify_capability(
                &secret,
                &token,
                1_000,
                lane_binding(
                    CapabilityAudience::Relay,
                    claims.issue,
                    other_attempt,
                    LaneAccount::Primary,
                ),
                |_| false,
            ),
            Err(CapabilityError::AttemptMismatch { expected, actual })
                if expected == other_attempt && actual == claims.attempt_id
        ));

        for wrong_aud in [CapabilityAudience::Broker, CapabilityAudience::Qa] {
            for binding in [
                ExpectedBinding::Repo {
                    aud: wrong_aud,
                    repo: "vulcancodehq/foreman",
                    account: LaneAccount::Primary,
                },
                lane_binding(
                    wrong_aud,
                    claims.issue,
                    claims.attempt_id,
                    LaneAccount::Primary,
                ),
            ] {
                let err =
                    verify_capability(&secret, &token, 1_000, binding, |_| false).unwrap_err();
                assert!(matches!(
                    err,
                    CapabilityError::AudienceMismatch { expected, actual }
                        if expected == wrong_aud && actual == CapabilityAudience::Relay
                ));
            }
        }

        for (tok_acc, peer_acc) in [
            (LaneAccount::Primary, LaneAccount::Routed),
            (LaneAccount::Routed, LaneAccount::Primary),
        ] {
            let c = sample_claims(tok_acc);
            let t = sign_capability(&secret, &c).unwrap();
            for binding in [
                ExpectedBinding::Repo {
                    aud: CapabilityAudience::Relay,
                    repo: "vulcancodehq/foreman",
                    account: peer_acc,
                },
                lane_binding(CapabilityAudience::Relay, c.issue, c.attempt_id, peer_acc),
            ] {
                let err = verify_capability(&secret, &t, 1_000, binding, |_| false).unwrap_err();
                assert!(matches!(
                    err,
                    CapabilityError::AccountMismatch { expected, actual }
                        if expected == peer_acc && actual == tok_acc
                ));
            }
        }
    }

    #[test]
    fn binding_mismatches_name_the_caller_and_token_values() {
        let secret = sample_secret();
        let claims = sample_claims(LaneAccount::Primary);
        let token = sign_capability(&secret, &claims).unwrap();
        let other_attempt = Uuid::new_v4();
        let lane = |repo, issue, attempt_id, account| ExpectedBinding::Lane {
            aud: CapabilityAudience::Relay,
            repo,
            issue,
            attempt_id,
            account,
        };
        let CapClaims {
            ref repo,
            issue,
            attempt_id,
            account,
            ..
        } = claims;
        type MismatchCase<'a> = (
            ExpectedBinding<'a>,
            fn(&CapabilityError) -> bool,
            &'a str,
            String,
            String,
        );
        let cases: [MismatchCase<'_>; 4] = [
            (
                lane("acme/other", issue, attempt_id, account),
                |e| matches!(e, CapabilityError::RepoMismatch { .. }),
                "request",
                "acme/other".to_owned(),
                repo.clone(),
            ),
            (
                lane(repo, 11, attempt_id, account),
                |e| matches!(e, CapabilityError::IssueMismatch { .. }),
                "request",
                "11".to_owned(),
                issue.to_string(),
            ),
            (
                lane(repo, issue, other_attempt, account),
                |e| matches!(e, CapabilityError::AttemptMismatch { .. }),
                "request",
                other_attempt.to_string(),
                attempt_id.to_string(),
            ),
            (
                lane(repo, issue, attempt_id, LaneAccount::Routed),
                |e| matches!(e, CapabilityError::AccountMismatch { .. }),
                "peer",
                LaneAccount::Routed.to_string(),
                account.to_string(),
            ),
        ];
        for (binding, is_variant, source, caller, bound) in cases {
            let error = verify_capability(&secret, &token, 1_000, binding, |_| false).unwrap_err();
            assert!(is_variant(&error), "{error:?}");
            let message = error.to_string();
            let label = |value: &str, other: &str| {
                let (before, _) = message.split_once(value).expect(value);
                before.rsplit(other).next().unwrap().to_owned()
            };
            let caller_label = label(&caller, &bound);
            assert!(caller_label.contains(source), "{message}");
            assert!(!caller_label.contains("expected"), "{message}");
            assert!(!caller_label.contains("token"), "{message}");
            assert!(label(&bound, &caller).contains("token"), "{message}");
        }
    }

    #[test]
    fn secret_debug_does_not_leak_key_bytes() {
        let secret = CapabilitySecret::new([0xFE; CAPABILITY_SECRET_LEN]);
        let formatted = format!("{secret:?}");
        assert!(!formatted.is_empty());
        assert!(!formatted.contains("254"));
        assert!(!formatted.to_ascii_lowercase().contains("fe"));
    }
}
