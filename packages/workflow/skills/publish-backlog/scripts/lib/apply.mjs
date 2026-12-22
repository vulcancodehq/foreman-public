import { readFile } from "node:fs/promises";
import { contentDigest, marker } from "./canonical.mjs";
import { compareFacts } from "./live.mjs";
import { runFile } from "./foreman.mjs";
import { validateManifest } from "./validate.mjs";
import {
  acquireLock,
  checkReceipt,
  checkStateLocation,
  newReceipt,
  readReceipt,
  receiptDirectory,
  writeReceipt,
} from "./receipt.mjs";

const markerLine =
  /^<!-- publish-backlog:v1 batch=([^\s]+) item=([^\s]+) digest=(sha256:[a-f0-9]{64}) -->$/gmu;
const publicationHint = "<!-- publish-backlog:v1 ";

const failure = (status, message, code = 1) => ({
  report: { status, message },
  code,
});

const parse = (result) => {
  if (result.code !== 0 || result.signal || result.error) return null;
  try {
    return JSON.parse(result.stdout);
  } catch {
    return null;
  }
};

const route = (repository, tail) => `repos/${repository}/${tail}`;

async function githubIssue(gh, repository, number, run) {
  const result = await run(gh, ["api", route(repository, `issues/${number}`)]);

  return parse(result);
}

function verifyIssue(issue, manifest, item, entry) {
  if (
    !issue ||
    issue.number !== entry.issue_number ||
    issue.node_id !== entry.node_id
  )
    return "issue number or node ID differs from receipt";
  if (
    entry.state !== "released" &&
    issue.state !== "open" &&
    issue.state !== "OPEN"
  )
    return "issue is no longer open and held";
  const markers = [...String(issue.body ?? "").matchAll(markerLine)];
  const expected = marker(manifest.batch.key, item.key, entry.content_digest);
  const released = entry.state === "released";
  if (
    markers.length !== 1 ||
    markers[0][0] !== expected ||
    (!released && !issue.body.trimEnd().endsWith(expected)) ||
    issue.body.split(publicationHint).length !== 2
  )
    return "marker is missing, duplicated or disagrees with receipt";
  const labels = (issue.labels ?? []).map((x) =>
    typeof x === "string" ? x : x.name,
  );
  const type = typeof issue.type === "string" ? issue.type : issue.type?.name;
  const milestone =
    typeof issue.milestone === "string"
      ? issue.milestone
      : (issue.milestone?.title ?? null);
  if (released) {
    if (labels.includes("foreman: hold") === entry.staging_hold_added)
      return "released hold state differs from receipt";

    return null;
  }
  if (entry.staging_hold_added && !labels.includes("foreman: hold"))
    return "tool-added staging hold was removed";
  const actual = contentDigest({
    title: issue.title,
    type,
    labels,
    milestone,
    body: issue.body,
    stagingHoldAdded: entry.staging_hold_added,
  });
  if (actual !== entry.content_digest)
    return "remote content was edited after creation";

  return null;
}

