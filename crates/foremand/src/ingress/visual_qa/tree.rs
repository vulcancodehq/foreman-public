use std::collections::{BTreeMap, btree_map::Entry};

use foreman_protocol::{is_clean_relative_path, validate_commit_sha};
use serde::Deserialize;
use serde_json::{Value, json};

use super::incomplete_answer;
use super::scenario::MAX_SCENARIO_BYTES;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{ChangedFile, GitHubGateway};

const MAX_TREE_ENTRIES: usize = 2_000;

#[derive(Clone, Deserialize)]
pub(super) struct TreeEntry {
    pub(super) name: String,
    mode: u32,
    oid: String,
    size: usize,
}

impl TreeEntry {
    pub(super) fn is_file(&self) -> bool {
        matches!(self.mode, 0o100644 | 0o100755)
    }

    pub(super) fn is_directory(&self) -> bool {
        self.mode == 0o040000
    }
}

pub(super) struct Tree<'a> {
    github: &'a GitHubGateway<'a>,
    revision: &'a str,
    entries: BTreeMap<String, Vec<TreeEntry>>,
}

impl<'a> Tree<'a> {
    pub(super) fn new(github: &'a GitHubGateway<'a>, revision: &'a str) -> Self {
        Self {
            github,
            revision,
            entries: BTreeMap::new(),
        }
    }

    pub(super) async fn directory(&mut self, path: &str) -> ForemandResult<&[TreeEntry]> {
        const QUERY: &str = "query VisualQaTree($owner: String!, $repo: String!, $expr: String!) { repository(owner: $owner, name: $repo) { object(expression: $expr) { __typename ... on Tree { entries { name mode oid size } } } } }";
        if !path.is_empty() && !is_clean_relative_path(path) {
            return Ok(&[]);
        }
        let listed = path.rsplit_once('/').is_some_and(|(parent, name)| {
            let siblings = self.entries.get(parent).map_or(&[][..], Vec::as_slice);
            let is_child = |entry: &TreeEntry| entry.name == name && entry.is_directory();
            siblings.iter().any(is_child)
        });
        let entries = match self.entries.entry(path.to_owned()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let data = self
                    .github
                    .repo_query(QUERY, json!({"expr": format!("{}:{path}", self.revision)}))
                    .await?;
                let mut rows = match answered_object(&data, "Tree")? {
                    Some(tree) => Vec::<TreeEntry>::deserialize(&tree["entries"])?,
                    None if listed => return Err(incomplete_answer(path)),
                    None => Vec::new(),
                };
                if rows.len() > MAX_TREE_ENTRIES {
                    return Err(ForemandError::Plan(
                        "Visual QA directory exceeds the entry limit".into(),
                    ));
                }
                rows.retain(|row| !row.name.contains('/') && is_clean_relative_path(&row.name));
                rows.sort_unstable_by(|a, b| a.name.cmp(&b.name));
                entry.insert(rows)
            }
        };
        Ok(entries)
    }

    pub(super) async fn scenario_paths(&mut self, root: &str) -> ForemandResult<Vec<String>> {
        let mut pending = vec![root.to_owned()];
        let mut paths = Vec::new();
        let mut visited = 0;
        while let Some(dir) = pending.pop() {
            let entries = self.directory(&dir).await?;
            visited += entries.len();
            if visited > MAX_TREE_ENTRIES {
                return Err(ForemandError::Plan(
                    "Visual QA scenario tree exceeds the entry limit".into(),
                ));
            }
            for entry in entries {
                if entry.is_directory() {
                    pending.push(format!("{dir}/{}", entry.name));
                } else if entry.is_file()
                    && entry.name.ends_with(".json")
                    && (1..=MAX_SCENARIO_BYTES).contains(&entry.size)
                {
                    paths.push(format!("{dir}/{}", entry.name));
                }
            }
        }
        paths.sort_unstable();
        Ok(paths)
    }

    pub(super) async fn scenario_texts(
        &self,
        paths: &[String],
    ) -> ForemandResult<Vec<Option<String>>> {
        let mut variables = "$owner: String!, $repo: String!".to_owned();
        let mut fields = String::new();
        let mut args = serde_json::Map::new();
        for (index, path) in paths.iter().enumerate() {
            variables.push_str(&format!(", $path{index}: String!"));
            fields.push_str(&format!(" entry{index}: object(expression: $path{index}) {{ ... on Blob {{ text isTruncated }} }}"));
            args.insert(
                format!("path{index}"),
                json!(format!("{}:{path}", self.revision)),
            );
        }
        let query = format!(
            "query VisualQaScenarios({variables}) {{ repository(owner: $owner, name: $repo) {{ {fields} }} }}"
        );
        let data = self.github.repo_query(&query, Value::Object(args)).await?;
        paths
            .iter()
            .enumerate()
            .map(|(index, path)| {
                let blob = &data["repository"][format!("entry{index}")];
                let text = blob_text(blob, path)?;
                Ok(text.filter(|text| text.len() <= MAX_SCENARIO_BYTES))
            })
            .collect()
    }

    /// Fails when GitHub reported a changed file at this revision but its directory, or one that
    /// encloses it below `root`, is not listed. `root` ends with a slash.
    pub(super) async fn confirm_listed(
        &mut self,
        file: &ChangedFile,
        root: &str,
    ) -> ForemandResult<()> {
        let path = file.filename.as_str();
        if file.status.as_deref() == Some("removed") || !is_clean_relative_path(path) {
            return Ok(());
        }
        let mut child = path;
        loop {
            let (parent, name) = child.rsplit_once('/').unwrap_or(("", child));
            let is_child =
                |entry: &TreeEntry| entry.name == name && (child == path || entry.is_directory());
            if !self.directory(parent).await?.iter().any(is_child) {
                return Err(incomplete_answer(child));
            }
            if !parent.starts_with(root) {
                return Ok(());
            }
            child = parent;
        }
    }

    pub(super) async fn has_file(&mut self, path: &str) -> ForemandResult<bool> {
        Ok(self.file_entry(path).await?.is_some())
    }

    pub(super) async fn read(
        &mut self,
        path: &str,
        limit: usize,
    ) -> ForemandResult<Option<Vec<u8>>> {
        let Some(entry) = self
            .file_entry(path)
            .await?
            .filter(|entry| entry.size > 0 && entry.size <= limit)
        else {
            return Ok(None);
        };
        let blob = match validate_commit_sha(&entry.oid) {
            Some(oid) => self.github.git_blob(&oid, entry.size).await?,
            None => None,
        };
        blob.filter(|bytes| bytes.len() == entry.size)
            .map(Some)
            .ok_or_else(|| incomplete_answer(path))
    }

    async fn file_entry(&mut self, path: &str) -> ForemandResult<Option<TreeEntry>> {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        Ok(self
            .directory(parent)
            .await?
            .iter()
            .find(|entry| entry.name == name && entry.is_file())
            .cloned())
    }
}

