use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use foreman_runtime::BoxFuture;
use serde_json::{Value, json};

use crate::{ForemandError, ForemandResult, TrackerWriteClient, WriteMethod};

type Reply = ForemandResult<Value>;
type PendingReply<'a> = BoxFuture<'a, Reply>;
type Override = dyn Fn(&mut MockTrackerState, &str, &RecordedCall) -> Option<Reply> + Send + Sync;

const FOREMAN_APP_ID: u64 = 1234;

#[derive(Debug, Clone)]
pub enum RecordedCall {
    RestGet(String),
    Rest {
        method: WriteMethod,
        path: String,
        body: Option<Value>,
    },
    GraphqlQuery(String, Value),
    GraphqlMutation {
        query: String,
        variables: Value,
    },
}

pub struct MockIssue {
    pub node: Value,
    children: Vec<String>,
}

impl MockIssue {
    pub fn new(
        title: &str,
        body: &str,
        kind: Option<&str>,
        milestone: Option<&str>,
        labels: Vec<String>,
    ) -> Self {
        let node = json!({
            "state": "OPEN", "title": title, "body": body,
            "issueType": kind.map(|name| json!({ "name": name })),
            "milestone": milestone.map(|title| json!({ "title": title })),
            "labels": { "nodes": label_nodes(&labels) }, "blockedBy": { "nodes": [] }
        });
        Self {
            node,
            children: Vec::new(),
        }
    }

    pub fn task(number: u64, body: &str, labels: &[&str]) -> Self {
        let title = format!("Issue #{number}");
        let labels = labels.iter().map(|&name| name.into()).collect();
        Self::new(&title, body, Some("Task"), None, labels)
    }

    fn patch(&mut self, body: &Value) {
        let updates = json!({
            "body": body["body"], "state": body["state"].as_str().map(str::to_ascii_uppercase),
            "stateReason": body["state_reason"].as_str().map(str::to_ascii_uppercase),
            "issueType": body["type"].as_str().map(|name| json!({ "name": name }))
        });
        for (field, value) in updates.as_object().unwrap() {
            if !value.is_null() {
                self.node[field] = value.clone();
            }
        }
    }
}

pub struct MockPull {
    pub node: Value,
    closes: Vec<u64>,
}

impl MockPull {
    pub fn open(branch: &str, head: &str, closes: Vec<u64>) -> Self {
        let node = json!({
            "state": "OPEN", "isDraft": false, "headRefName": branch, "headRefOid": head,
            "baseRefName": "main", "autoMergeRequest": null,
            "updatedAt": "1970-01-01T00:00:00Z",
            "closingIssuesReferences": { "pageInfo": { "hasNextPage": false } },
            "author": { "__typename": "Bot", "login": "foreman-lanes" },
            "armingEvents": { "nodes": [] }, "forcePushes": { "nodes": [] },
            "commits": { "nodes": [
                { "commit": { "oid": head, "committedDate": "1970-01-01T00:00:00Z" } }
            ] }
        });
        Self { node, closes }
    }

    pub fn merged(branch: &str, head: &str, commit: &str, at: &str, closes: Vec<u64>) -> Self {
        let mut pull = Self::open(branch, head, closes);
        pull.node["state"] = json!("MERGED");
        pull.node["mergeCommit"] = json!({ "oid": commit });
        pull.node["mergedAt"] = json!(at);
        pull
    }
}

pub enum MockProjectPaging {
    PageSize(usize),
    Stalled,
    Unbounded,
}

#[derive(Default)]
pub struct MockProjectBoard {
    pub id: String,
    pub items: Vec<Value>,
    pub paging: Option<MockProjectPaging>,
}

impl MockProjectBoard {
    fn query(&self, offset: usize) -> Value {
        let items = match self.paging {
            None => page(&self.items, offset, 100),
            Some(MockProjectPaging::PageSize(size)) => page(&self.items, offset, size),
            Some(MockProjectPaging::Stalled) => connection(&self.items, Some(0)),
            Some(MockProjectPaging::Unbounded) => connection(&self.items, Some(offset + 1)),
        };
        let statuses = ["Backlog", "Ready", "In progress", "In review", "Done"];
        let options = statuses.map(|name| json!({ "id": name, "name": name }));
        json!({ "repositoryOwner": { "projectV2": {
            "id": self.id, "items": items, "field": { "id": "PVTSSF_status", "options": options }
        } } })
    }
}

