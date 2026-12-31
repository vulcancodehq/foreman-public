import { join } from "node:path";
import {
  USERS,
  homeOf,
  uidOf,
  type LaneAccount,
  type Uids,
} from "./accounts.ts";
import { SYSTEM_PATH } from "./environment.ts";
import { BROKER_APPS, EVIDENCE_REPO, FIXTURE_REPO } from "./fixture.ts";
import { PublicFailure, publicMessage } from "./failure.ts";
import {
  ROOT_FILE,
  ROOT_PROGRAM,
  installDirectory,
  installFile,
  installJson,
  installPrivateDirectory,
  installText,
  privateTo,
  writePrivateFile,
} from "./install.ts";
import {
  BROKER_DIR,
  DIAG_STATE,
  DRIVERS,
  LANE_SOCKET,
  LIBEXEC,
  NODE,
  PROVIDERS_FILE,
  REVIEWER_CONFIG,
  ROLES_FILE,
  SHARED,
  WEBHOOK_PORT,
  founderPaths,
} from "./layout.ts";
import { installNode } from "./node-runtime.ts";
import { hasAbandonedCommands, sudo, until, type Executor } from "./process.ts";
import { PROVIDERS, PROVIDER_CREDENTIAL } from "./routes.ts";

export type Mode = "primary-only" | "full";

/** Signs the loopback webhooks that seed synthetic issues. It protects nothing. */
export const WEBHOOK_SECRET = "foreman-e2e-synthetic-webhook";

const APP_IDS = new Map(BROKER_APPS.map((app, index) => [app, index + 1]));

const lanesOf = (mode: Mode): LaneAccount[] =>
  mode === "full" ? ["primary", "routed"] : ["primary"];

const peers = (mode: Mode, founder: string) => ({
  founder_user: founder,
  lane_user: USERS.primary,
  ...(mode === "full" ? { routed_user: USERS.routed } : {}),
});

export async function configureSudoers(
  mode: Mode,
  founder: string,
): Promise<void> {
  const rules = [
    ...lanesOf(mode).map(
      (lane) =>
        `${founder} ALL = (${USERS[lane]}) NOPASSWD: SETENV: /usr/bin/env`,
    ),
    `${founder} ALL = (root) NOPASSWD: ${LIBEXEC}/roles-helper ""`,
    "",
  ].join("\n");
  const staged = join(founderPaths().home, "sudoers");
  await writePrivateFile(staged, rules);
  await sudo(["/usr/sbin/visudo", "-cf", staged]);
  await installFile(staged, "/private/etc/sudoers.d/foreman-e2e", {
    ...ROOT_FILE,
    mode: "0440",
  });
}

export async function configureSharedRoots(
  founder: string,
  group: string,
): Promise<void> {
  const own = { owner: founder, group, mode: "0755" };
  for (const path of [SHARED, join(SHARED, "workspaces")])
    await installDirectory(path, ROOT_PROGRAM);
  for (const name of ["trash", "caches"])
    await installDirectory(join(SHARED, name), own);
  await installDirectory(join(SHARED, "git"), { ...own, mode: "0700" });
}

export async function configureLane(lane: LaneAccount): Promise<void> {
  const user = USERS[lane];
  const own = { ...privateTo(user), mode: "0700" };
  await installDirectory(join(SHARED, "workspaces", lane), own);
  await installDirectory(join(SHARED, "caches", lane), {
    ...own,
    mode: "0711",
  });
  const config = ".config/foreman-lanes";
  await installPrivateDirectory(user, homeOf(user), config);
  await installJson(
    lane === "routed"
      ? { OPENROUTER_API_KEY: "synthetic-routed", ...PROVIDER_CREDENTIAL }
      : { CLAUDE_CODE_OAUTH_TOKEN: "synthetic-primary" },
    join(homeOf(user), config, "model-env.json"),
    privateTo(user),
  );
}

export async function configureBroker(
  mode: Mode,
  founder: string,
  { controlPlane }: { controlPlane: boolean },
): Promise<void> {
  const app = (name: (typeof BROKER_APPS)[number]) => ({
    app_id: APP_IDS.get(name),
    installation_ids: { acme: 1 },
    key_path: join(BROKER_DIR, `${name}.pem`),
  });

  await installJson(
    {
      ...peers(mode, founder),
      broker_user: USERS.broker,
      relay_user: USERS.relay,
      reviewer_user: USERS.reviewer,
      qa_user: USERS.qa,
      diagnostic_user: USERS.diag,
      repositories: [FIXTURE_REPO],
      ...(controlPlane ? { control_plane_app: app("control") } : {}),
      lanes_app: {
        ...app("lanes"),
        permissions: {
          contents: "write",
          pull_requests: "write",
          issues: "write",
        },
      },
      reviewer_app: app("reviewer"),
      qa_app: app("qa"),
      evidence_app: app("evidence"),
      qa_evidence_repository: EVIDENCE_REPO,
      reviewer_credential_path: join(BROKER_DIR, "reviewer-credential.json"),
    },
    join(BROKER_DIR, "brokerd.json"),
    privateTo(USERS.broker),
  );
}

