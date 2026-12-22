#!/usr/bin/env node
import { parseArgs } from "node:util";
import { readFile, realpath } from "node:fs/promises";
import { resolve, relative, isAbsolute } from "node:path";
import { fileURLToPath } from "node:url";
import { realpathSync } from "node:fs";
import { sha256 } from "./lib/canonical.mjs";
import {
  validateManifest,
  validateSnapshot,
  validateSpecification,
} from "./lib/validate.mjs";
import { project } from "./lib/projection.mjs";
import { lintProjection, runFile } from "./lib/foreman.mjs";
import {
  readLive,
  internalSnapshot,
  classifyFindings,
  previewFacts,
  compareFacts,
} from "./lib/live.mjs";
import { applyBatch, filterOwnedLive } from "./lib/apply.mjs";
import { publishBatch } from "./lib/release.mjs";
import {
  checkReceipt,
  checkStateLocation,
  readReceipt,
  receiptDirectory,
} from "./lib/receipt.mjs";

const disclaimer =
  "Structural validation does not establish product correctness. Review requirements, scope, gates, dependencies and overlap before publication.";
const usage =
  "Usage: publish-backlog preview --manifest <file> --planning-home <dir> (--snapshot <file> | --repository <owner/name>) [--state-dir <dir>] [--save-snapshot <file>] [--reviewed <report.json>] [--foreman <bin>] [--gh <bin>] [--json]; publish-backlog <apply|verify|release> --manifest <file> --planning-home <dir> --repository <owner/name> --reviewed <report.json> [--state-dir <dir>] [--foreman <bin>] [--gh <bin>] [--json].";

export async function main(argv, { run = runFile } = {}) {
  let parsed;
  try {
    parsed = parseArgs({
      args: argv,
      allowPositionals: true,
      options: {
        manifest: { type: "string" },
        snapshot: { type: "string" },
        repository: { type: "string" },
        "save-snapshot": { type: "string" },
        reviewed: { type: "string" },
        "state-dir": { type: "string" },
        "planning-home": { type: "string" },
        foreman: { type: "string" },
        gh: { type: "string" },
        json: { type: "boolean" },
      },
    });
  } catch (error) {
    console.error(`${usage}\n${error.message}`);

    return 2;
  }
  const { values, positionals } = parsed;
  if (
    positionals.length !== 1 ||
    !["preview", "apply", "verify", "release"].includes(positionals[0]) ||
    !values.manifest ||
    (positionals[0] === "preview" &&
      (Boolean(values.snapshot) === Boolean(values.repository) ||
        (Boolean(values["state-dir"]) && !values.repository) ||
        (values["save-snapshot"] && !values.repository))) ||
    (positionals[0] !== "preview" &&
      (!values.repository ||
        !values.reviewed ||
        values.snapshot ||
        values["save-snapshot"])) ||
    !values["planning-home"]
  ) {
    console.error(usage);

    return 2;
  }
  if (positionals[0] !== "preview") {
    const action = positionals[0];
    const applied = await (action === "apply" ? applyBatch : publishBatch)({
      ...(action === "apply" ? {} : { mode: action }),
      values,
      run,
      preflight: (manifest, receipt) =>
        preview(
          { ...values, reviewed: undefined },
          manifest,
          (live) =>
            filterOwnedLive(live, manifest, receipt, values.gh ?? "gh", run),
          run,
          action !== "apply",
        ),
    });

    return output(applied.report, values.json, applied.code);
  }
  const checked = await preview(values, undefined, undefined, run);

  return output(checked.report, values.json, checked.code);
}

