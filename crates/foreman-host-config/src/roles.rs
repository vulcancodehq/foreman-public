//! Role choices stored in the root-owned `/etc/foreman/roles.json`.

use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use foreman_ipc::{TrustedFilePolicy, read_trusted_bytes};
use foreman_protocol::{ConfigExplainRow, HarnessKind};
use serde::de::value::MapAccessDeserializer;
use serde::de::{DeserializeOwned, Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::hosts::{host_descriptor, subagent_model};
use crate::models::{
    ModelValidationError, find_model, validate_designer_model, validate_harness_model_effort,
};
use crate::providers::{
    OPENROUTER_PROVIDER_ID, PROVIDERS_FILE_PATH, ProviderConfig, ProviderRegistry,
    is_valid_provider_id,
};

pub const ROLES_FILE_PATH: &str = "/etc/foreman/roles.json";
pub const ROLES_FILE_VERSION: u32 = 1;
pub const MAX_ROLES_FILE_BYTES: usize = crate::MAX_CONFIG_BYTES;
/// Largest serialized [`RoleRequest`] that the root helper reads.
pub const MAX_ROLE_REQUEST_BYTES: usize = 4096;

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum::IntoStaticStr,
    strum::EnumString,
    strum::VariantArray,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ReviewerEffort {
    Low,
    Medium,
    High,
    Xhigh,
}

impl ReviewerEffort {
    pub const ALL: &'static [Self] = <Self as strum::VariantArray>::VARIANTS;

    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Implementer,
    Designer,
    Reviewer,
    Qa,
    Drafter,
    Verifier,
}

impl Role {
    pub const DAEMON_ROLES: [Self; 4] =
        [Self::Implementer, Self::Designer, Self::Reviewer, Self::Qa];
    pub const ALL: [Self; 6] = [
        Self::Implementer,
        Self::Designer,
        Self::Reviewer,
        Self::Qa,
        Self::Drafter,
        Self::Verifier,
    ];

    pub const fn is_refinement(self) -> bool {
        matches!(self, Self::Drafter | Self::Verifier)
    }

    pub const fn allows_per_harness(self) -> bool {
        self.is_refinement() || matches!(self, Self::Implementer)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Implementer => "implementer",
            Self::Designer => "designer",
            Self::Reviewer => "reviewer",
            Self::Qa => "qa",
            Self::Drafter => "drafter",
            Self::Verifier => "verifier",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|role| role.as_str() == raw)
            .ok_or_else(|| {
                format!(
                    "unknown role {raw:?}: expected implementer, designer, reviewer, qa, drafter or verifier"
                )
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RoleChoiceError {
    #[error(transparent)]
    Model(#[from] ModelValidationError),
    #[error("{role} does not support {harness} model {model:?}")]
    Harness {
        role: Role,
        model: String,
        harness: HarnessKind,
    },
    #[error(
        "{role} model {model:?} belongs to {model_harness} and is stored under {stored_harness}"
    )]
    StoredHarness {
        role: Role,
        model: String,
        stored_harness: HarnessKind,
        model_harness: HarnessKind,
    },
    #[error("{role} model {model:?} requires an effort ({})", supported_list(.supported))]
    EffortRequired {
        role: Role,
        model: String,
        supported: Vec<&'static str>,
    },
    #[error("{role} model {model:?} does not support effort {effort:?} ({})", supported_list(.supported))]
    UnsupportedEffort {
        role: Role,
        model: String,
        effort: String,
        supported: Vec<&'static str>,
    },
}

fn supported_list(supported: &[&str]) -> String {
    if supported.is_empty() {
        "no effort is supported".to_owned()
    } else {
        format!("supported: {}", supported.join(", "))
    }
}

/// Checks a role's model and effort against the model catalogue and returns the model's harness.
pub fn validate_role_choice(
    role: Role,
    model: &str,
    effort: Option<&str>,
) -> Result<HarnessKind, RoleChoiceError> {
    let entry = match role {
        Role::Designer => validate_designer_model(model)?,
        _ => find_model(model).ok_or_else(|| ModelValidationError::UnknownModel {
            model: model.to_owned(),
        })?,
    };
    if !host_descriptor(entry.harness)
        .supported_roles
        .contains(&role)
    {
        return Err(RoleChoiceError::Harness {
            role,
            model: model.to_owned(),
            harness: entry.harness,
        });
    }
    let supported: Vec<&'static str> = match role {
        Role::Reviewer | Role::Qa => entry
            .efforts
            .iter()
            .copied()
            .filter(|effort| effort.parse::<ReviewerEffort>().is_ok())
            .collect(),
        Role::Implementer | Role::Designer | Role::Drafter | Role::Verifier => {
            entry.efforts.to_vec()
        }
    };
    match effort {
        Some(effort) if !supported.contains(&effort) => Err(RoleChoiceError::UnsupportedEffort {
            role,
            model: model.to_owned(),
            effort: effort.to_owned(),
            supported,
        }),
        None if role == Role::Reviewer || (role != Role::Qa && !supported.is_empty()) => {
            Err(RoleChoiceError::EffortRequired {
                role,
                model: model.to_owned(),
                supported,
            })
        }
        _ if role.is_refinement() && subagent_model(model, effort).is_none() => {
            Err(RoleChoiceError::Harness {
                role,
                model: model.to_owned(),
                harness: entry.harness,
            })
        }
        _ => Ok(entry.harness),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleEntry {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// A named implementer route that runs Claude Code against a provider from the providers file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderRoleEntry {
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_window_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
}

impl ProviderRoleEntry {
    /// Checks everything except whether the providers file defines the provider.
    fn validate(&self) -> Result<(), String> {
        if !is_valid_provider_id(&self.provider) {
            return Err(format!(
                "provider ID {:?} is reserved or malformed",
                self.provider
            ));
        }
        validate_fallback_model(HarnessKind::Claude, &self.model, self.effort.as_deref())?;
        let within = |value: Option<u64>, range: RangeInclusive<u64>| {
            value.is_none_or(|value| range.contains(&value))
        };
        if !within(self.context_window_tokens, 1..=u64::MAX) {
            return Err("context_window_tokens must be at least 1".to_owned());
        }
        if !within(self.auto_compact_window_tokens, 100_000..=1_000_000) {
            return Err("auto_compact_window_tokens must be from 100000 to 1000000".to_owned());
        }
        if !within(self.max_output_tokens, 1..=128_000) {
            return Err("max_output_tokens must be from 1 to 128000".to_owned());
        }
        Ok(())
    }
}

/// Whether `name` matches `^[a-z0-9-]+$` and is neither a harness nor a route selector.
fn is_valid_provider_route_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !matches!(name, "primary" | "default")
        && name.parse::<HarnessKind>().is_err()
}

/// Checks that `role` can hold a provider route called `route`.
pub fn validate_provider_route_name(role: Role, route: &str) -> Result<(), String> {
    if role != Role::Implementer {
        return Err(format!(
            "{role} does not support provider routes: only implementer does"
        ));
    }
    if !is_valid_provider_route_name(route) {
        return Err(format!("route name {route:?} is reserved or malformed"));
    }
    Ok(())
}

/// Checks a provider route before it is written.
pub fn validate_provider_route(
    role: Role,
    route: &str,
    entry: &ProviderRoleEntry,
    registry: &ProviderRegistry,
) -> Result<(), String> {
    validate_provider_route_name(role, route)?;
    entry.validate()?;
    find_provider(registry, &entry.provider).map(|_| ())
}

/// Entries keyed by harness and, for the implementer only, by provider route name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RoleRoutes {
    #[serde(flatten)]
    harnesses: BTreeMap<HarnessKind, RoleEntry>,
    #[serde(flatten)]
    providers: BTreeMap<String, ProviderRoleEntry>,
}

impl RoleRoutes {
    fn is_empty(&self) -> bool {
        self.harnesses.is_empty() && self.providers.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    untagged,
    expecting = "a role entry or a nonempty object of harness or implementer provider route entries"
)]
pub enum RoleValue {
    Single(#[serde(deserialize_with = "object_value")] RoleEntry),
    ByRoute(RoleRoutes),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RolesFile {
    pub version: u32,
    pub revision: u64,
    pub updated_at: String,
    #[serde(deserialize_with = "roles_map")]
    pub roles: BTreeMap<Role, RoleValue>,
    #[serde(skip)]
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RoleChoice {
    pub model: String,
    pub effort: Option<String>,
    pub harness: HarnessKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleProfile {
    pub harness: HarnessKind,
    pub model: String,
    pub effort: Option<String>,
    pub profile_id: String,
}

impl RoleProfile {
    pub fn reviewer_effort(&self) -> Option<ReviewerEffort> {
        self.effort.as_deref()?.parse().ok()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleExecutionPlan {
    pub role: Role,
    pub profiles: Vec<RoleProfile>,
}

#[derive(Debug, Error)]
pub enum RolesError {
    #[error("roles file {} is missing. Configure the role with foreman roles set", .path.display())]
    Missing { path: PathBuf },
    #[error("roles file {} is untrusted: {source}", .path.display())]
    Untrusted {
        path: PathBuf,
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("roles file {} is invalid: {reason}", .path.display())]
    Invalid { path: PathBuf, reason: String },
    #[error("roles file {} does not set {role}", .path.display())]
    Unset { path: PathBuf, role: Role },
    #[error("roles file {} has per-harness entries for {role}", .path.display())]
    PerHarness { path: PathBuf, role: Role },
    #[error("roles file {} has an invalid {role}: {source}", .path.display())]
    InvalidRole {
        path: PathBuf,
        role: Role,
        source: RoleChoiceError,
    },
    #[error("roles file {} has an invalid implementer route {route:?}: {reason}", .path.display())]
    InvalidProviderRoute {
        path: PathBuf,
        route: String,
        reason: String,
    },
}

impl RolesError {
    pub fn file_state(&self) -> &'static str {
        match self {
            Self::Missing { .. } => "missing",
            Self::Untrusted { .. } => "untrusted",
            Self::Invalid { .. }
            | Self::Unset { .. }
            | Self::PerHarness { .. }
            | Self::InvalidRole { .. }
            | Self::InvalidProviderRoute { .. } => "invalid",
        }
    }
}

/// Reads the roles file under the trusted system-file policy for `owner_uid` (root in production).
pub fn read_roles(path: &Path, owner_uid: u32) -> Result<RolesFile, RolesError> {
    let policy = TrustedFilePolicy::system(owner_uid)
        .optional(true)
        .max_bytes(MAX_ROLES_FILE_BYTES);
    let bytes = read_trusted_bytes(path, &policy)
        .map_err(|source| RolesError::Untrusted {
            path: path.to_owned(),
            source: Box::new(source),
        })?
        .ok_or_else(|| RolesError::Missing {
            path: path.to_owned(),
        })?;
    RolesFile::from_json(path, &bytes)
}

fn is_valid_fallback_model_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && (s.as_bytes()[0].is_ascii_alphanumeric() || s.starts_with('@'))
        && !s.contains("..")
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-' | b'@')
        })
}

fn validate_fallback_model(
    harness: HarnessKind,
    model: &str,
    effort: Option<&str>,
) -> Result<(), String> {
    if !is_valid_fallback_model_slug(model) {
        return Err(format!("invalid model identifier {model:?}"));
    }
    if let Some(effort) = effort {
        if effort.is_empty() || effort.trim() != effort {
            return Err(format!("invalid effort {effort:?}"));
        }
        validate_harness_model_effort(harness, model, Some(effort))
            .map_err(|err| format!("incompatible model/effort: {err}"))?;
    }
    Ok(())
}

fn find_provider<'a>(
    registry: &'a ProviderRegistry,
    slug: &str,
) -> Result<&'a ProviderConfig, String> {
    registry
        .get(slug)
        .ok_or_else(|| format!("unknown provider {slug:?}. Add it to {PROVIDERS_FILE_PATH}"))
}

/// Validates a fallback route's model, effort and harness, and returns its provider. Launch and
/// both forms of `config --explain` use it, so they accept the same routes.
pub fn fallback_provider<'a>(
    registry: &'a ProviderRegistry,
    slug: &str,
    harness: HarnessKind,
    model: &str,
    effort: Option<&str>,
) -> Result<&'a ProviderConfig, String> {
    let slug = slug.to_ascii_lowercase();
    let provider = find_provider(registry, &slug)?;
    if slug != OPENROUTER_PROVIDER_ID && harness != HarnessKind::Claude {
        return Err(format!("provider {slug:?} requires harness claude"));
    }
    if host_descriptor(harness).openrouter.is_none() {
        return Err(format!(
            "provider {slug:?} is not supported for harness '{harness}'"
        ));
    }
    validate_fallback_model(harness, model, effort)?;
    Ok(provider)
}

