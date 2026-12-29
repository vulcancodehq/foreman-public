mod app;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use foreman_git::RepoSlug;
use foreman_protocol::RpcError;
use foreman_protocol::diag::MAX_REPLAY_TIMEOUT_SECS;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

pub(super) use self::app::cleanup_budget;
use self::app::{AppSession, ReplayApp};
use super::jobs::Cancellation;
use super::{DiagService, check_cancelled, err};
use crate::browser::{
    BrowserError, BrowserShimDriver, BrowserStep, DEFAULT_FIXED_CLOCK_ISO, OpenTabRequest,
    WarmShimLease,
};
use crate::recipe::{BrowserProfile, BrowserTheme, ChecksRecipe, MAX_RECIPE_BYTES};
use crate::rpc::{
    ERR_BROWSER_ERROR, ERR_CANCELLED, ERR_RECIPE_INVALID, ERR_WORKSPACE_ERROR, ReplayParams,
    ReplayResponse, ReplayScenarioSpec, ScenarioCaptureResult,
};
use crate::workspace::WorkspaceLease;

const RECIPE_REPLAY_OVERHEAD_SECS: u64 = 60;

impl DiagService {
    pub(super) async fn run_replay(
        &self,
        jid: &str,
        slug: &RepoSlug,
        p: &ReplayParams,
        mut cancel: Cancellation,
    ) -> Result<ReplayResponse, RpcError> {
        check_cancelled(&cancel)?;
        let started = Instant::now();
        let mut budget_secs = p.timeout_secs.unwrap_or(self.config.default_timeout_secs);
        let mut specs = p.scenarios.clone();
        let recipe = if let Some(path) = p.recipe_path.as_deref() {
            let load = self.load_recipe(slug, &p.commit_sha, p.recipe_revision.as_deref(), path);
            let recipe = if p.app_origin.is_none() {
                before_deadline(
                    started + Duration::from_secs(MAX_REPLAY_TIMEOUT_SECS),
                    &mut cancel,
                    load,
                )
                .await?
            } else {
                load.await?
            };
            let resolve_bodies = self.resolve_route_bodies(
                slug,
                p.recipe_revision.as_deref().unwrap_or(&p.commit_sha),
                Path::new(path),
                &mut specs,
            );
            if p.app_origin.is_none() {
                budget_secs = budget_secs
                    .max(
                        recipe
                            .launch
                            .timeout_secs
                            .saturating_add(RECIPE_REPLAY_OVERHEAD_SECS),
                    )
                    .min(MAX_REPLAY_TIMEOUT_SECS);
                before_deadline(
                    started + Duration::from_secs(budget_secs),
                    &mut cancel,
                    resolve_bodies,
                )
                .await?;
            } else {
                resolve_bodies.await?;
            };
            Some(recipe)
        } else {
            None
        };
        let budget = Duration::from_secs(budget_secs);
        let outcome = if let Some(origin) = p.app_origin.as_deref() {
            let profile = recipe
                .map(|recipe| recipe.browser_profile)
                .or_else(|| p.browser_profile.clone())
                .unwrap_or_else(default_profile);
            let ws = self
                .workspaces
                .acquire_commit_workspace(slug, &p.commit_sha)
                .await
                .map_err(|error| err(ERR_WORKSPACE_ERROR, error))?;
            check_cancelled(&cancel)?;
            let deadline = Instant::now() + budget;
            let _lease =
                before_deadline(deadline, &mut cancel, self.warm_browser(&profile)).await?;
            let ctx = self.tab_context(p, profile, origin, deadline);
            let (scenarios, timed_out) =
                run_scenarios(ctx, &specs, &ws, &mut cancel, self.replay_grace()).await?;
            ReplayOutcome::new(scenarios, timed_out, &ws)
        } else {
            let recipe = recipe.ok_or_else(|| err(ERR_RECIPE_INVALID, "missing replay recipe"))?;
            let source = ReplaySource {
                job_id: jid,
                slug,
                params: p,
                specs: &specs,
            };
            self.run_recipe_replay(source, recipe, started + budget, &mut cancel)
                .await?
        };
        Ok(outcome.response(jid, p))
    }