async function preview(
  values,
  manifestInput,
  filterLive,
  run = runFile,
  postApply = false,
) {
  let live;
  let manifest = manifestInput;

  const finish = (report, _json, code) => ({ report, code, manifest, live });

  let snapshot;
  try {
    manifest ??= JSON.parse(await readFile(values.manifest, "utf8"));
    if (values.snapshot)
      snapshot = JSON.parse(await readFile(values.snapshot, "utf8"));
  } catch (error) {
    const result = {
      errors: [
        { path: "input", message: `JSON read/parse failed: ${error.message}` },
      ],
      disclaimer,
    };

    return finish({ status: "invalid", ...result }, values.json, 1);
  }
  const errors = validateManifest(manifest);
  if (
    values.repository &&
    !errors.length &&
    values.repository.toLowerCase() !== manifest.repository.toLowerCase()
  )
    errors.push({
      path: "repository",
      message: "repository does not match manifest.repository",
    });
  if (!errors.length && values["state-dir"] && !filterLive) {
    try {
      const dir = receiptDirectory(manifest, values["state-dir"]);
      await checkStateLocation(dir, values["planning-home"], run);
      const receipt = await readReceipt(dir);
      if (!receipt) throw new Error("held batch receipt is missing");
      checkReceipt(receipt, manifest);
      filterLive = (current) =>
        filterOwnedLive(current, manifest, receipt, values.gh ?? "gh", run);
    } catch (error) {
      return finish(
        {
          status: "invalid",
          errors: [{ path: "state-dir", message: error.message }],
          disclaimer,
        },
        values.json,
        1,
      );
    }
  }
  if (!errors.length && values.repository) {
    live = await readLive({
      repository: values.repository,
      gh: values.gh ?? "gh",
      foreman: values.foreman ?? "foreman",
      saveSnapshot: values["save-snapshot"],
      run,
    });
    if (filterLive && live.status === "ok") {
      const filtered = await filterLive(live);
      if (filtered.status !== "ok") return finish(filtered, values.json, 1);
      live = filtered;
    }
    if (live.status === "capability-gap")
      return finish({ ...live, disclaimer }, values.json, 3);
    if (live.status === "invalid")
      return finish({ ...live, disclaimer }, values.json, 1);
    if (live.status === "setup-incomplete") {
      const current = internalSnapshot(live);
      const projection = project(manifest, current, "");
      const report = await withReviewed(
        {
          status: "setup-incomplete",
          repository: manifest.repository,
          setup: live.setup,
          baseline: live.baseline,
          message: `Target setup is incomplete. Run foreman doctor ${values.repository} for exact fixes.${live.setup.some((finding) => finding.rule === "merge-check-not-required") ? " Classic branch protection requires admin read access; this finding may reflect limited access." : ""}`,
          saved_snapshot: live.saved,
          facts: previewFacts(manifest, current, projection, live.probe, live),
          disclaimer,
        },
        values.reviewed,
      );

      return finish(report, values.json, 1);
    }
    snapshot = internalSnapshot(live);
  }
  if (!errors.length)
    errors.push(
      ...validateSnapshot(snapshot, manifest, {
        skipMilestonePattern: Boolean(live),
        caseInsensitiveRepository: Boolean(live),
        postApply,
      }),
    );
  let spec = "";
  if (!errors.length) {
    try {
      const home = await realpath(values["planning-home"]);
      const path = resolve(home, manifest.source.specification),
        rel = relative(home, path);
      if (
        isAbsolute(rel) ||
        rel === ".." ||
        rel.startsWith(`..${process.platform === "win32" ? "\\" : "/"}`)
      )
        throw new Error("source path escapes planning home");
      const real = await realpath(path),
        realRel = relative(home, real);
      if (
        isAbsolute(realRel) ||
        realRel === ".." ||
        realRel.startsWith(`..${process.platform === "win32" ? "\\" : "/"}`)
      )
        throw new Error("source symlink escapes planning home");
      const bytes = await readFile(real);
      spec = bytes.toString("utf8");
      if (manifest.source.revision.startsWith("sha256:")) {
        if (`sha256:${sha256(bytes)}` !== manifest.source.revision)
          errors.push({
            path: "source.revision",
            message: "specification SHA-256 mismatch",
          });
      } else {
        const git = await run("git", [
          "-C",
          home,
          "cat-file",
          "-e",
          `${manifest.source.revision}:./${manifest.source.specification}`,
        ]);
        if (git.error?.code === "ENOENT")
          return finish(
            {
              status: "capability-gap",
              message: "source revision unverified (git missing)",
              errors,
              disclaimer,
            },
            values.json,
            3,
          );
        if (git.code !== 0) {
          const commit = await run("git", [
            "-C",
            home,
            "cat-file",
            "-e",
            `${manifest.source.revision}^{commit}`,
          ]);
          errors.push({
            path: "source.revision",
            message:
              commit.code === 0
                ? "Git revision does not contain the specification"
                : "Git commit is not in the planning home's repository; a squash-merged or deleted planning branch may have pruned it. If the batch is unapplied, re-plan with source.revision set to sha256: of the exact specification bytes. If it may be applied, keep the manifest unchanged and restore the commit into this repository, for example from the merged pull request's head ref.",
          });
        } else {
          const pinned = await run("git", [
            "-C",
            home,
            "show",
            `${manifest.source.revision}:./${manifest.source.specification}`,
          ]);
          if (pinned.code !== 0 || pinned.error || pinned.signal)
            errors.push({
              path: "source.revision",
              message: "cannot read specification at pinned Git revision",
            });
          else spec = pinned.stdout;
        }
      }
      if (!errors.length) errors.push(...validateSpecification(manifest, spec));
    } catch (error) {
      errors.push({ path: "source.specification", message: error.message });
    }
  }
  if (errors.length) {
    const report = { status: "invalid", errors, disclaimer };
    if (live) {
      const projection = project(manifest, snapshot, spec);
      report.facts = previewFacts(
        manifest,
        snapshot,
        projection,
        live.probe,
        live,
      );
    }

    return finish(await withReviewed(report, values.reviewed), values.json, 1);
  }
  const projection = project(manifest, snapshot, spec);
  for (const [i, issue] of projection.issues.entries())
    if (issue.body.length > 65536)
      errors.push({
        path: `items[${i}].body`,
        message: "projected body exceeds 65,536 characters",
      });
  if (errors.length)
    return finish({ status: "invalid", errors, disclaimer }, values.json, 1);
  const foreman = await lintProjection(
    values.foreman ?? "foreman",
    manifest,
    snapshot,
    projection,
    run,
    live?.base,
  );
  if (live && foreman.findings) {
    foreman.findings = classifyFindings(
      foreman.findings,
      live.baseline,
      projection,
    );
    if (
      foreman.findings.some(
        (finding) =>
          finding.rule === "milestone-unordered" &&
          manifest.milestones.some((milestone) =>
            String(finding.message ?? "").startsWith(
              `milestone "${milestone.title}" does not match `,
            ),
          ),
      )
    )
      foreman.status = "errors";
    if (foreman.findings.some((finding) => finding.severity === "error"))
      foreman.status = "errors";
  }
  const baselineErrors =
    live?.baseline.filter((finding) => finding.severity === "error") ?? [];
  if (baselineErrors.length && foreman.status === "ok")
    foreman.status = "errors";
  const report = {
    status: foreman.status,
    repository: manifest.repository,
    batch: manifest.batch.key,
    projection,
    foreman,
    ...(live
      ? {
          baseline: live.baseline,
          saved_snapshot: live.saved,
          message:
            foreman.status === "errors" &&
            (baselineErrors.length ||
              foreman.findings?.some(
                (f) => f.severity === "error" && f.origin === "pre-existing",
              ))
              ? "An existing tracker error blocks publication under full-repository lint."
              : undefined,
        }
      : {}),
    semantic_review: [
      "Verify each release requirement against a concrete Done when line.",
      "Confirm later, withdrawn and uncovered requirement dispositions.",
      "Review consequential questions and human gates; trace each Done when line to its prerequisite items and review dependency intent.",
      "Investigate overlap candidates and existing issue references.",
    ],
    disclaimer,
  };
  report.facts = previewFacts(manifest, snapshot, projection, foreman, live);
  const reviewedReport = await withReviewed(report, values.reviewed);
  if (live && reviewedReport.status === "ok")
    reviewedReport.message =
      "Publication can proceed after semantic review. Preview made no GitHub changes and did not start Foreman.";

  return finish(
    reviewedReport,
    values.json,
    reviewedReport.status === "ok"
      ? 0
      : ["invalid", "errors", "stale"].includes(reviewedReport.status)
        ? 1
        : 3,
  );
}

