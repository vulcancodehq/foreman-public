use std::fs::{self, Permissions};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt, symlink};
use std::thread;

use foreman_host_config::roles::Role;
use foreman_protocol::HarnessKind;
use nix::sys::stat::Mode;
use nix::unistd::mkfifo;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;

fn private_tmp() -> TempDir {
    tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn at(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap()
}

fn run(path: &Path, now: DateTime<Utc>, input: &[u8]) -> Result<RoleReply, String> {
    let providers = path.with_file_name("providers.json");
    run_with_paths(path, &providers, current_euid(), now, input)
}

fn set(path: &Path, mut request: Value) -> Result<RoleReply, String> {
    if let Some(request) = request.as_object_mut() {
        request.entry("action").or_insert_with(|| json!("set"));
    }
    send(path, request)
}

fn send(path: &Path, request: Value) -> Result<RoleReply, String> {
    run(path, at(0), request.to_string().as_bytes())
}

fn dir_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn set_updates_refinement_roles_by_harness_with_mode_0644_and_new_revisions() {
    let tmp = private_tmp();
    let path = tmp.path().join("roles.json");
    let first = run(
        &path,
        at(1_800_000_000),
        br#"{"action":"set","role":"reviewer","model":"gpt-6.1-sol","effort":"high"}"#,
    );
    assert_eq!(
        first,
        Ok(RoleReply::Written {
            revision: 1,
            updated_at: "2027-01-15T08:00:00Z".into(),
        })
    );
    let meta = fs::metadata(&path).unwrap();
    assert_eq!(meta.mode() & 0o7777, 0o644);
    assert_eq!(meta.uid(), current_euid());

    set(&path, json!({"role": "qa", "model": "sonnet"})).unwrap();
    set(
        &path,
        json!({"role": "reviewer", "model": "opus", "effort": "xhigh"}),
    )
    .unwrap();
    for (role, model, effort) in [
        ("drafter", "gemini-4-carbon", "medium"),
        ("verifier", "gpt-6.1-sol", "ultra"),
        ("drafter", "opus", "high"),
        ("drafter", "gpt-6.2-sol", "ultra"),
        ("drafter", "sonnet", "medium"),
    ] {
        set(
            &path,
            json!({"role": role, "model": model, "effort": effort}),
        )
        .unwrap();
    }
    let file = read_roles(&path, current_euid()).unwrap();
    assert_eq!(file.revision, 8);
    assert_eq!(file.choice(Role::Reviewer).unwrap().model, "opus");
    assert_eq!(file.choice(Role::Qa).unwrap().effort, None);
    assert_eq!(file.roles.len(), 4);
    let written = serde_json::to_value(&file).unwrap();
    assert_eq!(
        written["roles"]["drafter"],
        json!({
            "agy": {"model": "gemini-4-carbon", "effort": "medium"},
            "claude": {"model": "sonnet", "effort": "medium"},
            "codex": {"model": "gpt-6.2-sol", "effort": "ultra"},
        })
    );
    assert_eq!(
        written["roles"]["verifier"],
        json!({"codex": {"model": "gpt-6.1-sol", "effort": "ultra"}})
    );
    assert!(file.choice(Role::Implementer).is_err());
    assert_eq!(dir_names(tmp.path()), ["roles.json"]);
}

#[test]
fn set_migrates_legacy_roles_with_known_models_to_per_harness_entries() {
    let tmp = private_tmp();
    let path = tmp.path().join("roles.json");
    let legacy = json!({
        "version": 1, "revision": 1, "updated_at": "1970-01-01T00:00:00Z",
        "roles": {
            "implementer": {"model": "sonnet", "effort": "low"},
            "drafter": {"model": "opus", "effort": "high"},
            "verifier": {"model": "retired-model"},
        },
    });
    fs::write(&path, legacy.to_string()).unwrap();

    for role in ["implementer", "drafter", "verifier"] {
        set(
            &path,
            json!({"role": role, "model": "gpt-6.1-sol", "effort": "high"}),
        )
        .unwrap();
    }
    let written: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        written["roles"],
        json!({
            "implementer": {
                "claude": {"model": "sonnet", "effort": "low"},
                "codex": {"model": "gpt-6.1-sol", "effort": "high"},
            },
            "drafter": {
                "claude": {"model": "opus", "effort": "high"},
                "codex": {"model": "gpt-6.1-sol", "effort": "high"},
            },
            "verifier": {"codex": {"model": "gpt-6.1-sol", "effort": "high"}},
        })
    );
}

