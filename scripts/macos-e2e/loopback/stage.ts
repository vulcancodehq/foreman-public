import type { Fields } from "../../packaging/json-fields.ts";
import type { RpcReply } from "../drivers/unix-rpc.ts";
import type { LaneAccount } from "../lib/accounts.ts";
import type { FakeGithub } from "./fake-github.ts";

export interface CliOptions {
  /** Returns the JSON output of a command that exits with findings. */
  allowFailure?: boolean;
  timeoutMs?: number;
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
  /** The watch events after `since`, oldest first. */
  events: (since: number) => Promise<Fields[]>;
  /** Launch flags that the lane driver needs on this host. */
  laneEnvironment: (account: LaneAccount) => readonly string[];
  /** Creates an empty file in a lane's workspace as the lane's own account. */
  touch: (account: LaneAccount, path: string) => Promise<void>;
  exists: (path: string) => Promise<boolean>;
  /** Reads a marker that the lane driver wrote, or null when it wrote none. */
  marker: (lane: LaneFiles, name: string) => Promise<Fields | null>;
  /** Uses the lane's last capability on `relay.sock` and `foremand-lane.sock`. */
  probeRevoked: (account: LaneAccount) => Promise<Fields>;
  diagnose: (op: string, params: object) => Promise<RpcReply>;
  /** Ends `foremand` with SIGKILL and returns once its successor serves. */
  killForemand: () => Promise<{ before: number; after: number }>;
  /** The newest finished run that `foreman-qad` stored for a head. */
  qaRun: (pull: number, head: string) => Promise<Fields>;
  processGroup: (pid: number) => Promise<number>;
  /** Whether signal 0 gives ESRCH for a process, or for a group when `id` is negative. */
  isGone: (id: number) => boolean;
}
