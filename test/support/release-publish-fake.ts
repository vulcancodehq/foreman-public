import assert from "node:assert/strict";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { publish, run, type Command } from "../../scripts/release.ts";
import { projected } from "./release-host.ts";

type InventoryFault =
  "" | "missing" | "duplicate asset" | "published" | "absent";
interface Release {
  tag_name: string;
  draft: boolean;
  assets: Array<{ name: string; state: "uploaded"; size: number }>;
  body?: string;
}

export function releasePublishFake() {
  const lab = realpathSync(
    mkdtempSync(join(tmpdir(), "foreman-publish-fake-")),
  );
  const source = join(lab, "source");
  mkdirSync(source);

  const git = (...args: string[]) => run("git", args, source).trim();

  const tag = "v1.0.1";
  try {
    git("init", "-b", "main");
    git("config", "user.name", "Release Fixture");
    git("config", "user.email", "release@example.test");
    const key = join(lab, "key");
    run("ssh-keygen", ["-q", "-t", "ed25519", "-N", "", "-f", key], lab);
    writeFileSync(
      join(lab, "allowed-signers"),
      `release@example.test ${readFileSync(`${key}.pub`, "utf8")}`,
    );
    git("config", "gpg.format", "ssh");
    git("config", "user.signingkey", key);
    git("config", "gpg.ssh.allowedSignersFile", join(lab, "allowed-signers"));
    mkdirSync(join(source, "scripts/distribution"), { recursive: true });
    writeFileSync(join(source, "scripts/distribution/generate.ts"), "");
    writeFileSync(join(source, "package.json"), '{"version":"1.0.0"}\n');
    writeFileSync(join(source, "CHANGELOG.md"), "# Changelog\n");
    git("add", ".");
    git("commit", "-S", "-m", "feat: synthetic publisher");
    writeFileSync(join(source, "package.json"), '{"version":"1.0.1"}\n');
    writeFileSync(
      join(source, "CHANGELOG.md"),
      "# Changelog\n\n## 1.0.1 — 2026-10-21\n\nSynthetic release.\n",
    );
    git("add", ".");
    git("commit", "-S", "-m", "chore(release): 1.0.1");
    git("tag", "-s", tag, "-m", `Release ${tag}`);
  } catch (error) {
    rmSync(lab, { recursive: true, force: true });
    throw error;
  }

  return {
    cleanup: () => rmSync(lab, { recursive: true, force: true }),
    scenario(fault: InventoryFault = "") {
      const release: Release = { tag_name: tag, draft: true, assets: [] };
      const releases = new Map([[tag, release]]);
      const reads: number[] = [];
      let uploads = 0;
      let inventoryFault: InventoryFault = "";

      const command: Command = (file, args, cwd = source) => {
        if (file === "git") return run(file, args, cwd);
        if (file === "node" && args[0] === "--input-type=module") {
          const options = JSON.parse(
            args[2]!.match(/generateDistribution\((.+)\);$/)![1]!,
          ) as { destination: string };
          mkdirSync(options.destination);
          writeFileSync(join(options.destination, "release.json"), "{}\n");

          return "";
        }
        if (file === "tar" && args[0] === "-czf") {
          writeFileSync(args[1]!, "synthetic distribution");

          return "";
        }
        if (file === "gh") {
          if (args[0] === "api") {
            let current = [...releases.values()];
            if (inventoryFault === "missing")
              current = current.map((r) => ({
                ...r,
                assets: r.assets.slice(1),
              }));
            if (inventoryFault === "duplicate asset")
              current = current.map((r) => ({
                ...r,
                assets: [...r.assets, ...r.assets.slice(0, 1)],
              }));
            if (inventoryFault === "published")
              current = current.map((r) => ({ ...r, draft: false }));
            if (inventoryFault === "absent") current = [];
            const pages: Release[][] =
              uploads > 0
                ? [
                    Array.from({ length: 100 }, (_, index) => ({
                      tag_name: `v9.0.${index}`,
                      draft: false,
                      assets: [],
                      body: "x".repeat(12_000),
                    })),
                    [
                      ...current,
                      ...Array.from(
                        { length: 100 - current.length },
                        (_, index) => ({
                          tag_name: `v8.0.${index}`,
                          draft: false,
                          assets: [],
                        }),
                      ),
                    ],
                  ]
                : [current];
            if (uploads > 0)
              assert.ok(
                Buffer.byteLength(JSON.stringify(pages[0])) > 1024 * 1024,
              );
            const endpoint = args.find((arg) => arg.startsWith("repos/"))!;
            const page = Number(
              new URL(endpoint, "https://example.test").searchParams.get(
                "page",
              ) ?? 1,
            );
            reads.push(page);
            assert.equal(
              args[args.indexOf("--jq") + 1],
              `{count: length, releases: [.[] | select(.tag_name == ${JSON.stringify(tag)}) | {id, tag_name, draft, prerelease, immutable, published_at, assets: [.assets[] | {id, name, state, size, digest}]}]}`,
            );
            const history = pages[page - 1] ?? [];

            return JSON.stringify({
              count: history.length,
              releases: history
                .filter((r) => r.tag_name === tag)
                .map(projected),
            });
          }
          if (args[1] === "upload") {
            reads.length = 0;
            assert.ok(release.draft);
            assert.ok(args.includes("--clobber"));
            const assets = args.slice(3, args.indexOf("--repo"));
            uploads += assets.length;
            release.assets = assets.map((path) => ({
              name: basename(path),
              state: "uploaded",
              size: statSync(path).size,
            }));
            inventoryFault = fault;

            return "";
          }
          if (args[1] === "edit") {
            assert.deepEqual(
              reads,
              [1, 2, 3],
              "reconciliation must restart at page 1 and read past a full matching page",
            );
            release.draft = false;

            return "";
          }
        }
        throw new Error(`Unexpected command: ${file} ${args.join(" ")}`);
      };

      return {
        release,
        reads,
        publish: () => publish(tag, { cwd: source, cmd: command }),
      };
    },
  };
}