#[derive(Default)]
pub struct MockTrackerState {
    pub issues: HashMap<String, MockIssue>,
    pulls: HashMap<String, Value>,
    /// GitHub's `updatedAt` for every later pull request write.
    pub pull_write_time: Option<String>,
    pub labels: Vec<String>,
    pub label_page_size: Option<usize>,
    pub milestones: Vec<(u64, String)>,
    pub config_yaml: Option<String>,
    pub file_at_ref: HashMap<String, Option<String>>,
    pub compare_responses: HashMap<String, Value>,
    pub reviews: HashMap<String, Vec<Value>>,
    pub check_runs: Vec<Value>,
    pub foreman_app_id: Option<u64>,
    pub comments: Vec<Value>,
    pair_reviews: Vec<Value>,
    pub project: MockProjectBoard,
    next_id: u64,
    calls: Vec<RecordedCall>,
    reply_override: Option<Arc<Override>>,
}

impl MockTrackerState {
    fn read(&self, path: &[&str]) -> Reply {
        let response = match path {
            ["labels"] => json!(label_nodes(&self.labels)),
            ["commits", sha, "check-runs" | "check-runs?filter=all"] => {
                let all = self.pair_reviews.iter().chain(&self.check_runs);
                let runs: Vec<_> = all.filter(|run| run["head_sha"] == *sha).collect();
                json!({ "check_runs": runs })
            }
            ["compare", range] => {
                let range = range.strip_suffix("?per_page=1").unwrap_or(range);
                let ahead = json!({ "status": "ahead", "files": [], "total_commits": 1 });
                self.compare_responses.get(range).cloned().unwrap_or(ahead)
            }
            ["issues", n, "comments"] => {
                let comments: Vec<_> = self.comments.iter().filter(|c| c["issue"] == *n).collect();
                json!(comments)
            }
            ["pulls", n, "reviews"] => json!(self.reviews.get(*n).map_or(&[][..], Vec::as_slice)),
            _ => return Err(unexpected(path.join("/"))),
        };
        Ok(response)
    }

    fn write_issue(&mut self, id: &str, method: WriteMethod, path: &[&str], body: &Value) -> Reply {
        use WriteMethod::{Delete, Patch, Post, Put};

        let issue = self.issues.get_mut(id).expect("missing mock issue");
        let labels = &mut issue.node["labels"]["nodes"];
        match (method, path) {
            (Patch, []) => issue.patch(body),
            (Put, ["labels"]) => *labels = json!(label_nodes(&strings(body))),
            (Post, ["labels"]) => {
                let labels = labels.as_array_mut().unwrap();
                for name in strings(body) {
                    let exists = labels
                        .iter()
                        .any(|label| text(&label["name"]).eq_ignore_ascii_case(&name));
                    if !exists {
                        labels.push(json!({ "name": name }));
                    }
                }
            }
            (Delete, ["labels", label]) => {
                let query = format!("label={label}");
                let (_, name) = url::form_urlencoded::parse(query.as_bytes())
                    .next()
                    .unwrap();
                let labels = labels.as_array_mut().unwrap();
                labels.retain(|label| !text(&label["name"]).eq_ignore_ascii_case(&name));
            }
            _ => return Err(unexpected(format!("{method:?} {id}/{path:?}"))),
        }
        Ok(Value::Null)
    }

    fn issue_node(&self, id: &str) -> Option<Value> {
        let issue = self.issues.get(id)?;
        let children: Vec<_> = issue
            .children
            .iter()
            .map(|id| &self.issues[id].node)
            .collect();
        let mut node = issue.node.clone();
        node["subIssues"] = json!({ "nodes": children });
        Some(node)
    }

