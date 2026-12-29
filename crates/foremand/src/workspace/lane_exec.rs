use std::collections::BTreeMap;
#[cfg(target_os = "macos")]
use std::ffi::CString;
use std::ffi::OsString;
use std::fmt;
#[cfg(target_os = "macos")]
use std::io;
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use foreman_ipc::{TrustedFilePolicy, read_trusted_bytes};
use foreman_protocol::ALLOWED_AI_CREDENTIAL_ENV;
use foreman_runtime::seatbelt::{
    SEATBELT_ACTIVE_ENV, apply_lane_shell_env, provision_cache_account,
};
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
/// requested as `KEY=VARIABLE` mappings, then replaces this process with `command`. On macOS,
/// execs via `posix_spawnp(POSIX_SPAWN_SETEXEC)` with `responsibility_spawnattrs_setdisclaim` so
/// the lane does not inherit `foremand`'s TCC responsible-process identity. Only one mode may
/// request credentials. `provider_keys_only` applies the key rules of
/// [`CredentialMode::Required`] to a credential file that exists, without requesting a key.
#[doc(hidden)]
pub fn exec_lane_harness(
    home: Option<&Path>,
    cache_dir: Option<&Path>,
    requests: [(CredentialMode, &[String]); 2],
    provider_keys_only: bool,
    command: &[String],
) -> ForemandError {
    let prepare = || {
        let [program, args @ ..] = command else {
            return Err(ws_err("missing harness command"));
        };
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
        let mut extra_env = Vec::new();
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
                    extra_env.push((var.to_owned(), value.clone()));
                }
            }
        }
        if let Some(dir) = cache_dir {
            provision_cache_account(dir, uid)?;
        }
        Ok((program.as_str(), args, extra_env))
    };
    match prepare() {
        Ok((program, args, extra_env)) => {
            umask(Mode::S_IWGRP | Mode::S_IWOTH);
            exec_prepared_command(program, args, lane_env(extra_env))
        }
        Err(err) => err,
    }
}

/// Merges the mapped credentials into the inherited environment, then applies the lane's shell
/// policy. The launch marks a fenced lane, and the kernel must confirm that this process, which
/// `sandbox-exec` started, is sandboxed. A direct caller cannot forge that.
fn lane_env(extra_env: Vec<(String, String)>) -> BTreeMap<OsString, OsString> {
    let write_fenced =
        std::env::var_os(SEATBELT_ACTIVE_ENV).is_some_and(|value| value == "1") && is_sandboxed();
    let mut env: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    env.extend(
        extra_env
            .into_iter()
            .map(|(var, value)| (var.into(), value.into())),
    );
    apply_lane_shell_env(&mut env, write_fenced);
    env
}

#[cfg(not(target_os = "macos"))]
fn is_sandboxed() -> bool {
    false
}

#[cfg(target_os = "macos")]
fn is_sandboxed() -> bool {
    unsafe extern "C" {
        fn sandbox_check(
            pid: libc::pid_t,
            op: *const libc::c_char,
            filter: libc::c_int,
            ...
        ) -> libc::c_int;
    }
    // SAFETY: A null operation with filter 0 reads no variadic argument. libSystem then reports
    // only whether the pid is sandboxed.
    unsafe { sandbox_check(libc::getpid(), std::ptr::null(), 0) == 1 }
}

#[cfg(not(target_os = "macos"))]
fn exec_prepared_command(
    program: &str,
    args: &[String],
    env: BTreeMap<OsString, OsString>,
) -> ForemandError {
    use std::os::unix::process::CommandExt;

    let mut cmd = std::process::Command::new(program);
    cmd.args(args).env_clear().envs(env);
    cmd.exec().into()
}

#[cfg(target_os = "macos")]
fn build_c_env(env: BTreeMap<OsString, OsString>) -> Result<Vec<CString>, ForemandError> {
    let mut storage = Vec::with_capacity(env.len());
    for (key, value) in env {
        let mut entry = Vec::with_capacity(key.len() + 1 + value.len());
        entry.extend_from_slice(key.as_bytes());
        entry.push(b'=');
        entry.extend_from_slice(value.as_bytes());
        let env_c = CString::new(entry)
            .map_err(|_| ForemandError::Io(io::Error::from_raw_os_error(libc::EINVAL)))?;
        storage.push(env_c);
    }
    Ok(storage)
}

#[cfg(target_os = "macos")]
struct SpawnAttr(libc::posix_spawnattr_t);

#[cfg(target_os = "macos")]
impl Drop for SpawnAttr {
    fn drop(&mut self) {
        // SAFETY: `self.0` was successfully initialized by `posix_spawnattr_init`.
        unsafe {
            libc::posix_spawnattr_destroy(&mut self.0);
        }
    }
}

