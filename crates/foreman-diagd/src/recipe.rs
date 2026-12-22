use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use foreman_git::{GitError, MirrorManager, RepoSlug};
pub use foreman_protocol::diag::VisualState;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

pub const MAX_RECIPE_BYTES: u64 = 256 * 1024;
pub const MAX_ARGV_LEN: usize = 128;
pub const MAX_ARG_BYTES: usize = 4096;
pub const MAX_RECIPE_CHECKS: usize = 128;
pub const SUPPORTED_RECIPE_VERSION: u32 = 1;
pub const DEFAULT_UTF8_LC_ALL: &str = if cfg!(target_os = "macos") {
    "en_US.UTF-8"
} else {
    "C.UTF-8"
};

const ALLOWED_CMD_ENV: &[&str] = &["PATH", "LANG", "LC_ALL", "TERM", "TZ"];
const ALLOWED_BROWSER_ENV: &[&str] = &["PATH", "LANG", "LC_ALL", "PLAYWRIGHT_BROWSERS_PATH"];
const FORBIDDEN_PREFIXES: &str = "GH_ GITHUB_ ANTHROPIC_ OPENAI_ CLAUDE_ CODEX_ GEMINI_ AGY_ AWS_ AZURE_ GCP_ GOOGLE_ FOREMAN_ PAIR_ LD_ DYLD_ SSH_ NPM_ YARN_ PNPM_ CARGO_REGISTRY_ XDG_CONFIG_ GIT_ NODE_ PYTHON PLAYWRIGHT_";
const FORBIDDEN_EXACT: &str = "PATH HOME TMPDIR CI NO_COLOR NODE_OPTIONS NODE_AUTH_TOKEN NODE_EXTRA_CA_CERTS NODE_TLS_REJECT_UNAUTHORIZED NODE_PATH PLAYWRIGHT_BROWSERS_PATH PLAYWRIGHT_LAUNCH_OPTIONS ELECTRON_RUN_AS_NODE SHELL CDPATH PROMPT_COMMAND BASH_ENV ENV ZDOTDIR IFS CURL_CA_BUNDLE SSL_KEYLOG_FILE SSL_CERT_FILE SSL_CERT_DIR HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY PYTHONPATH PYTHONSTARTUP PYTHONHOME PERL5OPT PERL5LIB RUBYOPT RUBYLIB RUSTC_WRAPPER RUSTFLAGS QA_PORT QA_ORIGIN QA_DATA_DIR QA_RECIPE_DIR QA_SCENARIO QA_STATE QA_FIXTURE XDG_CACHE_HOME XDG_DATA_HOME XDG_STATE_HOME";
const FORBIDDEN_SUFFIXES: &str =
    "_TOKEN _SECRET _API_KEY _PRIVATE_KEY _PASSWORD _CREDENTIAL _CREDENTIALS";
const FORBIDDEN_EXES: &str = "sh bash zsh dash ash ksh mksh csh tcsh fish cmd cmd.exe powershell pwsh env nohup nice timeout stdbuf xargs script exec chroot sudo su doas osascript open";

#[derive(Debug, Error)]
pub enum RecipeError {
    #[error("failed to read pinned recipe: {0}")]
    Git(#[from] GitError),
    #[error("invalid JSON in checks.json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported checks.json version {0}")]
    UnsupportedVersion(u32),
    #[error("checks.json environment must be \"isolated\", got {0:?}")]
    NonIsolatedEnvironment(String),
    #[error("invalid browser_profile: {0}")]
    InvalidBrowserProfile(String),
    #[error("invalid command argv ({context}): {reason}")]
    InvalidArgv { context: String, reason: String },
    #[error("forbidden or secret env key {key:?} in {context}")]
    ForbiddenEnvKey { key: String, context: String },
    #[error("invalid checks.json entry: {0}")]
    InvalidEntry(String),
}

use RecipeError as RE;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum::IntoStaticStr)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum BrowserTheme {
    Light,
    Dark,
    NoPreference,
}

