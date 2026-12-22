#!/usr/bin/env node
import { readFileSync, writeFileSync, appendFileSync } from "node:fs";
import { resolve } from "node:path";
const args = process.argv.slice(2);
if (process.env.FAKE_COMMAND_LOG)
  appendFileSync(
    process.env.FAKE_COMMAND_LOG,
    JSON.stringify({ binary: "foreman", args }) + "\n",
  );
if (args.join(" ") === "--version --json") {
  console.log(
    JSON.stringify({
      version: process.env.FAKE_FOREMAN_VERSION ?? "0.61.0",
      contract: 2,
      snapshotFormats: [1],
    }),
  );
  process.exit(0);
}
if (
  args[0] === "lint" &&
  args[1]?.includes("/") &&
  args[2] === "--save-snapshot" &&
  args[4] === "--json" &&
  args.length === 5
) {
  const snapshot =
    process.env.FAKE_FOREMAN_SNAPSHOT ??
    resolve(import.meta.dirname, "live-snapshot.json");
  const base = JSON.parse(readFileSync(snapshot, "utf8"));
  if (process.env.FAKE_GH_STATE) {
    const state = JSON.parse(readFileSync(process.env.FAKE_GH_STATE, "utf8"));
    base.milestones.push(...state.milestones);
    base.issues.push(
      ...state.issues.map((issue) => ({
        number: issue.number,
        title: issue.title,
        body: issue.body,
        type: issue.type.name,
        labels: issue.labels.map((label) => label.name),
        milestone: issue.milestone,
        parent:
          state.issues.find((other) => other.node_id === issue.parent)
            ?.number ?? null,
        blockedBy: (issue.blockedBy ?? []).map((id) => ({
          number: state.issues.find((other) => other.node_id === id)?.number,
        })),
        hierarchyComplete: true,
        selectionComplete: true,
      })),
    );
  }
  writeFileSync(args[3], JSON.stringify(base));
  const findings = process.env.FAKE_FOREMAN_BASELINE
    ? JSON.parse(readFileSync(process.env.FAKE_FOREMAN_BASELINE, "utf8"))
    : [];
  console.log(JSON.stringify({ findings }));
  process.exit(
    findings.some((finding) => finding.severity === "error") ? 1 : 0,
  );
}
if (
  args[0] === "lint" &&
  args[1] === "--snapshot" &&
  args[3] === "--config" &&
  args[5] === "--json" &&
  args.length === 6
) {
  const snapshot = JSON.parse(readFileSync(args[2], "utf8"));
  const config = readFileSync(args[4], "utf8");
  if (process.env.FAKE_FOREMAN_SNAPSHOT) {
    const expected = JSON.parse(
      readFileSync(process.env.FAKE_FOREMAN_SNAPSHOT, "utf8"),
    ).config;
    if (!args[4].endsWith(".yml") || config !== expected) process.exit(2);
  }
  if (snapshot.formatVersion !== 1) {
    console.error(
      "snapshot has no formatVersion; this foreman reads snapshot format 1",
    );
    process.exit(2);
  }
  if (!Array.isArray(snapshot.issues)) process.exit(2);
  const findings = process.env.FAKE_FOREMAN_PROJECTED
    ? JSON.parse(readFileSync(process.env.FAKE_FOREMAN_PROJECTED, "utf8"))
    : [];
  console.log(JSON.stringify({ findings }));
  if (process.env.FAKE_FOREMAN_PROJECTED_EXIT)
    process.exit(Number(process.env.FAKE_FOREMAN_PROJECTED_EXIT));
  process.exit(
    findings.some((finding) => finding.severity === "error") ? 1 : 0,
  );
}
process.exit(2);
