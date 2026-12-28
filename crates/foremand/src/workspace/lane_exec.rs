use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use foreman_ipc::{TrustedFilePolicy, read_trusted_bytes};
use foreman_protocol::ALLOWED_AI_CREDENTIAL_ENV;
use foreman_runtime::seatbelt::provision_cache_account;
use nix::sys::stat::{Mode, umask};
use nix::unistd;
use serde::de::{Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};

use crate::error::{ForemandError, ForemandResult};

use super::paths::{clean_abs_utf8, ws_err};
use super::runner::foremand_exe;

const MODEL_ENV_REL_PATH: &str = ".config/foreman-lanes/model-env.json";

/// Rules for the lane account's model credential file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialMode {
    /// The account may use a stored login, so the file and each key may be absent.
    #[default]
    Optional,
    /// Every key must be set, and the file must hold no primary account credential.
    Required,
}

impl CredentialMode {
    pub(super) fn parse(raw: &str) -> ForemandResult<Self> {
        match raw {
            "optional" => Ok(Self::Optional),
            "required" => Ok(Self::Required),
            _ => Err(ws_err("invalid credential mode")),
        }
    }
}

/// Runs under the lane identity. Provisions configured caches, loads the model credentials
/// requested as `KEY=VARIABLE` mappings, then replaces this process with `command`. Only one mode
/// may request credentials. `provider_keys_only` applies the key rules of
/// [`CredentialMode::Required`] to a credential file that exists, without requesting a key.
#[doc(hidden)]
pub fn exec_lane_harness(
    home: Option<&Path>,
    cache_dir: Option<&Path>,
    requests: [(CredentialMode, &[String]); 2],
    provider_keys_only: bool,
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
        let mut requested = requests.into_iter().filter(|(_, pairs)| !pairs.is_empty());
        let (mode, credentials) = requested.next().unwrap_or_default();
        if requested.next().is_some() {
            return Err(ws_err(
                "optional and required credentials cannot be combined",
            ));
        }
        if home.is_none() && (provider_keys_only || !credentials.is_empty()) {
            return Err(ws_err("model credentials need the lane home"));
        }
        if let Some(home) = home {
            clean_abs_utf8(home)?;
            let pairs = credentials
                .iter()
                .map(|pair| {
                    pair.split_once('=')
                        .filter(|(key, var)| is_env_name(key) && is_env_name(var))
                        .ok_or_else(|| ws_err("invalid credential mapping; expected KEY=VARIABLE"))
                })
                .collect::<ForemandResult<Vec<_>>>()?;
            if provider_keys_only {
                check_provider_key_file(home, uid)?;
            }
            let keys: Vec<&str> = pairs.iter().map(|(key, _)| *key).collect();
            let found = read_model_env(home, uid, mode, &keys)?;
            for (key, var) in pairs {
                if let Some(value) = found.get(key) {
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
    name.starts_with(|c: char| c.is_ascii_uppercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

pub(crate) struct LaneCredentials<'a> {
    pub(crate) home: &'a Path,
    pub(crate) mode: CredentialMode,
    pub(crate) mappings: &'a [(&'a str, &'a str)],
}

/// Starts a lane command through [`exec_lane_harness`] to prepare caches or load credentials.
pub(crate) fn lane_exec_command(
    credentials: Option<LaneCredentials<'_>>,
    cache_dir: Option<&Path>,
    program: &Path,
    args: Vec<String>,
) -> ForemandResult<(PathBuf, Vec<String>)> {
    let program = program
        .to_str()
        .ok_or_else(|| ws_err(format!("non-UTF-8 harness path {}", program.display())))?;
    let mut argv = vec!["lane-exec".to_owned()];
    if let Some(LaneCredentials {
        home,
        mode,
        mappings,
    }) = credentials
    {
        argv.extend(["--home".to_owned(), clean_abs_utf8(home)?.to_owned()]);
        let flag = match mode {
            CredentialMode::Optional => "--credential",
            CredentialMode::Required => "--required-credential",
        };
        for (key, var) in mappings {
            argv.extend([flag.to_owned(), format!("{key}={var}")]);
        }
    }
    if let Some(dir) = cache_dir {
        argv.extend(["--cache-dir".to_owned(), clean_abs_utf8(dir)?.to_owned()]);
    }
    argv.extend(["--".to_owned(), program.to_owned()]);
    argv.extend(args);
    Ok((foremand_exe()?, argv))
}

struct ModelEnvFile {
    values: BTreeMap<String, serde_json::Value>,
    has_duplicate_keys: bool,
}

impl<'de> Deserialize<'de> for ModelEnvFile {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FileVisitor;
        impl<'de> Visitor<'de> for FileVisitor {
            type Value = ModelEnvFile;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object of credentials")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut values = BTreeMap::new();
                let mut has_duplicate_keys = false;
                while let Some((key, value)) = map.next_entry()? {
                    has_duplicate_keys |= values.insert(key, value).is_some();
                }
                Ok(ModelEnvFile {
                    values,
                    has_duplicate_keys,
                })
            }
        }
        deserializer.deserialize_map(FileVisitor)
    }
}

impl ModelEnvFile {
    fn read(home: &Path, owner_uid: u32, optional: bool) -> ForemandResult<Option<Self>> {
        let policy = TrustedFilePolicy::private_secret(owner_uid).optional(optional);
        read_trusted_bytes(&home.join(MODEL_ENV_REL_PATH), &policy)
            .map_err(|err| refused(home, err.to_string()))?
            .map(|bytes| {
                serde_json::from_slice(&bytes).map_err(|_| refused(home, "not a JSON object"))
            })
            .transpose()
    }

    /// Refuses a repeated key and any credential that belongs to a primary account.
    fn check_provider_keys(&self, home: &Path) -> ForemandResult<()> {
        if self.has_duplicate_keys {
            return Err(refused(home, "repeats a key"));
        }
        match ALLOWED_AI_CREDENTIAL_ENV
            .iter()
            .find(|name| self.values.keys().any(|key| key.eq_ignore_ascii_case(name)))
        {
            Some(name) => Err(refused(
                home,
                format!("must not set {name}, which belongs to a primary account"),
            )),
            None => Ok(()),
        }
    }
}

fn refused(home: &Path, reason: impl fmt::Display) -> ForemandError {
    ws_err(format!(
        "model credential file {}: {reason}",
        home.join(MODEL_ENV_REL_PATH).display()
    ))
}

fn check_provider_key_file(home: &Path, owner_uid: u32) -> ForemandResult<()> {
    ModelEnvFile::read(home, owner_uid, true)?.map_or(Ok(()), |file| file.check_provider_keys(home))
}

/// Returns the `keys` that the lane account's model credential file sets, under the rules of
/// `mode`. Errors name the file and key, never a value.
pub(super) fn read_model_env(
    home: &Path,
    owner_uid: u32,
    mode: CredentialMode,
    keys: &[&str],
) -> ForemandResult<BTreeMap<String, String>> {
    let required = mode == CredentialMode::Required;
    if required && keys.is_empty() {
        return Err(refused(home, "no required key was requested"));
    }
    if !keys.iter().all(|key| is_env_name(key)) {
        return Err(refused(home, "a requested key is not a variable name"));
    }
    let Some(file) = ModelEnvFile::read(home, owner_uid, !required)? else {
        return Ok(BTreeMap::new());
    };
    if required {
        file.check_provider_keys(home)?;
    }
    let mut found = BTreeMap::new();
    for &name in keys {
        match file.values.get(name) {
            None if required => return Err(refused(home, format!("{name} is required"))),
            None => {}
            Some(serde_json::Value::String(value))
                if !value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic()) =>
            {
                found.insert(name.to_owned(), value.clone());
            }
            Some(_) => {
                return Err(refused(home, format!("{name} must be one non-empty token")));
            }
        }
    }
    Ok(found)
}
