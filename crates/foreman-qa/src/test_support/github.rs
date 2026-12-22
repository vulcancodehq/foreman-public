use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::{Value, json};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::{AppIdentities, git_blob_sha1};

/// Wiremock responder for `POST /repos/{repo}/git/blobs` computing exact Git blob SHA-1.
pub struct BlobEchoResponder;

impl Respond for BlobEchoResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).expect("blob json");
        let bytes = BASE64_STANDARD
            .decode(body["content"].as_str().expect("base64 content"))
            .expect("decode base64");
        ResponseTemplate::new(201).set_body_json(json!({ "sha": git_blob_sha1(&bytes) }))
    }
}

/// Stateful single-responder GitHub mock supporting static or dynamic evidence trees, mutable PR
/// head SHA, review dismissal tracking, and readback tamper injection across `foreman-qa`,
/// `foreman-qad`, and `pair-cli`.
pub struct MockQaGitHub {
    pub evidence_repo: String,
    pub product_repo: String,
    pub pr: u64,
    pub head: Arc<Mutex<String>>,
    pub commit_ev: String,
    pub app_ids: AppIdentities,
    pub qa_app_slug: Option<&'static str>,
    pub att_text: String,
    pub tree_entries: Mutex<BTreeMap<String, (String, usize)>>,
    pub blob_sizes: Mutex<BTreeMap<String, usize>>,
    pub dynamic_trees: bool,
    pub include_default_checks: bool,
    pub tamper_contents: Arc<AtomicBool>,
    pub contents_calls: Arc<AtomicUsize>,
    pub reviews: Mutex<Vec<Value>>,
    pub next_rev_id: AtomicUsize,
    pub gate_check_id: u64,
}

pub struct MockQaGitHubSpec<'a> {
    pub evidence_repo: &'a str,
    pub product_repo: &'a str,
    pub pr: u64,
    pub head_sha: &'a str,
    pub commit_ev: &'a str,
    pub app_ids: AppIdentities,
    pub review_id_gh: usize,
    pub gate_check_id: u64,
}

pub struct MockQaBaseline<'a> {
    pub base_sha: &'a str,
    pub policy_digest: &'a str,
    pub obligations: &'a [String],
    pub files: &'a [(String, String, usize)],
}

impl MockQaGitHub {
    pub async fn mount_pipeline(
        server: &MockServer,
        spec: MockQaGitHubSpec<'_>,
        baseline: MockQaBaseline<'_>,
    ) {
        let attestation = json!({
            "head_sha": spec.head_sha,
            "base_sha": baseline.base_sha,
            "classification": "ui",
            "policy_digest": baseline.policy_digest,
            "obligations": baseline.obligations.iter().map(|id| json!({ "review_id": id })).collect::<Vec<_>>(),
        });
        let mut mock = Self::from_spec(
            spec,
            Some(format!("<!-- foreman-visual-attest:v1 -->\n{attestation}")),
        );
        mock.tree_entries = Mutex::new(
            baseline
                .files
                .iter()
                .map(|(path, sha, size)| (path.clone(), (sha.clone(), *size)))
                .collect(),
        );
        Mock::given(any()).respond_with(mock).mount(server).await;
    }

    /// Returns the shared head value used by subsequent mock pull request reads.
    pub async fn mount_dynamic(
        server: &MockServer,
        spec: MockQaGitHubSpec<'_>,
        att_text: Option<String>,
    ) -> Arc<Mutex<String>> {
        let mut mock = Self::from_spec(spec, att_text);
        mock.dynamic_trees = true;
        let head = Arc::clone(&mock.head);
        Mock::given(any()).respond_with(mock).mount(server).await;
        head
    }

    fn from_spec(spec: MockQaGitHubSpec<'_>, att_text: Option<String>) -> Self {
        Self {
            evidence_repo: spec.evidence_repo.to_owned(),
            product_repo: spec.product_repo.to_owned(),
            pr: spec.pr,
            head: Arc::new(Mutex::new(spec.head_sha.to_owned())),
            commit_ev: spec.commit_ev.to_owned(),
            app_ids: spec.app_ids,
            qa_app_slug: None,
            include_default_checks: att_text.is_some(),
            att_text: att_text.unwrap_or_default(),
            tree_entries: Mutex::new(BTreeMap::new()),
            blob_sizes: Mutex::new(BTreeMap::new()),
            dynamic_trees: false,
            tamper_contents: Arc::new(AtomicBool::new(false)),
            contents_calls: Arc::new(AtomicUsize::new(0)),
            reviews: Mutex::new(Vec::new()),
            next_rev_id: AtomicUsize::new(spec.review_id_gh),
            gate_check_id: spec.gate_check_id,
        }
    }
}