    fn insert_issue(&mut self, slug: &str, n: u64, mut issue: MockIssue) {
        let id = format!("I_{slug}#{n}");
        issue.node["id"] = json!(id);
        issue.node["number"] = json!(n);
        issue.node["repository"] = json!({ "nameWithOwner": slug });
        self.issues.insert(id, issue);
    }

    fn write(&mut self, slug: &str, method: WriteMethod, path: &str, body: &Value) -> Reply {
        use WriteMethod::{Patch, Post};

        let slug = slug.to_ascii_lowercase();
        let response = match (method, resource(path).as_slice()) {
            (Post, ["issues"]) => {
                let n = take_id(&mut self.next_id);
                let milestone = self
                    .milestones
                    .iter()
                    .find(|(id, _)| Some(*id) == body["milestone"].as_u64());
                let milestone = milestone.map(|(_, title)| title.as_str());
                let title = text(&body["title"]);
                let narrative = text(&body["body"]);
                let kind = body["type"].as_str();
                let issue = MockIssue::new(title, narrative, kind, milestone, strings(body));
                self.insert_issue(&slug, n, issue);
                json!({ "number": n, "html_url": format!("https://github.com/{slug}/issues/{n}") })
            }
            (Post, ["labels"]) => {
                let name = text(&body["name"]);
                self.labels.push(name.into());
                json!({ "name": name })
            }
            (Post, ["check-runs"]) => {
                let mut run = body.clone();
                run["id"] = json!(take_id(&mut self.next_id));
                run["app"] = json!({"id": self.foreman_app_id});
                self.check_runs.push(run.clone());
                run
            }
            (Patch, ["check-runs", id]) => {
                let id = id.parse::<u64>().map_err(|_| unexpected(path))?;
                let run = self
                    .check_runs
                    .iter_mut()
                    .find(|run| run["id"] == id)
                    .ok_or_else(|| unexpected(path))?;
                for (key, value) in body.as_object().ok_or_else(|| unexpected(path))? {
                    run[key] = value.clone();
                }
                run.clone()
            }
            (Post, ["issues", n, "comments"]) => {
                let id = take_id(&mut self.next_id);
                let comment = json!({ "issue": n, "id": id, "body": body["body"] });
                self.comments.push(comment.clone());
                comment
            }
            (_, ["issues", n, suffix @ ..]) => {
                return self.write_issue(&format!("I_{slug}#{n}"), method, suffix, body);
            }
            (Patch, ["pulls", n]) => {
                let key = format!("PR_{slug}#{n}");
                let pull = self.pulls.get_mut(&key).expect("missing mock pull");
                pull["state"] = json!(text(&body["state"]).to_ascii_uppercase());
                touch_pull(pull, self.pull_write_time.as_deref());
                json!({ "updated_at": pull["updatedAt"], "head": { "sha": pull["headRefOid"] } })
            }
            _ => return Err(unexpected(format!("{method:?} {path}"))),
        };
        Ok(response)
    }