export async function configureBrokerSecrets(keys: string): Promise<void> {
  const own = privateTo(USERS.broker);
  await installPrivateDirectory(
    USERS.broker,
    homeOf(USERS.broker),
    ".config/foreman-broker",
  );
  for (const app of BROKER_APPS)
    await installFile(
      join(keys, `${app}.pem`),
      join(BROKER_DIR, `${app}.pem`),
      own,
    );
  await installJson({}, join(BROKER_DIR, "reviewer-credential.json"), own);
}

/** What the loopback suite adds to a service's configuration. The stock suite adds nothing. */
export type Overrides = Readonly<Record<string, unknown>>;

const RELAY_DIRECTORY = ".config/foreman-relay";

/** Replaces the relay's configuration, also after an interruption. */
export async function installRelay(
  { mode, founder }: { mode: Mode; founder: string },
  overrides: Overrides,
  execute?: Executor,
): Promise<void> {
  const config = {
    ...peers(mode, founder),
    broker_user: USERS.broker,
    gh_bin: "/usr/bin/false",
    protected_branches: ["main"],
    ...overrides,
  };
  const staged = join(founderPaths().home, "relayd.json");
  await writePrivateFile(staged, `${JSON.stringify(config, null, 2)}\n`);
  const own = ["-o", USERS.relay, "-g", "staff", "-m", "0600"];
  const target = join(homeOf(USERS.relay), RELAY_DIRECTORY, "relayd.json");
  const args = ["/usr/bin/install", ...own, "--", staged, target];
  await sudo(args, { ...RESTORING, execute });
}

export async function configureRelay(
  mode: Mode,
  founder: string,
  overrides: Overrides = {},
): Promise<void> {
  const home = homeOf(USERS.relay);
  await installPrivateDirectory(USERS.relay, home, RELAY_DIRECTORY);
  await installRelay({ mode, founder }, overrides);
}

export async function configureReviewerAndQa(
  { mode, founder }: { mode: Mode; founder: string },
  uids: Uids,
  overrides: { reviewer?: Overrides; qa?: Overrides } = {},
): Promise<void> {
  const broker = uidOf(uids, USERS.broker);
  await installPrivateDirectory(
    USERS.reviewer,
    homeOf(USERS.reviewer),
    ".config/pair",
  );
  await installJson({}, REVIEWER_CONFIG, privateTo(USERS.reviewer));
  await installDirectory("/private/etc/pair", ROOT_PROGRAM);
  await installJson(
    {
      ...peers(mode, founder),
      backend: "claude",
      backend_command: "/usr/bin/false",
      review_mode: "single",
      broker_uid: broker,
      ...overrides.reviewer,
    },
    "/private/etc/pair/reviewerd.json",
    ROOT_FILE,
  );
  await installJson(
    {
      ...peers(mode, founder),
      qa_user: USERS.qa,
      expected_broker_uid: broker,
      expected_diag_uid: uidOf(uids, USERS.diag),
      evidence_repo: EVIDENCE_REPO,
      app_identities: {
        qa_app_id: APP_IDS.get("qa"),
        reviewer_app_id: APP_IDS.get("reviewer"),
        foreman_app_id: APP_IDS.get("control"),
      },
      vision_backend: "claude",
      vision_command: "/usr/bin/false",
      ...overrides.qa,
    },
    "/private/etc/pair/qad.json",
    ROOT_FILE,
  );
}

export const IMPLEMENTER = { model: "sonnet", effort: "high" };

export const ROLES = {
  version: 1,
  revision: 1,
  updated_at: "2026-01-01T00:00:00Z",
  roles: {
    implementer: IMPLEMENTER,
    designer: { model: "haiku" },
    reviewer: { model: "sonnet", effort: "medium" },
    qa: { model: "haiku" },
  },
};

/** Also runs after an interruption, whose teardown leaves only seconds. */
export const RESTORING = { uninterruptible: true, timeoutMs: 10_000 } as const;

/**
 * Runs `work`, then every step of `restores`, whatever failed before it, and reports each failure.
 * An interrupted command can still change the host, so the restoration waits for its end.
 */
