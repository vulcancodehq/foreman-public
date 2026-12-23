import { BROKER_APPS, EVIDENCE_REPO, FIXTURE_REPO } from "../lib/fixture.ts";

export type Permission = "checks" | "contents" | "issues" | "pull_requests";

type AppName = (typeof BROKER_APPS)[number];

/** An account that GitHub shows as the author of a change. */
export interface Actor {
  id: number;
  login: string;
  type: "Bot" | "User";
  app: App | null;
}

export interface App {
  id: number;
  slug: string;
}

export interface Caller {
  actor: Actor;
  /** The one repository that the token can read. */
  repo: string;
  writes: ReadonlySet<Permission>;
}

export const APP_IDS: ReadonlyMap<AppName, number> = new Map(
  BROKER_APPS.map((name, index) => [name, index + 1]),
);

/** `foreman-e2e-brokerd` reports the same slug for each App. */
function appActor(id: number): Actor {
  const app = { id, slug: `foreman-e2e-app-${String(id)}` };

  return { id: 1000 + id, login: `${app.slug}[bot]`, type: "Bot", app };
}

export const APP_ACTORS: ReadonlyMap<AppName, Actor> = new Map(
  [...APP_IDS].map(([name, id]) => [name, appActor(id)]),
);

export const appActorOf = (name: AppName): Actor =>
  APP_ACTORS.get(name) ?? appActor(0);

/** The person who files the synthetic issues and publishes the outside check. */
export const MAINTAINER: Actor = {
  id: 1,
  login: "foreman-e2e-maintainer",
  type: "User",
  app: null,
};

/** The App that publishes the fixture's required CI check. It is none of Foreman's own. */
export const CI_ACTOR: Actor = appActor(99);

const caller = (
  name: AppName,
  repo: string,
  writes: readonly Permission[],
): Caller => ({ actor: appActorOf(name), repo, writes: new Set(writes) });

const REVIEW_WRITES = ["checks", "pull_requests"] as const;

/** The tokens that `foreman-e2e-brokerd` issues, with the permissions of the production broker. */
const CALLERS: ReadonlyMap<string, Caller> = new Map([
  [
    "control_plane_token",
    caller("control", FIXTURE_REPO, [
      "checks",
      "contents",
      "issues",
      "pull_requests",
    ]),
  ],
  [
    "lane_token",
    caller("lanes", FIXTURE_REPO, ["contents", "issues", "pull_requests"]),
  ],
  ["reviewer_token", caller("reviewer", FIXTURE_REPO, REVIEW_WRITES)],
  ["qa_token", caller("qa", FIXTURE_REPO, REVIEW_WRITES)],
  ["qa_evidence_token", caller("evidence", EVIDENCE_REPO, ["contents"])],
  ["qa_evidence_read_token", caller("evidence", EVIDENCE_REPO, [])],
]);

const TOKEN_PREFIX = "foreman-e2e-";

export const syntheticToken = (kind: string) => `${TOKEN_PREFIX}${kind}`;

/** Returns undefined for every token other than a synthetic one. */
const callerOf = (token: string): Caller | undefined =>
  token.startsWith(TOKEN_PREFIX)
    ? CALLERS.get(token.slice(TOKEN_PREFIX.length))
    : undefined;

/** Reads the credential of an API request. */
export function authenticate(
  authorization: string | undefined,
): Caller | undefined {
  const [, token = ""] =
    /^(?:Bearer|token) (\S+)$/i.exec(authorization ?? "") ?? [];

  return callerOf(token);
}

const GIT_USER = "x-access-token:";

/** Reads the credential of a Git request, which sends the token as the password of one user. */
export function authenticateGit(
  authorization: string | undefined,
): Caller | undefined {
  const [, encoded = ""] =
    /^Basic ([\w+/]+={0,2})$/i.exec(authorization ?? "") ?? [];
  const credential = Buffer.from(encoded, "base64").toString("utf8");

  return credential.startsWith(GIT_USER)
    ? callerOf(credential.slice(GIT_USER.length))
    : undefined;
}