#[cfg(target_os = "macos")]
impl SpawnAttr {
    fn for_disclaimed_exec() -> io::Result<Self> {
        // macOS `<sys/spawn.h>` flag that replaces the current process in-place while applying
        // `posix_spawnattr_t` attributes (including TCC responsibility disclaim).
        const POSIX_SPAWN_SETEXEC: libc::c_short = 0x0040;
        type SetDisclaimFn =
            unsafe extern "C" fn(*mut libc::posix_spawnattr_t, libc::c_int) -> libc::c_int;

        let mut raw_attr: libc::posix_spawnattr_t = std::ptr::null_mut();
        // SAFETY: `raw_attr` is a valid out-pointer for `posix_spawnattr_init`.
        let init_rc = unsafe { libc::posix_spawnattr_init(&mut raw_attr) };
        if init_rc != 0 {
            return Err(io::Error::from_raw_os_error(init_rc));
        }
        let mut attr = Self(raw_attr);

        // Rust sets SIGPIPE to SIG_IGN at startup; match `std::process::Command` by restoring
        // SIG_DFL on exec so downstream pipe closures terminate child commands normally.
        let mut sigdefault = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
        // SAFETY: `sigdefault` is a valid out-pointer for `sigemptyset` and `sigaddset`.
        let sig_rc = unsafe {
            if libc::sigemptyset(sigdefault.as_mut_ptr()) != 0
                || libc::sigaddset(sigdefault.as_mut_ptr(), libc::SIGPIPE) != 0
            {
                return Err(io::Error::last_os_error());
            }
            libc::posix_spawnattr_setsigdefault(&mut attr.0, sigdefault.as_ptr())
        };
        if sig_rc != 0 {
            return Err(io::Error::from_raw_os_error(sig_rc));
        }

        // SAFETY: `attr.0` is initialized; both flags are valid macOS `posix_spawnattr_setflags` bits.
        let flags_rc = unsafe {
            libc::posix_spawnattr_setflags(
                &mut attr.0,
                POSIX_SPAWN_SETEXEC | libc::POSIX_SPAWN_SETSIGDEF as libc::c_short,
            )
        };
        if flags_rc != 0 {
            return Err(io::Error::from_raw_os_error(flags_rc));
        }

        // Resolve private libSystem SPI dynamically so linking does not depend on SDK `.tbd` stubs.
        // SAFETY: `RTLD_DEFAULT` and a NUL-terminated symbol name are valid inputs to `dlsym`.
        let sym = unsafe {
            libc::dlsym(
                libc::RTLD_DEFAULT,
                c"responsibility_spawnattrs_setdisclaim".as_ptr(),
            )
        };
        if !sym.is_null() {
            // SAFETY: `responsibility_spawnattrs_setdisclaim` takes `(*mut posix_spawnattr_t, c_int) -> c_int`.
            let setdisclaim: SetDisclaimFn =
                unsafe { std::mem::transmute::<*mut libc::c_void, SetDisclaimFn>(sym) };
            // SAFETY: `attr.0` is an initialized `posix_spawnattr_t`.
            let disclaim_rc = unsafe { setdisclaim(&mut attr.0, 1) };
            if disclaim_rc != 0 {
                return Err(io::Error::from_raw_os_error(disclaim_rc));
            }
        }
        Ok(attr)
    }
}

#[cfg(target_os = "macos")]
fn exec_prepared_command(
    program: &str,
    args: &[String],
    env: BTreeMap<OsString, OsString>,
) -> ForemandError {
    let einval = || ForemandError::Io(io::Error::from_raw_os_error(libc::EINVAL));
    let Ok(program_c) = CString::new(program.as_bytes()) else {
        return einval();
    };
    let mut argv_storage = Vec::with_capacity(args.len() + 1);
    argv_storage.push(program_c.clone());
    for arg in args {
        let Ok(arg_c) = CString::new(arg.as_bytes()) else {
            return einval();
        };
        argv_storage.push(arg_c);
    }
    let envp_storage = match build_c_env(env) {
        Ok(env) => env,
        Err(err) => return err,
    };
    let mut argv: Vec<*mut libc::c_char> = argv_storage
        .iter()
        .map(|s| s.as_ptr().cast_mut())
        .chain(std::iter::once(std::ptr::null_mut()))
        .collect();
    let mut envp: Vec<*mut libc::c_char> = envp_storage
        .iter()
        .map(|s| s.as_ptr().cast_mut())
        .chain(std::iter::once(std::ptr::null_mut()))
        .collect();

    let attr = match SpawnAttr::for_disclaimed_exec() {
        Ok(attr) => attr,
        Err(err) => return err.into(),
    };

    // SAFETY: `program_c`, `argv`, and `envp` are NUL-terminated and live across `posix_spawnp`;
    // POSIX specifies `argv`/`envp` as `*const *mut c_char` but does not mutate their contents.
    let spawn_rc = unsafe {
        libc::posix_spawnp(
            std::ptr::null_mut(),
            program_c.as_ptr(),
            std::ptr::null(),
            &attr.0,
            argv.as_mut_ptr(),
            envp.as_mut_ptr(),
        )
    };
    io::Error::from_raw_os_error(spawn_rc).into()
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
