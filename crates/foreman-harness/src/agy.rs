use std::collections::HashMap;
use std::path::{Path, PathBuf};

use secrecy::{ExposeSecret, SecretString};
use serde_json::json;
use url::Url;

fn has_unsafe_rule_chars(path: &str) -> bool {
    path.chars()
        .any(|c| c.is_control() || "()*?[]{}\\,!~$'\"\u{2028}\u{2029}".contains(c))
}

pub(crate) fn workspace_scope(workspace: &Path) -> Result<(PathBuf, String), String> {
    let canonical = std::fs::canonicalize(workspace)
        .map_err(|e| format!("cannot canonicalize workspace {}: {e}", workspace.display()))?;
    let prefix = canonical
        .to_str()
        .filter(|s| *s != "/" && !has_unsafe_rule_chars(s))
        .ok_or_else(|| {
            format!(
                "unsafe permission-rule workspace path {}",
                canonical.display()
            )
        })?
        .to_owned();
    if !canonical.is_dir() {
        return Err(format!(
            "workspace must be a directory: {}",
            canonical.display()
        ));
    }
    Ok((canonical, prefix))
}

fn validate_agy_workspace_dir(workspace: &Path) -> Result<(PathBuf, String), String> {
    if !workspace.is_absolute()
        || workspace
            .to_str()
            .is_none_or(|s| s.split('/').any(|p| matches!(p, "." | "..")))
    {
        return Err(format!(
            "agy workspace must be an absolute normalized directory: {}",
            workspace.display()
        ));
    }
    workspace_scope(workspace)
}

fn validate_gemini_base_url(raw: &str) -> Result<(), String> {
    let url = Url::parse(raw).map_err(|e| format!("invalid GOOGLE_GEMINI_BASE_URL: {e}"))?;
    match (url.scheme(), url.host_str()) {
        ("https", Some(_)) | ("http", Some("127.0.0.1" | "localhost" | "[::1]" | "::1")) => Ok(()),
        _ => Err("GOOGLE_GEMINI_BASE_URL must use https:// (or loopback http://)".into()),
    }
}

fn push_sensitive_read_deny(deny: &mut Vec<String>, workspace: &Path, candidate: &Path) {
    let canonical = std::fs::canonicalize(candidate).ok();
    for path in std::iter::once(candidate).chain(canonical.as_deref()) {
        if !path.is_absolute() || workspace.starts_with(path) {
            continue;
        }
        let Some(path) = path.to_str().filter(|s| !has_unsafe_rule_chars(s)) else {
            continue;
        };
        let rule = format!("read_file({})", path.trim_end_matches('/'));
        if !deny.contains(&rule) {
            deny.push(rule);
        }
    }
}

/// Pins Antigravity's read scope to one canonical workspace directory and selects its credential mode.
pub fn build_agy_readonly_settings(
    workspace: &Path,
    home: &Path,
    credentials: &HashMap<String, SecretString>,
) -> Result<String, String> {
    let (canonical, path) = validate_agy_workspace_dir(workspace)?;
    let credential = |key| {
        credentials
            .get(key)
            .map(|v| v.expose_secret().trim())
            .filter(|v| !v.is_empty())
    };
    let has_key = credential("GEMINI_API_KEY").is_some();
    let has_adc = credential("AGY_ADC_AUTH").is_some_and(|v| {
        !matches!(
            v.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    });
    if has_key && has_adc {
        return Err("GEMINI_API_KEY and AGY_ADC_AUTH cannot both be enabled simultaneously".into());
    }
    if let Some(base_url) = credential("GOOGLE_GEMINI_BASE_URL") {
        if !has_key {
            return Err("GOOGLE_GEMINI_BASE_URL requires a non-empty GEMINI_API_KEY".into());
        }
        validate_gemini_base_url(base_url)?;
    }
    let mut deny = [
        "command(*)",
        "write_file(*)",
        "mcp(*)",
        "read_url(*)",
        "execute_url(*)",
        "download_url(*)",
        "unsandboxed(*)",
    ]
    .map(str::to_owned)
    .to_vec();
    push_sensitive_read_deny(&mut deny, &canonical, Path::new("/etc/pair"));
    if Path::new("/private/etc").is_dir() {
        push_sensitive_read_deny(&mut deny, &canonical, Path::new("/private/etc/pair"));
    }
    let canonical_home = std::fs::canonicalize(home).ok().filter(|p| p != home);
    for home in std::iter::once(home).chain(canonical_home.as_deref()) {
        for relative in [
            ".config",
            ".gemini",
            ".ssh",
            ".aws",
            ".local/state/foreman-reviewerd/reviewerd.db",
        ] {
            push_sensitive_read_deny(&mut deny, &canonical, &home.join(relative));
        }
    }
    Ok(json!({
        "agentMode": "plan",
        "toolPermission": "request-review",
        "enableTerminalSandbox": true,
        "allowNonWorkspaceAccess": false,
        "trustedWorkspaces": [],
        "modelProvider": if has_key { "gemini" } else { "" },
        "permissions": {"allow": [format!("read_file({path})")], "ask": [], "deny": deny},
    })
    .to_string())
}