// This operates on the complete open and closed scan before projection. Only a
// receipt-owned marker may disappear from the projected preflight snapshot.
export async function filterOwnedLive(
  live,
  manifest,
  receipt,
  gh = "gh",
  run = runFile,
) {
  const all = [...live.base.issues, ...live.closed];
  const candidates = all.filter((issue) =>
    issue.body.includes(`publish-backlog:v1 batch=${manifest.batch.key} `),
  );
  const owned = new Map();
  const keys = new Map(manifest.items.map((item) => [item.key, item]));
  if (!receipt && candidates.length)
    return {
      status: "ambiguous",
      message:
        "batch markers exist but the private receipt is missing; reconcile by hand",
    };
  if (receipt) {
    for (const [key, entry] of Object.entries(receipt.items)) {
      if (entry.state === "ambiguous")
        return {
          status: "ambiguous",
          message: `${key} is marked ambiguous; reconcile by hand`,
        };
    }
  }
  for (const candidate of candidates) {
    const markers = [...candidate.body.matchAll(markerLine)];
    if (
      markers.length !== 1 ||
      candidate.body.split(publicationHint).length !== 2 ||
      (receipt?.items[markers[0]?.[2]]?.state !== "released" &&
        !candidate.body.trimEnd().endsWith(markers[0][0]))
    )
      return {
        status: "ambiguous",
        ambiguous_key:
          markers.length && receipt?.items[markers[0][2]]
            ? markers[0][2]
            : null,
        message: `issue #${candidate.number} has conflicting or misplaced publication markers`,
      };
    const [, batch, key, digest] = markers[0];
    const item = keys.get(key),
      entry = receipt?.items[key];
    if (
      batch !== manifest.batch.key ||
      !item ||
      !entry ||
      ![
        "created",
        "create_requested",
        "relations_applied",
        "verified",
        "released",
      ].includes(entry.state) ||
      digest !== contentDigest(item) ||
      owned.has(key) ||
      (entry.issue_number && entry.issue_number !== candidate.number)
    )
      return {
        status: "ambiguous",
        ambiguous_key: item && entry ? key : null,
        message: `issue #${candidate.number} has unknown or duplicate batch marker ownership`,
      };
    const remote = await githubIssue(
      gh,
      manifest.repository,
      candidate.number,
      run,
    );
    if (!remote?.node_id)
      return {
        status: "ambiguous",
        ambiguous_key: key,
        message: `cannot read issue #${candidate.number} for ownership verification`,
      };
    const expected = {
      ...entry,
      issue_number: candidate.number,
      node_id: entry.node_id ?? remote.node_id,
      content_digest: entry.content_digest ?? digest,
      staging_hold_added:
        entry.staging_hold_added ?? !item.labels.includes("foreman: hold"),
    };
    if (entry.content_digest && entry.content_digest !== digest)
      return {
        status: "ambiguous",
        ambiguous_key: key,
        message: `issue #${candidate.number} marker and receipt disagree`,
      };
    const problem = verifyIssue(remote, manifest, item, expected);
    if (problem) {
      const ambiguous =
        problem.includes("marker") ||
        problem.includes("ID") ||
        problem.includes("number");

      return {
        status: ambiguous ? "ambiguous" : "human-edit",
        ...(ambiguous ? { ambiguous_key: key } : {}),
        message: `issue #${candidate.number}: ${problem}`,
      };
    }
    owned.set(key, expected);
  }
  for (const [key, entry] of Object.entries(receipt?.items ?? {})) {
    if (
      ["created", "relations_applied", "verified", "released"].includes(
        entry.state,
      ) &&
      !owned.has(key)
    ) {
      if (entry.issue_number)
        await githubIssue(gh, manifest.repository, entry.issue_number, run);

      return {
        status: "ambiguous",
        ambiguous_key: key,
        message: `${key} receipt issue is missing from the complete scan or transferred`,
      };
    }
  }
  const numbers = new Set(
    [...owned.values()].map((entry) => entry.issue_number),
  );
  const baseline = live.baseline.filter(
    (finding) =>
      ![...numbers].some((number) =>
        new RegExp(`(?:^|\\D)#?${number}(?:\\D|$)`, "u").test(
          String(finding.subject ?? ""),
        ),
      ),
  );

  return {
    ...live,
    owned,
    originalBase: live.base,
    base: {
      ...live.base,
      issues: live.base.issues.filter((issue) => !numbers.has(issue.number)),
    },
    closed: live.closed.filter((issue) => !numbers.has(issue.number)),
    baseline,
  };
}

async function viewerPermission(gh, repository, run) {
  const [owner, name] = repository.split("/");
  const query =
    "query($owner:String!,$name:String!){repository(owner:$owner,name:$name){viewerPermission}}";
  const result = await run(gh, [
    "api",
    "graphql",
    "-f",
    `query=${query}`,
    "-f",
    `owner=${owner}`,
    "-f",
    `name=${name}`,
  ]);

  return parse(result)?.data?.repository?.viewerPermission;
}

async function post(gh, repository, tail, payload, run) {
  return run(
    gh,
    ["api", "--method", "POST", route(repository, tail), "--input", "-"],
    {
      input: JSON.stringify(payload),
      maxBuffer: 1024 * 1024,
    },
  );
}

