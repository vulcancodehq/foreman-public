#!/usr/bin/env node
import { readFileSync, appendFileSync, writeFileSync } from "node:fs";

const args = process.argv.slice(2);
if (process.env.FAKE_COMMAND_LOG)
  appendFileSync(
    process.env.FAKE_COMMAND_LOG,
    JSON.stringify({ binary: "gh", args }) + "\n",
  );
if (args.length === 1 && args[0] === "--version") {
  console.log("gh version 2.0.0");
  process.exit(0);
}
if (args.join(" ") === "auth status") {
  process.exit(process.env.FAKE_GH_UNAUTHENTICATED ? 1 : 0);
}
if (args[0] === "api" && args[1] === "graphql") {
  if (args.some((arg) => arg.includes("viewerPermission"))) {
    console.log(
      JSON.stringify({
        data: {
          repository: {
            viewerPermission: process.env.FAKE_GH_PERMISSION ?? "WRITE",
          },
        },
      }),
    );
    process.exit(0);
  }
  if (process.env.FAKE_GH_STATE) {
    const path = process.env.FAKE_GH_STATE;
    const state = JSON.parse(readFileSync(path, "utf8"));
    const query = args.find((arg) => arg.startsWith("query="))?.slice(6) ?? "";

    const field = (name) =>
      args.find((arg) => arg.startsWith(`${name}=`))?.slice(name.length + 1);

    const ref = (id) => {
      const issue = state.issues.find((item) => item.node_id === id);

      return {
        id,
        number: issue?.number,
        repository: {
          nameWithOwner:
            process.env.FAKE_GH_REPOSITORY ?? "synthetic-example/pocket-log",
        },
      };
    };

    if (query.startsWith("query($id:")) {
      const issue = state.issues.find((item) => item.node_id === field("id"));

      const nodes = (values) => ({
        totalCount: values.length,
        nodes: values.map(ref),
      });

      console.log(
        JSON.stringify({
          data: {
            node: issue
              ? {
                  ...ref(issue.node_id),
                  parent: issue.parent ? ref(issue.parent) : null,
                  subIssues: nodes(issue.subIssues ?? []),
                  blockedBy: nodes(issue.blockedBy ?? []),
                }
              : null,
          },
        }),
      );
      process.exit(0);
    }
    if (query.includes("addSubIssue")) {
      const parent = state.issues.find(
        (item) => item.node_id === field("issueId"),
      );
      const child = state.issues.find(
        (item) => item.node_id === field("subIssueId"),
      );
      parent.subIssues ??= [];
      if (!parent.subIssues.includes(child.node_id))
        parent.subIssues.push(child.node_id);
      child.parent = parent.node_id;
      writeFileSync(path, JSON.stringify(state));
      console.log(
        JSON.stringify({
          data: {
            addSubIssue: {
              issue: ref(parent.node_id),
              subIssue: ref(child.node_id),
            },
          },
        }),
      );
      process.exit(0);
    }
    if (query.includes("addBlockedBy")) {
      const issue = state.issues.find(
        (item) => item.node_id === field("issueId"),
      );
      issue.blockedBy ??= [];
      if (!issue.blockedBy.includes(field("blockingIssueId")))
        issue.blockedBy.push(field("blockingIssueId"));
      writeFileSync(path, JSON.stringify(state));
      console.log(
        JSON.stringify({
          data: { addBlockedBy: { issue: ref(issue.node_id) } },
        }),
      );
      process.exit(0);
    }
  }
  const pages = process.env.FAKE_GH_PAGES
    ? JSON.parse(readFileSync(process.env.FAKE_GH_PAGES, "utf8"))
    : [
        {
          data: {
            repository: {
              issues: {
                nodes: [],
                pageInfo: { hasNextPage: false, endCursor: null },
              },
            },
          },
        },
      ];
  const after = args.find((arg) => arg.startsWith("after="))?.slice(6);
  const index = after === undefined ? 0 : Number(after);
  const page = pages[index] ?? pages.at(-1);
  console.log(JSON.stringify(page));
  process.exit(page.errors?.length ? 1 : 0);
}
if (process.env.FAKE_GH_STATE && args[0] === "api") {
  const path = process.env.FAKE_GH_STATE;
  const state = JSON.parse(readFileSync(path, "utf8"));
  if (args[1] === "user") {
    console.log(JSON.stringify({ login: "fake-publisher" }));
    process.exit(0);
  }
  if (args[1] === "--method" && args[2] === "DELETE") {
    const number = Number(args[3].match(/issues\/(\d+)/u)?.[1]);
    const issue = state.issues.find((value) => value.number === number);
    if (!issue) process.exit(2);
    issue.labels = issue.labels.filter(
      (label) => label.name !== "foreman: hold",
    );
    writeFileSync(path, JSON.stringify(state));
    console.log("[]");
    process.exit(0);
  }
  if (args[1]?.includes("/events?")) {
    console.log(
      JSON.stringify([
        {
          event: "labeled",
          label: { name: "foreman: hold" },
          actor: { login: "fake-publisher" },
        },
      ]),
    );
    process.exit(0);
  }
  if (
    args[1] === "--method" &&
    args[2] === "POST" &&
    args[4] === "--input" &&
    args[5] === "-"
  ) {
    const payload = JSON.parse(readFileSync(0, "utf8"));
    if (args[3].endsWith("/milestones")) {
      const value = {
        ...payload,
        number: 10 + state.milestones.length,
        state: "OPEN",
      };
      state.milestones.push(value);
      writeFileSync(path, JSON.stringify(state));
      console.log(JSON.stringify(value));
      process.exit(0);
    }
    if (args[3].endsWith("/issues")) {
      const value = {
        ...payload,
        number: 100 + state.issues.length,
        node_id: `I_${100 + state.issues.length}`,
        state: "open",
        type: { name: payload.type },
        labels: payload.labels.map((name) => ({ name })),
        milestone: payload.milestone
          ? {
              title: state.milestones.find(
                (m) => m.number === payload.milestone,
              )?.title,
            }
          : null,
      };
      state.issues.push(value);
      writeFileSync(path, JSON.stringify(state));
      console.log(JSON.stringify(value));
      process.exit(0);
    }
  }
  const issue = state.issues.find((value) =>
    args[1].endsWith(`/issues/${value.number}`),
  );
  if (issue) {
    console.log(JSON.stringify(issue));
    process.exit(0);
  }
}
process.exit(2);
