import assert from "node:assert/strict";
import { createHmac } from "node:crypto";
import type { TestContext } from "node:test";
import { jsonRecord } from "../../scripts/distribution/json.ts";
import { WEBHOOK_SECRET } from "../../scripts/macos-e2e/lib/configure.ts";
import { FIXTURE_REPO } from "../../scripts/macos-e2e/lib/fixture.ts";
import { FOREMAN, WEBHOOK_PORT } from "../../scripts/macos-e2e/lib/layout.ts";
import type { Executor } from "../../scripts/macos-e2e/lib/process.ts";
import {
  positiveInteger,
  text,
  type Fields,
} from "../../scripts/packaging/json-fields.ts";
import { FakeServices, commandExit } from "./macos-e2e.ts";

const MAX_PARALLEL = 2;

interface StoredIssue {
  state: string;
  updatedAt: number;
}

/** Answers webhooks and CLI calls from memory, like a `foremand` that cannot reach GitHub. */
export class FakeForemand {
  /** The issues of every webhook with a valid signature, by action. */
  readonly events: { action: string; issue: Fields }[] = [];
  readonly running = new Set<number>();
  /** The CLI commands and webhook actions that fail. */
  readonly refused = new Set<string>();
  /** The webhook actions that are accepted but change nothing. */
  readonly ignored = new Set<string>();
  readonly clock = new FakeServices().clock;
  readonly #issues = new Map<number, StoredIssue>();

  constructor(t: TestContext) {
    t.mock.method(globalThis, "fetch", this.#receive);
  }

  get open(): number[] {
    return [...this.#issues]
      .filter(([, { state }]) => state === "open")
      .map(([number]) => number)
      .sort((a, b) => a - b);
  }

  readonly execute: Executor = (_program, args) => {
    const [command = "", repo, issue] = args.slice(args.indexOf(FOREMAN) + 1);
    assert.equal(repo, FIXTURE_REPO);
    const reply = this.refused.has(command)
      ? undefined
      : this.#answer(command, Number(issue));

    return Promise.resolve(
      reply ? commandExit(0, JSON.stringify(reply)) : commandExit(1),
    );
  };

  #answer(command: string, issue: number): Fields | undefined {
    if (command === "plan") return { ready: this.#ready() };
    if (command === "stop")
      return this.running.delete(issue) ? { new_state: "exited" } : undefined;
    assert.equal(command, "launch");
    const isAdmitted = this.#ready().some(
      ({ number, admitted }) => number === issue && admitted,
    );
    if (!isAdmitted) return undefined;
    this.running.add(issue);
    const lane = {
      attempt_id: `attempt-${String(issue)}`,
      pid: 90_000 + issue,
      workspace_path: `/synthetic/${String(issue)}`,
    };

    return { launched: [lane] };
  }

  #ready() {
    const free = MAX_PARALLEL - this.running.size;

    return this.open
      .filter((number) => !this.running.has(number))
      .map((number, index) => ({ number, admitted: index < free }));
  }

  readonly #receive = (url: unknown, init: RequestInit = {}) => {
    assert.equal(
      url,
      `http://127.0.0.1:${String(WEBHOOK_PORT)}/foreman/webhooks`,
    );
    const { body } = init;
    assert.ok(typeof body === "string");
    const headers = new Headers(init.headers);
    const digest = createHmac("sha256", WEBHOOK_SECRET)
      .update(body)
      .digest("hex");
    const isSigned = headers.get("x-hub-signature-256") === `sha256=${digest}`;
    if (!isSigned) return Promise.resolve(new Response(null, { status: 401 }));
    assert.equal(headers.get("x-github-event"), "issues");
    const event = jsonRecord(JSON.parse(body));
    assert.deepEqual(event.repository, { full_name: FIXTURE_REPO });
    const [action, issue] = [text(event, "action"), jsonRecord(event.issue)];
    this.events.push({ action, issue });
    const isStored =
      this.ignored.has(action) ||
      (!this.refused.has(action) && this.#store(issue));

    return Promise.resolve(
      new Response(null, { status: isStored ? 200 : 500 }),
    );
  };

  #store(issue: Fields): boolean {
    const number = positiveInteger(issue, "number");
    const state = text(issue, "state");
    const updatedAt = Math.floor(Date.parse(text(issue, "updated_at")) / 1_000);
    const stored = this.#issues.get(number);
    if (stored?.updatedAt === updatedAt) return stored.state === state;
    if (!stored || stored.updatedAt < updatedAt)
      this.#issues.set(number, { state, updatedAt });

    return true;
  }
}
