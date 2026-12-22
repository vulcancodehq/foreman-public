use std::path::Path;

use foreman_protocol::{diag::MAX_REPLAY_STEPS, is_clean_relative_path};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Scope {
    #[default]
    Viewport,
    FullPage,
    Region,
}

pub(super) fn capture_steps(check: &Value, scope: Scope) -> Result<Vec<Value>, String> {
    let captures = check["captures"]
        .as_array()
        .ok_or("captures must be an array")?;
    let last = captures
        .iter()
        .rposition(|capture| capture["op"] == "screenshot")
        .ok_or("captures contain no screenshot")?;
    let target = &captures[last];
    let matching_scope = match scope {
        Scope::Region => !target["region"].is_null(),
        Scope::Viewport | Scope::FullPage => ["region", "click", "scroll"]
            .iter()
            .all(|key| target.get(*key).is_none()),
    };
    if !matching_scope {
        return Err("last screenshot does not match the reference scope".into());
    }
    let mut steps = Vec::new();
    let mut navigates = captures.iter().any(|capture| capture["op"] == "navigate");
    for (index, capture) in captures.iter().enumerate() {
        let op = required(capture, "op")?;
        let named = |map| lookup(check, map, required(capture, "name")?);
        if !navigates && !matches!(op, "route" | "release") {
            steps.push(json!({"action": "navigate", "url": "/"}));
            navigates = true;
        }
        let step = match op {
            "navigate" => json!({"action": "navigate", "url": required(capture, "path")?}),
            "route" => route(named("routes")?)?,
            "release" => {
                json!({"action": "release", "url_pattern": route_pattern(named("routes")?)?})
            }
            "wait" => {
                let wait = named("waits")?;
                json!({"action": "wait", "selector": required(wait, "selector")?,
                    "state": required(wait, "state")?, "timeout_ms": wait.get("timeout_ms").or_else(|| wait.get("timeoutMs"))})
            }
            "hover" | "focus" | "click" => {
                let map = match op {
                    "hover" => "hovers",
                    "focus" => "focuses",
                    _ => "clicks",
                };
                json!({"action": op, "selector": required(named(map)?, "selector")?})
            }
            "press" => json!({"action": "press", "key": required(capture, "key")?}),
            "measure" => {
                let name = required(capture, "name")?;
                let measurement = named("measurements")?;
                if !measurement["selector"].is_null() || !measurement["property"].is_null() {
                    json!({"action": "measurement", "name": name,
                        "selector": required(measurement, "selector")?, "property": required(measurement, "property")?})
                } else {
                    json!({"action": "measurement", "name": name, "expression": required(measurement, "expression")?})
                }
            }
            "screenshot" => screenshot(
                &mut steps,
                check,
                capture,
                index == last && scope == Scope::FullPage,
            )?,
            _ => return Err(format!("unsupported capture operation {op:?}")),
        };
        steps.push(step);
        if steps.len() > MAX_REPLAY_STEPS {
            return Err("replay step limit exceeded".into());
        }
    }
    Ok(steps)
}

fn required<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value[key]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| format!("missing or invalid capture field {key:?}"))
}

fn lookup<'a>(check: &'a Value, map: &str, name: &str) -> Result<&'a Value, String> {
    check[map]
        .get(name)
        .ok_or_else(|| format!("capture references an unknown {map} entry {name:?}"))
}

fn route_pattern(rule: &Value) -> Result<&str, String> {
    required(
        rule,
        if rule.get("path").is_some() {
            "path"
        } else {
            "url_pattern"
        },
    )
}

fn route(rule: &Value) -> Result<Value, String> {
    let action = rule["action"].as_str().unwrap_or("fulfill");
    if !matches!(action, "hold" | "fulfill" | "abort") {
        return Err(format!("unsupported capture route action {action:?}"));
    }
    let content_type = rule.get("content_type").or_else(|| rule.get("contentType"));
    let mut file = rule["bodyFile"]
        .as_str()
        .or_else(|| rule["body_file"].as_str());
    let mut body = rule.get("body").filter(|body| !body.is_null());
    if file.is_none()
        && content_type.is_none()
        && let Some(path) = body.and_then(Value::as_str)
        && is_clean_relative_path(path)
        && !path.chars().any(char::is_whitespace)
        && Path::new(path)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                !ext.is_empty() && ext.bytes().all(|byte| byte.is_ascii_alphanumeric())
            })
    {
        file = Some(path);
        body = None;
    }
    if file.is_some_and(|path| !is_clean_relative_path(path)) || file.is_some() && body.is_some() {
        return Err("invalid capture route body file".into());
    }
    let body = body.map(|body| {
        body.as_str()
            .map_or_else(|| body.to_string(), str::to_owned)
    });
    Ok(
        json!({"action": "route", "url_pattern": route_pattern(rule)?,
        "status": rule["status"].as_u64().unwrap_or(200), "content_type": content_type,
        "hold": action == "hold", "abort": action == "abort", "body": body, "body_file": file}),
    )
}

