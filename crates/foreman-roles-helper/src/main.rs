#![forbid(unsafe_code)]

mod source_digest;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process;

use chrono::{DateTime, SecondsFormat, Utc};
use foreman_host_config::roles::{
    MAX_ROLES_FILE_BYTES, ROLES_FILE_PATH, ROLES_FILE_VERSION, RoleEntry, RoleReply, RoleRequest,
    RolesError, RolesFile, decode_json, read_roles, validate_role_choice,
};
use foreman_ipc::config::replace_regular_file_at;
use foreman_ipc::{current_euid, open_trusted_dir_chain};
use foreman_protocol::{EXIT_OK, EXIT_USAGE_OR_ERROR};

const MAX_REQUEST_BYTES: u64 = 4096;

fn main() {
    if asks_for_source_digest(std::env::args_os().skip(1)) {
        println!("{}", source_digest::SOURCE_DIGEST);
        process::exit(EXIT_OK);
    }
    let result = if current_euid() != 0 {
        Err("the roles helper must run as root".to_owned())
    } else if std::env::args_os().nth(1).is_some() {
        Err("the roles helper takes no arguments".to_owned())
    } else {
        read_request().and_then(|input| set_role(Path::new(ROLES_FILE_PATH), 0, Utc::now(), &input))
    };
    let (reply, code) = match result {
        Ok(reply) => (reply, EXIT_OK),
        Err(error) => (RoleReply::Refused { error }, EXIT_USAGE_OR_ERROR),
    };
    let mut stdout = io::stdout().lock();
    if serde_json::to_writer(&mut stdout, &reply).is_ok() {
        let _ = writeln!(stdout);
    }
    process::exit(code);
}

fn asks_for_source_digest(args: impl IntoIterator<Item = OsString>) -> bool {
    args.into_iter().eq(["--source-digest"])
}

fn read_request() -> Result<Vec<u8>, String> {
    let mut input = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_REQUEST_BYTES + 1)
        .read_to_end(&mut input)
        .map_err(|err| format!("cannot read the request: {err}"))?;
    if input.len() as u64 > MAX_REQUEST_BYTES {
        return Err(format!("the request exceeds {MAX_REQUEST_BYTES} bytes"));
    }
    Ok(input)
}

/// Validates `input`, then replaces `path` with the updated file while holding an exclusive
/// lock on its directory. Every refusal or error leaves the previous file unchanged.
fn set_role(
    path: &Path,
    owner_uid: u32,
    now: DateTime<Utc>,
    input: &[u8],
) -> Result<RoleReply, String> {
    let request: RoleRequest =
        decode_json(input).map_err(|err| format!("invalid request: {err}"))?;
    let harness = validate_role_choice(request.role, &request.model, request.effort.as_deref())
        .map_err(|err| err.to_string())?;
    let (Some(dir), Some(leaf)) = (path.parent(), path.file_name()) else {
        return Err(format!("invalid roles file path {}", path.display()));
    };
    let directory =
        File::from(open_trusted_dir_chain(dir, Some(owner_uid)).map_err(|err| err.to_string())?);
    directory
        .lock()
        .map_err(|err| format!("cannot lock {}: {err}", dir.display()))?;
    let mut file = match read_roles(path, owner_uid) {
        Ok(file) => file,
        Err(RolesError::Missing { .. }) => RolesFile {
            version: ROLES_FILE_VERSION,
            revision: 0,
            updated_at: String::new(),
            roles: BTreeMap::new(),
            path: path.to_owned(),
        },
        Err(err) => return Err(err.to_string()),
    };
    file.revision = file
        .revision
        .checked_add(1)
        .ok_or("the roles file revision overflowed")?;
    file.updated_at = now.to_rfc3339_opts(SecondsFormat::Secs, true);
    file.set_entry(
        request.role,
        harness,
        RoleEntry {
            model: request.model,
            effort: request.effort,
        },
    );
    let mut bytes = serde_json::to_vec_pretty(&file).map_err(|err| err.to_string())?;
    bytes.push(b'\n');
    if bytes.len() > MAX_ROLES_FILE_BYTES {
        return Err(format!(
            "the new roles file would exceed {MAX_ROLES_FILE_BYTES} bytes"
        ));
    }
    replace_regular_file_at(&directory, leaf, &bytes, 0o644)
        .map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    let _ = directory.sync_all();
    Ok(RoleReply::Written {
        revision: file.revision,
        updated_at: file.updated_at,
    })
}

#[cfg(test)]
mod tests;