    fn query(&mut self, slug: &str, query: &str, vars: &Value) -> Reply {
        let offset = text(&vars["after"]).parse().unwrap_or(0);
        if query.contains("projectV2(") {
            return Ok(self.project.query(offset));
        }
        let name = vars["repo"].as_str().or(vars["name"].as_str());
        let slug = match (vars["owner"].as_str(), name) {
            (Some(owner), Some(name)) => format!("{owner}/{name}").to_ascii_lowercase(),
            _ => slug.to_ascii_lowercase(),
        };
        let n = vars["number"].as_u64().unwrap_or(0);
        let (field, node) = match query {
            q if q.contains("issue(number:") => {
                ("issue", json!(self.issue_node(&format!("I_{slug}#{n}"))))
            }
            q if q.contains("pullRequest(number:") => {
                let pull = self.pulls.get(&format!("PR_{slug}#{n}"));
                ("pullRequest", json!(pull))
            }
            q if q.contains("issues(first:") => {
                let nodes = self.issues.values().map(|issue| &issue.node);
                let mut nodes: Vec<_> = nodes
                    .filter(|i| i["repository"]["nameWithOwner"] == slug)
                    .collect();
                nodes.sort_by_key(|i| i["number"].as_u64());
                ("issues", json!({ "nodes": nodes }))
            }
            q if q.contains("milestones(") => {
                let nodes: Vec<_> = self
                    .milestones
                    .iter()
                    .map(|(n, t)| json!({ "number": n, "title": t }))
                    .collect();
                ("milestones", json!({ "nodes": nodes }))
            }
            q if q.contains("labels(first: 100, after:") => {
                let size = self.label_page_size.unwrap_or(100);
                ("labels", page(&label_nodes(&self.labels), offset, size))
            }
            q if q.contains("object(expression:") => {
                let expr = text(&vars["expr"]);
                let config = self.config_yaml.as_ref();
                let default = config.filter(|_| expr.ends_with(":.github/foreman.yml"));
                let file = self.file_at_ref.get(expr).map_or(default, Option::as_ref);
                ("object", json!(file.map(|text| json!({ "text": text }))))
            }
            _ => return Err(unexpected(query)),
        };
        Ok(json!({ "repository": { (field): node } }))
    }

    fn mutate(&mut self, query: &str, vars: &Value) -> Reply {
        let (_, selection) = query.split_once('{').ok_or_else(|| unexpected(query))?;
        let op = selection.split('(').next().unwrap().trim();
        if let Some(id) = vars["issueId"].as_str() {
            self.mutate_issue(op, id, vars)?;
            return Ok(json!({ (op): { "issue": { "id": id } } }));
        }
        if let Some(id) = vars["pullRequestId"].as_str() {
            let pull = self.pulls.get_mut(id).expect("missing mock pull");
            match op {
                "enablePullRequestAutoMerge" => {
                    pull["autoMergeRequest"] = json!({ "mergeMethod": "SQUASH" });
                    pull["armingEvents"]["nodes"] =
                        json!([{ "__typename": "AutoSquashEnabledEvent" }]);
                }
                "mergePullRequest" => {
                    pull["state"] = json!("MERGED");
                    pull["autoMergeRequest"] = Value::Null;
                }
                "disablePullRequestAutoMerge" => {
                    let at = self.pull_write_time.as_deref();
                    let at = at.unwrap_or(text(&pull["updatedAt"])).to_owned();
                    disarm(
                        pull,
                        json!({ "__typename": "Bot", "login": "foreman" }),
                        &at,
                    );
                }
                "markPullRequestReadyForReview" => pull["isDraft"] = json!(false),
                _ => return Err(unexpected(op)),
            }
            touch_pull(pull, self.pull_write_time.as_deref());
            return Ok(json!({ (op): { "pullRequest": {
                "id": id, "isDraft": pull["isDraft"], "updatedAt": pull["updatedAt"],
                "headRefOid": pull["headRefOid"]
            } } }));
        }
        self.mutate_project(op, vars)
    }

    fn mutate_issue(&mut self, op: &str, id: &str, vars: &Value) -> ForemandResult<()> {
        let related = match op {
            "addBlockedBy" | "removeBlockedBy" => text(&vars["blockingIssueId"]),
            "closeIssue" => text(&vars["duplicateIssueId"]),
            _ => text(&vars["subIssueId"]),
        };
        let node = &self.issues[related].node;
        let related_issue = json!({ "number": node["number"], "repository": node["repository"] });
        let issue = self.issues.get_mut(id).expect("missing mock issue");
        match op {
            "addBlockedBy" | "removeBlockedBy" => {
                let nodes = issue.node["blockedBy"]["nodes"].as_array_mut().unwrap();
                if op == "removeBlockedBy" {
                    nodes.retain(|entry| *entry != related_issue);
                } else if !nodes.contains(&related_issue) {
                    nodes.push(related_issue);
                }
            }
            "addSubIssue" => {
                if !issue.children.iter().any(|child| child == related) {
                    issue.children.push(related.into());
                }
            }
            "closeIssue" => {
                issue.node["state"] = json!("CLOSED");
                issue.node["stateReason"] = json!("DUPLICATE");
                issue.node["duplicateOf"] = related_issue;
            }
            _ => return Err(unexpected(op)),
        }
        Ok(())
    }

