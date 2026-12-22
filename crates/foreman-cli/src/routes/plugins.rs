use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use foreman_host_config::hosts::{
    HostDescriptor, PAIR_PLUGIN_ID, PluginInstallLocation, PluginLayout,
};
use foreman_ipc::read_regular_file_bounded_nofollow;
use serde_json::Value;

use super::codex_config::codex_pair_enabled;
use super::json::UniqueValue;
use super::{DiscoveredRoute, record, regular_file, sorted_dir_entries};
use crate::local_inspect::MAX_LOCAL_FILE_BYTES;

const MAX_PLUGIN_CONFIG_BYTES: usize = 256 * 1024;
const PAIR_NAME: &str = "pair";

enum JsonObjectRead {
    Missing,
    Present(serde_json::Map<String, Value>),
    Invalid,
}

fn read_json_object_bounded(path: &Path, limit: usize) -> JsonObjectRead {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return JsonObjectRead::Missing,
        Err(_) => return JsonObjectRead::Invalid,
        Ok(_) => {}
    }
    if !path.parent().is_some_and(trusted_dir) {
        return JsonObjectRead::Invalid;
    }
    let Ok(bytes) = read_regular_file_bounded_nofollow(path, limit) else {
        return JsonObjectRead::Invalid;
    };
    match serde_json::from_slice::<UniqueValue>(&bytes) {
        Ok(UniqueValue(Value::Object(map))) => JsonObjectRead::Present(map),
        _ => JsonObjectRead::Invalid,
    }
}

fn is_valid_plugin_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | ':'))
}

fn read_plugin_overrides(config_file: &Path) -> Option<BTreeMap<String, bool>> {
    let root = match read_json_object_bounded(config_file, MAX_PLUGIN_CONFIG_BYTES) {
        JsonObjectRead::Missing => return Some(BTreeMap::new()),
        JsonObjectRead::Invalid => return None,
        JsonObjectRead::Present(root) => root,
    };
    let mut overrides = BTreeMap::new();
    match root.get("plugins") {
        None => return Some(overrides),
        Some(Value::Object(plugins)) => {
            for (dir_name, entry) in plugins {
                match entry.as_object() {
                    None => {
                        overrides.insert(dir_name.clone(), false);
                    }
                    Some(obj) => match obj.get("enabled") {
                        None => {}
                        Some(Value::Bool(enabled)) => {
                            overrides.insert(dir_name.clone(), *enabled);
                        }
                        Some(_) => {
                            overrides.insert(dir_name.clone(), false);
                        }
                    },
                }
            }
        }
        Some(_) => return None,
    }
    Some(overrides)
}

fn read_plugin_manifest(
    plugin_dir: &Path,
    manifest_rels: &[&str],
) -> Option<serde_json::Map<String, Value>> {
    for rel in manifest_rels {
        match read_json_object_bounded(&plugin_dir.join(rel), MAX_PLUGIN_CONFIG_BYTES) {
            JsonObjectRead::Missing => continue,
            JsonObjectRead::Present(map) => return Some(map),
            JsonObjectRead::Invalid => return None,
        }
    }
    None
}

fn scan_installed_plugins(
    home: &Path,
    host: &HostDescriptor,
    found: &mut BTreeMap<String, DiscoveredRoute>,
) {
    let pair_dir = home.join(host.pair_plugin_rel);
    let Some(plugins_dir) = pair_dir.parent().filter(|dir| trusted_dir(dir)) else {
        return;
    };
    let Some(overrides) = read_plugin_overrides(&home.join(host.config_file_rel)) else {
        return;
    };
    let discovery = host.plugin_discovery;
    for (dir_name, plugin_dir) in sorted_dir_entries(plugins_dir) {
        if !trusted_dir(&plugin_dir) {
            continue;
        }
        let Some(manifest) = read_plugin_manifest(&plugin_dir, discovery.manifest_rels) else {
            continue;
        };
        let manifest_disabled = match manifest.get("disabled") {
            None => false,
            Some(Value::Bool(disabled)) => *disabled,
            Some(_) => continue,
        };
        let enabled = overrides
            .get(&dir_name)
            .copied()
            .unwrap_or(!manifest_disabled);
        if !enabled {
            continue;
        }
        let plugin_name = match manifest.get("name") {
            None if is_valid_plugin_name(&dir_name) => dir_name.as_str(),
            Some(Value::String(name)) if is_valid_plugin_name(name) => name.as_str(),
            _ => continue,
        };
        if (plugin_name == PAIR_NAME) != (plugin_dir == pair_dir) {
            continue;
        }
        scan_plugin_skills(&plugin_dir, plugin_name, discovery.source, found);
    }
}

