//! Anthropic-compatible providers stored in the root-owned `/etc/foreman/providers.json`.

use std::collections::BTreeMap;
use std::fmt;
use std::net::Ipv6Addr;
use std::path::{Path, PathBuf};

use foreman_ipc::{TrustedFilePolicy, read_trusted_bytes};
use foreman_protocol::ALLOWED_AI_CREDENTIAL_ENV;
use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use thiserror::Error;

use crate::hosts::{CLAUDE_OPENROUTER_BASE_URL, OPENROUTER_KEY_ENV};
use crate::roles::decode_json;

pub const PROVIDERS_FILE_PATH: &str = "/etc/foreman/providers.json";
pub const PROVIDERS_FILE_VERSION: u32 = 1;
pub const OPENROUTER_PROVIDER_ID: &str = "openrouter";

/// Route selectors and harness names that cannot be provider IDs.
pub const RESERVED_PROVIDER_IDS: &[&str] = &[
    "primary",
    "default",
    "claude",
    "codex",
    "agy",
    "open-weights",
];

const ALLOW_LOOPBACK_HTTP: bool = cfg!(any(test, feature = "test-support"));

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAuthMode {
    /// Sends the key as `Authorization: Bearer`.
    #[default]
    Bearer,
    /// Sends the key as `x-api-key`.
    ApiKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// API root to which Claude Code appends `/v1/messages`, stored without trailing slashes.
    pub base_url: String,
    /// Name of the provider's key in the lane's `model-env.json`.
    pub credential_key: String,
    #[serde(default)]
    pub auth_mode: ProviderAuthMode,
    #[serde(default = "enabled")]
    pub disable_tool_search: bool,
}

const fn enabled() -> bool {
    true
}

/// The configured providers and the built-in `openrouter`, which a configured entry replaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRegistry {
    providers: BTreeMap<String, ProviderConfig>,
}

#[derive(Debug, Error)]
pub enum ProvidersError {
    #[error("providers file {} is untrusted: {source}", .path.display())]
    Untrusted {
        path: PathBuf,
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("providers file {} is invalid: {reason}", .path.display())]
    Invalid { path: PathBuf, reason: String },
}

/// Reads the providers file under the trusted system-file policy for `owner_uid` (root in
/// production). An absent file yields the built-in registry; any other problem is an error.
pub fn read_providers(path: &Path, owner_uid: u32) -> Result<ProviderRegistry, ProvidersError> {
    let policy = TrustedFilePolicy::system(owner_uid)
        .optional(true)
        .max_bytes(crate::MAX_CONFIG_BYTES);
    let bytes = read_trusted_bytes(path, &policy).map_err(|source| ProvidersError::Untrusted {
        path: path.to_owned(),
        source: Box::new(source),
    })?;
    bytes.map_or_else(
        || Ok(ProviderRegistry::default()),
        |bytes| {
            ProviderRegistry::from_json(&bytes).map_err(|reason| ProvidersError::Invalid {
                path: path.to_owned(),
                reason,
            })
        },
    )
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        let openrouter = ProviderConfig {
            base_url: CLAUDE_OPENROUTER_BASE_URL.to_owned(),
            credential_key: OPENROUTER_KEY_ENV.to_owned(),
            auth_mode: ProviderAuthMode::Bearer,
            disable_tool_search: true,
        };
        Self {
            providers: BTreeMap::from([(OPENROUTER_PROVIDER_ID.to_owned(), openrouter)]),
        }
    }
}

impl ProviderRegistry {
    pub fn get(&self, id: &str) -> Option<&ProviderConfig> {
        self.providers.get(id)
    }

    /// Source key names to remove from the ambient environment of a lane.
    pub fn credential_keys(&self) -> impl Iterator<Item = &str> {
        self.providers
            .values()
            .map(|provider| provider.credential_key.as_str())
    }

