import type { Fields } from "../../packaging/json-fields.ts";
import type { RpcReply } from "../drivers/unix-rpc.ts";
import type { LaneAccount } from "../lib/accounts.ts";
import type { Overrides } from "../lib/configure.ts";
import type { withCompanion } from "../lib/services.ts";
import type { FakeGithub } from "./fake-github.ts";

export interface CliOptions {
  /** Returns the JSON output of a command that exits with findings. */
  allowFailure?: boolean;
  timeoutMs?: number;
  /** Also runs after an interruption, which restoring a setting needs. */
  uninterruptible?: boolean;
}

export interface LaneFiles {
  account: LaneAccount;
  workspace: string;
}

/** What a loopback scenario may do to the host. Every account change stays behind this interface. */
export interface Stage {
  github: FakeGithub;
  /** The first commit of the fixture repository. */
  headSha: string;
  /** The founder's mirror, which a lane reads after a conflict. */
  mirror: string;
  foreman: (args: readonly string[], options?: CliOptions) => Promise<Fields>;
  pair: (args: readonly string[], options?: CliOptions) => Promise<Fields>;
  /** The exit status of a `foreman` command that may fail. */
  exitCode: (args: readonly string[]) => Promise<number>;
  withCompanion: typeof withCompanion;
  /** The watch events after `since`, oldest first. */
  events: (since: number) => Promise<Fields[]>;
  /** Launch flags that the lane driver needs on this host. */
  laneEnvironment: (account: LaneAccount) => readonly string[];
  /** Creates an empty file in a lane's workspace as the lane's own account. */
  touch: (account: LaneAccount, path: string) => Promise<void>;
  exists: (path: string) => Promise<boolean>;
  /** Reads a marker that the lane driver wrote, or null when it wrote none. */
  marker: (lane: LaneFiles, name: string) => Promise<Fields | null>;
  /** Polls every lane socket until each one refuses the capability, and returns the last report. */
  settledRevocation: (
    account: LaneAccount,
    capability: string,
  ) => Promise<Fields>;
  /** Runs one mode of the isolation probes as a lane account, with a capability on its stdin. */
  probe: (
    account: LaneAccount,
    args: readonly string[],
    capability?: string,
  ) => Promise<Fields>;
  /** Takes the capability that the account's newest lane recorded, and removes its file. */
  takeCapability: (account: LaneAccount) => Promise<string>;
  /** Removes that file if nothing took the capability. */
  discardCapability: (account: LaneAccount) => Promise<unknown>;
  /** The owner, mode and type of a path that the founder cannot read. */
  ownership: (path: string) => Promise<string>;
  diagnose: (op: string, params: object) => Promise<RpcReply>;
  /** Runs a `foreman` command that needs `sudo`. */
  privileged: (args: readonly string[]) => Promise<Fields>;
  /** Defines the synthetic provider for `work`, then removes it and restores the roles file. */
  withProviders: <T>(work: () => Promise<T>) => Promise<T>;
  /** Runs `work` while `foremand` has these settings too, then restores its configuration. */
  withForemand: <T>(overrides: Overrides, work: () => Promise<T>) => Promise<T>;
  /** Runs `work`, which must not ask for `foreman status`, in PR-only mode, then restores it. */
  withPrOnly: <T>(work: () => Promise<T>) => Promise<T>;
  /** Ends `foremand` with SIGKILL and returns once its successor serves. */
  killForemand: () => Promise<{ before: number; after: number }>;
  /** The newest finished run that `foreman-qad` stored for a head. */
  qaRun: (pull: number, head: string) => Promise<Fields>;
  /** Every assessment that `foreman-qad` began for a head, oldest first, also those it retried. */
  qaAssessments: (pull: number, head: string) => Promise<Fields[]>;
  processGroup: (pid: number) => Promise<number>;
  /** Whether signal 0 gives ESRCH for a process, or for a group when `id` is negative. */
  isGone: (id: number) => boolean;
}
