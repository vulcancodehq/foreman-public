use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use foreman_ipc::{TrustedFilePolicy, read_trusted_bytes};
use foreman_protocol::RepoSlug;
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

use crate::config::RuntimeConfig;
use crate::error::ObserveError;
use crate::strict_json;

const VERSION: u32 = 1;
const MAX_HOST_BYTES: usize = 64 * 1024;
const UNIT_KINDS: [&str; 3] = [".service", ".timer", ".socket"];

/// A struct that is read from a JSON object only, because serde also reads one from an array.
#[derive(Debug, Default)]
pub(crate) struct Object<T>(pub(crate) T);

impl<'de, T: DeserializeOwned> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let fields = Map::<String, Value>::deserialize(deserializer)?;
        let value = T::deserialize(Value::Object(fields)).map_err(D::Error::custom)?;
        Ok(Self(value))
    }
}

/// Key of a guest in the host inventory: lowercase letters, digits, `-` and `_`.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct TargetName(String);

impl TargetName {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for TargetName {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        (is_machine_name(&text) && !text.contains('.'))
            .then_some(Self(text))
            .ok_or("not a target name")
    }
}

/// One guest, and the only repository that is shown of it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TargetConfig {
    #[serde(skip)]
    pub(crate) name: TargetName,
    pub(crate) guest: String,
    pub(crate) repo: RepoSlug,
    guest_cgroup: Option<String>,
}

impl TargetConfig {
    pub(crate) fn guest_cgroup(&self) -> PathBuf {
        let (slice, guest) = ("/sys/fs/cgroup/machine.slice", &self.guest);
        let unit_cgroup = || format!("{slice}/systemd-nspawn@{guest}.service");
        self.guest_cgroup.clone().unwrap_or_else(unit_cgroup).into()
    }

    fn is_valid(&self) -> bool {
        is_machine_name(&self.guest)
            && !self.guest.contains("..")
            && !self.repo.as_str().starts_with('-')
            && self.guest_cgroup.as_ref().is_none_or(|path| {
                path.starts_with('/') && !path.contains("..") && !path.contains(char::is_control)
            })
    }
}

/// A service whose containers are shown and whose transcripts a policy can grant.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DockerContainerSpec {
    pub(crate) name: String,
    /// Other names of the service inside its Compose project.
    #[serde(default)]
    aliases: Vec<String>,
}

impl DockerContainerSpec {
    fn services(&self) -> impl Iterator<Item = &String> {
        std::iter::once(&self.name).chain(&self.aliases)
    }

    /// Names that Docker can show for a container of this service.
    pub(crate) fn docker_names(&self, docker: &DockerConfig) -> Vec<String> {
        let compose = |prefix| self.services().map(move |name| format!("{prefix}{name}-1"));
        let compose = docker.compose_prefix.iter().flat_map(compose);
        compose.chain([self.name.clone()]).collect()
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DockerConfig {
    pub(crate) ci_prefix: Option<String>,
    pub(crate) compose_prefix: Option<String>,
    pub(crate) containers: Vec<Object<DockerContainerSpec>>,
}

impl DockerConfig {
    fn is_valid(&self) -> bool {
        let mut prefixes = self.ci_prefix.iter().chain(&self.compose_prefix);
        let is_prefix = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
        let containers = || self.containers.iter().map(|Object(one)| one);
        let docker_names = containers().flat_map(|one| one.docker_names(self));
        prefixes.all(|prefix| is_name(prefix, 64, is_prefix))
            && are_distinct(containers().flat_map(|one| one.services()), is_machine_name)
            && are_distinct(&docker_names.collect::<Vec<_>>(), |_| true)
    }
}

/// The guests, units and containers that this host lets a request name.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HostConfig {
    version: u32,
    pub(crate) default_target: TargetName,
    targets: BTreeMap<TargetName, Object<TargetConfig>>,
    pub(crate) status_units: Vec<String>,
    /// Units whose transcripts a policy can grant.
    log_units: Vec<String>,
    #[serde(default)]
    pub(crate) docker: Object<DockerConfig>,
}

impl HostConfig {
    pub(crate) fn load(config: &RuntimeConfig) -> Result<Self, ObserveError> {
        let trust = TrustedFilePolicy::system(config.policy_uid).max_bytes(MAX_HOST_BYTES);
        let bytes = read_trusted_bytes(&config.host_path, &trust).ok().flatten();
        bytes
            .and_then(|bytes| Self::parse(&bytes))
            .ok_or(ObserveError::HostConfigUnavailable)
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        let mut host: Self = strict_json::from_object(bytes)?;
        for (name, Object(target)) in &mut host.targets {
            target.name = name.clone();
        }
        let docker = &mut host.docker.0;
        for prefix in [&mut docker.ci_prefix, &mut docker.compose_prefix] {
            prefix.take_if(|prefix| prefix.is_empty());
        }
        let valid = host.version == VERSION
            && host.has_target(&host.default_target)
            && host.targets.values().all(|target| target.0.is_valid())
            && are_distinct(&host.status_units, is_unit)
            && are_distinct(&host.log_units, is_unit)
            && host.docker.0.is_valid();
        valid.then_some(host)
    }

    pub(crate) fn has_target(&self, name: &TargetName) -> bool {
        self.targets.contains_key(name)
    }

    /// Finds the target that a request names, or else the default one.
    pub(crate) fn target(&self, name: Option<&TargetName>) -> Result<&TargetConfig, ObserveError> {
        let target = self.targets.get(name.unwrap_or(&self.default_target));
        let Object(target) = target.ok_or(ObserveError::InvalidRequest)?;
        Ok(target)
    }