    async fn run_recipe_replay(
        &self,
        source: ReplaySource<'_>,
        recipe: ChecksRecipe,
        deadline: Instant,
        cancel: &mut Cancellation,
    ) -> Result<ReplayOutcome, RpcError> {
        let ReplaySource {
            job_id,
            slug,
            params,
            specs,
        } = source;
        for id in specs.iter().filter_map(|spec| spec.check_id.as_deref()) {
            if recipe.find_check(id).is_none() {
                return Err(err(ERR_RECIPE_INVALID, format!("check `{id}` missing")));
            }
        }
        let provision = async {
            self.workspaces
                .provision_isolated_workspace(slug, &params.commit_sha, job_id)
                .await
                .map_err(|error| err(ERR_WORKSPACE_ERROR, error))
        };
        let ws = before_deadline(deadline, cancel, provision).await?;
        let recipe_dir = params
            .recipe_path
            .as_deref()
            .and_then(|path| Path::new(path).parent())
            .unwrap_or(Path::new(""));
        let mut app = ReplayApp::prepare(
            ws,
            &self.config,
            &self.base_env,
            (job_id, recipe_dir),
            recipe.cleanup.argv.clone(),
        )
        .await?;
        let result = async {
            let app = app.session()?;
            app.start(&recipe, deadline, cancel).await?;
            let ctx = self.tab_context(
                params,
                recipe.browser_profile.clone(),
                app.origin(),
                deadline,
            );
            self.capture_recipe_scenarios(app, &recipe, (ctx, specs), cancel)
                .await
        }
        .await;
        let cleanup = app.finish().await;
        if let Err(error) = &cleanup {
            tracing::warn!(repo = %params.repo, %job_id, reason = %error.message, "Visual QA replay cleanup failed");
        }
        result.and_then(|outcome| cleanup.map(|()| outcome))
    }

    async fn capture_recipe_scenarios(
        &self,
        app: &AppSession,
        recipe: &ChecksRecipe,
        (ctx, specs): (Arc<TabCtx>, &[ReplayScenarioSpec]),
        cancel: &mut Cancellation,
    ) -> Result<ReplayOutcome, RpcError> {
        let deadline = ctx.deadline;
        let mut captures = Vec::with_capacity(specs.len());
        let mut timed_out = false;
        for spec in specs {
            if let Some(check) = spec
                .check_id
                .as_deref()
                .and_then(|id| recipe.find_check(id))
            {
                app.drive(check, spec.state.as_ref(), deadline, cancel)
                    .await?;
            }
            let _lease = before_deadline(deadline, cancel, self.warm_browser(&ctx.prof)).await?;
            let (captured, expired) = run_scenarios(
                ctx.clone(),
                std::slice::from_ref(spec),
                app.workspace(),
                cancel,
                self.replay_grace(),
            )
            .await?;
            captures.extend(captured);
            if expired {
                timed_out = true;
                break;
            }
        }
        if timed_out {
            captures.extend(specs[captures.len()..].iter().map(|spec| {
                ScenarioCaptureResult::failed(
                    spec.scenario_id.clone(),
                    spec.viewport_key.clone(),
                    true,
                    "timed out",
                )
            }));
        }
        check_cancelled(cancel)?;
        Ok(ReplayOutcome::new(captures, timed_out, app.workspace()))
    }

    async fn resolve_route_bodies(
        &self,
        slug: &RepoSlug,
        revision: &str,
        recipe_path: &Path,
        specs: &mut [ReplayScenarioSpec],
    ) -> Result<(), RpcError> {
        let dir = recipe_path.parent().unwrap_or(Path::new(""));
        let mut total = 0;
        for step in specs.iter_mut().flat_map(|spec| &mut spec.steps) {
            let BrowserStep::Route {
                body_file,
                body,
                content_type,
                ..
            } = step
            else {
                continue;
            };
            let Some(file) = body_file.take() else {
                continue;
            };
            let path = dir.join(file);
            let raw = self
                .workspaces
                .mirrors()
                .cat_file(slug, revision, &path.to_string_lossy(), MAX_RECIPE_BYTES)
                .await
                .map_err(|error| err(ERR_RECIPE_INVALID, error))?;
            total += raw.len();
            if total > 4 * 1024 * 1024 {
                return Err(err(
                    ERR_RECIPE_INVALID,
                    "replay route bodies exceed the byte limit",
                ));
            }
            *body = Some(String::from_utf8(raw).map_err(|error| err(ERR_RECIPE_INVALID, error))?);
            content_type.get_or_insert_with(|| route_content_type(&path).into());
        }
        Ok(())
    }