pub const OPEN_WEIGHTS_ROUTE: &str = "open-weights";
/// Marks and routes that stand for every provider route. `openrouter` is the legacy name.
pub const ROUTED_GROUP_ALIASES: [&str; 2] = [OPEN_WEIGHTS_ROUTE, OPENROUTER_PROVIDER_ID];

pub fn is_routed_group_alias(route: &str) -> bool {
    ROUTED_GROUP_ALIASES
        .iter()
        .any(|alias| route.eq_ignore_ascii_case(alias))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderRouteSource {
    RolesFile,
    RepoConfig,
}

/// An implementer route on an API-key provider, declared by the host or by a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRoute {
    pub name: String,
    pub source: ProviderRouteSource,
    pub harness: HarnessKind,
    pub entry: ProviderRoleEntry,
}

impl ProviderRoute {
    pub fn is_host(&self) -> bool {
        self.source == ProviderRouteSource::RolesFile
    }
}

/// Lists the host's routes by name, then the repository fallbacks whose names no host route has.
pub fn provider_routes(
    host: &BTreeMap<String, ProviderRoleEntry>,
    fallbacks: impl IntoIterator<Item = ProviderRoute>,
) -> Vec<ProviderRoute> {
    let unshadowed = fallbacks
        .into_iter()
        .filter(|fallback| !host.contains_key(&fallback.name.to_ascii_lowercase()));
    host.iter()
        .map(|(name, entry)| ProviderRoute {
            name: name.clone(),
            source: ProviderRouteSource::RolesFile,
            harness: HarnessKind::Claude,
            entry: entry.clone(),
        })
        .chain(unshadowed)
        .collect()
}