    fn from_json(bytes: &[u8]) -> Result<Self, String> {
        let file: ProvidersFile = decode_json(bytes).map_err(|err| err.to_string())?;
        if file.version != PROVIDERS_FILE_VERSION {
            return Err(format!("unsupported version {}", file.version));
        }
        let mut registry = Self::default();
        for (id, entry) in file.providers {
            if !is_valid_provider_id(&id) {
                return Err(format!("provider ID {id:?} is reserved or malformed"));
            }
            let provider = decode_json::<ProviderConfig>(entry.get().as_bytes())
                .map_err(|err| err.to_string())
                .and_then(|provider| provider.validated(ALLOW_LOOPBACK_HTTP))
                .map_err(|reason| format!("provider {id:?}: {reason}"))?;
            registry.providers.insert(id, provider);
        }
        Ok(registry)
    }
}

/// Whether `id` matches `^[a-z0-9][a-z0-9-]*$` and is not reserved.
pub fn is_valid_provider_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !RESERVED_PROVIDER_IDS.contains(&id)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProvidersFile {
    version: u32,
    #[serde(deserialize_with = "provider_map")]
    providers: BTreeMap<String, Box<RawValue>>,
}

fn provider_map<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, Box<RawValue>>, D::Error> {
    struct ProvidersVisitor;
    impl<'de> Visitor<'de> for ProvidersVisitor {
        type Value = BTreeMap<String, Box<RawValue>>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object of provider entries")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut providers = BTreeMap::new();
            while let Some((id, entry)) = map.next_entry()? {
                if providers.insert(id, entry).is_some() {
                    return Err(A::Error::custom("duplicate provider ID"));
                }
            }
            Ok(providers)
        }
    }
    deserializer.deserialize_map(ProvidersVisitor)
}

impl ProviderConfig {
    fn validated(mut self, allow_loopback_http: bool) -> Result<Self, String> {
        self.base_url = normalize_base_url(&self.base_url, allow_loopback_http)
            .map_err(|reason| format!("base_url {reason}"))?;
        let key = self.credential_key.as_str();
        if !key.starts_with(|c: char| c.is_ascii_uppercase())
            || !key
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err("credential_key must match ^[A-Z][A-Z0-9_]*$".to_owned());
        }
        if ALLOWED_AI_CREDENTIAL_ENV.contains(&key) {
            return Err(format!("credential_key {key} belongs to a primary account"));
        }
        Ok(self)
    }
}

/// Validates an API root and removes its trailing slashes. Errors never repeat the URL, which
/// may hold a misplaced secret.
fn normalize_base_url(raw: &str, allow_loopback_http: bool) -> Result<String, &'static str> {
    if !raw.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("must be printable ASCII without whitespace");
    }
    if raw.contains(['?', '#', '\\']) {
        return Err("must not contain a query, a fragment or a backslash");
    }
    let (rest, is_https) = match (raw.strip_prefix("https://"), raw.strip_prefix("http://")) {
        (Some(rest), _) => (rest, true),
        (None, Some(rest)) => (rest, false),
        (None, None) => return Err("must start with https://"),
    };
    let authority = rest
        .split_once('/')
        .map_or(rest, |(authority, _)| authority);
    if authority.contains('@') {
        return Err("must not contain user information");
    }
    let host = authority_host(authority).ok_or("must have a valid host and port")?;
    let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]");
    if !is_https && !(allow_loopback_http && is_loopback) {
        return Err("must start with https://");
    }
    let url = raw.trim_end_matches('/');
    if url.to_ascii_lowercase().ends_with("/v1/messages") {
        return Err("must be the API root without /v1/messages");
    }
    Ok(url.to_owned())
}

fn authority_host(authority: &str) -> Option<&str> {
    let host_end = if authority.starts_with('[') {
        authority.find(']')? + 1
    } else {
        authority.find(':').unwrap_or(authority.len())
    };
    let (host, port) = authority.split_at(host_end);
    let valid_port = port.is_empty()
        || port.strip_prefix(':').is_some_and(|digits| {
            digits.bytes().all(|b| b.is_ascii_digit())
                && digits.parse::<u16>().is_ok_and(|port| port != 0)
        });
    let valid_host = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(ip) => ip.parse::<Ipv6Addr>().is_ok(),
        None => host.split('.').all(is_dns_label),
    };
    (valid_port && valid_host).then_some(host)
}

