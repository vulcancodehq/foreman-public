use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use foreman_ipc::{TrustedFilePolicy, read_trusted_bytes};
use foreman_runtime::seatbelt::provision_cache_account;
use nix::sys::stat::{Mode, umask};
use nix::unistd;

use crate::error::{ForemandError, ForemandResult};
use crate::harness::OPENROUTER_KEY_ENV;

use super::paths::{clean_abs_utf8, ws_err};
use super::runner::foremand_exe;

const MODEL_ENV_REL_PATH: &str = ".config/foreman-lanes/model-env.json";

/// Runs under the lane identity. Provisions configured caches, loads any requested model
/// credentials as `KEY=VARIABLE` mappings, then replaces this process with `command`.
#[doc(hidden)]
pub fn exec_lane_harness(
    home: Option<&Path>,
    cache_dir: Option<&Path>,
    credentials: &[String],
    command: &[String],
) -> ForemandError {
    use std::os::unix::process::CommandExt;
    let prepare = || {
        let [program, args @ ..] = command else {
            return Err(ws_err("missing harness command"));
        };
        let mut cmd = std::process::Command::new(program);
        cmd.args(args);
        let uid = unistd::geteuid().as_raw();
        if let Some(home) = home {
            clean_abs_utf8(home)?;
            let pairs = credentials
                .iter()
                .map(|pair| {
                    pair.split_once('=')
                        .filter(|(key, var)| is_env_name(key) && is_env_name(var))
                        .ok_or_else(|| ws_err(format!("invalid credential mapping {pair:?}")))
                })
                .collect::<ForemandResult<Vec<_>>>()?;
            let keys: Vec<&str> = pairs.iter().map(|(key, _)| *key).collect();
            let mut found = read_model_env(home, uid, &keys)?;
            for (key, var) in pairs {
                if let Some(value) = found.remove(key) {
                    cmd.env(var, value);
                }
            }
        }
        if let Some(dir) = cache_dir {
            provision_cache_account(dir, uid)?;
        }
        Ok(cmd)
    };
    match prepare() {
        Ok(mut cmd) => {
            umask(Mode::S_IWGRP | Mode::S_IWOTH);
            cmd.exec().into()
        }
        Err(err) => err,
    }
}

fn is_env_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// Starts a lane command through [`exec_lane_harness`] to prepare caches or load credentials.
pub(crate) fn lane_exec_command(
    home: Option<&Path>,
    cache_dir: Option<&Path>,
    credentials: &[(&str, &str)],
    program: &Path,
    args: Vec<String>,
) -> ForemandResult<(PathBuf, Vec<String>)> {
    let program = program
        .to_str()
        .ok_or_else(|| ws_err(format!("non-UTF-8 harness path {}", program.display())))?;
    let mut argv = vec!["lane-exec".to_owned()];
    if let Some(home) = home {
        argv.extend(["--home".to_owned(), clean_abs_utf8(home)?.to_owned()]);
        for (key, var) in credentials {
            argv.extend(["--credential".to_owned(), format!("{key}={var}")]);
        }
    }
    if let Some(dir) = cache_dir {
        argv.extend(["--cache-dir".to_owned(), clean_abs_utf8(dir)?.to_owned()]);
    }
    argv.extend(["--".to_owned(), program.to_owned()]);
    argv.extend(args);
    Ok((foremand_exe()?, argv))
}

/// Returns the `keys` that the lane account's model credential file sets. A missing file sets
/// none, except on a routed account, whose file must set only its route key. Errors name the file
/// and key, never a value.
pub(super) fn read_model_env(
    home: &Path,
    owner_uid: u32,
    keys: &[&str],
) -> ForemandResult<BTreeMap<String, String>> {
    let path = home.join(MODEL_ENV_REL_PATH);
    let refuse = |reason: String| {
        ws_err(format!(
            "model credential file {}: {reason}",
            path.display()
        ))
    };
    let routed = keys.contains(&OPENROUTER_KEY_ENV);
    let policy = TrustedFilePolicy::private_secret(owner_uid).optional(!routed);
    let Some(bytes) = read_trusted_bytes(&path, &policy).map_err(|err| refuse(err.to_string()))?
    else {
        return Ok(BTreeMap::new());
    };
    let Ok(serde_json::Value::Object(values)) = serde_json::from_slice(&bytes) else {
        return Err(refuse("not a JSON object".into()));
    };
    if routed && (values.len() != 1 || !values.contains_key(OPENROUTER_KEY_ENV)) {
        return Err(refuse(format!("must set only {OPENROUTER_KEY_ENV}")));
    }
    let mut found = BTreeMap::new();
    for &name in keys {
        match values.get(name) {
            None => {}
            Some(serde_json::Value::String(value))
                if !value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic()) =>
            {
                found.insert(name.to_owned(), value.clone());
            }
            Some(_) => {
                return Err(refuse(format!("{name} must be one non-empty token")));
            }
        }
    }
    Ok(found)
}