/// Selects from [`provider_routes`] by name, then by provider. A group alias prefers host routes.
/// Among fallbacks, `openrouter` prefers its provider over that name, and `open-weights` selects
/// the first one unless one has that name.
pub fn select_provider_route<'a>(
    routes: &'a [ProviderRoute],
    requested: &str,
) -> Option<&'a ProviderRoute> {
    let named = routes
        .iter()
        .find(|route| route.name.eq_ignore_ascii_case(requested));
    let of_provider = routes
        .iter()
        .find(|route| route.entry.provider.eq_ignore_ascii_case(requested));
    if !is_routed_group_alias(requested) {
        return named.or(of_provider);
    }
    let first = routes.first();
    let host = named
        .filter(|route| route.is_host())
        .or(first.filter(|route| route.is_host()));
    host.or(if requested.eq_ignore_ascii_case(OPEN_WEIGHTS_ROUTE) {
        named.or(first)
    } else {
        of_provider.or(named)
    })
}

pub struct ExplainedRoute {
    pub route: String,
    pub model: String,
    pub effort: Option<String>,
}

/// Explains the selected implementer route and the host's configured lane role choices.
pub fn explain_lane_roles<'a>(
    path: &Path,
    owner_uid: u32,
    select: impl FnOnce(
        Result<&BTreeMap<HarnessKind, RoleChoice>, &RolesError>,
        Result<&BTreeMap<String, ProviderRoleEntry>, &RolesError>,
    ) -> (&'a str, Result<ExplainedRoute, String>),
) -> Vec<ConfigExplainRow> {
    let file = read_roles(path, owner_uid);
    let path_source = path.to_string_lossy();
    let implementers = file.as_ref().map(RolesFile::implementer_choices);
    let implementers = implementers
        .as_ref()
        .map_err(|err| *err)
        .and_then(Result::as_ref);
    let host_routes = file.as_ref().map(RolesFile::implementer_provider_routes);
    let host_routes = host_routes
        .as_ref()
        .map_err(|err| *err)
        .and_then(Result::as_ref);
    let (source, selected) = select(implementers, host_routes);
    let (route, model, effort, error) = match selected {
        Ok(choice) => (Some(choice.route), Some(choice.model), choice.effort, None),
        Err(err) => (None, None, None, Some(err)),
    };
    let mut rows = vec![explain_role_row(
        "implementer.route",
        route,
        source,
        error.as_deref(),
    )];
    rows.extend(explain_model_effort(
        "implementer",
        model,
        effort,
        source,
        error.as_deref(),
    ));
    let natives = implementers
        .into_iter()
        .flat_map(BTreeMap::values)
        .map(|choice| (choice.harness.as_str(), &choice.model, &choice.effort));
    let providers = host_routes
        .into_iter()
        .flatten()
        .map(|(name, entry)| (name.as_str(), &entry.model, &entry.effort));
    let configured: Vec<_> = natives.chain(providers).collect();
    if configured.len() > 1 {
        for (name, model, effort) in configured {
            rows.extend(explain_model_effort(
                &format!("implementer.{name}"),
                Some(model.clone()),
                effort.clone(),
                &path_source,
                None,
            ));
        }
    }

    let designer = file
        .as_ref()
        .map_err(ToString::to_string)
        .and_then(|file| file.choice(Role::Designer).map_err(|err| err.to_string()));
    let (model, effort, error) = match designer {
        Ok(choice) => (Some(choice.model), choice.effort, None),
        Err(err) => (None, None, Some(err)),
    };
    rows.extend(explain_model_effort(
        "designer",
        model,
        effort,
        &path_source,
        error.as_deref(),
    ));
    rows
}