fn is_dns_label(label: &str) -> bool {
    !label.is_empty()
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use foreman_ipc::current_euid;
    use tempfile::TempDir;

    use super::*;

    const GATEWAY: &str =
        r#"{"base_url":"https://gateway.test/api","credential_key":"GATEWAY_KEY"}"#;

    fn file(providers: &str) -> String {
        format!(r#"{{"version":1,"providers":{providers}}}"#)
    }

    #[test]
    fn reader_defaults_when_absent_and_refuses_untrusted_or_invalid_files() {
        let tmp = TempDir::new().unwrap();
        let uid = current_euid();
        let path = tmp.path().join("providers.json");
        let kind = |result: Result<ProviderRegistry, ProvidersError>| match result {
            Ok(_) => "Ok",
            Err(ProvidersError::Untrusted { .. }) => "Untrusted",
            Err(ProvidersError::Invalid { .. }) => "Invalid",
        };
        for absent in [path.clone(), tmp.path().join("absent/providers.json")] {
            let registry = read_providers(&absent, uid).unwrap();
            assert_eq!(registry, ProviderRegistry::default());
            assert_eq!(
                registry.credential_keys().collect::<Vec<_>>(),
                ["OPENROUTER_API_KEY"]
            );
        }

        let valid = file(&format!(r#"{{"gateway":{GATEWAY}}}"#));
        for (body, mode, expected) in [
            (valid.as_str(), 0o644, "Ok"),
            (&valid, 0o664, "Untrusted"),
            (&valid, 0o646, "Untrusted"),
            ("{", 0o644, "Invalid"),
        ] {
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(kind(read_providers(&path, uid)), expected, "{mode:o}");
        }
        fs::write(&path, &valid).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            kind(read_providers(&path, uid.wrapping_add(1))),
            "Untrusted"
        );
        let link = tmp.path().join("link.json");
        symlink(&path, &link).unwrap();
        assert_eq!(kind(read_providers(&link, uid)), "Untrusted");
        let dir = tmp.path().join("dir.json");
        fs::create_dir(&dir).unwrap();
        assert_eq!(kind(read_providers(&dir, uid)), "Untrusted");
    }

    #[test]
    fn registry_applies_defaults_and_replaces_the_builtin_provider() {
        let body = file(&format!(
            r#"{{"gateway":{GATEWAY},"openrouter":{{"base_url":"https://proxy.test/","credential_key":"PROXY_KEY","auth_mode":"api_key","disable_tool_search":false}}}}"#
        ));
        let registry = ProviderRegistry::from_json(body.as_bytes()).unwrap();
        assert_eq!(
            registry.get("gateway"),
            Some(&ProviderConfig {
                base_url: "https://gateway.test/api".into(),
                credential_key: "GATEWAY_KEY".into(),
                auth_mode: ProviderAuthMode::Bearer,
                disable_tool_search: true,
            })
        );
        assert_eq!(
            registry.get("openrouter"),
            Some(&ProviderConfig {
                base_url: "https://proxy.test".into(),
                credential_key: "PROXY_KEY".into(),
                auth_mode: ProviderAuthMode::ApiKey,
                disable_tool_search: false,
            })
        );
        assert_eq!(registry.get("unknown"), None);
        assert_eq!(
            ProviderRegistry::from_json(file("{}").as_bytes()).unwrap(),
            ProviderRegistry::default()
        );
    }

    #[test]
    fn registry_refuses_malformed_files_ids_and_keys() {
        let valid = file(&format!(r#"{{"gateway":{GATEWAY}}}"#));
        assert!(ProviderRegistry::from_json(valid.as_bytes()).is_ok());
        let mut invalid = vec![
            valid.replace(r#""version":1"#, r#""version":2"#),
            valid.replace(r#""version":1,"#, ""),
            valid.replace(r#""version":1"#, r#""version":1,"version":1"#),
            valid.replace(r#""version":1"#, r#""version":1,"extra":1"#),
            valid.replace(r#""base_url""#, r#""extra":1,"base_url""#),
            valid.replace(
                r#""credential_key""#,
                r#""base_url":"https://b.test","credential_key""#,
            ),
            valid.replace("GATEWAY_KEY\"", "GATEWAY_KEY\",\"auth_mode\":\"basic\""),
            valid.replace(
                "GATEWAY_KEY\"",
                "GATEWAY_KEY\",\"disable_tool_search\":\"yes\"",
            ),
            format!("[1,{{\"gateway\":{GATEWAY}}}]"),
            file("[]"),
            file(r#"{"gateway":["https://gateway.test","GATEWAY_KEY"]}"#),
            file(r#"{"gateway":{"base_url":"https://gateway.test"}}"#),
            file(r#"{"gateway":{"credential_key":"GATEWAY_KEY"}}"#),
            file(&format!(r#"{{"gateway":{GATEWAY},"gateway":{GATEWAY}}}"#)),
            file(&format!(
                r#"{{"openrouter":{GATEWAY},"openrouter":{GATEWAY}}}"#
            )),
        ];
        invalid.extend(
            ",-gateway,Gateway,gate_way,gate.way,gate way"
                .split(',')
                .chain(RESERVED_PROVIDER_IDS.iter().copied())
                .map(|id| file(&format!(r#"{{"{id}":{GATEWAY}}}"#))),
        );
        invalid.extend(
            ",gateway_key,1KEY,_KEY,MY-KEY,MY KEY,KEY\\n"
                .split(',')
                .chain(ALLOWED_AI_CREDENTIAL_ENV.iter().copied())
                .map(|key| valid.replace("GATEWAY_KEY", key)),
        );
        for body in invalid {
            assert!(
                ProviderRegistry::from_json(body.as_bytes()).is_err(),
                "{body}"
            );
        }
    }

    #[test]
    fn base_urls_are_https_roots_without_trailing_slashes() {
        for root in [
            "https://gateway.test",
            "https://gateway.test:8443/zen/v1",
            "https://192.0.2.1/api",
            "https://[2001:db8::1]:443/api",
        ] {
            for slashes in ["", "/", "//"] {
                let url = normalize_base_url(&format!("{root}{slashes}"), false);
                assert_eq!(url.as_deref(), Ok(root));
            }
        }
        let malformed = "gateway.test ftp://gateway.test HTTPS://gateway.test http://gateway.test \
            http://127.0.0.1.gateway.test http://localhost@gateway.test https:// https:///api \
            https://:443 https://user:pass@gateway.test https://@gateway.test \
            https://gateway.test?k=v https://gateway.test/api? https://gateway.test/#frag \
            https://gateway.test\\@other.test https://gäteway.test https://gateway..test \
            https://-gateway.test https://gate_way.test https://gateway.test: \
            https://gateway.test:0 https://gateway.test:65536 https://gateway.test:+443 \
            https://[::1 https://[gateway] https://[::1]443 \
            https://gateway.test/v1/messages https://gateway.test/api/V1/Messages//";
        let unprintable = [
            "",
            " https://gateway.test",
            "https://gateway.test/a b",
            "https://gateway.test\n",
            "https://gateway.test/\u{7f}",
        ];
        for raw in malformed.split(' ').chain(unprintable) {
            assert!(normalize_base_url(raw, true).is_err(), "{raw:?}");
        }
    }

    #[test]
    fn plain_http_needs_test_support_and_a_loopback_host() {
        for raw in [
            "http://127.0.0.1:8080",
            "http://localhost/api",
            "http://[::1]:8080",
        ] {
            assert_eq!(normalize_base_url(raw, true).as_deref(), Ok(raw));
            assert!(normalize_base_url(raw, false).is_err(), "{raw}");
        }
    }
}