export async function withRestored<T>(
  work: () => Promise<T>,
  restores: readonly (() => Promise<unknown>)[],
): Promise<T> {
  const failures: unknown[] = [];

  const attempt = async <R>(step: () => Promise<R>) => {
    const [outcome] = await Promise.allSettled([Promise.resolve().then(step)]);
    if (outcome.status === "rejected") failures.push(outcome.reason);

    return outcome;
  };

  const worked = await attempt(work);

  const isQuiet = () => Promise.resolve(!hasAbandonedCommands());

  const quiet = () => until("abandoned commands to end", isQuiet, RESTORING);

  for (const step of [quiet, ...restores]) await attempt(step);
  const [first, ...others] = failures;
  if (others.length > 0)
    throw new PublicFailure(failures.map(publicMessage).join("; "), {
      cause: first,
    });
  if (worked.status === "fulfilled" && failures.length === 0)
    return worked.value;
  throw first;
}

export async function installRoles(execute?: Executor): Promise<void> {
  const staged = join(founderPaths().home, "roles.json");
  await writePrivateFile(staged, `${JSON.stringify(ROLES, null, 2)}\n`);
  const own = ["-o", "root", "-g", "wheel", "-m", "0644"];
  const target = `/private${ROLES_FILE}`;
  const options = { ...RESTORING, execute };
  await sudo(["/usr/bin/install", ...own, "--", staged, target], options);
}

export const installProviders = () =>
  installJson(PROVIDERS, `/private${PROVIDERS_FILE}`, ROOT_FILE);

export const removeProviders = (execute?: Executor) =>
  sudo(["/bin/rm", "-f", "--", `/private${PROVIDERS_FILE}`], {
    ...RESTORING,
    execute,
  });

export async function configureDiagnostics(
  founder: string,
  overrides: Overrides = {},
): Promise<void> {
  const home = homeOf(USERS.diag);
  await installPrivateDirectory(USERS.diag, home, "state");
  await installDirectory("/private/etc/foreman", ROOT_PROGRAM);
  await installRoles();
  await installDirectory("/Library/ForemanE2E", ROOT_PROGRAM);
  await installDirectory(SEEDS, ROOT_PROGRAM);
  await installJson(
    {
      founder_user: founder,
      qa_user: USERS.qa,
      diag_home: home,
      mirror_root: join(DIAG_STATE, "git"),
      base_trees_root: join(DIAG_STATE, "git"),
      workspaces_root: join(DIAG_STATE, "workspaces"),
      trash_root: join(DIAG_STATE, "trash"),
      seed_cache_root: SEEDS,
      node_binary: NODE,
      ...overrides,
    },
    "/private/etc/foreman/diagd.json",
    ROOT_FILE,
  );
}

export const SEEDS = "/Library/ForemanE2E/seeds";

export async function configureForemand(
  uids: Uids,
  overrides: Overrides = {},
): Promise<void> {
  const paths = founderPaths();
  const config = {
    socket_path: paths.socket,
    db_path: paths.database,
    pair_user_config_path: join(paths.home, ".config/pair/config.json"),
    lane_socket_path: LANE_SOCKET,
    mirrors_root: join(SHARED, "git"),
    bases_root: join(SHARED, "git"),
    workspaces_root: join(SHARED, "workspaces"),
    trash_root: join(SHARED, "trash"),
    caches_root: join(SHARED, "caches"),
    lane_identity: {
      mode: "restricted_users",
      primary_user: USERS.primary,
      routed_user: USERS.routed,
    },
    seatbelt_write_fence: true,
    expected_broker_uid: uidOf(uids, USERS.broker),
    harness_commands: { claude: join(DRIVERS, "claude") },
    default_lane_env: { PATH: SYSTEM_PATH },
    stop_running_lanes_on_shutdown: false,
    webhook: {
      bind_addr: `127.0.0.1:${String(WEBHOOK_PORT)}`,
      secret: WEBHOOK_SECRET,
    },
    ...overrides,
  };
  await writePrivateFile(paths.config, JSON.stringify(config, null, 2));
}

/** Lane and service accounts cannot enter the checkout, so the drivers get root-owned copies. */
export async function installDrivers(source: string): Promise<void> {
  await installDirectory(DRIVERS, ROOT_PROGRAM);
  await installNode();
  for (const name of [
    "claude-plugins",
    "egress-probe",
    "fixture-change",
    "implement-lane",
    "isolation-probes",
    "scripted-lane",
    "scripted-reviewer",
    "scripted-vision",
    "stub-hc",
    "unix-rpc",
  ])
    await installFile(
      join(source, `${name}.ts`),
      join(DRIVERS, `${name}.ts`),
      ROOT_FILE,
    );
  await installText(
    `#!/bin/sh\nexec ${NODE} ${DRIVERS}/scripted-lane.ts "$@"\n`,
    join(DRIVERS, "claude"),
    ROOT_PROGRAM,
  );
  await installText(
    `#!/bin/sh\nexec ${NODE} ${DRIVERS}/stub-hc.ts "$@"\n`,
    join(DRIVERS, "stub-hc"),
    ROOT_PROGRAM,
  );
}