async function withReviewed(report, file) {
  if (
    !file ||
    !report.facts ||
    !["ok", "errors", "setup-incomplete", "invalid"].includes(report.status)
  )
    return report;
  let reviewed;
  try {
    reviewed = JSON.parse(await readFile(file, "utf8"));
  } catch (error) {
    return {
      status: "invalid",
      errors: [
        {
          path: "reviewed",
          message: `JSON read/parse failed: ${error.message}`,
        },
      ],
      disclaimer,
    };
  }
  report.stale = compareFacts(reviewed.facts, report.facts);
  if (report.stale.length) report.status = "stale";

  return report;
}

function output(report, json, code) {
  if (json) console.log(JSON.stringify(report, null, 2));
  else {
    console.log(`Status: ${report.status ?? "invalid"}`);
    for (const e of report.errors ?? []) console.log(`${e.path}: ${e.message}`);
    for (const e of report.stale ?? [])
      console.log(
        `Changed ${e.path}: reviewed=${JSON.stringify(e.reviewed)} current=${JSON.stringify(e.current)}`,
      );
    for (const finding of report.setup ?? [])
      console.log(`Setup ${finding.rule}: ${finding.message}`);
    if (report.projection) {
      const p = report.projection;
      console.log("Planned issues and native relations:");
      for (const i of p.issues)
        console.log(
          `  #${i.number} ${i.title} [${i.type}] parent=${i.parent_number ?? "none"} blocked by=${i.blocked_by_numbers.join(",") || "none"} labels=${i.labels.join(",")}`,
        );
      for (const d of p.delegations)
        console.log(
          `Delegation ${d.decision}: ${d.actions.join(", ")} grant=${d.grant ?? "none"}; ${d.authority}`,
        );
      console.log("Milestones:");
      for (const m of p.milestones) console.log(`  ${m.title}: ${m.state}`);
      console.log("Existing references:");
      for (const r of p.references)
        console.log(`  #${r.number} ${r.title} (${r.state})`);
      for (const warning of p.warnings) console.log(`Warning: ${warning}`);
      console.log("Overlap candidates:");
      for (const o of p.overlaps)
        console.log(`  ${o.planned} / #${o.existing} ${o.title}`);
      console.log("Coverage evidence:");
      for (const c of p.coverage)
        console.log(
          `  ${c.requirement}: ${c.items.map((i) => `${i.key} [${i.done_when.join("; ")}]`).join(", ") || c.disposition}`,
        );
      for (const e of p.enabling)
        console.log(`  enabling ${e.key}: ${e.rationale}`);
      console.log(p.note);
    }
    if (report.message) console.log(report.message);
    for (const [key, item] of Object.entries(report.items ?? {}))
      console.log(`  ${key}: ${item.state} #${item.issue_number}`);
    if (report.foreman) {
      console.log(
        `Foreman ${report.foreman.version ?? "unavailable"}: ${report.foreman.status} (${report.foreman.findings?.length ?? 0} findings)`,
      );
      if (report.foreman.message) console.log(`  ${report.foreman.message}`);
      for (const f of report.foreman.findings ?? [])
        console.log(
          `  ${f.severity}${f.origin ? ` (${f.origin})` : ""}: ${f.subject ?? ""} ${f.message ?? ""}`,
        );
    }
    if (report.saved_snapshot)
      console.log(
        `Private snapshot saved: ${report.saved_snapshot} (do not commit)`,
      );
    if (report.semantic_review) {
      console.log("Semantic review:");
      for (const step of report.semantic_review) console.log(`  - ${step}`);
    }
    if (report.disclaimer) console.log(report.disclaimer);
  }

  return code;
}

if (
  process.argv[1] &&
  realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)
)
  process.exitCode = await main(process.argv.slice(2));