    async fn warm_browser(&self, profile: &BrowserProfile) -> Result<WarmShimLease, RpcError> {
        self.browser
            .lease_warm(profile)
            .await
            .map_err(|error| err(ERR_BROWSER_ERROR, error))
    }

    fn replay_grace(&self) -> Duration {
        Duration::from_secs(self.config.cleanup_grace_secs)
    }

    fn tab_context(
        &self,
        p: &ReplayParams,
        prof: BrowserProfile,
        origin: &str,
        deadline: Instant,
    ) -> Arc<TabCtx> {
        Arc::new(TabCtx {
            tabs: Arc::clone(&self.tab_slots),
            browser: Arc::clone(&self.browser),
            prof,
            origin: origin.into(),
            clock_iso: p
                .fixed_clock_iso
                .clone()
                .unwrap_or_else(|| DEFAULT_FIXED_CLOCK_ISO.into()),
            deadline,
        })
    }
}

struct ReplaySource<'a> {
    job_id: &'a str,
    slug: &'a RepoSlug,
    params: &'a ReplayParams,
    specs: &'a [ReplayScenarioSpec],
}

struct ReplayOutcome {
    scenarios: Vec<ScenarioCaptureResult>,
    timed_out: bool,
    dep_manifest_hash: Option<String>,
    seed_reused: bool,
}

impl ReplayOutcome {
    fn new(scenarios: Vec<ScenarioCaptureResult>, timed_out: bool, ws: &WorkspaceLease) -> Self {
        Self {
            scenarios,
            timed_out,
            dep_manifest_hash: ws.dep_manifest_hash().map(str::to_owned),
            seed_reused: ws.seed_reused(),
        }
    }

    fn response(self, jid: &str, p: &ReplayParams) -> ReplayResponse {
        let Self {
            scenarios,
            timed_out,
            dep_manifest_hash,
            seed_reused,
        } = self;
        let timed_out = timed_out || scenarios.iter().any(|s| s.timed_out);
        let exit_code = match (timed_out, scenarios.iter().any(|s| s.exit_code != 0)) {
            (true, _) => -1,
            (false, true) => 1,
            (false, false) => 0,
        };
        let ok = scenarios.iter().filter(|s| s.exit_code == 0).count();
        let sha_short = &p.commit_sha[..p.commit_sha.len().min(12)];
        let mut summary = format!(
            "replayed {ok}/{} on {}@{sha_short}",
            p.scenarios.len(),
            p.repo
        );
        let (scenarios, screenshot_png_b64, measurements_json) = if p.is_batch {
            (scenarios, None, None)
        } else {
            let first = scenarios.into_iter().next().unwrap_or_default();
            if let Some(error) = first.error {
                summary.push_str(": ");
                summary.push_str(&error);
            }
            (
                Vec::new(),
                first.screenshot_png_b64,
                first.measurements_json,
            )
        };
        ReplayResponse {
            job_id: jid.into(),
            exit_code,
            timed_out,
            screenshot_png_b64,
            measurements_json,
            scenarios,
            stdout_summary: summary,
            artifacts_dir: None,
            dep_manifest_hash,
            seed_reused,
        }
    }
}

fn default_profile() -> BrowserProfile {
    BrowserProfile {
        locale: "en-US".into(),
        timezone: "UTC".into(),
        theme: BrowserTheme::Light,
        fonts: vec!["Inter".into()],
        playwright_version: "1.52.0".into(),
        browser_version: "136.0".into(),
    }
}

