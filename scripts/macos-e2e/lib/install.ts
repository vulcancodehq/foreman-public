import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { sudo } from "./process.ts";

interface Ownership {
  owner: string;
  group: string;
  mode: string;
}

export const ROOT_FILE: Ownership = {
  owner: "root",
  group: "wheel",
  mode: "0644",
};
export const ROOT_PROGRAM: Ownership = { ...ROOT_FILE, mode: "0755" };

export const privateTo = (owner: string): Ownership => ({
  owner,
  group: "staff",
  mode: "0600",
});

const flags = ({ owner, group, mode }: Ownership) =>
  ["-o", owner, "-g", group, "-m", mode] as const;

export async function installDirectory(
  path: string,
  ownership: Ownership,
): Promise<void> {
  await sudo(["/usr/bin/install", "-d", ...flags(ownership), "--", path]);
}

export async function installFile(
  source: string,
  target: string,
  ownership: Ownership,
): Promise<void> {
  await sudo(["/usr/bin/install", ...flags(ownership), "--", source, target]);
}

export async function installText(
  contents: string,
  target: string,
  ownership: Ownership,
): Promise<void> {
  const directory = await mkdtemp(join(tmpdir(), "foreman-e2e-install-"));
  try {
    const source = join(directory, "file");
    await writeFile(source, contents, { mode: 0o600 });
    await installFile(source, target, ownership);
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
}

export const installJson = (
  value: unknown,
  target: string,
  ownership: Ownership,
) => installText(`${JSON.stringify(value, null, 2)}\n`, target, ownership);

export async function installPrivateDirectory(
  user: string,
  home: string,
  relative: string,
): Promise<void> {
  let path = home;
  for (const component of relative.split("/")) {
    path = join(path, component);
    await installDirectory(path, { ...privateTo(user), mode: "0700" });
  }
}

export async function writePrivateFile(
  path: string,
  contents: string,
): Promise<void> {
  await mkdir(dirname(path), { recursive: true, mode: 0o700 });
  await writeFile(path, contents, { mode: 0o600 });
}
