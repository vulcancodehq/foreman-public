use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR};
use serde_json::Value;
use tempfile::TempDir;

use super::run_pair;

#[test]
fn pair_qa_scenario_validate_covers_valid_digest_evaluator_symlink_and_unverifiable() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("design");
    fs::create_dir_all(&dir).unwrap();
    let png_bytes = b"\x89PNG\r\n\x1a\nfake-reference-bytes";
    let png_path = dir.join("empty.png");
    fs::write(&png_path, png_bytes).unwrap();
    let png_sha = foreman_protocol::sha256_hex(png_bytes);
    let sha40 = "a".repeat(40);
    let key_digest = foreman_protocol::sha256_hex(b"secret-answer-key");

    let valid_scenario = serde_json::json!({
        "version": 1,
        "issue": 42,
        "repository": "example/app",
        "implementation": { "commit": sha40 },
        "reference": {
            "kind": "approved_design",
            "revision": "design-v1",
            "sha256": png_sha,
            "path": "empty.png",
            "scope": "viewport"
        },
        "state": { "scenario": "home", "id": "empty" },
        "viewport": { "width": 1280, "height": 720, "scale": 2 },
        "fixture": { "identity": "seed-v1" },
        "recipe": { "reference": "skills/verify-app#home-empty", "revision": "declaration" },
        "acceptance": {
            "details": ["Empty state card is centered at 1280px with rendered-fonts check."],
            "accepted_differences": []
        },
        "evaluator": { "key_digest": key_digest, "key_ref": "private/eval.json" }
    });
    let valid_path = dir.join("valid.json");
    fs::write(
        &valid_path,
        serde_json::to_string_pretty(&valid_scenario).unwrap(),
    )
    .unwrap();

    let (code, stdout, stderr) = run_pair(
        &[
            "qa-scenario",
            "validate",
            valid_path.to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    assert_eq!(code, EXIT_OK, "valid scenario failed: {stderr}\n{stdout}");
    let out: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(out["ok"], true);
    assert!(foreman_protocol::is_sha256_hex(
        out["review_id"].as_str().unwrap()
    ));

    let mut bad_sha = valid_scenario.clone();
    bad_sha["reference"]["sha256"] = serde_json::json!("b".repeat(64));
    let bad_sha_path = dir.join("bad-sha.json");
    fs::write(&bad_sha_path, serde_json::to_string(&bad_sha).unwrap()).unwrap();
    let (code, stdout, _) = run_pair(
        &[
            "qa-scenario",
            "validate",
            bad_sha_path.to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    assert_eq!(code, EXIT_FINDINGS);
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        parsed["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["code"] == "reference_digest_mismatch")
    );

    let mut leaked = valid_scenario.clone();
    leaked["acceptance"]["details"] = serde_json::json!([
        "secret-answer-key",
        "Shows layout at 1440px when offline on macOS"
    ]);
    let leaked_path = dir.join("leaked.json");
    fs::write(&leaked_path, serde_json::to_string(&leaked).unwrap()).unwrap();
    let (code, stdout, _) = run_pair(
        &[
            "qa-scenario",
            "validate",
            leaked_path.to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    assert_eq!(code, EXIT_FINDINGS);
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    let codes: Vec<&str> = parsed["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["code"].as_str())
        .collect();
    assert!(codes.contains(&"evaluator_content"), "codes: {codes:?}");
    assert!(codes.contains(&"unverifiable_detail"), "codes: {codes:?}");

    let outside = tmp.path().join("outside.png");
    fs::write(&outside, png_bytes).unwrap();
    symlink("../outside.png", dir.join("escape.png")).unwrap();
    symlink("..", dir.join("outside-dir")).unwrap();
    fs::create_dir(dir.join("images")).unwrap();
    fs::write(dir.join("images/reference.png"), png_bytes).unwrap();
    symlink("images", dir.join("inside-alias")).unwrap();
    let escaped_path = dir.join("escaped.json");
    for (reference, expected) in [
        ("images/reference.png", EXIT_OK),
        ("escape.png", EXIT_FINDINGS),
        ("outside-dir/outside.png", EXIT_FINDINGS),
        ("inside-alias/reference.png", EXIT_FINDINGS),
        ("../outside.png", EXIT_FINDINGS),
        (outside.to_str().unwrap(), EXIT_FINDINGS),
    ] {
        let mut scenario = valid_scenario.clone();
        scenario["reference"]["path"] = serde_json::json!(reference);
        fs::write(&escaped_path, scenario.to_string()).unwrap();
        let (code, stdout, stderr) = run_pair(
            &[
                "qa-scenario",
                "validate",
                escaped_path.to_str().unwrap(),
                "--json",
            ],
            &[],
        );
        assert_eq!(code, expected, "{reference}: {stderr}\n{stdout}");
        let parsed: Value = serde_json::from_str(&stdout).unwrap();
        if expected == EXIT_FINDINGS {
            assert_eq!(parsed["findings"][0]["code"], "reference_path");
        }
    }

    let broken_path = dir.join("broken.json");
    fs::write(&broken_path, "{not-json").unwrap();
    let (code, stdout, _) = run_pair(
        &[
            "qa-scenario",
            "validate",
            broken_path.to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    assert_eq!(code, EXIT_FINDINGS);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["findings"][0]["code"],
        "invalid_json"
    );

    let (code, _, _) = run_pair(
        &[
            "qa-scenario",
            "validate",
            dir.join("missing.json").to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);
}

#[test]
fn pair_qa_mockup_render_invokes_shim_safely_and_validates_args() {
    let tmp = TempDir::new().unwrap();
    let recipe_dir = tmp.path().join("recipe");
    fs::create_dir_all(&recipe_dir).unwrap();
    fs::write(
        recipe_dir.join("checks.json"),
        serde_json::json!({
            "version": 1,
            "profile": {
                "locale": "en-US",
                "timezone": "UTC",
                "theme": "light",
                "fonts": ["Test Sans"],
                "playwright_version": "1.50.0",
                "browser_version": "133.0.0"
            },
            "checks": [{ "id": "empty-state" }]
        })
        .to_string(),
    )
    .unwrap();
    let page = tmp.path().join("mockup.html");
    fs::write(&page, "<!doctype html><html><body>hi</body></html>").unwrap();
    let out_png = tmp.path().join("empty.png");

    let pw_dir = tmp.path().join("playwright");
    fs::create_dir_all(&pw_dir).unwrap();
    fs::write(pw_dir.join("package.json"), r#"{"version":"1.50.0"}"#).unwrap();
    fs::write(
        pw_dir.join("index.mjs"),
        r#"
export const chromium = {
  executablePath: () => "/fake/chrome",
  async launchPersistentContext() {
    const page = {
      on() {},
      async goto() {},
      async evaluate(fn, arg) {
        if (String(fn).includes("fonts.check")) return arg === "Test Sans";
        return undefined;
      },
      async screenshot() { return Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]); },
    };
    return {
      browser: () => ({ version: () => "133.0.0" }),
      async route() {},
      async routeWebSocket() {},
      pages: () => [page],
      async newCDPSession() {
        return {
          async send(m) {
            if (m === "DOM.getDocument") return { root: { nodeId: 1 } };
            if (m === "DOM.querySelectorAll") return { nodeIds: [1] };
            if (m === "CSS.getPlatformFontsForNode") return { fonts: [{ familyName: "Test Sans" }] };
            return {};
          },
          async detach() {},
        };
      },
      async close() {},
    };
  },
};
"#,
    )
    .unwrap();

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let shim_path = repo_root.join("scripts/qa/qa-mockup-shim.mjs");
    assert!(shim_path.is_file(), "missing {}", shim_path.display());

    let recipe_arg = format!("{}#empty-state", recipe_dir.display());
    let (code, stdout, stderr) = run_pair(
        &[
            "qa-mockup",
            "render",
            page.to_str().unwrap(),
            "--recipe",
            &recipe_arg,
            "--width",
            "1280",
            "--height",
            "720",
            "--scale",
            "2",
            "--out",
            out_png.to_str().unwrap(),
            "--playwright",
            pw_dir.to_str().unwrap(),
            "--state-query",
            "?state=empty",
            "--json",
        ],
        &[("FOREMAN_QA_MOCKUP_SHIM", shim_path.to_str().unwrap())],
    );
    assert_eq!(code, EXIT_OK, "qa-mockup render failed: {stderr}\n{stdout}");
    assert!(out_png.is_file());
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["pixel_width"], 2560);
    assert_eq!(parsed["pixel_height"], 1440);
    assert_eq!(parsed["fonts_rendered"], serde_json::json!(["Test Sans"]));

    let (code, _, _) = run_pair(
        &[
            "qa-mockup",
            "render",
            page.to_str().unwrap(),
            "--recipe",
            &recipe_arg,
            "--width",
            "1280",
            "--height",
            "720",
            "--out",
            out_png.to_str().unwrap(),
            "--playwright",
            "relative/playwright",
        ],
        &[("FOREMAN_QA_MOCKUP_SHIM", shim_path.to_str().unwrap())],
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);
}