fn explain_model_effort(
    role: &str,
    model: Option<String>,
    effort: Option<String>,
    source: &str,
    error: Option<&str>,
) -> [ConfigExplainRow; 2] {
    [("model", model), ("effort", effort)]
        .map(|(field, value)| explain_role_row(&format!("{role}.{field}"), value, source, error))
}

fn explain_role_row(
    key: &str,
    value: Option<String>,
    source: &str,
    error: Option<&str>,
) -> ConfigExplainRow {
    ConfigExplainRow {
        key: key.to_owned(),
        value: value.map_or(Value::Null, Value::String),
        source: source.to_owned(),
        error: error.map(str::to_owned),
    }
}

impl RolesFile {
    /// Validates the file format and version. Individual entries are validated when selected.
    pub fn from_json(path: &Path, bytes: &[u8]) -> Result<Self, RolesError> {
        let invalid = |reason: String| RolesError::Invalid {
            path: path.to_owned(),
            reason,
        };
        if bytes.len() > MAX_ROLES_FILE_BYTES {
            return Err(invalid(format!(
                "roles file exceeds {MAX_ROLES_FILE_BYTES} bytes"
            )));
        }
        let mut file: Self = decode_json(bytes).map_err(|err| invalid(err.to_string()))?;
        if file.version != ROLES_FILE_VERSION {
            return Err(invalid(format!("unsupported version {}", file.version)));
        }
        file.path = path.to_owned();
        Ok(file)
    }

    /// The stored choice for `role`, checked against this build's rules for that role only.
    pub fn choice(&self, role: Role) -> Result<RoleChoice, RolesError> {
        let value = self.roles.get(&role).ok_or_else(|| RolesError::Unset {
            path: self.path.clone(),
            role,
        })?;
        let RoleValue::Single(entry) = value else {
            return Err(RolesError::PerHarness {
                path: self.path.clone(),
                role,
            });
        };
        self.validated_choice(role, entry, None)
    }

    /// Validates a refinement role's choices and indexes single entries by their catalogue harness.
    pub fn refinement_choices(
        &self,
        role: Role,
    ) -> Result<BTreeMap<HarnessKind, RoleChoice>, RolesError> {
        self.choices_by_harness(role)
    }

    pub fn implementer_choices(&self) -> Result<BTreeMap<HarnessKind, RoleChoice>, RolesError> {
        let choices = self.choices_by_harness(Role::Implementer)?;
        if choices.is_empty() {
            return Err(RolesError::Unset {
                path: self.path.clone(),
                role: Role::Implementer,
            });
        }
        Ok(choices)
    }

    /// The implementer's provider routes by name, without checking the providers file.
    pub fn implementer_provider_routes(
        &self,
    ) -> Result<BTreeMap<String, ProviderRoleEntry>, RolesError> {
        let Some(RoleValue::ByRoute(routes)) = self.roles.get(&Role::Implementer) else {
            return Ok(BTreeMap::new());
        };
        for (route, entry) in &routes.providers {
            entry
                .validate()
                .map_err(|reason| RolesError::InvalidProviderRoute {
                    path: self.path.clone(),
                    route: route.clone(),
                    reason,
                })?;
        }
        Ok(routes.providers.clone())
    }

    /// Whether the implementer has native choices or provider routes that this build accepts.
    pub fn has_implementer_route(&self) -> bool {
        self.implementer_choices().is_ok()
            || self
                .implementer_provider_routes()
                .is_ok_and(|routes| !routes.is_empty())
    }

    fn choices_by_harness(
        &self,
        role: Role,
    ) -> Result<BTreeMap<HarnessKind, RoleChoice>, RolesError> {
        let choice = |entry: &RoleEntry, stored_harness| {
            let choice = self.validated_choice(role, entry, stored_harness)?;
            Ok((choice.harness, choice))
        };
        match self.roles.get(&role) {
            None => Ok(BTreeMap::new()),
            Some(RoleValue::Single(entry)) => Ok(BTreeMap::from([choice(entry, None)?])),
            Some(RoleValue::ByRoute(routes)) => routes
                .harnesses
                .iter()
                .map(|(&harness, entry)| choice(entry, Some(harness)))
                .collect(),
        }
    }

    fn validated_choice(
        &self,
        role: Role,
        entry: &RoleEntry,
        stored_harness: Option<HarnessKind>,
    ) -> Result<RoleChoice, RolesError> {
        let invalid = |source| RolesError::InvalidRole {
            path: self.path.clone(),
            role,
            source,
        };
        let harness =
            validate_role_choice(role, &entry.model, entry.effort.as_deref()).map_err(invalid)?;
        if let Some(stored_harness) = stored_harness
            && stored_harness != harness
        {
            return Err(invalid(RoleChoiceError::StoredHarness {
                role,
                model: entry.model.clone(),
                stored_harness,
                model_harness: harness,
            }));
        }
        Ok(RoleChoice {
            model: entry.model.clone(),
            effort: entry.effort.clone(),
            harness,
        })
    }

    /// Stores a validated entry and preserves other harnesses for roles with per-harness choices.
    pub fn set_entry(&mut self, role: Role, harness: HarnessKind, entry: RoleEntry) {
        let value = if role.allows_per_harness() {
            let mut routes = self.take_routes(role);
            routes.harnesses.insert(harness, entry);
            RoleValue::ByRoute(routes)
        } else {
            RoleValue::Single(entry)
        };
        self.roles.insert(role, value);
    }

    /// Stores a validated implementer provider route and preserves the other routes.
    pub fn set_provider_route(&mut self, route: String, entry: ProviderRoleEntry) {
        let mut routes = self.take_routes(Role::Implementer);
        routes.providers.insert(route, entry);
        self.roles
            .insert(Role::Implementer, RoleValue::ByRoute(routes));
    }