    fn mutate_project(&mut self, op: &str, vars: &Value) -> Reply {
        match op {
            "addProjectV2ItemById" => {
                let mut content = self.issues[text(&vars["contentId"])].node.clone();
                content["__typename"] = json!("Issue");
                let id = format!("PVTI_added_{}", take_id(&mut self.next_id));
                self.project
                    .items
                    .push(json!({ "id": id, "content": content, "isArchived": false }));
                Ok(json!({ (op): { "item": { "id": id } } }))
            }
            "updateProjectV2ItemFieldValue" => {
                let id = text(&vars["itemId"]);
                let items = &mut self.project.items;
                let item = items.iter_mut().find(|i| i["id"] == id);
                item.expect("missing mock project item")["fieldValueByName"] =
                    json!({ "optionId": vars["optionId"] });
                Ok(json!({ (op): { "projectV2Item": { "id": id } } }))
            }
            _ => Err(unexpected(op)),
        }
    }
}

pub struct MockTrackerClient(Mutex<MockTrackerState>);

impl MockTrackerClient {
    pub fn new(next_id: u64) -> Self {
        Self(Mutex::new(MockTrackerState {
            next_id,
            foreman_app_id: Some(FOREMAN_APP_ID),
            milestones: vec![(1, "v1".into())],
            ..MockTrackerState::default()
        }))
    }

    pub fn state(&self) -> MutexGuard<'_, MockTrackerState> {
        self.0.lock().unwrap()
    }

    pub fn seed_issue(&self, repo: &str, n: u64, issue: MockIssue) {
        self.state()
            .insert_issue(&repo.to_ascii_lowercase(), n, issue);
    }

    pub fn seed_pull(&self, repo: &str, n: u64, mut pull: MockPull) {
        let repo = repo.to_ascii_lowercase();
        let nodes: Vec<_> = pull
            .closes
            .iter()
            .map(|n| json!({ "number": n, "repository": { "nameWithOwner": repo } }))
            .collect();
        let id = format!("PR_{repo}#{n}");
        pull.node["id"] = json!(id);
        pull.node["baseRepository"] = json!({ "nameWithOwner": repo });
        pull.node["closingIssuesReferences"]["nodes"] = json!(nodes);
        self.state().pulls.insert(id, pull.node);
    }

    /// Changes a pull request on GitHub without telling foremand.
    pub fn update_pull(&self, repo: &str, n: u64, change: impl FnOnce(&mut Value)) {
        let id = format!("PR_{}#{n}", repo.to_ascii_lowercase());
        change(self.state().pulls.get_mut(&id).expect("missing mock pull"));
    }

    /// Switches auto-merge off as `actor` at `at`, without telling foremand.
    pub fn disarm_pull(&self, repo: &str, n: u64, actor: Value, at: &str) {
        self.update_pull(repo, n, |pull| disarm(pull, actor, at));
    }

    pub fn seed_pair_review(&self, head_sha: &str, conclusion: &str, summary: &str) {
        let mut state = self.state();
        let id = take_id(&mut state.next_id);
        state.pair_reviews.push(json!({
            "id": id, "name": "Pair review", "head_sha": head_sha, "status": "completed",
            "conclusion": conclusion, "output": { "summary": summary, "text": "" }
        }));
    }

    pub fn calls(&self) -> Vec<RecordedCall> {
        self.state().calls.clone()
    }

    pub fn write_count(&self) -> usize {
        use RecordedCall::{GraphqlMutation, Rest};
        let writes = |call: &&RecordedCall| matches!(call, Rest { .. } | GraphqlMutation { .. });
        self.state().calls.iter().filter(writes).count()
    }

    pub fn clear(&self) {
        self.state().calls.clear();
    }

    pub fn override_response(&self, callback: Arc<Override>) {
        self.state().reply_override = Some(callback);
    }

    pub fn clear_faults(&self) {
        self.state().reply_override = None;
    }

    pub fn fail_when(&self, matches: impl Fn(&RecordedCall) -> bool + Send + Sync + 'static) {
        self.override_response(Arc::new(move |_, _, call| {
            matches(call).then(|| Err(ForemandError::Plan("injected tracker failure".into())))
        }));
    }

    pub fn fail_rest(&self, method: WriteMethod, path_contains: &str) {
        let subpath = path_contains.to_owned();
        self.fail_when(move |call| matches!(call, RecordedCall::Rest { method: actual, path, .. } if *actual == method && path.contains(&subpath)));
    }

    fn respond<'a>(&'a self, repo: &'a str, call: RecordedCall) -> PendingReply<'a> {
        Box::pin(async move {
            use RecordedCall::*;

            let mut state = self.state();
            let callback = state.reply_override.clone();
            let reply = callback.and_then(|f| f(&mut state, repo, &call));
            let reply = reply.unwrap_or_else(|| match &call {
                RestGet(path) => state.read(&resource(path)),
                Rest { method, path, body } => {
                    state.write(repo, *method, path, body.as_ref().unwrap_or(&Value::Null))
                }
                GraphqlQuery(query, vars) => state.query(repo, query, vars),
                GraphqlMutation { query, variables } => state.mutate(query, variables),
            });
            state.calls.push(call);
            reply
        })
    }
}