/// Returns `None` when GitHub answers that the object does not exist or is not a `kind`.
pub(super) fn answered_object<'a>(
    data: &'a Value,
    kind: &str,
) -> ForemandResult<Option<&'a Value>> {
    let object = data
        .pointer("/repository/object")
        .ok_or_else(|| incomplete_answer("repository object"))?;
    let other_kind = object.get("__typename").is_some_and(|name| name != kind);
    Ok(Some(object).filter(|object| !object.is_null() && !other_kind))
}

/// Reads a text file, or returns `None` when the revision has no such file or GitHub cannot send
/// it as text.
pub(super) async fn file_text(
    github: &GitHubGateway<'_>,
    revision: &str,
    path: &str,
) -> ForemandResult<Option<String>> {
    const QUERY: &str = "query VisualQaFile($owner: String!, $repo: String!, $expr: String!) { repository(owner: $owner, name: $repo) { object(expression: $expr) { __typename ... on Blob { text isTruncated } } } }";
    let expr = format!("{revision}:{path}");
    let data = github.repo_query(QUERY, json!({"expr": expr})).await?;
    let blob = answered_object(&data, "Blob")?;
    blob.map_or(Ok(None), |blob| blob_text(blob, path))
}

/// Returns `None` for a binary file, or one that GitHub cut short.
fn blob_text(blob: &Value, path: &str) -> ForemandResult<Option<String>> {
    match (blob["isTruncated"].as_bool(), blob.get("text")) {
        (Some(false), Some(Value::String(text))) => Ok(Some(text.clone())),
        (Some(false), Some(Value::Null)) | (Some(true), _) => Ok(None),
        _ => Err(incomplete_answer(path)),
    }
}