fn route_content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("json") => "application/json",
        Some("html") => "text/html",
        Some("xml") => "application/xml",
        Some("js" | "mjs") => "text/javascript",
        Some("css") => "text/css",
        Some("svg") => "image/svg+xml",
        _ => "text/plain",
    }
}

async fn before_deadline<T>(
    deadline: Instant,
    cancel: &mut Cancellation,
    work: impl Future<Output = Result<T, RpcError>>,
) -> Result<T, RpcError> {
    tokio::select! {
        biased;
        reason = cancellation_reason(cancel) => Err(err(ERR_CANCELLED, reason)),
        result = timeout_at(deadline, work) => result.map_err(|_| err(ERR_WORKSPACE_ERROR, "replay deadline expired"))?,
    }
}

async fn run_scenarios(
    ctx: Arc<TabCtx>,
    specs: &[ReplayScenarioSpec],
    ws: &WorkspaceLease,
    cancel: &mut Cancellation,
    grace: Duration,
) -> Result<(Vec<ScenarioCaptureResult>, bool), RpcError> {
    let (tab_cancel_tx, tab_cancel_rx) = watch::channel(None::<String>);
    let mut set = JoinSet::new();
    for (i, sc) in specs.iter().cloned().enumerate() {
        let (c, lease, rx) = (Arc::clone(&ctx), ws.clone(), tab_cancel_rx.clone());
        set.spawn(async move {
            let _l = lease;
            (i, run_tab(c, sc, rx).await)
        });
    }
    let mut results: Vec<Option<ScenarioCaptureResult>> = vec![None; specs.len()];
    let timed_out = loop {
        tokio::select! {
            biased;
            reason = cancellation_reason(cancel) => {
                let _ = tab_cancel_tx.send(Some(reason.clone()));
                drain_tabs_cooperatively(&mut set, grace).await;
                return Err(err(ERR_CANCELLED, reason));
            },
            () = tokio::time::sleep_until(ctx.deadline) => {
                let _ = tab_cancel_tx.send(Some("deadline exceeded".into()));
                drain_tabs_cooperatively(&mut set, grace).await;
                break true;
            }
            next = set.join_next() => {
                let Some(next) = next else { break false };
                record_tab_result(&mut results, next);
            }
        }
    };
    Ok((collect_scenarios(results, specs, timed_out), timed_out))
}

async fn cancellation_reason(cancel: &mut Cancellation) -> String {
    cancel
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|reason| reason.clone())
        .unwrap_or_else(|| "cancelled".into())
}

fn record_tab_result(
    results: &mut [Option<ScenarioCaptureResult>],
    outcome: Result<(usize, ScenarioCaptureResult), tokio::task::JoinError>,
) {
    match outcome {
        Ok((index, result)) => results[index] = Some(result),
        Err(error) if error.is_panic() => tracing::error!(%error, "replay tab worker panicked"),
        Err(_) => {}
    }
}

fn collect_scenarios(
    results: Vec<Option<ScenarioCaptureResult>>,
    specs: &[ReplayScenarioSpec],
    timed_out: bool,
) -> Vec<ScenarioCaptureResult> {
    results
        .into_iter()
        .zip(specs)
        .map(|(result, spec)| {
            result.unwrap_or_else(|| {
                ScenarioCaptureResult::failed(
                    spec.scenario_id.clone(),
                    spec.viewport_key.clone(),
                    timed_out,
                    if timed_out {
                        "timed out"
                    } else {
                        "tab worker failed"
                    },
                )
            })
        })
        .collect()
}

async fn drain_tabs_cooperatively<T: 'static>(set: &mut JoinSet<T>, grace: Duration) {
    let wait = async { while set.join_next().await.is_some() {} };
    if tokio::time::timeout(grace, wait).await.is_err() {
        set.abort_all();
        while set.join_next().await.is_some() {}
    }
}

struct TabCtx {
    tabs: Arc<Semaphore>,
    browser: Arc<dyn BrowserShimDriver>,
    prof: BrowserProfile,
    origin: String,
    clock_iso: String,
    deadline: Instant,
}

struct TabRelease<'a>(&'a dyn BrowserShimDriver, String);

