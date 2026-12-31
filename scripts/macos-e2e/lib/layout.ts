import { homedir } from "node:os";
import { join } from "node:path";
import { USERS, homeOf } from "./accounts.ts";

export const PREFIX = "/usr/local";
const BIN = `${PREFIX}/bin`;
export const FOREMAN = `${BIN}/foreman`;
export const FOREMAND = `${BIN}/foremand`;
export const PAIR = `${BIN}/pair`;
export const PANE_BRIDGE = `${BIN}/foreman-pane-bridge`;
export const NODE = `${BIN}/node`;
export const SHARE = `${PREFIX}/share/foreman`;
export const LIBEXEC = `${PREFIX}/libexec/foreman`;
export const DRIVERS = `${PREFIX}/libexec/foreman-e2e`;
export const RUN_DIR = "/private/var/run/foreman";
export const LOG_DIR = "/private/var/log/foreman";
export const LANE_SOCKET = `${RUN_DIR}/lane/foremand-lane.sock`;
export const SHARED = "/Users/Shared/foreman";
export const DIAGNOSTIC_SOURCE = "/Users/Shared/foreman-e2e";
export const ROLES_FILE = "/etc/foreman/roles.json";
export const PROVIDERS_FILE = "/etc/foreman/providers.json";
export const BROKER_DIR = join(homeOf(USERS.broker), ".config/foreman-broker");
export const REVIEWER_CONFIG = join(
  homeOf(USERS.reviewer),
  ".config/pair/config.json",
);
/** The private directories in which the sidecars keep the transcripts of their models. */
export const TRANSCRIPTS = {
  reviewer: join(
    homeOf(USERS.reviewer),
    ".local/state/foreman-reviewerd/transcripts",
  ),
  qa: join(homeOf(USERS.qa), ".local/state/foreman-qad/transcripts"),
} as const;
export const DIAG_STATE = join(homeOf(USERS.diag), "state");
export const WEBHOOK_PORT = 7432;

export const HELPERS = [
  { step: "roles-helper", bundled: "foreman-roles-helper" },
  { step: "rundir-helper", bundled: "foreman-rundir-helper" },
] as const;

export const labelOf = (service: string) =>
  `com.vulcancodehq.foreman.${service}`;

export const daemonPlist = (service: string) =>
  `/Library/LaunchDaemons/${labelOf(service)}.plist`;

/** Paths below the founder's synthetic home, which the offline environment sets. */
export const founderPaths = () => {
  const home = homedir();
  const state = join(home, ".local/state/foreman");
  const logs = join(home, "Library/Logs/foreman");

  return {
    home,
    config: join(home, ".config/foreman/foremand.yaml"),
    socket: join(state, "control/foremand.sock"),
    database: join(state, "control/state.db"),
    releases: join(home, ".local/share/vulcancode/releases"),
    agent: join(home, "Library/LaunchAgents", `${labelOf("foremand")}.plist`),
    canary: join(home, "founder-canary"),
    logs,
    laneLogs: join(logs, "lanes"),
  };
};