fn screenshot(
    steps: &mut Vec<Value>,
    check: &Value,
    capture: &Value,
    full_page: bool,
) -> Result<Value, String> {
    if !capture["click"].is_null() {
        let click = lookup(check, "clicks", required(capture, "click")?)?;
        steps.push(json!({"action": "click", "selector": required(click, "selector")?}));
    }
    if !capture["scroll"].is_null() {
        let scroll = lookup(check, "scrolls", required(capture, "scroll")?)?;
        let y = scroll["y"]
            .as_i64()
            .or_else(|| scroll["top"].as_i64())
            .or_else(|| scroll["to"].as_i64());
        let block = scroll["block"]
            .as_str()
            .or_else(|| (scroll["to"] == "end").then_some("end"));
        steps.push(json!({"action": "scroll", "selector": scroll["selector"],
            "x": scroll["x"], "y": y, "block": block, "restore": true}));
    }
    let selector = if capture["region"].is_null() {
        None
    } else {
        let region = lookup(check, "regions", required(capture, "region")?)?;
        let selector = region
            .as_str()
            .map_or_else(|| required(region, "selector"), Ok)?;
        steps.push(json!({"action": "wait", "selector": selector, "state": "visible"}));
        Some(selector)
    };
    let mut step = json!({"action": "screenshot", "full_page": full_page});
    if let Some(selector) = selector {
        step["selector"] = json!(selector);
    }
    Ok(step)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replays_reviewed_interactions_and_keeps_the_viewport_capture() {
        let check = json!({
            "recording": "video",
            "routes": {
                "pending": {"path": "/api/summary", "action": "hold"},
                "failure": {"url_pattern": "**/api/details", "action": "fulfill", "status": 503, "bodyFile": "fixtures/failure.json"},
                "offline": {"path": "/api/history", "action": "abort"}
            },
            "waits": {"spinner": {"selector": "#spinner", "state": "visible", "timeout_ms": 250}},
            "hovers": {"help": {"selector": "#help"}},
            "focuses": {"help": {"selector": "#help"}},
            "clicks": {"open": {"selector": "#open"}},
            "scrolls": {"end": {"selector": "#output", "to": "end"}},
            "regions": {"output": "#output"},
            "measurements": {"width": {"selector": "#output", "property": "width", "expression": "legacy"}},
            "captures": [
                {"op": "route", "name": "pending"}, {"op": "route", "name": "failure"},
                {"op": "route", "name": "offline"}, {"op": "navigate", "path": "/items"},
                {"op": "wait", "name": "spinner"}, {"op": "hover", "name": "help"},
                {"op": "focus", "name": "help"}, {"op": "press", "key": "Tab"},
                {"op": "measure", "name": "width"},
                {"op": "screenshot", "name": "output", "region": "output", "click": "open", "scroll": "end"},
                {"op": "screenshot", "name": "viewport"}, {"op": "release", "name": "pending"}
            ]
        });
        let steps = capture_steps(&check, Scope::Viewport).unwrap();
        assert_eq!(
            steps
                .iter()
                .map(|step| step["action"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "route",
                "route",
                "route",
                "navigate",
                "wait",
                "hover",
                "focus",
                "press",
                "measurement",
                "click",
                "scroll",
                "wait",
                "screenshot",
                "screenshot",
                "release",
            ]
        );
        assert_eq!(steps[0]["hold"], true);
        assert_eq!(steps[1]["body_file"], "fixtures/failure.json");
        assert_eq!(steps[1]["status"], 503);
        assert_eq!(steps[2]["abort"], true);
        assert_eq!(steps[4]["timeout_ms"], 250);
        assert_eq!(
            steps[8],
            json!({"action": "measurement", "name": "width", "selector": "#output", "property": "width"})
        );
        assert_eq!(steps[9]["selector"], "#open");
        assert_eq!(steps[10]["block"], "end");
        assert_eq!(
            steps[12],
            json!({"action": "screenshot", "selector": "#output", "full_page": false})
        );
        assert_eq!(
            steps[13],
            json!({"action": "screenshot", "full_page": false})
        );
        assert_eq!(steps[14]["url_pattern"], "/api/summary");
    }

    #[test]
    fn returns_the_declared_screenshot_scope() {
        for (scope, mut screenshot, expected) in [
            (
                Scope::Viewport,
                json!({}),
                Some(json!({"action":"screenshot", "full_page":false})),
            ),
            (
                Scope::FullPage,
                json!({}),
                Some(json!({"action":"screenshot", "full_page":true})),
            ),
            (
                Scope::Region,
                json!({"region": "panel"}),
                Some(json!({"action":"screenshot", "selector":"#panel", "full_page":false})),
            ),
            (Scope::Viewport, json!({"region": "panel"}), None),
            (Scope::Viewport, json!({"click": "open"}), None),
            (Scope::FullPage, json!({"scroll": "end"}), None),
            (Scope::Viewport, json!({"click": null}), None),
            (Scope::Region, json!({}), None),
        ] {
            screenshot["op"] = json!("screenshot");
            screenshot["name"] = json!("panel");
            let check = json!({
                "regions": {"panel": "#panel"},
                "clicks": {"open": {"selector": "#open"}},
                "scrolls": {"end": {"selector": "#panel", "to": "end"}},
                "captures": [screenshot],
            });
            assert_eq!(
                capture_steps(&check, scope)
                    .ok()
                    .and_then(|mut steps| steps.pop()),
                expected
            );
        }
    }
}
