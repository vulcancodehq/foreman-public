use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::PermissionsExt;

use crate::upgrade::archive::sha256_hex;
use serde_json::json;

use super::*;

const HOST_DIR: &str = "/opt/homebrew/bin";

pub(crate) fn create_dirs(dir: &Path) {
    let missing: Vec<&Path> = dir.ancestors().take_while(|d| !d.exists()).collect();
    fs::create_dir_all(dir).unwrap();
    for dir in missing {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

pub(crate) fn write_file(path: &Path, body: &str, mode: u32) {
    create_dirs(path.parent().unwrap());
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

pub(crate) fn write_release(root: &Path, marker: &str) {
    let mut files = serde_json::Map::new();
    for host in HarnessKind::ALL {
        for (rel, body) in [
            (
                "plugin.json",
                format!("{{\"name\":\"pair\",\"marker\":\"{marker}\"}}"),
            ),
            ("skills/review/SKILL.md", format!("review {marker}\n")),
        ] {
            let file = format!("{}/plugins/pair/{rel}", host.as_str());
            write_file(&root.join(&file), &body, 0o644);
            let sha = sha256_hex(body.as_bytes());
            files.insert(file, json!({"sha256": sha, "mode": 0o644}));
        }
    }
    write_file(&root.join("install.mjs"), "// synthetic\n", 0o644);
    let release = json!({"files": files}).to_string();
    write_file(&root.join("release.json"), &release, 0o644);
}

fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &dst.join(entry.file_name()));
        } else {
            fs::copy(entry.path(), dst.join(entry.file_name())).unwrap();
        }
    }
}

fn regular_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            regular_files(root, &entry.path(), out);
        } else if kind.is_file() {
            let bytes = fs::read(entry.path()).unwrap();
            let rel = entry
                .path()
                .strip_prefix(root)
                .unwrap()
                .display()
                .to_string();
            out.push(format!("{}  ./{rel}\n", sha256_hex(&bytes)));
        }
    }
}

fn ok(stdout: String) -> CmdOutput {
    CmdOutput {
        exit_code: 0,
        stdout,
        stderr: String::new(),
    }
}

#[derive(Default)]
pub(crate) struct FakeLanes {
    pub(crate) homes: BTreeMap<String, PathBuf>,
    pub(crate) hosts: BTreeMap<String, Vec<HarnessKind>>,
    registered: RefCell<BTreeMap<(String, HarnessKind), PathBuf>>,
    /// Replies to the command of an account and host whose arguments contain the text.
    replies: Vec<(String, HarnessKind, String, CmdOutput)>,
    /// Every command of this account and host times out.
    pub(crate) hang: Option<(String, HarnessKind)>,
    pub(crate) wrapper_replies: BTreeMap<String, Result<CmdOutput, String>>,
    /// Where a host lives when not in the default directory.
    pub(crate) bin: BTreeMap<HarnessKind, String>,
    pub(crate) calls: RefCell<Vec<(String, Vec<String>)>>,
}

impl FakeLanes {
    /// Makes `user`'s `host` command containing `text` exit `code`; `out` is its stdout, or
    /// its stderr when it fails.
    pub(crate) fn reply(
        &mut self,
        user: &str,
        host: HarnessKind,
        text: &str,
        (code, out): (i32, &str),
    ) {
        let (stdout, stderr) = if code == 0 { (out, "") } else { ("", out) };
        let out = CmdOutput {
            exit_code: code,
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
        };
        self.replies
            .push((user.to_owned(), host, text.to_owned(), out));
    }

    pub(crate) fn account(&mut self, user: &str, home: &Path, hosts: &[HarnessKind]) {
        self.homes.insert(user.to_owned(), home.to_path_buf());
        self.hosts.insert(user.to_owned(), hosts.to_vec());
    }

    pub(crate) fn plugin_dir(&self, user: &str, host: HarnessKind) -> PathBuf {
        let home = &self.homes[user];
        match host {
            HarnessKind::Claude => home.join(".claude/plugins/cache/vulcancode-local/pair/0.29.2"),
            HarnessKind::Codex => home.join(".codex/plugins/cache/vulcancode-local/pair/0.29.2"),
            HarnessKind::Agy => home.join(".gemini/config/plugins/pair"),
        }
    }

    /// Installs the Pair plugin of the release at `root` for `user`'s `host`, as its plan does.
    pub(crate) fn install(&self, user: &str, host: HarnessKind, root: &Path) {
        let dir = self.plugin_dir(user, host);
        let _ = fs::remove_dir_all(&dir);
        copy_tree(&root.join(host.as_str()).join("plugins/pair"), &dir);
        if host != HarnessKind::Agy {
            self.registered
                .borrow_mut()
                .insert((user.to_owned(), host), root.to_path_buf());
        }
    }

