import { realpathSync } from "node:fs";
import { tmpdir } from "node:os";

export function isolateDistributionGitDiscovery(): string {
  const ceiling = realpathSync(tmpdir());
  process.env.GIT_CEILING_DIRECTORIES = ceiling;

  return ceiling;
}