    /// Removes an implementer provider route, and the role when no other route remains.
    pub fn unset_provider_route(&mut self, route: &str) -> Result<(), String> {
        let not_found = || format!("implementer route {route:?} not found");
        let Some(RoleValue::ByRoute(routes)) = self.roles.get_mut(&Role::Implementer) else {
            return Err(not_found());
        };
        routes.providers.remove(route).ok_or_else(not_found)?;
        if routes.is_empty() {
            self.roles.remove(&Role::Implementer);
        }
        Ok(())
    }

    fn take_routes(&mut self, role: Role) -> RoleRoutes {
        match self.roles.remove(&role) {
            Some(RoleValue::Single(previous)) => RoleRoutes {
                harnesses: find_model(&previous.model)
                    .map(|model| BTreeMap::from([(model.harness, previous)]))
                    .unwrap_or_default(),
                ..RoleRoutes::default()
            },
            Some(RoleValue::ByRoute(routes)) => routes,
            None => RoleRoutes::default(),
        }
    }

    /// Validates the configured choice and uses it as the plan's primary profile.
    pub fn resolve_role_plan(&self, role: Role) -> Result<RoleExecutionPlan, RolesError> {
        let choice = if role == Role::Implementer {
            let choices = self.implementer_choices()?;
            single_harness_choice(&choices)
                .cloned()
                .ok_or_else(|| RolesError::PerHarness {
                    path: self.path.clone(),
                    role,
                })?
        } else {
            self.choice(role)?
        };
        let RoleChoice {
            model,
            effort,
            harness,
        } = choice;
        Ok(RoleExecutionPlan {
            role,
            profiles: vec![RoleProfile {
                harness,
                model,
                effort,
                profile_id: "primary".to_owned(),
            }],
        })
    }
}

pub fn single_harness_choice<T>(choices: &BTreeMap<HarnessKind, T>) -> Option<&T> {
    let mut choices = choices.values();
    let first = choices.next();
    first.filter(|_| choices.next().is_none())
}

/// Decodes the roles file or a helper request from a JSON object only.
pub fn decode_json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, serde_json::Error> {
    serde_json::from_slice::<MapOnly<T>>(bytes).map(|MapOnly(value)| value)
}

struct MapOnly<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for MapOnly<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = T;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map))
            }
        }
        deserializer
            .deserialize_map(ObjectVisitor(PhantomData))
            .map(MapOnly)
    }
}

fn object_value<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    MapOnly::deserialize(deserializer).map(|MapOnly(value)| value)
}

impl<'de> Deserialize<'de> for RoleRoutes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RoutesVisitor;
        impl<'de> Visitor<'de> for RoutesVisitor {
            type Value = RoleRoutes;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a nonempty object of route entries")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RoleRoutes, A::Error> {
                let mut routes = RoleRoutes::default();
                while let Some(name) = map.next_key::<String>()? {
                    let duplicate = if let Ok(harness) = name.parse::<HarnessKind>() {
                        let MapOnly(entry) = map.next_value()?;
                        routes.harnesses.insert(harness, entry).is_some()
                    } else if is_valid_provider_route_name(&name) {
                        let MapOnly(entry) = map.next_value::<MapOnly<ProviderRoleEntry>>()?;
                        if !is_valid_provider_id(&entry.provider) {
                            return Err(A::Error::custom("reserved or malformed provider ID"));
                        }
                        routes.providers.insert(name, entry).is_some()
                    } else {
                        return Err(A::Error::custom("reserved or malformed route name"));
                    };
                    if duplicate {
                        return Err(A::Error::custom("duplicate route"));
                    }
                }
                if routes.is_empty() {
                    return Err(A::Error::custom("expected at least one route entry"));
                }
                Ok(routes)
            }
        }
        deserializer.deserialize_map(RoutesVisitor)
    }
}

fn roles_map<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<Role, RoleValue>, D::Error> {
    struct RolesVisitor;
    impl<'de> Visitor<'de> for RolesVisitor {
        type Value = BTreeMap<Role, RoleValue>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object of roles")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut roles = BTreeMap::new();
            while let Some(role) = map.next_key::<Role>()? {
                let entry = if role.allows_per_harness() {
                    map.next_value()?
                } else {
                    RoleValue::Single(map.next_value::<MapOnly<RoleEntry>>()?.0)
                };
                if role != Role::Implementer
                    && matches!(&entry, RoleValue::ByRoute(routes) if !routes.providers.is_empty())
                {
                    return Err(A::Error::custom(format_args!(
                        "{role} does not support provider routes"
                    )));
                }
                if roles.insert(role, entry).is_some() {
                    return Err(A::Error::custom(format_args!("duplicate role `{role}`")));
                }
            }
            Ok(roles)
        }
    }
    deserializer.deserialize_map(RolesVisitor)
}

/// What `foreman roles set` and `foreman roles unset` send to the root helper on stdin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum RoleRequest {
    Set {
        role: Role,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
    SetRoute {
        role: Role,
        route: String,
        #[serde(deserialize_with = "object_value")]
        entry: ProviderRoleEntry,
    },
    UnsetRoute {
        role: Role,
        route: String,
    },
}

