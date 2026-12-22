use std::collections::{BTreeMap, btree_map::Entry};

use foreman_protocol::{is_clean_relative_path, validate_commit_sha};
use serde::Deserialize;
use serde_json::{Value, json};

use super::scenario::MAX_SCENARIO_BYTES;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::GitHubGateway;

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
        const QUERY: &str = "query VisualQaTree($owner: String!, $repo: String!, $expr: String!) { repository(owner: $owner, name: $repo) { object(expression: $expr) { ... on Tree { entries { name mode oid size } } } } }";
        if !path.is_empty() && !is_clean_relative_path(path) {
            return Ok(&[]);
        }
        let entries = match self.entries.entry(path.to_owned()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let data = self
                    .github
                    .repo_query(QUERY, json!({"expr": format!("{}:{path}", self.revision)}))
                    .await?;
                let mut rows: Vec<TreeEntry> = data
                    .pointer("/repository/object/entries")
                    .filter(|value| !value.is_null())
                    .map(Vec::deserialize)
                    .transpose()?
                    .unwrap_or_default();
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
        Ok((0..paths.len())
            .map(|index| {
                let entry = &data["repository"][format!("entry{index}")];
                entry["text"]
                    .as_str()
                    .filter(|text| {
                        entry["isTruncated"] == false && text.len() <= MAX_SCENARIO_BYTES
                    })
                    .map(ToOwned::to_owned)
            })
            .collect())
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
        let Some(oid) = validate_commit_sha(&entry.oid) else {
            return Ok(None);
        };
        Ok(self
            .github
            .git_blob(&oid, entry.size)
            .await?
            .filter(|bytes| bytes.len() == entry.size))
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