    pub(crate) fn container(&self, name: &str) -> Result<&DockerContainerSpec, ObserveError> {
        let mut containers = self.docker.0.containers.iter().map(|one| &one.0);
        let container = containers.find(|one| one.name == name);
        container.ok_or(ObserveError::InvalidRequest)
    }

    pub(crate) fn log_unit(&self, name: &str) -> Result<&str, ObserveError> {
        let unit = self.log_units.iter().find(|unit| *unit == name);
        Ok(unit.ok_or(ObserveError::InvalidRequest)?)
    }
}

/// The first character is alphanumeric, so that no name can be read as an option.
fn is_name(text: &str, max_len: usize, allowed: impl Fn(char) -> bool) -> bool {
    text.len() <= max_len
        && text.starts_with(|c: char| c.is_ascii_alphanumeric())
        && text.chars().all(allowed)
}

fn is_machine_name(text: &str) -> bool {
    let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c);
    is_name(text, 64, allowed)
}

fn is_unit(text: &str) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "@._:-".contains(c);
    is_name(text, 128, allowed)
        && !text.contains("..")
        && UNIT_KINDS.iter().any(|kind| text.ends_with(kind))
}

fn are_distinct<'a>(names: impl IntoIterator<Item = &'a String>, valid: fn(&str) -> bool) -> bool {
    let mut seen = HashSet::new();
    names.into_iter().all(|n| valid(n) && seen.insert(n))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn host() -> Value {
        json!({"version": 1, "default_target": "main",
            "targets": {"main": {"guest": "main-guest", "repo": "acme/app"}},
            "status_units": ["a@b.service", "c.timer"], "log_units": ["d.socket"],
            "docker": {"ci_prefix": "ci-", "compose_prefix": "mon-",
                "containers": [{"name": "acme-bridge", "aliases": ["bridge"]}, {"name": "caddy"}]}})
    }

    fn parse(host: &Value) -> Option<HostConfig> {
        HostConfig::parse(host.to_string().as_bytes())
    }

    #[test]
    fn optional_parts_have_safe_defaults() {
        let mut value = host();
        value["docker"] = json!({"ci_prefix": "", "compose_prefix": ""});
        let parsed = parse(&value).unwrap();
        let cgroup = "/sys/fs/cgroup/machine.slice/systemd-nspawn@main-guest.service";
        let guest_cgroup = parsed.target(None).unwrap().guest_cgroup();
        assert_eq!(guest_cgroup.to_str(), Some(cgroup));
        let docker = parsed.docker.0;
        assert!(docker.ci_prefix.is_none() && docker.compose_prefix.is_none());
        value.as_object_mut().unwrap().remove("docker");
        assert!(parse(&value).unwrap().docker.0.containers.is_empty());
    }

    /// Invalid values for each place. `LONG` stands for 65 characters.
    const INVALID: &str = r#"{
        "/version": [0, 2, "1"],
        "/default_target": ["other", "", "-a", "_a", "A", "a.b", "LONG"],
        "/targets": [{}, {"main": {"guest": "g", "repo": "a/b"}, "a.b": {"guest": "g", "repo": "a/b"}}],
        "/targets/main": [{"guest": "g"}, {"guest": "g", "repo": "a/b", "x": 1}, ["g", "a/b", null]],
        "/targets/main/guest": ["", "-a", ".a", "A", "a..b", "a/b", "a@b", "a\n", "LONG"],
        "/targets/main/repo": ["acme", "-acme/app", "acme/app/x", "acme/.."],
        "/targets/main/guest_cgroup": ["", "sys", "/sys/../etc", "/a\u0000", "/a\n"],
        "/status_units/0": ["", "-a.service", "a", "a.mount", "a..service", "a/b.service",
            "*.service", "c.timer", "LONGLONG.service"],
        "/log_units": [["d.socket", "d.socket"], ["d"]],
        "/docker": [{"x": 1}, [], ["ci-", "mon-", []], null],
        "/docker/ci_prefix": ["-a", "a b", "a/", "LONG"],
        "/docker/compose_prefix": ["-a", "a b", "a/", "LONG"],
        "/docker/containers/1": [{"name": "caddy", "x": 1}, ["caddy", []], {"name": "mon-bridge-1"},
            {"name": "mon-acme-bridge-1"}, {"name": "caddy", "aliases": ["b", "b"]}],
        "/docker/containers/0/name": ["mon-caddy-1"],
        "/docker/containers/1/name": ["", "-a", "A", "a b", "LONG", "acme-bridge", "bridge"],
        "/docker/containers/0/aliases/0": ["", "-a", "A", "a b", "LONG", "acme-bridge", "caddy"]
    }"#;

    #[test]
    fn one_invalid_value_refuses_the_whole_inventory() {
        let mut host = host();
        host["targets"]["main"]["guest_cgroup"] = json!("/sys/x");
        assert!(parse(&host).is_some());
        let invalid: Value =
            serde_json::from_str(&INVALID.replace("LONG", &"a".repeat(65))).unwrap();
        for (pointer, values) in invalid.as_object().unwrap() {
            for value in values.as_array().unwrap() {
                let mut broken = host.clone();
                *broken.pointer_mut(pointer).unwrap() = value.clone();
                assert!(parse(&broken).is_none(), "{broken}");
            }
        }
        for field in [r#""version":1"#, r#""note":1"#] {
            let broken = host.to_string().replacen('{', &format!("{{{field},"), 1);
            assert!(HostConfig::parse(broken.as_bytes()).is_none(), "{broken}");
        }
    }
}
