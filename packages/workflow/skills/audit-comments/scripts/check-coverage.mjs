import { readFileSync, realpathSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";

try {
  const args = process.argv.slice(2),
    options = {};
  for (let i = 0; i < args.length; i += 2) {
    if (!["--plan", "--results"].includes(args[i]) || !args[i + 1])
      throw new Error("usage: --plan <plan.json> --results <dir>");
    options[args[i]] = args[i + 1];
  }
  if (!options["--plan"] || !options["--results"])
    throw new Error("--plan and --results are required");
  const plan = JSON.parse(readFileSync(options["--plan"], "utf8"));
  if (
    plan.version !== 1 ||
    !/^[a-f0-9]{40}$/.test(plan.sha) ||
    !Array.isArray(plan.slices) ||
    !Array.isArray(plan.excluded)
  )
    throw new Error("invalid plan");
  const results = realpathSync(options["--results"]);
  const gaps = plan.excluded.map((item) => ({
    ...item,
    reason: `excluded: ${item.reason}`,
  }));
  const findings = [],
    complete = [];
  for (const slice of plan.slices) {
    if (!/^[0-9]+$/.test(slice.id) || !Array.isArray(slice.files))
      throw new Error("invalid slice");

    const gap = (reason, path) =>
      gaps.push({ slice: slice.id, ...(path ? { path } : {}), reason });

    let result;
    try {
      result = JSON.parse(
        readFileSync(join(results, `slice-${slice.id}.json`), "utf8"),
      );
    } catch {
      gap("missing or unparsable result");
      continue;
    }
    const start = gaps.length;
    if (!result || result.slice !== slice.id || result.sha !== plan.sha) {
      gap("slice or SHA mismatch");
      continue;
    }
    if (
      !["complete", "partial", "failed"].includes(result.status) ||
      !Array.isArray(result.files_read) ||
      !Array.isArray(result.unread) ||
      !Array.isArray(result.findings)
    ) {
      gap("invalid reader result");
      continue;
    }
    if (result.status !== "complete") gap(`reader ${result.status}`);
    for (const file of slice.files)
      if (!result.files_read.includes(file)) gap("planned file not read", file);
    for (const file of result.files_read)
      if (!slice.files.includes(file)) gap("read outside slice", file);
    for (const item of result.unread) {
      if (
        !item ||
        typeof item.path !== "string" ||
        typeof item.reason !== "string"
      )
        gap("invalid unread entry");
      else gap(`unread: ${item.reason}`, item.path);
    }
    for (const finding of result.findings) {
      if (!finding || !slice.files.includes(finding.path)) {
        gap("finding outside slice", finding?.path);
        continue;
      }
      if (
        !["delete", "refactor-then-delete", "retain"].includes(finding.class) ||
        !Number.isInteger(finding.line) ||
        finding.line < 1 ||
        !["symbol", "text", "reason", "evidence", "confidence"].every(
          (key) => typeof finding[key] === "string" && finding[key].trim(),
        )
      ) {
        gap("invalid finding", finding.path);
        continue;
      }
      if (!result.files_read.includes(finding.path)) continue;
      findings.push({ ...finding, slice: slice.id });
    }
    if (start === gaps.length) complete.push(slice.id);
  }
  const coverage = { version: 1, sha: plan.sha, complete, gaps, findings };
  const text = JSON.stringify(coverage, null, 2) + "\n";
  writeFileSync(resolve(results, "coverage.json"), text);
  process.stdout.write(text);
  process.exitCode = gaps.length ? 1 : 0;
} catch (error) {
  console.error(error.message);
  process.exitCode = 2;
}