impl Respond for MockQaGitHub {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let j = |code: u16, body: Value| ResponseTemplate::new(code).set_body_json(body);
        let ev_base = format!("/repos/{}", self.evidence_repo);
        let prod_base = format!("/repos/{}", self.product_repo);
        let pr_path = format!("{prod_base}/pulls/{}", self.pr);
        let p = req.url.path();
        match (req.method.as_str(), p) {
            ("GET", x) if x == ev_base => {
                j(200, json!({ "private": true, "default_branch": "main" }))
            }
            ("GET", x) if x == format!("{ev_base}/git/ref/heads/main") => {
                j(200, json!({ "object": { "sha": "1".repeat(40) } }))
            }
            ("GET", x) if x.starts_with(&format!("{ev_base}/git/commits/")) => {
                j(200, json!({ "tree": { "sha": "2".repeat(40) } }))
            }
            ("POST", x) if x == format!("{ev_base}/git/blobs") => {
                let body: Value = serde_json::from_slice(&req.body).expect("blob json");
                let bytes = BASE64_STANDARD
                    .decode(body["content"].as_str().expect("base64 content"))
                    .expect("decode base64");
                let sha = git_blob_sha1(&bytes);
                if self.dynamic_trees {
                    self.blob_sizes
                        .lock()
                        .unwrap()
                        .insert(sha.clone(), bytes.len());
                }
                j(201, json!({ "sha": sha }))
            }
            ("POST", x) if x == format!("{ev_base}/git/trees") => {
                if self.dynamic_trees {
                    let body: Value = serde_json::from_slice(&req.body).expect("tree json");
                    let sizes = self.blob_sizes.lock().unwrap();
                    let mut tree = self.tree_entries.lock().unwrap();
                    for item in body["tree"].as_array().into_iter().flatten() {
                        if let (Some(path), Some(sha)) =
                            (item["path"].as_str(), item["sha"].as_str())
                        {
                            tree.insert(
                                path.to_owned(),
                                (sha.to_owned(), sizes.get(sha).copied().unwrap_or(1)),
                            );
                        }
                    }
                }
                j(201, json!({ "sha": "2".repeat(40) }))
            }
            ("POST", x) if x == format!("{ev_base}/git/commits") => {
                j(201, json!({ "sha": self.commit_ev }))
            }
            ("PATCH", x) if x == format!("{ev_base}/git/refs/heads/main") => {
                j(200, json!({ "object": { "sha": self.commit_ev } }))
            }
            ("GET", x) if x.starts_with(&format!("{ev_base}/contents/")) => {
                self.contents_calls.fetch_add(1, Ordering::SeqCst);
                let q = req.url.query().unwrap_or("");
                if !q.contains(&self.commit_ev) {
                    return j(404, json!({ "message": "Not Found" }));
                }
                let contents_prefix = format!("{ev_base}/contents/");
                let pfx = format!("{}/", x.strip_prefix(&contents_prefix).unwrap_or(x));
                let tamper = self.tamper_contents.load(Ordering::SeqCst);
                let rows = self
                    .tree_entries
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(path, _)| path.starts_with(&pfx))
                    .map(|(path, (sha, size))| {
                        let out_sha = if tamper { "f".repeat(40) } else { sha.clone() };
                        json!({ "type": "file", "path": path, "sha": out_sha, "size": size })
                    })
                    .collect();
                j(200, Value::Array(rows))
            }
            ("GET", x) if x == pr_path => {
                let h = self.head.lock().unwrap().clone();
                j(200, json!({ "head": { "sha": h } }))
            }
            ("GET", x) if x == format!("{pr_path}/reviews") => {
                j(200, Value::Array(self.reviews.lock().unwrap().clone()))
            }
            ("POST", x) if x == format!("{pr_path}/reviews") => {
                let b: Value = serde_json::from_slice(&req.body).unwrap();
                let id = self.next_rev_id.fetch_add(1, Ordering::SeqCst) as u64;
                let st = match b["event"].as_str().unwrap_or("") {
                    "APPROVE" => "APPROVED",
                    "REQUEST_CHANGES" => "CHANGES_REQUESTED",
                    _ => "COMMENTED",
                };
                let mut review = json!({
                    "id": id,
                    "state": st,
                    "commit_id": b["commit_id"],
                    "body": b["body"],
                });
                if let Some(slug) = self.qa_app_slug {
                    review["user"] = json!({ "login": format!("{slug}[bot]"), "type": "Bot" });
                } else {
                    review["performed_via_github_app"] = json!({ "id": self.app_ids.qa_app_id });
                }
                self.reviews.lock().unwrap().push(review);
                j(
                    200,
                    json!({ "id": id, "html_url": format!("https://github.com/{}/pull/{}#r-{id}", self.product_repo, self.pr) }),
                )
            }
            ("PUT", x) if x.ends_with("/dismissals") => {
                if let Some(id_str) = x
                    .strip_suffix("/dismissals")
                    .and_then(|rest| rest.rsplit('/').next())
                    && let Ok(dismiss_id) = id_str.parse::<u64>()
                {
                    for rev in self.reviews.lock().unwrap().iter_mut() {
                        if rev["id"].as_u64() == Some(dismiss_id) {
                            rev["state"] = json!("DISMISSED");
                        }
                    }
                }
                j(200, json!({ "state": "DISMISSED" }))
            }
            ("POST", x) if x == format!("{prod_base}/check-runs") => {
                j(201, json!({ "id": self.gate_check_id }))
            }
            ("GET", x) if x.ends_with("/check-runs") => {
                if !self.include_default_checks {
                    return j(200, json!({ "check_runs": [] }));
                }
                let h = self.head.lock().unwrap().clone();
                j(
                    200,
                    json!({ "check_runs": [
                        {
                            "id": 7001,
                            "name": "Visual QA classification",
                            "head_sha": h,
                            "external_id": format!("foreman-visual-attest:v1:{}:{h}", self.pr),
                            "status": "completed",
                            "conclusion": "success",
                            "app": { "id": self.app_ids.foreman_app_id },
                            "output": { "text": self.att_text }
                        },
                        {
                            "id": 7002,
                            "name": "Pair review",
                            "head_sha": h,
                            "external_id": "pair:1",
                            "status": "completed",
                            "conclusion": "success",
                            "app": { "id": self.app_ids.reviewer_app_id },
                            "output": { "text": "" }
                        }
                    ] }),
                )
            }
            _ => ResponseTemplate::new(404),
        }
    }
}
