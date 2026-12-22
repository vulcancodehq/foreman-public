import { readFile } from "node:fs/promises";
import { compareFacts, readLive } from "./live.mjs";
import { runFile } from "./foreman.mjs";
import { validateManifest } from "./validate.mjs";
import {
  acquireLock,
  checkReceipt,
  checkStateLocation,
  readReceipt,
  receiptDirectory,
  writeReceipt,
} from "./receipt.mjs";

const result = (status, message, code = 1) => ({
  report: { status, message },
  code,
});

const itemsReport = (manifest, receipt) =>
  Object.fromEntries(
    manifest.items.map((item) => [
      item.key,
      {
        state: receipt.items[item.key].state,
        issue_number: receipt.items[item.key].issue_number,
      },
    ]),
  );

const route = (repository, tail) => `repos/${repository}/${tail}`;

class CapabilityError extends Error {}

function parsed(response) {
  if (response.code !== 0 || response.signal || response.error) return null;
  try {
    const value = JSON.parse(response.stdout);

    return value.errors?.length ? null : value;
  } catch {
    return null;
  }
}

async function api(run, gh, args) {
  return parsed(
    await run(gh, ["api", ...args], { maxBuffer: 16 * 1024 * 1024 }),
  );
}

const relationQuery = `query($id:ID!){node(id:$id){... on Issue{id number repository{nameWithOwner} parent{id number repository{nameWithOwner}} subIssues(first:100){totalCount nodes{id number repository{nameWithOwner}}} blockedBy(first:100){totalCount nodes{id number repository{nameWithOwner}}}}}}`;

async function graph(run, gh, repository, entry) {
  const response = await api(run, gh, [
    "graphql",
    "-f",
    `query=${relationQuery}`,
    "-f",
    `id=${entry.node_id}`,
  ]);
  const issue = response?.data?.node;
  if (
    !issue ||
    issue.id !== entry.node_id ||
    issue.number !== entry.issue_number ||
    issue.repository?.nameWithOwner?.toLowerCase() !== repository.toLowerCase()
  )
    throw new CapabilityError(
      `cannot read native relations for #${entry.issue_number}`,
    );
  for (const name of ["subIssues", "blockedBy"]) {
    const connection = issue[name];
    if (
      !Number.isSafeInteger(connection?.totalCount) ||
      !Array.isArray(connection.nodes) ||
      connection.totalCount !== connection.nodes.length ||
      connection.nodes.some(
        (node) =>
          !node?.id ||
          !Number.isSafeInteger(node.number) ||
          !node.repository?.nameWithOwner,
      )
    )
      throw new CapabilityError(
        `native ${name} for #${entry.issue_number} is incomplete`,
      );
  }
  if (
    issue.parent &&
    (!issue.parent.id ||
      !Number.isSafeInteger(issue.parent.number) ||
      !issue.parent.repository?.nameWithOwner)
  )
    throw new CapabilityError(
      `native parent for #${entry.issue_number} is incomplete`,
    );

  return issue;
}

const ids = (nodes) => new Set(nodes.map((node) => node.id));

const equal = (a, b) => a.size === b.size && [...a].every((id) => b.has(id));

const unique = (values) => new Set(values);

async function expectedGraphs(manifest, receipt, run, gh) {
  const external = new Map();
  for (const item of manifest.items)
    for (const edge of item.blocked_by ?? [])
      if (edge.issue && !external.has(edge.issue)) {
        const issue = await api(run, gh, [
          route(manifest.repository, `issues/${edge.issue}`),
        ]);
        if (issue?.number !== edge.issue || !issue.node_id)
          throw new CapabilityError(
            `cannot read external blocker #${edge.issue}`,
          );
        external.set(edge.issue, issue.node_id);
      }

  return new Map(
    manifest.items.map((item) => {
      const entry = receipt.items[item.key];
      const parent = item.parent ? receipt.items[item.parent].node_id : null;
      const children = unique(
        manifest.items
          .filter((child) => child.parent === item.key)
          .map((child) => receipt.items[child.key].node_id),
      );
      const blockers = unique(
        (item.blocked_by ?? []).map((edge) =>
          edge.key ? receipt.items[edge.key].node_id : external.get(edge.issue),
        ),
      );

      return [item.key, { entry, parent, children, blockers }];
    }),
  );
}

async function readGraphs(manifest, expected, run, gh) {
  const actual = new Map();
  for (const [key, want] of expected) {
    const issue = await graph(run, gh, manifest.repository, want.entry);
    const parent = issue.parent?.id ?? null;
    const children = ids(issue.subIssues.nodes),
      blockers = ids(issue.blockedBy.nodes);
    if (
      (parent && parent !== want.parent) ||
      [...children].some((id) => !want.children.has(id)) ||
      [...blockers].some((id) => !want.blockers.has(id))
    )
      throw new Error(
        `${key} has unexpected native parent, sub-issue or blocker; reconcile human edits`,
      );
    actual.set(key, { parent, children, blockers });
  }

  return actual;
}