impl BrowserTheme {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserProfile {
    pub locale: String,
    pub timezone: String,
    pub theme: BrowserTheme,
    pub fonts: Vec<String>,
    pub playwright_version: String,
    pub browser_version: String,
}

impl BrowserProfile {
    pub fn validate(&self) -> Result<(), RecipeError> {
        if !is_valid_locale(&self.locale) {
            return Err(RE::InvalidBrowserProfile(format!(
                "invalid locale {:?}",
                self.locale
            )));
        }
        if !is_valid_timezone(&self.timezone) {
            return Err(RE::InvalidBrowserProfile(format!(
                "invalid timezone {:?}",
                self.timezone
            )));
        }
        if !is_pinned_semver(&self.playwright_version) {
            return Err(RE::InvalidBrowserProfile(format!(
                "invalid playwright_version {:?}",
                self.playwright_version
            )));
        }
        if !is_pinned_semver(&self.browser_version) {
            return Err(RE::InvalidBrowserProfile(format!(
                "invalid browser_version {:?}",
                self.browser_version
            )));
        }
        let fonts_ok = !self.fonts.is_empty()
            && self.fonts.len() <= 64
            && self.fonts.iter().all(|f| {
                !f.trim().is_empty() && f.len() <= 128 && !f.chars().any(char::is_control)
            });
        if !fonts_ok {
            return Err(RE::InvalidBrowserProfile("invalid fonts".into()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipeStep {
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchStep {
    pub argv: Vec<String>,
    #[serde(alias = "timeoutSeconds")]
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckEntry {
    pub id: String,
    pub feature: String,
    #[serde(default)]
    pub credentials: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub drive: RecipeStep,
    pub evidence: Vec<String>,
    pub state: Option<VisualState>,
    pub fixture: Option<String>,
    #[serde(rename = "recording")]
    _recording: Option<Recording>,
    #[serde(default)]
    captures: Vec<VisualCapture>,
    #[serde(default)]
    regions: BTreeMap<String, Region>,
    #[serde(default)]
    clicks: BTreeMap<String, Target>,
    #[serde(default)]
    hovers: BTreeMap<String, Target>,
    #[serde(default)]
    focuses: BTreeMap<String, Target>,
    #[serde(default)]
    measurements: BTreeMap<String, Measurement>,
    #[serde(default)]
    waits: BTreeMap<String, Wait>,
    #[serde(default)]
    routes: BTreeMap<String, Route>,
    #[serde(default)]
    scrolls: BTreeMap<String, Scroll>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Recording {
    None,
    Trace,
    Video,
    Both,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
enum Region {
    Selector(String),
    Target(Target),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    selector: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Measurement {
    selector: Option<String>,
    property: Option<String>,
    expression: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wait {
    selector: String,
    state: String,
    #[serde(alias = "timeoutMs")]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RouteAction {
    Hold,
    Fulfill,
    Abort,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    #[serde(alias = "url_pattern")]
    path: String,
    action: Option<RouteAction>,
    status: Option<u16>,
    #[serde(alias = "contentType")]
    content_type: Option<String>,
    body: Option<Value>,
    #[serde(alias = "bodyFile")]
    body_file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scroll {
    selector: Option<String>,
    x: Option<i32>,
    y: Option<i32>,
    top: Option<i32>,
    block: Option<String>,
    to: Option<ScrollTo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
enum ScrollTo {
    Pixels(u32),
    Position(ScrollPosition),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ScrollPosition {
    End,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum VisualCapture {
    Navigate {
        path: String,
    },
    Screenshot {
        name: String,
        region: Option<String>,
        scroll: Option<String>,
        click: Option<String>,
    },
    Measure {
        name: String,
    },
    Hover {
        name: String,
    },
    Focus {
        name: String,
    },
    Click {
        name: String,
    },
    Press {
        key: String,
    },
    Route {
        name: String,
    },
    Release {
        name: String,
    },
    Wait {
        name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChecksRecipe {
    pub version: u32,
    pub recipe: String,
    pub environment: String,
    #[serde(alias = "profile")]
    pub browser_profile: BrowserProfile,
    pub launch: LaunchStep,
    pub doctor: RecipeStep,
    pub cleanup: RecipeStep,
    pub checks: Vec<CheckEntry>,
}

impl ChecksRecipe {
    pub fn find_check(&self, id: &str) -> Option<&CheckEntry> {
        self.checks.iter().find(|c| c.id == id)
    }
}

pub async fn load_pinned_recipe(
    mirrors: &MirrorManager,
    slug: &RepoSlug,
    recipe_revision: &str,
    recipe_path: &str,
) -> Result<ChecksRecipe, RecipeError> {
    let bytes = mirrors
        .cat_file(slug, recipe_revision, recipe_path, MAX_RECIPE_BYTES)
        .await?;
    parse_and_validate_recipe(&bytes)
}

pub fn parse_and_validate_recipe(raw: &[u8]) -> Result<ChecksRecipe, RecipeError> {
    if raw.len() as u64 > MAX_RECIPE_BYTES {
        return Err(RE::InvalidEntry(format!(
            "checks.json exceeds {} bytes",
            MAX_RECIPE_BYTES
        )));
    }
    let recipe: ChecksRecipe = serde_json::from_slice(raw)?;
    validate_recipe(&recipe)?;
    Ok(recipe)
}

pub fn validate_recipe(r: &ChecksRecipe) -> Result<(), RecipeError> {
    if r.version != SUPPORTED_RECIPE_VERSION {
        return Err(RE::UnsupportedVersion(r.version));
    }
    if r.recipe.trim().is_empty() || r.recipe.len() > 128 || r.recipe.chars().any(char::is_control)
    {
        return Err(RE::InvalidEntry("invalid recipe name".into()));
    }
    if r.environment != "isolated" {
        return Err(RE::NonIsolatedEnvironment(r.environment.clone()));
    }
    r.browser_profile.validate()?;
    if r.launch.timeout_secs == 0 || r.checks.len() > MAX_RECIPE_CHECKS {
        return Err(RE::InvalidEntry("invalid timeout or check count".into()));
    }
    validate_command_argv("launch", &r.launch.argv)?;
    validate_command_argv("doctor", &r.doctor.argv)?;
    validate_command_argv("cleanup", &r.cleanup.argv)?;
    let mut seen = HashSet::with_capacity(r.checks.len());
    for c in &r.checks {
        let ok = is_kebab(&c.id)
            && seen.insert(c.id.as_str())
            && is_rel(&c.feature)
            && !c.evidence.is_empty()
            && c.evidence.iter().all(|p| is_rel(p));
        if !ok {
            return Err(RE::InvalidEntry(format!("invalid check {:?}", c.id)));
        }
        if !c.credentials.is_empty() {
            return Err(RE::InvalidEntry(format!(
                "credentials forbidden in isolated diagd check {:?}",
                c.id
            )));
        }
        validate_command_argv(&c.id, &c.drive.argv)?;
        for (k, v) in &c.env {
            validate_safe_env_key(k, &c.id)?;
            if v.contains('\0') || v.len() > MAX_ARG_BYTES {
                return Err(RE::InvalidEntry(format!("invalid env {k}")));
            }
        }
        c.validate_visual()?;
    }
    Ok(())
}

impl CheckEntry {
    fn validate_visual(&self) -> Result<(), RecipeError> {
        let valid = self.state.as_ref().is_none_or(VisualState::is_valid)
            && self.fixture.as_deref().is_none_or(nonblank)
            && valid_map(&self.regions, |region| match region {
                Region::Selector(selector) => nonblank(selector),
                Region::Target(target) => nonblank(&target.selector),
            })
            && [&self.clicks, &self.hovers, &self.focuses]
                .into_iter()
                .all(|map| valid_map(map, |entry| nonblank(&entry.selector)))
            && valid_map(&self.waits, |wait| {
                nonblank(&wait.selector)
                    && matches!(wait.state.as_str(), "visible" | "hidden")
                    && wait
                        .timeout_ms
                        .is_none_or(|ms| (1..=crate::rpc::MAX_WAIT_STEP_MS).contains(&ms))
            })
            && valid_map(&self.measurements, |m| {
                match (m.selector.as_deref(), m.property.as_deref()) {
                    (Some(selector), Some(property)) => nonblank(selector) && nonblank(property),
                    (None, None) => m.expression.as_deref().is_some_and(nonblank),
                    _ => false,
                }
            })
            && valid_map(&self.routes, |r| {
                nonblank(&r.path)
                    && r.status.is_none_or(|status| (200..=599).contains(&status))
                    && r.content_type.as_deref().is_none_or(nonblank)
                    && r.body_file.as_deref().is_none_or(is_rel)
                    && (r.body.is_none() || r.body_file.is_none())
                    && (!matches!(r.action, Some(RouteAction::Hold | RouteAction::Abort))
                        || [
                            r.body.is_none(),
                            r.body_file.is_none(),
                            r.content_type.is_none(),
                            r.status.is_none(),
                        ]
                        .into_iter()
                        .all(|absent| absent))
            })
            && valid_map(&self.scrolls, |scroll| {
                scroll.selector.as_deref().is_none_or(nonblank)
                    && scroll
                        .block
                        .as_deref()
                        .is_none_or(|block| matches!(block, "start" | "center" | "end" | "nearest"))
                    && (scroll.selector.is_some()
                        || scroll.x.is_some()
                        || scroll.y.is_some()
                        || scroll.top.is_some()
                        || scroll.to.is_some()
                        || scroll.block.is_some())
            })
            && self
                .captures
                .iter()
                .all(|capture| self.valid_capture(capture));
        if !valid {
            return Err(RE::InvalidEntry(format!(
                "invalid visual metadata for {:?}",
                self.id
            )));
        }
        Ok(())
    }

    fn valid_capture(&self, capture: &VisualCapture) -> bool {
        match capture {
            VisualCapture::Navigate { path } => nonblank(path),
            VisualCapture::Screenshot {
                name,
                region,
                scroll,
                click,
            } => {
                is_kebab(name)
                    && region
                        .as_ref()
                        .is_none_or(|name| self.regions.contains_key(name))
                    && scroll
                        .as_ref()
                        .is_none_or(|name| self.scrolls.contains_key(name))
                    && click
                        .as_ref()
                        .is_none_or(|name| self.clicks.contains_key(name))
            }
            VisualCapture::Measure { name } => self.measurements.contains_key(name),
            VisualCapture::Hover { name } => self.hovers.contains_key(name),
            VisualCapture::Focus { name } => self.focuses.contains_key(name),
            VisualCapture::Click { name } => self.clicks.contains_key(name),
            VisualCapture::Route { name } | VisualCapture::Release { name } => {
                self.routes.contains_key(name)
            }
            VisualCapture::Wait { name } => self.waits.contains_key(name),
            VisualCapture::Press { key } => matches!(
                key.as_str(),
                "Tab"
                    | "Shift+Tab"
                    | "Escape"
                    | "Enter"
                    | "Space"
                    | "ArrowUp"
                    | "ArrowDown"
                    | "ArrowLeft"
                    | "ArrowRight"
            ),
        }
    }
}

fn valid_map<T>(entries: &BTreeMap<String, T>, valid: impl Fn(&T) -> bool) -> bool {
    entries
        .iter()
        .all(|(name, entry)| is_kebab(name) && valid(entry))
}

fn nonblank(value: &str) -> bool {
    !value.trim().is_empty() && !value.contains('\0')
}

pub fn is_forbidden_env_key(key: &str) -> bool {
    let u = key.to_ascii_uppercase();
    FORBIDDEN_EXACT.split(' ').any(|e| u == e)
        || FORBIDDEN_PREFIXES.split(' ').any(|p| u.starts_with(p))
        || FORBIDDEN_SUFFIXES.split(' ').any(|s| u.ends_with(s))
}

pub fn validate_safe_env_key(key: &str, ctx: &str) -> Result<(), RecipeError> {
    let head = key
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_uppercase() || b == b'_');
    let body = key
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    if key.is_empty() || key.len() > 128 || !head || !body || is_forbidden_env_key(key) {
        return Err(RE::ForbiddenEnvKey {
            key: key.to_owned(),
            context: ctx.to_owned(),
        });
    }
    Ok(())
}

pub fn validate_command_argv(ctx: &str, argv: &[String]) -> Result<(), RecipeError> {
    let bad = |r: &str| RE::InvalidArgv {
        context: ctx.into(),
        reason: r.into(),
    };
    if argv.is_empty() || argv.len() > MAX_ARGV_LEN {
        return Err(bad("argv must be non-empty and bounded"));
    }
    let exe = &argv[0];
    let bad_ch = |c: char| c.is_control() || c.is_whitespace() || ";|&$`<>(){}\\'\"".contains(c);
    if exe.trim().is_empty()
        || exe.len() > MAX_ARG_BYTES
        || exe.split('/').any(|s| s == "..")
        || exe.chars().any(bad_ch)
    {
        return Err(bad("executable has forbidden characters or traversal"));
    }
    let base = Path::new(exe)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(exe);
    if FORBIDDEN_EXES
        .split(' ')
        .any(|s| s.eq_ignore_ascii_case(base))
    {
        return Err(bad("shell or wrapper executable forbidden"));
    }
    if argv
        .iter()
        .any(|a| a.is_empty() || a.len() > MAX_ARG_BYTES || a.contains(['\0', '\r', '\n']))
    {
        return Err(bad("argument is empty, oversized, or contains NUL/newline"));
    }
    Ok(())
}

fn copy_allowed_env(
    base: &HashMap<String, String>,
    allowed: &[&str],
    home: &Path,
    tmp: &Path,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for &k in allowed {
        if let Some(v) = base.get(k) {
            out.insert(k.to_owned(), v.clone());
        }
    }
    out.insert("HOME".into(), home.to_string_lossy().into_owned());
    out.insert("TMPDIR".into(), tmp.to_string_lossy().into_owned());
    out
}

pub fn build_scrubbed_command_env(
    base: &HashMap<String, String>,
    home: &Path,
    tmp: &Path,
    extra: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, RecipeError> {
    let mut out = copy_allowed_env(base, ALLOWED_CMD_ENV, home, tmp);
    for (k, v) in extra {
        validate_safe_env_key(k, "command_env")?;
        if v.contains('\0') {
            return Err(RE::ForbiddenEnvKey {
                key: k.clone(),
                context: "NUL".into(),
            });
        }
        out.insert(k.clone(), v.clone());
    }
    if out
        .get("LC_ALL")
        .is_none_or(|value| value.trim().is_empty())
    {
        out.insert("LC_ALL".into(), DEFAULT_UTF8_LC_ALL.into());
    }
    out.insert("HOME".into(), home.to_string_lossy().into_owned());
    out.insert("TMPDIR".into(), tmp.to_string_lossy().into_owned());
    out.insert("CI".into(), "1".into());
    out.insert("NO_COLOR".into(), "1".into());
    Ok(out)
}

pub fn build_scrubbed_browser_env(
    base: &HashMap<String, String>,
    home: &Path,
    tmp: &Path,
    browsers_path: Option<&Path>,
) -> BTreeMap<String, String> {
    let mut out = copy_allowed_env(base, ALLOWED_BROWSER_ENV, home, tmp);
    if let Some(p) = browsers_path {
        out.insert(
            "PLAYWRIGHT_BROWSERS_PATH".into(),
            p.to_string_lossy().into_owned(),
        );
    }
    out
}

fn is_pinned_semver(v: &str) -> bool {
    if v.is_empty() || v.len() > 64 || v.contains("..") {
        return false;
    }
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    let core_ok = (2..=4).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    let pre_ok = pre.is_none_or(|p| {
        !p.is_empty()
            && p.split('.')
                .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_alphanumeric()))
    });
    core_ok && pre_ok
}

fn is_valid_locale(v: &str) -> bool {
    (2..=32).contains(&v.len())
        && v.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
        && v.split('-')
            .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn is_valid_timezone(v: &str) -> bool {
    if v.is_empty() || v.len() > 64 || v.starts_with('/') || v.ends_with('/') || v.contains("..") {
        return false;
    }
    let segs: Vec<&str> = v.split('/').collect();
    (1..=4).contains(&segs.len())
        && segs.iter().all(|s| {
            !s.is_empty()
                && *s != "."
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_+-".contains(&b))
        })
}

fn is_kebab(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.split('-').all(|g| {
            !g.is_empty()
                && g.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn is_rel(p: &str) -> bool {
    p.len() <= 512 && foreman_protocol::is_clean_relative_path(p)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reviewed_visual_recipe_metadata_preserves_strict_validation() {
        let recipe = json!({
            "version": 1, "recipe": "screen", "environment": "isolated",
            "profile": {"locale": "en-US", "timezone": "UTC", "theme": "light",
                "fonts": ["Arial"], "playwright_version": "1.52.0", "browser_version": "136.0.0"},
            "launch": {"argv": ["app"], "timeoutSeconds": 5},
            "doctor": {"argv": ["app", "doctor"]}, "cleanup": {"argv": ["app", "cleanup"]},
            "checks": [{
                "id": "header", "feature": "header.md", "drive": {"argv": ["app", "drive"]},
                "evidence": ["header.png"], "state": {"scenario": "Header", "id": "header"},
                "fixture": "sample", "recording": "both",
                "regions": {"header": "#header"},
                "clicks": {"dismiss": {"selector": "#dismiss"}},
                "measurements": {"width": {"selector": "#header", "property": "width"}},
                "routes": {"pending": {"path": "/api/status", "action": "hold"}},
                "waits": {"loading": {"selector": "#loading", "state": "visible"}},
                "hovers": {"help": {"selector": "#help"}},
                "focuses": {"switcher": {"selector": "#switch"}},
                "scrolls": {"end": {"selector": "#panel", "to": "end"}},
                "captures": [
                    {"op": "navigate", "path": "/header"},
                    {"op": "route", "name": "pending"}, {"op": "wait", "name": "loading"},
                    {"op": "hover", "name": "help"}, {"op": "focus", "name": "switcher"},
                    {"op": "press", "key": "Tab"}, {"op": "measure", "name": "width"},
                    {"op": "screenshot", "name": "header", "region": "header", "click": "dismiss", "scroll": "end"},
                    {"op": "release", "name": "pending"}, {"op": "screenshot", "name": "viewport"}
                ]
            }]
        });
        let parse =
            |value: &serde_json::Value| parse_and_validate_recipe(value.to_string().as_bytes());
        let valid = parse(&recipe).unwrap();
        assert_eq!(valid.browser_profile.fonts, ["Arial"]);
        assert_eq!(valid.launch.timeout_secs, 5);
        assert_eq!(
            valid
                .find_check("header")
                .unwrap()
                .state
                .as_ref()
                .unwrap()
                .id,
            "header"
        );
        for (path, value) in [
            ("/launch/argv/0", json!("sh")),
            ("/checks/0/captures/0/path", json!(1)),
            ("/checks/0/captures/1/name", json!("missing")),
            ("/checks/0/recording", json!("unknown")),
            ("/checks/0/waits/loading/state", json!("unknown")),
            ("/profile/theme", json!("unknown")),
        ] {
            let mut invalid = recipe.clone();
            *invalid.pointer_mut(path).unwrap() = value;
            assert!(parse(&invalid).is_err(), "{path}");
        }
        for (fields, key, value) in [
            ("/checks/0/captures/0", "other", json!("value")),
            ("/checks/0", "garbage", json!(true)),
            ("/checks/0", "credentials", json!(["GITHUB_TOKEN"])),
            (
                "/checks/0",
                "env",
                json!({"QA_ORIGIN": "https://example.test"}),
            ),
        ] {
            let mut invalid = recipe.clone();
            invalid.pointer_mut(fields).unwrap()[key] = value;
            assert!(parse(&invalid).is_err(), "{fields}/{key}");
        }
    }
}