/// The one JSON object the root helper prints on stdout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RoleReply {
    Written { revision: u64, updated_at: String },
    Refused { error: String },
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;
    use foreman_ipc::current_euid;
    use tempfile::TempDir;

    #[test]
    fn role_rules_accept_exact_catalogue_models_and_role_efforts_only() {
        use HarnessKind::{Agy, Claude, Codex};
        use Role::{Designer, Drafter, Implementer, Qa, Reviewer, Verifier};
        let cases = [
            (Implementer, "opus", Some("max"), Ok(Claude)),
            (Implementer, "gpt-6.3-astra", Some("ultra"), Ok(Codex)),
            (Implementer, "haiku", None, Ok(Claude)),
            (Implementer, "opus", None, Err("EffortRequired")),
            (Implementer, "haiku", Some("low"), Err("UnsupportedEffort")),
            (Implementer, "claude-opus-4-6", Some("high"), Err("Model")),
            (Implementer, "opus-high", None, Err("Model")),
            (Implementer, "gpt-5.4", Some("high"), Err("Model")),
            (Designer, "gemini-4-carbon", Some("high"), Ok(Agy)),
            (Designer, "claude-fable-5-2", Some("high"), Err("Model")),
            (Reviewer, "gpt-6.1-sol", Some("xhigh"), Ok(Codex)),
            (
                Reviewer,
                "gpt-6.1-sol",
                Some("max"),
                Err("UnsupportedEffort"),
            ),
            (Reviewer, "opus", None, Err("EffortRequired")),
            (Reviewer, "haiku", None, Err("EffortRequired")),
            (Qa, "sonnet", None, Ok(Claude)),
            (Qa, "gpt-6-luna", None, Ok(Codex)),
            (Qa, "sonnet", Some("high"), Ok(Claude)),
            (Qa, "gpt-6.3-astra", Some("xhigh"), Ok(Codex)),
            (Qa, "gpt-6.3-astra", Some("ultra"), Err("UnsupportedEffort")),
            (Qa, "haiku", Some("low"), Err("UnsupportedEffort")),
            (Qa, "gemini-4-neon", None, Err("Harness")),
            (Qa, "claude-sonnet-4-6", None, Err("Model")),
            (Drafter, "haiku", None, Ok(Claude)),
            (Verifier, "fable", Some("max"), Ok(Claude)),
            (Drafter, "haiku", Some("low"), Err("UnsupportedEffort")),
            (Verifier, "opus", None, Err("EffortRequired")),
            (Verifier, "claude-fable-5-2", Some("high"), Err("Harness")),
            (Drafter, "gpt-6.2-sol", Some("ultra"), Ok(Codex)),
            (
                Verifier,
                "gpt-5.6-luna",
                Some("ultra"),
                Err("UnsupportedEffort"),
            ),
            (Drafter, "gemini-4-neon", Some("xhigh"), Ok(Agy)),
            (Verifier, "gemini-4-carbon", Some("medium"), Ok(Agy)),
            (
                Drafter,
                "gemini-4-carbon",
                Some("xhigh"),
                Err("UnsupportedEffort"),
            ),
            (Verifier, "gemini-4-neon", None, Err("EffortRequired")),
            (Implementer, "gemini-helium", Some("low"), Ok(Agy)),
            (Designer, "gemini-helium", Some("medium"), Ok(Agy)),
            (Reviewer, "gemini-helium", Some("xhigh"), Ok(Agy)),
            (Drafter, "gemini-helium", Some("high"), Ok(Agy)),
            (Verifier, "gemini-helium", Some("xhigh"), Ok(Agy)),
            (
                Implementer,
                "gemini-helium",
                Some("max"),
                Err("UnsupportedEffort"),
            ),
            (Reviewer, "gemini-helium", None, Err("EffortRequired")),
            (Designer, "gemini-helium-high", Some("high"), Err("Model")),
            (Qa, "gemini-helium", Some("high"), Err("Harness")),
        ];
        for (role, model, effort, expected) in cases {
            let actual = validate_role_choice(role, model, effort).map_err(|err| match err {
                RoleChoiceError::Model(_) => "Model",
                RoleChoiceError::Harness { .. } => "Harness",
                RoleChoiceError::StoredHarness { .. } => "StoredHarness",
                RoleChoiceError::EffortRequired { .. } => "EffortRequired",
                RoleChoiceError::UnsupportedEffort { .. } => "UnsupportedEffort",
            });
            assert_eq!(actual, expected, "{role} {model} {effort:?}");
        }
    }

    #[test]
    fn reader_types_missing_untrusted_and_invalid_files_and_checks_each_role_alone() {
        let tmp = TempDir::new().unwrap();
        let uid = current_euid();
        let path = tmp.path().join("roles.json");
        let kind = |result: Result<RolesFile, RolesError>| match result {
            Ok(_) => "Ok",
            Err(RolesError::Missing { .. }) => "Missing",
            Err(RolesError::Untrusted { .. }) => "Untrusted",
            Err(RolesError::Invalid { .. }) => "Invalid",
            Err(_) => "other",
        };
        assert_eq!(kind(read_roles(&path, uid)), "Missing");
        assert_eq!(
            kind(read_roles(&tmp.path().join("absent/roles.json"), uid)),
            "Missing"
        );

        let valid = r#"{"version":1,"revision":3,"updated_at":"2026-12-15T00:00:00Z","roles":{"implementer":{"model":"opus","effort":"high"},"reviewer":{"model":"gpt-5.4","effort":"high"}}}"#;
        for (body, mode, expected) in [
            (valid, 0o644, "Ok"),
            (valid, 0o664, "Untrusted"),
            ("{", 0o644, "Invalid"),
            (
                &valid.replace(r#""version":1"#, r#""version":2"#),
                0o644,
                "Invalid",
            ),
            (&valid.replace("implementer", "lead"), 0o644, "Invalid"),
            (
                &valid.replace(
                    r#""effort":"high"}"#,
                    r#""effort":"high","harness":"claude"}"#,
                ),
                0o644,
                "Invalid",
            ),
            (
                &valid.replace(r#""revision""#, r#""extra":1,"revision""#),
                0o644,
                "Invalid",
            ),
            (
                &valid.replace(r#""revision""#, r#""version":1,"revision""#),
                0o644,
                "Invalid",
            ),
            (
                r#"[1,7,"2026-12-17T10:00:00Z",{"qa":["sonnet",null]}]"#,
                0o644,
                "Invalid",
            ),
            (
                &valid.replace(r#"{"model":"opus","effort":"high"}"#, r#"["opus","high"]"#),
                0o644,
                "Invalid",
            ),
            (
                r#"{"version":1,"revision":7,"updated_at":"2026-12-17T10:00:00Z","roles":{"qa":["sonnet",null],"qa":{"model":"opus"}}}"#,
                0o644,
                "Invalid",
            ),
            (
                r#"{"version":1,"revision":7,"updated_at":"2026-12-17T10:00:00Z","roles":{"qa":{"model":"sonnet"},"qa":{"model":"opus"}}}"#,
                0o644,
                "Invalid",
            ),
        ] {
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(kind(read_roles(&path, uid)), expected, "{body} {mode:o}");
        }
        assert_eq!(kind(read_roles(&path, uid.wrapping_add(1))), "Untrusted");

        let link = tmp.path().join("link.json");
        symlink(&path, &link).unwrap();
        assert_eq!(kind(read_roles(&link, uid)), "Untrusted");

        fs::write(&path, valid).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let file = read_roles(&path, uid).unwrap();
        assert_eq!(
            file.choice(Role::Implementer).unwrap(),
            RoleChoice {
                model: "opus".into(),
                effort: Some("high".into()),
                harness: HarnessKind::Claude,
            }
        );
        assert!(matches!(
            file.choice(Role::Reviewer),
            Err(RolesError::InvalidRole { role: Role::Reviewer, ref path, .. }) if *path == file.path
        ));
        assert!(matches!(
            file.choice(Role::Qa),
            Err(RolesError::Unset { role: Role::Qa, .. })
        ));
    }

    #[test]
    fn reader_refuses_malformed_role_values_and_misplaced_harnesses() {
        let path = Path::new(ROLES_FILE_PATH);
        for (role, entry) in [
            ("drafter", r#"["opus","high"]"#),
            ("verifier", r#"{}"#),
            ("drafter", r#"{"model":"haiku","claude":{"model":"haiku"}}"#),
            ("verifier", r#"{"unknown":{"model":"haiku"}}"#),
            (
                "drafter",
                r#"{"claude":{"model":"haiku"},"claude":{"model":"haiku"}}"#,
            ),
            ("verifier", r#"{"claude":["opus","high"]}"#),
            ("drafter", r#"{"claude":null}"#),
            ("implementer", r#"{}"#),
            (
                "implementer",
                r#"{"unknown":{"model":"opus","effort":"high"}}"#,
            ),
            ("qa", r#"{"claude":{"model":"sonnet"}}"#),
        ] {
            let body = format!(
                r#"{{"version":1,"revision":0,"updated_at":"","roles":{{"{role}":{entry}}}}}"#
            );
            assert!(
                matches!(
                    RolesFile::from_json(path, body.as_bytes()),
                    Err(RolesError::Invalid { .. })
                ),
                "{role} {entry}"
            );
        }

        let entry = r#"{"provider":"p","model":"m"}"#;
        let implementer = |routes: &str| ("implementer", routes.to_owned());
        let mut cases: Vec<_> = ["designer", "reviewer", "qa", "drafter", "verifier"]
            .map(|role| (role, format!(r#"{{"glm":{entry}}}"#)))
            .into();
        cases.extend(
            ["claude", "primary", "default", "Glm", "g_lm", ""]
                .map(|name| implementer(&format!(r#"{{"{name}":{entry}}}"#))),
        );
        cases.push(implementer(&format!(r#"{{"glm":{entry},"glm":{entry}}}"#)));
        cases.extend(
            [
                r#"{"provider":"claude","model":"m"}"#,
                r#"{"provider":"-p","model":"m"}"#,
                r#"{"model":"m"}"#,
                r#"["p","m"]"#,
                r#"{"provider":"p","model":"m","harness":"claude"}"#,
                r#"{"provider":"p","model":"m","max_output_tokens":-1}"#,
            ]
            .map(|entry| implementer(&format!(r#"{{"glm":{entry}}}"#))),
        );
        for (role, value) in cases {
            let body = format!(
                r#"{{"version":1,"revision":0,"updated_at":"","roles":{{"{role}":{value}}}}}"#
            );
            assert!(
                RolesFile::from_json(path, body.as_bytes()).is_err(),
                "{role} {value}"
            );
        }

        let file = RolesFile::from_json(
            path,
            br#"{"version":1,"revision":0,"updated_at":"","roles":{"drafter":{"codex":{"model":"haiku"}},"verifier":{"model":"haiku"},"qa":{"model":"sonnet"}}}"#,
        )
        .unwrap();
        assert!(matches!(
            file.choice(Role::Drafter),
            Err(RolesError::PerHarness { role: Role::Drafter, path: error_path }) if error_path == path
        ));
        assert!(matches!(
            file.refinement_choices(Role::Drafter),
            Err(RolesError::InvalidRole {
                path: error_path,
                role: Role::Drafter,
                source: RoleChoiceError::StoredHarness {
                    role: Role::Drafter,
                    model,
                    stored_harness: HarnessKind::Codex,
                    model_harness: HarnessKind::Claude,
                },
            }) if error_path == path && model == "haiku"
        ));
        assert_eq!(file.choice(Role::Qa).unwrap().model, "sonnet");
        assert_eq!(
            file.refinement_choices(Role::Verifier).unwrap()[&HarnessKind::Claude],
            file.choice(Role::Verifier).unwrap()
        );
    }

    fn roles_file(implementer: Value) -> RolesFile {
        let body = serde_json::json!({
            "version": 1, "revision": 1, "updated_at": "",
            "roles": {
                "implementer": implementer,
                "designer": {"model": "opus", "effort": "high"},
                "reviewer": {"model": "opus", "effort": "high"},
                "qa": {"model": "sonnet"},
            },
        });
        RolesFile::from_json(Path::new(ROLES_FILE_PATH), body.to_string().as_bytes()).unwrap()
    }

    #[test]
    fn provider_routes_round_trip_beside_native_entries_without_affecting_other_roles() {
        let glm = serde_json::json!({
            "provider": "opencode", "model": "glm-5", "effort": "high",
            "context_window_tokens": 200_000, "auto_compact_window_tokens": 150_000,
            "max_output_tokens": 64_000,
        });
        let native = serde_json::json!({"model": "opus", "effort": "high"});
        for (implementer, natives, routes) in [
            (native.clone(), 1, 0),
            (serde_json::json!({"claude": native}), 1, 0),
            (serde_json::json!({"claude": native, "glm": glm}), 1, 1),
            (serde_json::json!({"glm": glm, "model": glm}), 0, 2),
        ] {
            let file = roles_file(implementer.clone());
            assert_eq!(
                serde_json::to_value(&file).unwrap()["roles"]["implementer"],
                implementer
            );
            match file.implementer_choices() {
                Ok(choices) => assert_eq!(choices.len(), natives),
                Err(err) => assert!(natives == 0 && matches!(err, RolesError::Unset { .. })),
            }
            assert_eq!(file.implementer_provider_routes().unwrap().len(), routes);
            assert!(file.has_implementer_route());
            for role in [Role::Designer, Role::Reviewer, Role::Qa] {
                file.resolve_role_plan(role).unwrap();
            }
        }
    }

    #[test]
    fn provider_routes_check_model_effort_and_token_bounds_when_read() {
        let long = "m".repeat(129);
        for (field, value, valid) in [
            ("model", Value::from("@preset/deepseek-only"), true),
            ("model", "bad..model".into(), false),
            ("model", "".into(), false),
            ("model", "-model".into(), false),
            ("model", "a b".into(), false),
            ("model", "a\n".into(), false),
            ("model", long.into(), false),
            ("effort", "max".into(), true),
            ("effort", "ultra".into(), false),
            ("effort", "".into(), false),
            ("context_window_tokens", 0.into(), false),
            ("context_window_tokens", 1.into(), true),
            ("auto_compact_window_tokens", 99_999.into(), false),
            ("auto_compact_window_tokens", 100_000.into(), true),
            ("auto_compact_window_tokens", 1_000_000.into(), true),
            ("auto_compact_window_tokens", 1_000_001.into(), false),
            ("max_output_tokens", 0.into(), false),
            ("max_output_tokens", 1.into(), true),
            ("max_output_tokens", 128_000.into(), true),
            ("max_output_tokens", 128_001.into(), false),
        ] {
            let mut entry = serde_json::json!({"provider": "opencode", "model": "glm-5"});
            entry[field] = value.clone();
            let file = roles_file(serde_json::json!({"glm": entry}));
            assert_eq!(
                file.implementer_provider_routes().is_ok(),
                valid,
                "{field} {value}"
            );
            assert_eq!(file.has_implementer_route(), valid, "{field} {value}");
            file.resolve_role_plan(Role::Reviewer).unwrap();
        }
    }

    #[test]
    fn roles_file_refuses_bytes_past_size_limit() {
        let path = Path::new(ROLES_FILE_PATH);
        let mut bytes =
            br#"{"version":1,"revision":1,"updated_at":"2026-12-17T00:00:00Z","roles":{}}"#
                .to_vec();
        bytes.resize(MAX_ROLES_FILE_BYTES, b' ');
        assert!(RolesFile::from_json(path, &bytes).is_ok());
        bytes.push(b' ');
        assert!(matches!(
            RolesFile::from_json(path, &bytes),
            Err(RolesError::Invalid { .. })
        ));
    }

    #[test]
    fn role_plans_preserve_valid_efforts_for_each_role_and_round_trip_multiple_profiles() {
        let mut file = RolesFile::from_json(
            Path::new(ROLES_FILE_PATH),
            br#"{"version":1,"revision":1,"updated_at":"2026-12-17T00:00:00Z","roles":{}}"#,
        )
        .unwrap();
        for (role, model, effort, harness, reviewer_effort) in [
            (Role::Implementer, "haiku", None, HarnessKind::Claude, None),
            (
                Role::Implementer,
                "opus",
                Some("max"),
                HarnessKind::Claude,
                None,
            ),
            (
                Role::Implementer,
                "gpt-6.3-astra",
                Some("ultra"),
                HarnessKind::Codex,
                None,
            ),
            (
                Role::Designer,
                "opus",
                Some("max"),
                HarnessKind::Claude,
                None,
            ),
            (
                Role::Designer,
                "gpt-6.3-astra",
                Some("ultra"),
                HarnessKind::Codex,
                None,
            ),
            (
                Role::Reviewer,
                "gpt-6.1-sol",
                Some("xhigh"),
                HarnessKind::Codex,
                Some(ReviewerEffort::Xhigh),
            ),
            (Role::Qa, "sonnet", None, HarnessKind::Claude, None),
        ] {
            file.roles.remove(&role);
            file.set_entry(
                role,
                harness,
                RoleEntry {
                    model: model.to_owned(),
                    effort: effort.map(str::to_owned),
                },
            );
            let plan = file.resolve_role_plan(role).unwrap();
            assert_eq!(plan.role, role);
            let [profile] = plan.profiles.as_slice() else {
                panic!("expected one primary profile")
            };
            assert_eq!(profile.profile_id, "primary");
            assert_eq!(profile.model, model);
            assert_eq!(profile.harness, harness);
            assert_eq!(profile.effort.as_deref(), effort);
            assert_eq!(profile.reviewer_effort(), reviewer_effort);
        }

        file.set_entry(
            Role::Implementer,
            HarnessKind::Claude,
            RoleEntry {
                model: "haiku".into(),
                effort: None,
            },
        );
        assert_eq!(file.implementer_choices().unwrap().len(), 2);
        assert!(matches!(
            file.resolve_role_plan(Role::Implementer),
            Err(RolesError::PerHarness { .. })
        ));

        let mut plan = file.resolve_role_plan(Role::Reviewer).unwrap();
        plan.profiles.push(RoleProfile {
            harness: HarnessKind::Claude,
            model: "opus".to_owned(),
            effort: Some("high".to_owned()),
            profile_id: "secondary".to_owned(),
        });
        let encoded = serde_json::to_value(&plan).unwrap();
        assert_eq!(encoded["role"], "reviewer");
        assert_eq!(encoded["profiles"][1]["effort"], "high");
        assert_eq!(
            serde_json::from_value::<RoleExecutionPlan>(encoded).unwrap(),
            plan
        );
    }
}