async function mutate(run, gh, name, input) {
  const query =
    name === "addSubIssue"
      ? "mutation($issueId:ID!,$subIssueId:ID!){addSubIssue(input:{issueId:$issueId,subIssueId:$subIssueId}){issue{id} subIssue{id}}}"
      : "mutation($issueId:ID!,$blockingIssueId:ID!){addBlockedBy(input:{issueId:$issueId,blockingIssueId:$blockingIssueId}){issue{id} blockingIssue{id}}}";
  const response = await api(run, gh, [
    "graphql",
    "-f",
    `query=${query}`,
    ...Object.entries(input).flatMap(([key, value]) => [
      "-f",
      `${key}=${value}`,
    ]),
  ]);
  if (!response?.data?.[name]?.issue?.id)
    throw new Error(`${name} outcome is uncertain; retry after read-back`);
}

async function holdOwner(run, gh, repository, entry, login) {
  let page = 1,
    labeled = 0;
  for (;;) {
    const events = await api(run, gh, [
      route(
        repository,
        `issues/${entry.issue_number}/events?per_page=100&page=${page}`,
      ),
    ]);
    if (!Array.isArray(events) || events.length > 100)
      throw new CapabilityError(
        `cannot read complete hold events for #${entry.issue_number}`,
      );
    for (const event of events) {
      if (event.label?.name !== "foreman: hold") continue;
      if (event.event === "unlabeled")
        throw new Error(
          `hold on #${entry.issue_number} was removed and may be human-owned`,
        );
      if (event.event === "labeled") {
        labeled++;
        if (event.actor?.login !== login || labeled > 1)
          throw new Error(
            `hold on #${entry.issue_number} has ambiguous ownership`,
          );
      }
    }
    if (events.length < 100) break;
    page++;
  }
}