impl Drop for TabRelease<'_> {
    fn drop(&mut self) {
        self.0.release_tab(&self.1);
    }
}

async fn run_tab(
    c: Arc<TabCtx>,
    sc: ReplayScenarioSpec,
    mut cancel: Cancellation,
) -> ScenarioCaptureResult {
    let (sid, vkey) = (sc.scenario_id.clone(), sc.viewport_key.clone());
    match run_tab_inner(&c, &sc, &mut cancel).await {
        Ok((png, mjson)) => ScenarioCaptureResult {
            scenario_id: sid,
            viewport_key: vkey,
            screenshot_png_b64: png,
            measurements_json: mjson,
            ..Default::default()
        },
        Err((to, msg)) => ScenarioCaptureResult::failed(sid, vkey, to, msg),
    }
}

async fn run_tab_inner(
    c: &TabCtx,
    sc: &ReplayScenarioSpec,
    cancel: &mut Cancellation,
) -> Result<(Option<String>, Option<String>), (bool, String)> {
    if cancel.borrow().is_some() {
        return Err((false, "cancelled".into()));
    }
    let _permit = tokio::select! {
        biased;
        _ = cancel.changed() => return Err((false, "cancelled".into())),
        r = timeout_at(c.deadline, Arc::clone(&c.tabs).acquire_owned()) => match r {
            Ok(Ok(p)) => p,
            Ok(Err(_)) => return Err((false, "tab pool closed".into())),
            Err(_) => return Err((true, "tab slot timeout".into())),
        }
    };
    let client_tab_id = format!("tab-{}", Uuid::new_v4());
    let _release = TabRelease(c.browser.as_ref(), client_tab_id.clone());
    let req = OpenTabRequest {
        tab_id: Some(client_tab_id.clone()),
        app_origin: c.origin.clone(),
        viewport_width: sc.viewport_width,
        viewport_height: sc.viewport_height,
        device_scale_factor: sc.device_scale_factor,
        locale: c.prof.locale.clone(),
        timezone: c.prof.timezone.clone(),
        color_scheme: c.prof.theme.as_str().into(),
        reduced_motion: "reduce".into(),
        service_workers: "block".into(),
        fixed_clock_iso: c.clock_iso.clone(),
    };
    let tab = match tokio::select! {
        biased;
        _ = cancel.changed() => Err((false, "cancelled".into())),
        r = timeout_at(c.deadline, c.browser.open_tab(req)) => match r {
            Ok(Ok(tab)) => Ok(tab),
            Ok(Err(e)) => Err((matches!(e, BrowserError::Timeout(_)), e.to_string())),
            Err(_) => Err((true, "open_tab timeout".into())),
        }
    } {
        Ok(tab) => tab,
        Err(open_err) => {
            let _ =
                tokio::time::timeout(Duration::from_secs(3), c.browser.close_tab(&client_tab_id))
                    .await;
            return Err(open_err);
        }
    };
    let step_out = async {
        let (mut png, mut meas) = (None, Vec::new());
        for step in &sc.steps {
            if cancel.borrow().is_some() {
                return Err((false, "cancelled".into()));
            }
            let r = tokio::select! {
                biased;
                _ = cancel.changed() => return Err((false, "cancelled".into())),
                r = timeout_at(c.deadline, c.browser.step(&tab.tab_id, step)) => r
                    .map_err(|_| (true, "deadline exceeded".into()))?
                    .map_err(|e| (matches!(e, BrowserError::Timeout(_)), e.to_string()))?,
            };
            if r.screenshot_png_b64.is_some() {
                png = r.screenshot_png_b64;
            }
            if let Some(m) = r.measurement {
                meas.push(m);
            }
        }
        let mjson = match meas.len() {
            0 => None,
            1 => serde_json::to_string(&meas[0]).ok(),
            _ => serde_json::to_string(&meas).ok(),
        };
        Ok((png, mjson))
    }
    .await;
    let _ = tokio::time::timeout(Duration::from_secs(3), c.browser.close_tab(&tab.tab_id)).await;
    step_out
}
