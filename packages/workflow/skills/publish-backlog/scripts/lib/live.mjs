import { readFile, writeFile, mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { manifestDigest, sha256, canonical } from "./canonical.mjs";
import { probeForeman, runFile } from "./foreman.mjs";
import { toForeman } from "./projection.mjs";

const closedQuery = `query($owner:String!,$name:String!,$after:String) {
  repository(owner:$owner,name:$name) {
    issues(states:CLOSED,first:100,after:$after) {
      nodes { number title state body }
      pageInfo { hasNextPage endCursor }
    }
  }
}`;
export const setupRules = new Set([
  "config-missing",
  "config-invalid",
  "issue-types-missing",
  "auto-merge-not-allowed",
  "merge-check-not-required",
  "control-issue-missing",
  "label-undefined",
  "label-unknown",
]);

const excerpt = (result) =>
  (result.stderr ?? result.error?.message ?? "").slice(0, 300);

const gap = (message) => ({ status: "capability-gap", message });

const matchingRepo = (a, b) =>
  typeof a === "string" && a.toLowerCase() === b.toLowerCase();

function parseFindings(result, name) {
  if (result.signal || result.error?.killed || ![0, 1].includes(result.code))
    return gap(`${name} failed (exit ${result.code}): ${excerpt(result)}`);
  const unusable = gap(
    `${name} returned unusable findings (exit ${result.code}): ${excerpt(result)}`,
  );
  try {
    const parsed = JSON.parse(result.stdout);
    if (Array.isArray(parsed.findings)) return { findings: parsed.findings };
  } catch {
    return unusable;
  }

  return unusable;
}

export function validateLiveSnapshot(base, repository) {
  if (!base || base.formatVersion !== 1)
    return gap(
      `Foreman snapshot format mismatch: expected format 1, got ${base?.formatVersion ?? "missing"}`,
    );
  if (!matchingRepo(base.repo, repository))
    return {
      status: "invalid",
      errors: [
        {
          path: "repository",
          message: "Foreman snapshot repository does not match --repository",
        },
      ],
    };
  for (const field of [
    "issues",
    "labels",
    "milestones",
    "issueTypes",
    "requiredChecks",
    "pullRequests",
  ])
    if (!Array.isArray(base[field]))
      return gap(`Foreman snapshot has incomplete ${field}`);
  if (base.milestones.length >= 100)
    return gap(
      "Foreman snapshot milestones may be incomplete at the 100-entry limit",
    );
  for (const issue of base.issues) {
    if (
      !Number.isSafeInteger(issue.number) ||
      typeof issue.title !== "string" ||
      typeof issue.body !== "string" ||
      !Array.isArray(issue.labels)
    )
      return gap("Foreman snapshot has incomplete issue fields");
    if (issue.hierarchyComplete === false)
      return gap(`issue #${issue.number} hierarchyComplete is false`);
    if (issue.selectionComplete === false)
      return gap(`issue #${issue.number} selectionComplete is false`);
    if (!Array.isArray(issue.blockedBy))
      return gap(`issue #${issue.number} blockedBy is incomplete`);
    if (issue.blockedBy.length >= 100)
      return gap(
        `issue #${issue.number} blockedBy may be incomplete at the 100-entry limit`,
      );
  }

  return null;
}

export async function readClosedIssues(gh, repository, run = runFile) {
  const [owner, name] = repository.split("/");
  const issues = [];
  let after;
  const cursors = new Set();
  for (;;) {
    const args = [
      "api",
      "graphql",
      "-f",
      `query=${closedQuery}`,
      "-f",
      `owner=${owner}`,
      "-f",
      `name=${name}`,
    ];
    if (after !== undefined) args.push("-f", `after=${after}`);
    const result = await run(gh, args, { maxBuffer: 16 * 1024 * 1024 });
    if (result.signal || (result.error && typeof result.code !== "number"))
      return gap(
        `gh cannot read ${repository} closed issues: ${excerpt(result)}`,
      );
    let page;
    try {
      page = JSON.parse(result.stdout);
    } catch {
      return result.code === 0
        ? gap("gh closed-issue page is not JSON")
        : gap(`gh cannot read ${repository} closed issues: ${excerpt(result)}`);
    }
    if (
      page.errors !== undefined &&
      (!Array.isArray(page.errors) || page.errors.length)
    ) {
      const missing =
        Array.isArray(page.errors) &&
        page.errors.some((error) => error.type === "NOT_FOUND");

      return gap(
        missing
          ? `current gh login cannot read repository ${repository}`
          : `gh closed-issue page has GraphQL errors: ${JSON.stringify(page.errors).slice(0, 300)}`,
      );
    }
    if (result.code !== 0)
      return gap(
        `gh cannot read ${repository} closed issues: ${excerpt(result)}`,
      );
    if (!page.data) return gap("gh closed-issue page has incomplete data");
    const connection = page.data.repository?.issues;
    if (!page.data?.repository)
      return gap(`current gh login cannot read repository ${repository}`);
    if (
      !connection ||
      !Array.isArray(connection.nodes) ||
      typeof connection.pageInfo?.hasNextPage !== "boolean" ||
      !(
        typeof connection.pageInfo.endCursor === "string" ||
        connection.pageInfo.endCursor === null
      )
    )
      return gap("gh closed-issue page has incomplete issues or pageInfo");
    if (
      connection.nodes.some(
        (issue) =>
          !Number.isSafeInteger(issue.number) ||
          issue.state !== "CLOSED" ||
          typeof issue.title !== "string" ||
          typeof issue.body !== "string",
      )
    )
      return gap("gh closed-issue page has incomplete issue fields");
    if (
      connection.nodes.length > 100 ||
      (connection.pageInfo.hasNextPage && connection.nodes.length === 0)
    )
      return gap("gh closed-issue pageInfo is inconsistent with issue count");
    issues.push(...connection.nodes);
    if (!connection.pageInfo.hasNextPage) break;
    const next = connection.pageInfo.endCursor;
    if (!next || cursors.has(next) || next === after)
      return gap("gh closed-issue pageInfo has an inconsistent cursor");
    cursors.add(next);
    after = next;
  }
  if (new Set(issues.map((issue) => issue.number)).size !== issues.length)
    return gap("gh closed-issue pages contain duplicate issue numbers");

  return { issues };
}

export async function readLive({
  repository,
  gh = "gh",
  foreman = "foreman",
  saveSnapshot,
  run = runFile,
}) {
  const ghVersion = await run(gh, ["--version"]);
  if (ghVersion.code !== 0 || ghVersion.error)
    return gap("gh executable missing; install gh and run gh auth login");
  const auth = await run(gh, ["auth", "status"]);
  if (auth.code !== 0 || auth.error)
    return gap(
      "gh is not authenticated; run gh auth login with repository read access",
    );
  const probe = await probeForeman(foreman, run);
  if (probe.status !== "ok") return gap(probe.message);
  const dir = await mkdtemp(join(tmpdir(), "publish-backlog-"));
  try {
    const file = join(dir, "live.json");
    const result = await run(
      foreman,
      ["lint", repository, "--save-snapshot", file, "--json"],
      {
        timeout: 180_000,
        maxBuffer: 16 * 1024 * 1024,
      },
    );
    const parsed = parseFindings(result, "Foreman live lint");
    if (parsed.status) return parsed;
    let bytes, base;
    try {
      bytes = await readFile(file);
      base = JSON.parse(bytes);
    } catch {
      return gap("Foreman live lint did not save a readable snapshot");
    }
    const invalid = validateLiveSnapshot(base, repository);
    if (invalid) return invalid;
    if (
      typeof base.config !== "string" &&
      !parsed.findings.some((finding) => setupRules.has(finding.rule))
    )
      return gap("Foreman snapshot has no usable config text");
    const closed = await readClosedIssues(gh, repository, run);
    if (closed.status) return closed;
    if (
      closed.issues.some((issue) =>
        base.issues.some((open) => open.number === issue.number),
      )
    )
      return gap("Foreman open issues overlap gh closed issues");
    if (saveSnapshot) {
      try {
        await writeFile(saveSnapshot, bytes, { flag: "wx", mode: 0o600 });
      } catch (error) {
        return gap(`cannot save private snapshot: ${error.message}`);
      }
    }
    const baseline = parsed.findings;
    const setup = baseline.filter((finding) => setupRules.has(finding.rule));

    return {
      status: setup.length ? "setup-incomplete" : "ok",
      base,
      closed: closed.issues,
      baseline,
      setup,
      probe,
      saved: saveSnapshot ?? null,
    };
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

export function internalSnapshot(live) {
  const { base, closed } = live;
  const milestones = base.milestones.map(({ title, state }) => ({
    title,
    state,
  }));
  const issues = [
    ...base.issues.map((issue) => ({
      number: issue.number,
      state: "OPEN",
      title: issue.title,
      type: issue.type,
      labels: issue.labels,
      milestone: issue.milestone?.title ?? null,
      body: issue.body,
      parent: issue.parent,
      blocked_by: issue.blockedBy
        .filter(
          (blocker) => !blocker.repo || matchingRepo(blocker.repo, base.repo),
        )
        .map((blocker) => blocker.number),
    })),
    ...closed.map((issue) => ({
      number: issue.number,
      state: "CLOSED",
      title: issue.title,
      type: null,
      labels: [],
      milestone: null,
      body: issue.body,
      parent: null,
      blocked_by: [],
    })),
  ];

  return {
    repository: base.repo,
    config: {
      contract: 2,
      areas: base.labels
        .filter((label) => label.startsWith("area: "))
        .map((label) => label.slice(6)),
    },
    issue_types: base.issueTypes,
    labels: base.labels,
    milestones,
    issues,
  };
}

const findingKey = (finding) =>
  canonical([finding.rule ?? "", finding.subject ?? "", finding.message ?? ""]);

export function classifyFindings(projected, baseline, projection) {
  const existing = new Set(baseline.map(findingKey));

  return projected.map((finding) => {
    const subject = String(finding.subject ?? "");
    const batch = projection.issues.some((issue) =>
      new RegExp(`(?:^|\\D)${issue.number}(?:\\D|$)`, "u").test(subject),
    );

    return {
      ...finding,
      origin: existing.has(findingKey(finding))
        ? "pre-existing"
        : batch
          ? "batch"
          : "introduced",
    };
  });
}

export function previewFacts(
  manifest,
  snapshot,
  projection,
  lint,
  live = null,
) {
  const base = live?.base;
  const synthetic = base ?? toForeman(manifest, snapshot, projection).snapshot;
  const relevantLabels = [
    ...new Set(manifest.items.flatMap((issue) => issue.labels)),
  ].sort();

  return {
    facts_version: 1,
    repository: manifest.repository.toLowerCase(),
    manifest: manifestDigest(manifest),
    source_revision: manifest.source.revision,
    foreman: {
      version: lint.version ?? live?.probe.version ?? null,
      contract: lint.contract ?? live?.probe.contract ?? null,
      snapshot_format:
        lint.snapshot_format ?? live?.probe.snapshot_format ?? null,
    },
    config_sha256:
      synthetic.config === null
        ? null
        : sha256(
            typeof synthetic.config === "string"
              ? synthetic.config
              : JSON.stringify(synthetic.config),
          ),
    default_branch: synthetic.defaultBranch,
    required_checks: [...synthetic.requiredChecks].sort(),
    settings: synthetic.settings,
    issue_types: [...snapshot.issue_types].sort(),
    labels: Object.fromEntries(
      relevantLabels.map((label) => [label, snapshot.labels.includes(label)]),
    ),
    milestones: Object.fromEntries(
      manifest.milestones.map((m) => [
        m.title,
        snapshot.milestones.find((x) => x.title === m.title)?.state ??
          "MISSING",
      ]),
    ),
    references: projection.references.map((reference) => ({
      number: reference.number,
      state: reference.state ?? null,
      title: reference.title ?? null,
    })),
    overlaps: projection.overlaps
      .map((overlap) => [overlap.planned, overlap.existing])
      .sort((a, b) => canonical(a).localeCompare(canonical(b))),
    marker_collisions: snapshot.issues
      .filter((issue) =>
        issue.body.includes(`publish-backlog:v1 batch=${manifest.batch.key} `),
      )
      .map((issue) => issue.number)
      .sort((a, b) => a - b),
    baseline_errors: (live?.baseline ?? [])
      .filter((finding) => finding.severity === "error")
      .map(findingKey)
      .sort(),
  };
}

export function compareFacts(reviewed, current) {
  if (reviewed?.facts_version !== 1)
    return [
      {
        path: "facts_version",
        reviewed: reviewed?.facts_version ?? null,
        current: 1,
      },
    ];
  const changed = [];
  for (const key of Object.keys(current)) {
    if (canonical(reviewed[key] ?? null) !== canonical(current[key] ?? null))
      changed.push({
        path: key,
        reviewed: reviewed[key] ?? null,
        current: current[key],
      });
  }

  return changed;
}