#[test]
fn refused_writes_leave_the_previous_file_unchanged() {
    let tmp = private_tmp();
    let path = tmp.path().join("roles.json");
    set(&path, json!({"role": "qa", "model": "sonnet"})).unwrap();
    let before = fs::read(&path).unwrap();
    for request in [
        json!({"role": "qa", "model": "sonnet", "path": "/tmp/roles.json"}),
        json!({"role": "drafter", "model": "haiku", "harness": "codex"}),
        json!({"role": "lead", "model": "opus", "effort": "high"}),
        json!({"role": "implementer", "model": "claude-opus-4-6", "effort": "high"}),
        json!({"role": "implementer", "model": "opus"}),
        json!({"role": "reviewer", "model": "opus", "effort": "max"}),
        json!({"role": "qa", "model": "gemini-4-neon"}),
        json!({"role": "drafter", "model": "unknown"}),
        json!({"role": "drafter", "model": "claude-fable-5-2", "effort": "high"}),
        json!({"role": "verifier", "model": "gemini-4-carbon", "effort": "xhigh"}),
        json!(["reviewer", "opus", "high"]),
    ] {
        assert!(set(&path, request.clone()).is_err(), "{request}");
        assert_eq!(fs::read(&path).unwrap(), before, "{request}");
    }
    assert!(run(&path, at(0), b"not json").is_err());

    let valid = json!({"role": "implementer", "model": "opus", "effort": "high"});
    for existing in [
        r#"{"version":2,"revision":1,"updated_at":"","roles":{}}"#,
        "{",
        r#"[1,7,"2026-12-17T10:00:00Z",{"qa":["sonnet",null]}]"#,
        r#"{"version":1,"revision":7,"updated_at":"2026-12-17T10:00:00Z","roles":{"qa":["sonnet",null],"qa":{"model":"opus"}}}"#,
    ] {
        fs::write(&path, existing).unwrap();
        assert!(set(&path, valid.clone()).is_err(), "{existing}");
        assert_eq!(fs::read_to_string(&path).unwrap(), existing);
    }

    let near_limit = json!({
        "version": 1,
        "revision": 1,
        "updated_at": "2026-12-17T10:00:00Z",
        "roles": {"reviewer": {"model": "x".repeat(262_000), "effort": "high"}},
    })
    .to_string();
    fs::write(&path, &near_limit).unwrap();
    read_roles(&path, current_euid()).unwrap();
    assert!(set(&path, valid.clone()).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), near_limit);
    set(
        &path,
        json!({"role": "reviewer", "model": "opus", "effort": "high"}),
    )
    .unwrap();

    fs::remove_file(&path).unwrap();
    let elsewhere = tmp.path().join("elsewhere.json");
    fs::write(&elsewhere, &before).unwrap();
    symlink(&elsewhere, &path).unwrap();
    assert!(set(&path, valid.clone()).is_err());
    assert_eq!(fs::read_link(&path).unwrap(), elsewhere);
    assert_eq!(fs::read(&elsewhere).unwrap(), before);
    assert_eq!(dir_names(tmp.path()), ["elsewhere.json", "roles.json"]);

    fs::remove_file(&path).unwrap();
    mkfifo(&path, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    assert!(set(&path, valid.clone()).is_err());
    assert!(fs::symlink_metadata(&path).unwrap().file_type().is_fifo());
    assert_eq!(dir_names(tmp.path()), ["elsewhere.json", "roles.json"]);

    let missing_dir = tmp.path().join("absent/roles.json");
    assert!(set(&missing_dir, valid).is_err());
    assert!(!tmp.path().join("absent").exists());
}