impl TrackerWriteClient for MockTrackerClient {
    fn foreman_app_id(&self) -> Option<u64> {
        self.state().foreman_app_id
    }

    fn rest_get<'a>(&'a self, repo: &'a str, path: &'a str) -> PendingReply<'a> {
        self.respond(repo, RecordedCall::RestGet(path.into()))
    }

    fn rest_json<'a>(
        &'a self,
        repo: &'a str,
        method: WriteMethod,
        path: &'a str,
        body: Option<Value>,
    ) -> PendingReply<'a> {
        let path = path.into();
        self.respond(repo, RecordedCall::Rest { method, path, body })
    }

    fn graphql_query<'a>(&'a self, repo: &'a str, query: &'a str, vars: Value) -> PendingReply<'a> {
        self.respond(repo, RecordedCall::GraphqlQuery(query.into(), vars))
    }

    fn graphql_mutation<'a>(
        &'a self,
        repo: &'a str,
        query: &'a str,
        variables: Value,
    ) -> PendingReply<'a> {
        let query = query.into();
        self.respond(repo, RecordedCall::GraphqlMutation { query, variables })
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn resource(path: &str) -> Vec<&str> {
    path.split('/').skip(4).collect()
}

fn touch_pull(pull: &mut Value, at: Option<&str>) {
    if let Some(at) = at {
        pull["updatedAt"] = json!(at);
    }
}

fn disarm(pull: &mut Value, actor: Value, at: &str) {
    pull["autoMergeRequest"] = Value::Null;
    pull["armingEvents"]["nodes"] = json!([{
        "__typename": "AutoMergeDisabledEvent", "createdAt": at, "actor": actor
    }]);
}

fn unexpected(request: impl std::fmt::Display) -> ForemandError {
    ForemandError::InvalidParams(format!("unexpected mock tracker request {request}"))
}

fn take_id(next: &mut u64) -> u64 {
    let id = *next;
    *next += 1;
    id
}

fn strings(body: &Value) -> Vec<String> {
    serde_json::from_value(body["labels"].clone()).unwrap_or_default()
}

fn label_nodes(labels: &[String]) -> Vec<Value> {
    labels.iter().map(|name| json!({ "name": name })).collect()
}

fn page(nodes: &[Value], offset: usize, size: usize) -> Value {
    let start = offset.min(nodes.len());
    let end = start.saturating_add(size).min(nodes.len());
    connection(&nodes[start..end], (end < nodes.len()).then_some(end))
}

fn connection(nodes: &[Value], cursor: Option<usize>) -> Value {
    json!({ "nodes": nodes, "pageInfo": { "hasNextPage": cursor.is_some(), "endCursor": cursor.map(|n| n.to_string()) } })
}
