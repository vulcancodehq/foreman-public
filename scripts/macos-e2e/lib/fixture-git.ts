import { withoutCredentials } from "./environment.ts";
import { run } from "./process.ts";

/** Runs Git with a synthetic identity and none of the host's configuration. */
export const git = (cwd: string, args: readonly string[]) =>
  run(
    "git",
    [
      "-c",
      "user.name=Foreman E2E Fixture",
      "-c",
      "user.email=fixture@example.test",
      ...args,
    ],
    {
      cwd,
      timeoutMs: 120_000,
      env: {
        ...withoutCredentials(process.env),
        GIT_CONFIG_NOSYSTEM: "1",
        GIT_CONFIG_GLOBAL: "/dev/null",
      },
    },
  );

export async function commitAll(directory: string): Promise<string> {
  await git(directory, ["init", "--quiet", "--initial-branch=main"]);
  await git(directory, ["add", "--all"]);
  await git(directory, ["commit", "--quiet", "--message=Synthetic fixture"]);

  return (await git(directory, ["rev-parse", "HEAD"])).stdout.trim();
}