#[test]
fn provider_routes_are_set_and_unset_beside_native_entries() {
    let tmp = private_tmp();
    let path = tmp.path().join("roles.json");
    let roles = || {
        let file: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        file["roles"].clone()
    };
    let legacy = json!({
        "version": 1, "revision": 1, "updated_at": "",
        "roles": {"implementer": {"model": "opus", "effort": "high"}},
    });
    fs::write(&path, legacy.to_string()).unwrap();
    let native = json!({"model": "opus", "effort": "high"});
    let router = json!({"provider": "openrouter", "model": "@preset/deepseek-only"});
    let set_route = |route: &str, entry: &Value| json!({"action": "set_route", "role": "implementer", "route": route, "entry": entry});
    let unset =
        |route: &str| json!({"action": "unset_route", "role": "implementer", "route": route});

    send(&path, set_route("open-weights", &router)).unwrap();
    assert_eq!(
        roles(),
        json!({"implementer": {"claude": native, "open-weights": router}})
    );

    let providers = tmp.path().join("providers.json");
    let gateway = r#"{"version":1,"providers":{"gateway":{"base_url":"https://gateway.test","credential_key":"GATEWAY_KEY"}}}"#;
    fs::write(&providers, gateway).unwrap();
    let glm = json!({
        "provider": "gateway", "model": "glm-5", "effort": "high",
        "context_window_tokens": 200_000, "auto_compact_window_tokens": 150_000,
        "max_output_tokens": 64_000,
    });
    send(&path, set_route("glm", &glm)).unwrap();
    set(
        &path,
        json!({"role": "implementer", "model": "gpt-6.1-sol", "effort": "high"}),
    )
    .unwrap();
    send(&path, unset("open-weights")).unwrap();
    assert_eq!(
        roles(),
        json!({"implementer": {
            "claude": native,
            "codex": {"model": "gpt-6.1-sol", "effort": "high"},
            "glm": glm,
        }})
    );

    let before = fs::read(&path).unwrap();
    let mut on_qa = set_route("glm", &glm);
    on_qa["role"] = json!("qa");
    let mut unset_qa = unset("glm");
    unset_qa["role"] = json!("qa");
    let mut unset_model = unset("glm");
    unset_model["model"] = json!("glm-5");
    let with = |field: &str, value: Value| {
        let mut entry = glm.clone();
        entry[field] = value;
        set_route("glm", &entry)
    };
    for request in [
        on_qa,
        unset_qa,
        unset_model,
        unset("open-weights"),
        unset("claude"),
        set_route("primary", &glm),
        set_route("Glm", &glm),
        set_route("glm", &json!(["gateway", "glm-5"])),
        with("provider", json!("unknown")),
        with("provider", json!("GATEWAY")),
        with("model", json!("bad..model")),
        with("effort", json!("ultra")),
        with("max_output_tokens", json!(128_001)),
        with("base_url", json!("https://other.test")),
        json!({"role": "qa", "model": "sonnet"}),
    ] {
        assert!(send(&path, request.clone()).is_err(), "{request}");
        assert_eq!(fs::read(&path).unwrap(), before, "{request}");
    }
    for (body, mode) in [("{", 0o644), (gateway, 0o666)] {
        fs::write(&providers, body).unwrap();
        fs::set_permissions(&providers, Permissions::from_mode(mode)).unwrap();
        for entry in [&glm, &router] {
            assert!(
                send(&path, set_route("glm", entry)).is_err(),
                "{body} {entry}"
            );
        }
        assert_eq!(fs::read(&path).unwrap(), before, "{body}");
    }

    let provider_only = json!({
        "version": 1, "revision": 6, "updated_at": "",
        "roles": {"implementer": {"glm": glm}, "qa": {"model": "sonnet"}},
    });
    fs::write(&path, provider_only.to_string()).unwrap();
    assert_eq!(
        send(&path, unset("glm")),
        Ok(RoleReply::Written {
            revision: 7,
            updated_at: "1970-01-01T00:00:00Z".into(),
        })
    );
    assert_eq!(roles(), json!({"qa": {"model": "sonnet"}}));
    assert!(send(&path, unset("glm")).is_err());
}

#[test]
fn requests_past_the_size_limit_are_refused() {
    let mut input = vec![b' '; MAX_ROLE_REQUEST_BYTES];
    assert_eq!(read_request(input.as_slice()).unwrap().len(), input.len());
    input.push(b' ');
    assert!(read_request(input.as_slice()).is_err());
}

#[test]
fn concurrent_sets_never_lose_an_update() {
    use HarnessKind::{Agy, Claude, Codex};
    let tmp = private_tmp();
    let path = tmp.path().join("roles.json");
    let entries = [
        (Role::Implementer, "opus", Some("high"), Claude),
        (Role::Implementer, "gpt-6.1-sol", Some("xhigh"), Codex),
        (Role::Designer, "opus", Some("high"), Claude),
        (Role::Reviewer, "opus", Some("high"), Claude),
        (Role::Qa, "sonnet", None, Claude),
        (Role::Drafter, "opus", Some("high"), Claude),
        (Role::Drafter, "gemini-4-neon", Some("high"), Agy),
        (Role::Verifier, "opus", Some("high"), Claude),
        (Role::Verifier, "gpt-6.1-sol", Some("high"), Codex),
    ];
    thread::scope(|scope| {
        for (role, model, effort, _) in entries.into_iter().chain(entries) {
            let path = &path;
            scope.spawn(move || {
                set(
                    path,
                    json!({"role": role, "model": model, "effort": effort}),
                )
                .unwrap();
            });
        }
    });
    let file = read_roles(&path, current_euid()).unwrap();
    assert_eq!(file.revision, 2 * entries.len() as u64);
    for (role, model, _, harness) in entries {
        let choice = if role == Role::Implementer {
            file.implementer_choices()
                .unwrap()
                .remove(&harness)
                .unwrap()
        } else if role.is_refinement() {
            file.refinement_choices(role)
                .unwrap()
                .remove(&harness)
                .unwrap()
        } else {
            file.choice(role).unwrap()
        };
        assert_eq!(choice.model, model, "{role} {harness}");
    }
}

#[test]
fn only_the_lone_flag_asks_for_the_embedded_source_digest() {
    for (args, expected) in [
        (&["--source-digest"][..], true),
        (&[], false),
        (&["--source-digest", "extra"], false),
        (&["extra", "--source-digest"], false),
        (&["--source-digest="], false),
    ] {
        let args = args.iter().map(OsString::from);
        assert_eq!(asks_for_source_digest(args.clone()), expected, "{args:?}");
    }
    assert!(foreman_protocol::is_sha256_hex(
        source_digest::SOURCE_DIGEST
    ));
}