export async function publishBatch({
  mode,
  values,
  preflight,
  run = runFile,
  liveRead = readLive,
  clock = () => new Date(),
}) {
  let manifest, reviewed;
  try {
    manifest = JSON.parse(await readFile(values.manifest, "utf8"));
    reviewed = JSON.parse(await readFile(values.reviewed, "utf8"));
  } catch (error) {
    return result(
      "invalid",
      `cannot read manifest or reviewed report: ${error.message}`,
    );
  }
  if (reviewed.status !== "ok" || !reviewed.facts)
    return result("invalid", "reviewed report must have status ok and facts");
  const errors = validateManifest(manifest);
  if (errors.length) return { report: { status: "invalid", errors }, code: 1 };
  if (values.repository.toLowerCase() !== manifest.repository.toLowerCase())
    return result("invalid", "repository does not match manifest");
  const dir = receiptDirectory(manifest, values["state-dir"]);
  let unlock,
    wrote = false;
  try {
    await checkStateLocation(dir, values["planning-home"], run);
    unlock = await acquireLock(dir, clock);
    const receipt = await readReceipt(dir);
    if (!receipt)
      return result(
        "refused",
        "complete apply receipt is missing; reconcile any batch markers",
      );
    checkReceipt(receipt, manifest);
    if (
      manifest.items.some(
        (item) =>
          !["created", "relations_applied", "verified", "released"].includes(
            receipt.items[item.key]?.state,
          ) ||
          !receipt.items[item.key]?.issue_number ||
          !receipt.items[item.key]?.node_id,
      )
    )
      return result(
        "refused",
        "every manifest item needs a complete created receipt",
      );
    if (
      mode === "release" &&
      manifest.items.some(
        (item) =>
          !["verified", "released"].includes(receipt.items[item.key].state),
      )
    )
      return result(
        "refused",
        "all unreleased items must be verified before release",
      );
    const checked = await preflight(manifest, receipt);
    if (checked.code !== 0 || checked.report.status !== "ok")
      return { report: checked.report, code: checked.code };
    const current = { ...checked.report.facts };
    for (const declaration of manifest.milestones)
      if (
        reviewed.facts.milestones?.[declaration.title] === "MISSING" &&
        current.milestones?.[declaration.title] === "OPEN"
      )
        current.milestones = {
          ...current.milestones,
          [declaration.title]: "MISSING",
        };
    const stale = compareFacts(reviewed.facts, current);
    if (stale.length) return { report: { status: "stale", stale }, code: 1 };
    const permission = await api(run, values.gh ?? "gh", [
      "graphql",
      "-f",
      "query=query($owner:String!,$name:String!){repository(owner:$owner,name:$name){viewerPermission}}",
      "-f",
      `owner=${manifest.repository.split("/")[0]}`,
      "-f",
      `name=${manifest.repository.split("/")[1]}`,
    ]);
    if (
      !["WRITE", "MAINTAIN", "ADMIN"].includes(
        permission?.data?.repository?.viewerPermission,
      )
    )
      return result(
        "capability-gap",
        "repository write permission unavailable",
        3,
      );
    const gh = values.gh ?? "gh";
    const expected = await expectedGraphs(manifest, receipt, run, gh);
    const actual = await readGraphs(manifest, expected, run, gh);
    if (mode === "verify") {
      for (const [key, want] of expected) {
        if (want.entry.state === "released") continue;
        if (want.parent && actual.get(key).parent !== want.parent) {
          wrote = true;
          await mutate(run, gh, "addSubIssue", {
            issueId: want.parent,
            subIssueId: want.entry.node_id,
          });
        }
        for (const blocker of want.blockers)
          if (!actual.get(key).blockers.has(blocker)) {
            wrote = true;
            await mutate(run, gh, "addBlockedBy", {
              issueId: want.entry.node_id,
              blockingIssueId: blocker,
            });
          }
      }
    }
    const final = await readGraphs(manifest, expected, run, gh);
    for (const [key, want] of expected) {
      const seen = final.get(key);
      if (
        seen.parent !== want.parent ||
        !equal(seen.children, want.children) ||
        !equal(seen.blockers, want.blockers)
      )
        return result(
          "refused",
          `${key} native graph is incomplete`,
          wrote ? 4 : 1,
        );
    }
    if (mode === "verify")
      for (const item of manifest.items) {
        const entry = receipt.items[item.key];
        if (["released", "verified"].includes(entry.state)) continue;
        receipt.items[item.key] = {
          ...entry,
          state: "relations_applied",
          updated_at: clock().toISOString(),
        };
        await writeReceipt(dir, receipt);
        wrote = true;
      }
    const live = await liveRead({
      repository: manifest.repository,
      gh,
      foreman: values.foreman ?? "foreman",
      run,
    });
    if (live.status !== "ok")
      return result(
        live.status ?? "capability-gap",
        live.message ?? "full-repository lint unavailable",
        wrote ? 4 : live.status === "capability-gap" ? 3 : 1,
      );
    const findings = live.baseline ?? [];
    if (findings.some((finding) => finding.severity === "error"))
      return {
        report: {
          status: "errors",
          foreman: { status: "errors", findings },
          message: "full-repository Foreman lint has errors",
        },
        code: wrote ? 4 : 1,
      };
    if (mode === "verify") {
      for (const item of manifest.items) {
        const entry = receipt.items[item.key];
        if (entry.state === "released") continue;
        receipt.items[item.key] = {
          ...entry,
          state: "verified",
          updated_at: clock().toISOString(),
        };
        await writeReceipt(dir, receipt);
        wrote = true;
      }

      return {
        report: {
          status: "verified",
          items: itemsReport(manifest, receipt),
        },
        code: 0,
      };
    }
    const login = (await api(run, gh, ["user"]))?.login;
    if (!login)
      return result(
        "capability-gap",
        "cannot read authenticated login for hold ownership",
        3,
      );
    for (const item of manifest.items) {
      const entry = receipt.items[item.key];
      if (entry.state === "released" || !entry.staging_hold_added) continue;
      const issue = await api(run, gh, [
        route(manifest.repository, `issues/${entry.issue_number}`),
      ]);
      if (
        !issue?.labels?.some(
          (label) =>
            (typeof label === "string" ? label : label.name) ===
            "foreman: hold",
        )
      )
        return result(
          "refused",
          `owned hold missing on #${entry.issue_number}; reconcile receipt`,
        );
      await holdOwner(run, gh, manifest.repository, entry, login);
    }
    for (const item of manifest.items) {
      const entry = receipt.items[item.key];
      if (entry.state === "released") continue;
      if (entry.staging_hold_added) {
        wrote = true;
        const removed = await run(gh, [
          "api",
          "--method",
          "DELETE",
          route(
            manifest.repository,
            `issues/${entry.issue_number}/labels/foreman%3A%20hold`,
          ),
        ]);
        if (removed.code !== 0 || removed.signal || removed.error)
          return result(
            "held",
            `hold removal for #${entry.issue_number} failed; retry`,
            4,
          );
        const issue = await api(run, gh, [
          route(manifest.repository, `issues/${entry.issue_number}`),
        ]);
        if (
          !issue?.labels ||
          issue.labels.some(
            (label) =>
              (typeof label === "string" ? label : label.name) ===
              "foreman: hold",
          )
        )
          return result(
            "held",
            `hold removal for #${entry.issue_number} could not be confirmed`,
            4,
          );
      }
      receipt.items[item.key] = {
        ...entry,
        state: "released",
        updated_at: clock().toISOString(),
      };
      await writeReceipt(dir, receipt);
      wrote = true;
    }

    return {
      report: {
        status: "released",
        items: itemsReport(manifest, receipt),
      },
      code: 0,
    };
  } catch (error) {
    return result(
      wrote
        ? "held"
        : error instanceof CapabilityError
          ? "capability-gap"
          : "refused",
      error.message,
      wrote ? 4 : error instanceof CapabilityError ? 3 : 1,
    );
  } finally {
    if (unlock) await unlock();
  }
}