fn trusted_dir(path: &Path) -> bool {
    foreman_ipc::open_trusted_dir_chain(path, Some(foreman_ipc::current_euid())).is_ok()
}

fn indexed_pair(home: &Path, host: &HostDescriptor, index_rel: &str) -> Option<PathBuf> {
    let discovery = host.plugin_discovery;
    let PluginInstallLocation::PathField(path_key) = discovery.install_location else {
        return None;
    };
    let (_, pair_id) = discovery.pair_identity;
    let JsonObjectRead::Present(settings) =
        read_json_object_bounded(&home.join(host.config_file_rel), MAX_LOCAL_FILE_BYTES)
    else {
        return None;
    };
    if settings.get("enabledPlugins")?.get(pair_id)?.as_bool() != Some(true) {
        return None;
    }
    let JsonObjectRead::Present(installed) =
        read_json_object_bounded(&home.join(index_rel), MAX_LOCAL_FILE_BYTES)
    else {
        return None;
    };
    let entries = installed.get("plugins")?.get(pair_id)?.as_array()?;
    let mut users = entries
        .iter()
        .filter(|v| v.get("scope").is_none_or(|s| s == "user"));
    let entry = users.next()?;
    let path = PathBuf::from(entry.get(path_key)?.as_str()?);
    let cache = home.join(host.pair_plugin_rel);
    if users.next().is_some() || path.parent() != Some(cache.as_path()) || !trusted_dir(&path) {
        return None;
    }
    Some(path)
}

fn cached_pair(home: &Path, host: &HostDescriptor) -> Option<PathBuf> {
    let config_file = home.join(host.config_file_rel);
    if !config_file.parent().is_some_and(trusted_dir) {
        return None;
    }
    let bytes = read_regular_file_bounded_nofollow(&config_file, MAX_LOCAL_FILE_BYTES).ok()?;
    if !codex_pair_enabled(std::str::from_utf8(&bytes).ok()?, PAIR_PLUGIN_ID)? {
        return None;
    }
    let cache = home.join(host.pair_plugin_rel);
    if !trusted_dir(&cache) {
        return None;
    }
    let mut entries = fs::read_dir(cache).ok()?;
    let plugin = entries.next()?.ok()?.path();
    if entries.next().is_some() || !trusted_dir(&plugin) {
        return None;
    }
    Some(plugin)
}

pub(super) fn scan_pair(
    home: &Path,
    host: &HostDescriptor,
    found: &mut BTreeMap<String, DiscoveredRoute>,
) {
    let discovery = host.plugin_discovery;
    let (plugin, has_commands) = match discovery.layout {
        PluginLayout::IndexedJson {
            installed_index_rel,
        } => (indexed_pair(home, host, installed_index_rel), true),
        PluginLayout::VersionedTomlCache => (cached_pair(home, host), false),
        PluginLayout::JsonDirectory => {
            scan_installed_plugins(home, host, found);
            return;
        }
    };
    let Some(dir) = plugin else {
        return;
    };
    let Some(manifest) = read_plugin_manifest(&dir, discovery.manifest_rels) else {
        return;
    };
    if manifest.get("name").and_then(Value::as_str) != Some(PAIR_NAME)
        || manifest.get("disabled").is_some_and(|v| v != false)
    {
        return;
    }
    scan_plugin_skills(&dir, PAIR_NAME, discovery.source, found);
    if has_commands {
        let commands = dir.join("commands");
        if !trusted_dir(&commands) {
            return;
        }
        for (file, path) in sorted_dir_entries(&commands) {
            if let Some(name) = file.strip_suffix(".md")
                && is_valid_plugin_name(name)
                && regular_file(&path)
            {
                record(
                    found,
                    format!("{PAIR_NAME}:{name}"),
                    discovery.source,
                    &commands,
                );
            }
        }
    }
}

fn scan_plugin_skills(
    plugin: &Path,
    name: &str,
    kind: &'static str,
    found: &mut BTreeMap<String, DiscoveredRoute>,
) {
    let skills = plugin.join("skills");
    if !trusted_dir(&skills) {
        return;
    }
    for (skill, dir) in sorted_dir_entries(&skills) {
        if is_valid_plugin_name(&skill) && trusted_dir(&dir) && regular_file(&dir.join("SKILL.md"))
        {
            record(found, format!("{name}:{skill}"), kind, &dir);
        }
    }
}
