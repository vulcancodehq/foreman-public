import { fileURLToPath } from "node:url";
import { readFileSync, writeFileSync } from "node:fs";
import Ajv2020 from "ajv/dist/2020.js";
import addFormats from "ajv-formats";
import { toForeman } from "../../../skills/publish-backlog/scripts/lib/projection.mjs";

const schema = JSON.parse(
  readFileSync(
    fileURLToPath(
      import.meta
        .resolve("@vulcancodehq/foreman-contract/schema/snapshot.schema.json"),
    ),
  ),
);
const ajv = new Ajv2020({ strict: false });
addFormats(ajv);
const validate = ajv.compile(schema);

const ok = (data) => ({ code: 0, stdout: JSON.stringify(data), stderr: "" });

const failed = () => ({
  code: 1,
  stdout: "",
  stderr: "injected lost response",
});

const flags = (args) =>
  Object.fromEntries(
    args
      .filter((arg) => /^[a-zA-Z]+=/u.test(arg))
      .map((arg) => {
        const at = arg.indexOf("=");

        return [arg.slice(0, at), arg.slice(at + 1)];
      }),
  );

export class MemoryAdapter {
  constructor(manifest, fixture, fault = null) {
    this.manifest = manifest;
    this.fixture = fixture;
    this.issues = new Map(
      fixture.issues.map((issue) => [
        issue.number,
        {
          ...structuredClone(issue),
          node_id: `I_${issue.number}`,
          labels: issue.labels.map((name) => ({ name })),
          milestone: issue.milestone ? { title: issue.milestone } : null,
          state: "open",
          parent: null,
          blockers: new Set(),
          events: [],
        },
      ]),
    );
    this.milestones = fixture.milestones.map((milestone, index) => ({
      ...milestone,
      number: index + 1,
    }));
    this.mutations = [];
    this.fault = fault;
    this.nextNumber = 100;
    this.run = this.run.bind(this);
  }
  fail(kind) {
    if (this.fault === kind) {
      this.fault = null;

      return true;
    }

    return false;
  }
  snapshot() {
    const internal = {
      ...this.fixture,
      milestones: this.milestones.map(({ title, state }) => ({ title, state })),
      issues: [...this.issues.values()].map((issue) => ({
        number: issue.number,
        state: "OPEN",
        title: issue.title,
        type: typeof issue.type === "string" ? issue.type : issue.type.name,
        labels: issue.labels.map((label) => label.name),
        milestone: issue.milestone?.title ?? null,
        body: issue.body,
        parent: issue.parent,
        blocked_by: [...issue.blockers],
      })),
    };
    const generated = toForeman(this.manifest, internal, {
      issues: [],
      milestones: [],
    });
    generated.snapshot.milestones = this.milestones;
    generated.snapshot.issues = generated.snapshot.issues.map((issue) => ({
      ...issue,
      blockedBy: issue.blockedBy.map((edge) => ({
        ...edge,
        repo: this.manifest.repository,
      })),
    }));
    if (!validate(generated.snapshot))
      throw Error(`invalid snapshot: ${ajv.errorsText(validate.errors)}`);

    return generated.snapshot;
  }
  issue(number) {
    const issue = this.issues.get(number);
    if (!issue) throw Error(`unknown issue #${number}`);

    return {
      ...issue,
      type: { name: issue.type },
      labels: issue.labels,
      milestone: issue.milestone,
      state: issue.state,
    };
  }
  graph(id) {
    const issue = [...this.issues.values()].find(
      (entry) => entry.node_id === id,
    );
    if (!issue) throw Error(`unknown node ${id}`);

    const ref = (node) => ({
      id: node.node_id,
      number: node.number,
      repository: { nameWithOwner: this.manifest.repository },
    });

    const children = [...this.issues.values()]
      .filter((entry) => entry.parent === issue.number)
      .map(ref);
    const blockers = [...issue.blockers].map((number) =>
      ref(this.issues.get(number)),
    );

    return {
      ...ref(issue),
      parent: issue.parent ? ref(this.issues.get(issue.parent)) : null,
      subIssues: { totalCount: children.length, nodes: children },
      blockedBy: { totalCount: blockers.length, nodes: blockers },
    };
  }
  async run(binary, args, options = {}) {
    if (binary === "git" && args[2] === "rev-parse")
      return { code: 1, stdout: "", stderr: "git unavailable" };
    if (binary === "git") throw Error(`unexpected git ${args.join(" ")}`);
    if (binary === "foreman") {
      if (args.join(" ") === "--version --json")
        return ok({ version: "0.61.0", contract: 2, snapshotFormats: [1] });
      if (
        args[0] === "lint" &&
        args[1] === this.manifest.repository &&
        args[2] === "--save-snapshot" &&
        args[4] === "--json"
      ) {
        writeFileSync(args[3], JSON.stringify(this.snapshot()));

        return ok({ findings: [] });
      }
      if (
        args[0] === "lint" &&
        args[1] === "--snapshot" &&
        args[3] === "--config" &&
        args[5] === "--json"
      ) {
        const snapshot = JSON.parse(readFileSync(args[2], "utf8"));
        if (!validate(snapshot))
          throw Error(
            `invalid projected snapshot: ${ajv.errorsText(validate.errors)}`,
          );
        readFileSync(args[4], "utf8");

        return ok({ findings: [] });
      }
    }
    if (binary !== "gh") throw Error(`unexpected binary ${binary}`);
    if (args.join(" ") === "--version")
      return { code: 0, stdout: "gh version 2.0.0\n" };
    if (args.join(" ") === "auth status")
      return { code: 0, stdout: "logged in\n" };
    if (args[0] !== "api") throw Error(`unexpected gh ${args.join(" ")}`);
    if (args[1] === "graphql") {
      const { query, id, issueId, subIssueId, blockingIssueId } = flags(args);
      if (query.includes("viewerPermission"))
        return ok({ data: { repository: { viewerPermission: "WRITE" } } });
      if (query.includes("issues(states:CLOSED"))
        return ok({
          data: {
            repository: {
              issues: {
                nodes: [],
                pageInfo: { hasNextPage: false, endCursor: null },
              },
            },
          },
        });
      if (query.includes("node(id:$id)"))
        return ok({ data: { node: this.graph(id) } });
      if (query.includes("addSubIssue")) {
        const child = [...this.issues.values()].find(
          (issue) => issue.node_id === subIssueId,
        );
        const parent = [...this.issues.values()].find(
          (issue) => issue.node_id === issueId,
        );
        if (!child || !parent) throw Error("unknown relation node");
        child.parent = parent.number;
        this.mutations.push({ kind: "parent", target: child.number });
        if (this.fail("lost-parent")) return failed();

        return ok({
          data: {
            addSubIssue: {
              issue: { id: issueId },
              subIssue: { id: subIssueId },
            },
          },
        });
      }
      if (query.includes("addBlockedBy")) {
        const issue = [...this.issues.values()].find(
          (entry) => entry.node_id === issueId,
        );
        const blocker = [...this.issues.values()].find(
          (entry) => entry.node_id === blockingIssueId,
        );
        if (!issue || !blocker) throw Error("unknown blocker node");
        if (this.fail("failed-blocker")) return failed();
        issue.blockers.add(blocker.number);
        this.mutations.push({ kind: "blocker", target: issue.number });

        return ok({
          data: {
            addBlockedBy: {
              issue: { id: issueId },
              blockingIssue: { id: blockingIssueId },
            },
          },
        });
      }
    }
    if (args[1] === "user") return ok({ login: "fixture-bot" });
    if (args[1] === "--method" && args[2] === "POST") {
      const payload = JSON.parse(options.input);
      if (args[3].endsWith("/milestones")) {
        const milestone = {
          title: payload.title,
          number: this.milestones.length + 1,
          state: "OPEN",
        };
        this.milestones.push(milestone);
        this.mutations.push({ kind: "milestone", target: milestone.title });

        return ok(milestone);
      }
      if (args[3].endsWith("/issues")) {
        const number = this.nextNumber++;
        const issue = {
          ...payload,
          number,
          node_id: `I_${number}`,
          state: "open",
          type: payload.type,
          labels: payload.labels.map((name) => ({ name })),
          milestone: payload.milestone
            ? {
                title: this.milestones.find(
                  (m) => m.number === payload.milestone,
                ).title,
              }
            : null,
          parent: null,
          blockers: new Set(),
          events: payload.labels.includes("foreman: hold")
            ? [
                {
                  event: "labeled",
                  label: { name: "foreman: hold" },
                  actor: { login: "fixture-bot" },
                },
              ]
            : [],
        };
        this.issues.set(number, issue);
        this.mutations.push({ kind: "issue", target: number });
        if (this.fail("lost-create")) return failed();

        return ok({ number, node_id: issue.node_id });
      }
    }
    if (args[1] === "--method" && args[2] === "DELETE") {
      const number = Number(/issues\/(\d+)/u.exec(args[3])?.[1]);
      const issue = this.issues.get(number);
      if (!issue || !args[3].endsWith("/labels/foreman%3A%20hold"))
        throw Error(`unexpected delete ${args.join(" ")}`);
      if (this.fail("failed-release")) return failed();
      issue.labels = issue.labels.filter(
        (label) => label.name !== "foreman: hold",
      );
      issue.events.push({
        event: "unlabeled",
        label: { name: "foreman: hold" },
        actor: { login: "fixture-bot" },
      });
      this.mutations.push({ kind: "release", target: number });

      return ok(null);
    }
    if (args[1]?.includes("/events?")) {
      const number = Number(/issues\/(\d+)/u.exec(args[1])?.[1]);

      return ok(this.issues.get(number)?.events ?? []);
    }
    if (args[1]?.includes("/issues/")) {
      const number = Number(args[1].split("/").at(-1));

      return ok(this.issue(number));
    }
    throw Error(`unexpected gh ${args.join(" ")}`);
  }
}