    pub(crate) fn run(&self, user: &str, args: &[String]) -> Result<CmdOutput, String> {
        self.calls
            .borrow_mut()
            .push((user.to_owned(), args.to_vec()));
        let utility = if args.first().is_some_and(|arg| arg == "-C") {
            args.get(2..).unwrap_or_default()
        } else {
            args
        };
        if utility
            .get(1)
            .is_some_and(|arg| arg == crate::lane_gh_wrapper::COMMAND)
        {
            let check = utility.get(2).is_some_and(|arg| arg == "--check");
            return self.wrapper_replies.get(user).cloned().unwrap_or_else(|| {
                Ok(ok(
                    if check { "current\n" } else { "installed\n" }.to_owned()
                ))
            });
        }
        let path = args
            .first()
            .and_then(|a| a.strip_prefix("PATH="))
            .unwrap_or_default()
            .to_owned();
        let mut args: Vec<&str> = args
            .iter()
            .map(String::as_str)
            .filter(|a| !a.starts_with("PATH=") && *a != "LC_ALL=C")
            .collect();
        let program = args.first().copied().unwrap_or_default();
        let resolved = |host: HarnessKind| {
            let bin = self
                .bin
                .get(&host)
                .cloned()
                .unwrap_or_else(|| format!("{HOST_DIR}/{}", host.as_str()));
            if program.contains('/') {
                program == bin
            } else {
                let dir = Path::new(&bin).parent().unwrap().to_str().unwrap();
                path.split(':').any(|d| d == dir)
            }
        };
        if let Some(name) = program.rsplit('/').next() {
            args[0] = name;
        }
        if let ["-C", dir, "/usr/bin/find", ..] = &args[..] {
            let mut lines = Vec::new();
            regular_files(Path::new(dir), Path::new(dir), &mut lines);
            return Ok(ok(lines.concat()));
        }
        if let ["node", install_mjs, "plan", host, ..] = &args[..] {
            let src = Path::new(install_mjs)
                .parent()
                .unwrap()
                .join(host)
                .join("plugins/pair");
            let plan = json!({"install": [[host, "plugin", "install", src]], "rollback": []});
            return Ok(ok(plan.to_string()));
        }
        let host = *HarnessKind::ALL
            .iter()
            .find(|h| args.first() == Some(&h.as_str()))
            .ok_or_else(|| format!("unexpected lane command {args:?}"))?;
        if self.hang == Some((user.to_owned(), host)) {
            return Err("/usr/bin/sudo timed out after 120000ms".to_owned());
        }
        if let Some((.., out)) = self.replies.iter().find(|(u, h, text, _)| {
            u == user && *h == host && args.join(" ").contains(text.as_str())
        }) {
            return Ok(out.clone());
        }
        if !resolved(host) || !self.hosts.get(user).is_some_and(|h| h.contains(&host)) {
            return Ok(CmdOutput {
                exit_code: 127,
                stdout: String::new(),
                stderr: format!("env: {}: No such file or directory", host.as_str()),
            });
        }
        let dir = self.plugin_dir(user, host);
        let installed = dir.is_dir();
        match &args[1..] {
            ["plugin", "list", ..] => Ok(ok(match host {
                HarnessKind::Claude => json!(if installed {
                    vec![json!({"id": "pair@vulcancode-local", "enabled": true, "installPath": dir})]
                } else {
                    vec![]
                }),
                HarnessKind::Codex => json!({"installed": if installed {
                    vec![json!({"name": "pair", "installed": true, "enabled": true, "version": "0.29.2"})]
                } else {
                    vec![]
                }}),
                HarnessKind::Agy => json!(if installed {
                    vec![json!({"name": "pair", "enabled": true, "path": dir})]
                } else {
                    vec![]
                }),
            }
            .to_string())),
            ["plugin", "marketplace", "list", "--json"] => {
                let registered = self.registered.borrow();
                let location = registered
                    .get(&(user.to_owned(), host))
                    .map(|root| root.join(host.as_str()));
                let entries: Vec<Value> = location
                    .into_iter()
                    .map(|l| match host {
                        HarnessKind::Codex => json!({"name": MARKETPLACE, "root": l}),
                        _ => json!({"name": MARKETPLACE, "installLocation": l}),
                    })
                    .collect();
                Ok(ok(match host {
                    HarnessKind::Codex => json!({"marketplaces": entries}),
                    _ => json!(entries),
                }
                .to_string()))
            }
            ["plugin", "install", src] => {
                let root = Path::new(src).ancestors().nth(3).unwrap();
                self.install(user, host, root);
                Ok(ok(String::new()))
            }
            other => Err(format!("unexpected {} command {other:?}", host.as_str())),
        }
    }
}