export async function applyBatch({
  values,
  preflight,
  run = runFile,
  clock = () => new Date(),
}) {
  let manifest, reviewed;
  try {
    manifest = JSON.parse(await readFile(values.manifest, "utf8"));
    reviewed = JSON.parse(await readFile(values.reviewed, "utf8"));
  } catch (error) {
    return failure(
      "invalid",
      `cannot read manifest or reviewed report: ${error.message}`,
    );
  }
  if (reviewed.status !== "ok" || !reviewed.facts)
    return failure("invalid", "reviewed report must have status ok and facts");
  const errors = validateManifest(manifest);
  if (errors.length) return { report: { status: "invalid", errors }, code: 1 };
  if (values.repository.toLowerCase() !== manifest.repository.toLowerCase())
    return failure("invalid", "repository does not match manifest");
  const dir = receiptDirectory(manifest, values["state-dir"]);
  let release;
  let startedWrites = false;
  try {
    await checkStateLocation(dir, values["planning-home"], run);
    release = await acquireLock(dir, clock);
    let receipt = await readReceipt(dir);
    if (receipt) checkReceipt(receipt, manifest);
    const checked = await preflight(manifest, receipt);
    if (checked.code !== 0 || checked.report.status !== "ok") {
      if (
        receipt &&
        checked.report.ambiguous_key &&
        receipt.items[checked.report.ambiguous_key]
      ) {
        receipt.items[checked.report.ambiguous_key].state = "ambiguous";
        receipt.items[checked.report.ambiguous_key].updated_at =
          clock().toISOString();
        await writeReceipt(dir, receipt);
      }
      const progressed = Object.values(receipt?.items ?? {}).some((entry) =>
        ["create_requested", "created", "ambiguous"].includes(entry.state),
      );

      return {
        report: checked.report,
        code:
          progressed &&
          ["ambiguous", "human-edit"].includes(checked.report.status)
            ? 4
            : checked.code,
      };
    }
    const live = checked.live;
    if (!live || !live.base.labels.includes("foreman: hold"))
      return failure("invalid", "target is missing the foreman: hold label");
    const current = { ...checked.report.facts };
    if (receipt)
      for (const declared of manifest.milestones)
        if (
          reviewed.facts.milestones?.[declared.title] === "MISSING" &&
          current.milestones?.[declared.title] === "OPEN"
        )
          current.milestones = {
            ...current.milestones,
            [declared.title]: "MISSING",
          };
    const stale = compareFacts(reviewed.facts, current);
    if (stale.length) return { report: { status: "stale", stale }, code: 1 };
    const permission = await viewerPermission(
      values.gh ?? "gh",
      manifest.repository,
      run,
    );
    if (!["WRITE", "MAINTAIN", "ADMIN"].includes(permission))
      return failure(
        "capability-gap",
        `repository write permission unavailable (${permission ?? "unknown"})`,
        3,
      );
    receipt ??= newReceipt(manifest);
    for (const item of manifest.items) {
      if (!receipt.items[item.key]) {
        receipt.items[item.key] = {
          state: "planned",
          issue_number: null,
          node_id: null,
          content_digest: null,
          staging_hold_added: !item.labels.includes("foreman: hold"),
          updated_at: clock().toISOString(),
        };
        await writeReceipt(dir, receipt);
      }
    }
    const milestoneNumbers = new Map(
      live.originalBase.milestones
        .filter((m) => m.state === "OPEN")
        .map((m) => [m.title, m.number]),
    );
    for (const declaration of manifest.items.some(
      (item) =>
        !["created", "relations_applied", "verified", "released"].includes(
          receipt.items[item.key].state,
        ),
    )
      ? manifest.milestones
      : []) {
      if (
        live.originalBase.milestones.filter(
          (m) => m.title === declaration.title && m.state === "OPEN",
        ).length > 1
      )
        return failure(
          "ambiguous",
          `more than one open milestone is named ${declaration.title}`,
          4,
        );
      if (milestoneNumbers.has(declaration.title)) continue;
      startedWrites = true;
      const result = await post(
        values.gh ?? "gh",
        manifest.repository,
        "milestones",
        declaration,
        run,
      );
      const created = parse(result);
      if (
        !Number.isSafeInteger(created?.number) ||
        created.title !== declaration.title
      )
        return failure(
          "held",
          `milestone ${declaration.title} creation outcome is uncertain; retry after a new complete preflight`,
          4,
        );
      milestoneNumbers.set(declaration.title, created.number);
    }
    for (const item of manifest.items) {
      const entry = receipt.items[item.key];
      if (
        ["created", "relations_applied", "verified", "released"].includes(
          entry.state,
        )
      )
        continue;
      if (live.owned.has(item.key)) {
        receipt.items[item.key] = {
          ...live.owned.get(item.key),
          state: "created",
          updated_at: clock().toISOString(),
        };
        await writeReceipt(dir, receipt);
        continue;
      }
      const digest = contentDigest(item);
      receipt.items[item.key] = {
        ...entry,
        state: "create_requested",
        updated_at: clock().toISOString(),
      };
      await writeReceipt(dir, receipt);
      const payload = {
        title: item.title,
        body: `${item.body.replace(/\s+$/u, "")}\n\n${marker(manifest.batch.key, item.key, digest)}`,
        labels: [...new Set([...item.labels, "foreman: hold"])],
        ...(item.milestone
          ? { milestone: milestoneNumbers.get(item.milestone) }
          : {}),
        type: item.type,
      };
      startedWrites = true;
      const created = parse(
        await post(
          values.gh ?? "gh",
          manifest.repository,
          "issues",
          payload,
          run,
        ),
      );
      if (!Number.isSafeInteger(created?.number) || !created.node_id)
        return failure(
          "held",
          `${item.key} create outcome is uncertain; retry to scan remote markers`,
          4,
        );
      const remote = await githubIssue(
        values.gh ?? "gh",
        manifest.repository,
        created.number,
        run,
      );
      const next = {
        ...entry,
        state: "created",
        issue_number: created.number,
        node_id: created.node_id,
        content_digest: digest,
        updated_at: clock().toISOString(),
      };
      const problem = verifyIssue(remote, manifest, item, next);
      if (problem)
        return failure(
          "held",
          `${item.key} readback failed: ${problem}; retry for reconciliation`,
          4,
        );
      receipt.items[item.key] = next;
      await writeReceipt(dir, receipt);
    }

    return {
      report: {
        status: "held",
        repository: manifest.repository,
        batch: manifest.batch.key,
        items: Object.fromEntries(
          Object.entries(receipt.items).map(([key, entry]) => [
            key,
            { state: entry.state, issue_number: entry.issue_number },
          ]),
        ),
        message:
          "All batch items are created with holds. Run verify before release.",
      },
      code: 0,
    };
  } catch (error) {
    return failure(
      startedWrites ? "held" : "refused",
      error.message,
      startedWrites ? 4 : 1,
    );
  } finally {
    if (release) await release();
  }
}
