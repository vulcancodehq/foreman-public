import assert from "node:assert/strict";
import {
  appendFileSync,
  cpSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
  readdirSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { readJsonRecord } from "../../scripts/distribution/json.ts";
import {
  publish,
  releaseMain,
  run,
  type Command,
} from "../../scripts/release.ts";
import { projected } from "./release-host.ts";
export const root = resolve(import.meta.dirname, "../..");

function sourceVersion(source: string): string {
  const { version } = readJsonRecord(join(source, "package.json"));
  assert.ok(typeof version === "string");

  return version;
}

function projectedTag(args: string[]): string {
  if (!args.includes("--jq")) return "";
  const projection = args[args.indexOf("--jq") + 1];
  const rawTag = projection?.match(/select\(\.tag_name == (.+)\) \|/)?.[1];
  assert.ok(rawTag);
  const tag: unknown = JSON.parse(rawTag);
  assert.ok(typeof tag === "string");
  assert.equal(
    projection,
    `{count: length, releases: [.[] | select(.tag_name == ${JSON.stringify(tag)}) | {id, tag_name, draft, prerelease, immutable, published_at, assets: [.assets[] | {id, name, state, size, digest}]}]}`,
  );

  return tag;
}

export async function releaseFixture() {
  const lab = realpathSync(
    mkdtempSync(join(tmpdir(), "foreman-release-distribution-")),
  );
  const source = join(lab, "source");
  mkdirSync(source);
  const deleted = new Set(
    run("git", ["ls-files", "-d"], root).trim().split("\n").filter(Boolean),
  );
  for (const path of run("git", ["ls-files", "-co", "--exclude-standard"], root)
    .trim()
    .split("\n")) {
    if (!path || deleted.has(path)) continue;
    mkdirSync(dirname(join(source, path)), { recursive: true });
    cpSync(join(root, path), join(source, path));
  }

  const git = (...args: string[]) => run("git", args, source).trim();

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
  git("config", "commit.gpgsign", "true");
  writeFileSync(join(source, ".git/info/exclude"), "node_modules\n");
  git("add", ".");
  git("commit", "-S", "-m", "feat: synthetic workspace");
  symlinkSync(join(root, "node_modules"), join(source, "node_modules"), "dir");
  const origin = join(lab, "origin.git");
  run("git", ["init", "--bare", origin], lab);
  git("remote", "add", "origin", origin);
  git("push", "-u", "origin", "main");
  const releases = new Map<
    string,
    {
      tag_name: string;
      draft: boolean;
      assets: Array<{ name: string; state: "uploaded"; size: number }>;
    }
  >();
  let failAfterArchive = false;
  let uploads = 0;
  let extraAsset = false;
  const creations = new Map<string, number>();

  const releaseByTag = (tag: string) => {
    const release = releases.get(tag);
    assert.ok(release, tag);

    return release;
  };

  const uploadAssets = (tag: string, assets: string[]) => {
    const release = releaseByTag(tag);
    assert.ok(release.draft);
    for (const asset of assets) {
      uploads++;
      cpSync(asset, join(lab, tag, basename(asset)));
      release.assets = readdirSync(join(lab, tag)).map((name) => ({
        name,
        state: "uploaded",
        size: statSync(join(lab, tag, name)).size,
      }));
      if (failAfterArchive && asset.endsWith(".tar.gz")) {
        failAfterArchive = false;
        throw new Error("interrupted after archive upload");
      }
    }
  };

  const command: Command = (file, args, cwd = source) => {
    if (file === "gh") {
      if (args[0] === "api") {
        const current = [...releases.values()].map((release) =>
          extraAsset
            ? {
                ...release,
                assets: [
                  ...release.assets,
                  { name: "unexpected.txt", state: "uploaded", size: 1 },
                ],
              }
            : release,
        );
        const pages = [current.map(projected)];
        const history = join(lab, "history.json");
        writeFileSync(history, JSON.stringify(pages));
        const endpoint = args.find((arg) => arg.startsWith("repos/"));
        assert.ok(endpoint);
        const page = Number(
          new URL(endpoint, "https://example.test").searchParams.get("page") ??
            1,
        );
        const tag = projectedTag(args);

        return run(
          process.execPath,
          [
            "--input-type=module",
            "-e",
            `
          import {readFileSync} from 'node:fs';
          const pages = JSON.parse(readFileSync(process.argv[1], 'utf8'));
          const page = pages[Number(process.argv[2]) - 1] ?? [];
          process.stdout.write(JSON.stringify(process.argv[3] === 'true'
            ? {count: page.length, releases: page.filter(r => r.tag_name === process.argv[4])}
            : pages));
        `,
            history,
            String(page),
            String(args.includes("--jq")),
            tag,
          ],
          cwd,
        );
      }
      const tag = args[2];
      assert.ok(tag);
      if (args[1] === "create") {
        creations.set(tag, (creations.get(tag) ?? 0) + 1);
        releases.set(tag, { tag_name: tag, draft: true, assets: [] });
        mkdirSync(join(lab, tag));
      } else if (args[1] === "upload") {
        assert.ok(args.includes("--clobber"));
        uploadAssets(tag, args.slice(3, args.indexOf("--repo")));
      } else if (args[1] === "edit") {
        releaseByTag(tag).draft = false;
      } else throw new Error(`Unexpected gh command: ${args.join(",")}`);

      return "";
    }

    return run(file, args, cwd);
  };

  const publisher = (tag: string) =>
    publish(tag, { cwd: source, cmd: command });

  const finishNativePublication = (tag: string) => {
    const release = releases.get(tag);
    assert.ok(release?.draft);
    release.draft = false;
  };

  const firstChecked = git("rev-parse", "HEAD");
  await releaseMain(source, firstChecked, publisher);
  const firstTag = `v${sourceVersion(source)}`;
  finishNativePublication(firstTag);
  const hostFile = join(
    source,
    "packages/pair/hosts/codex/skills/status/SKILL.md",
  );
  appendFileSync(hostFile, "\nSynthetic release B.\n");
  git("add", ".");
  git("commit", "-S", "-m", "fix: second fixture release");
  git("push", "origin", "main");
  const secondChecked = git("rev-parse", "HEAD");
  failAfterArchive = true;
  await assert.rejects(
    releaseMain(source, secondChecked, publisher),
    /interrupted after archive upload/,
  );
  const secondTag = `v${sourceVersion(source)}`;
  const tags = git("tag", "-l");
  git("reset", "--hard", secondChecked);
  extraAsset = true;
  await assert.rejects(
    releaseMain(source, secondChecked, publisher),
    /Asset inventory/,
  );
  assert.equal(releaseByTag(secondTag).draft, true);
  extraAsset = false;
  const recoveryVersion = sourceVersion(source);
  assert.match(
    await releaseMain(source, secondChecked, publisher),
    /Recovered/,
  );
  assert.equal(git("tag", "-l"), tags);
  assert.equal(sourceVersion(source), recoveryVersion);
  assert.equal(creations.get(secondTag), 1);
  finishNativePublication(secondTag);
  git("reset", "--hard", secondTag);
  writeFileSync(
    join(source, "changes/999998-synthetic-token-notes.md"),
    "# fix: redact ghp_ and github_pat_ token prefixes\n",
  );
  appendFileSync(hostFile, "\nSynthetic policy-refusal release.\n");
  git("add", ".");
  git("commit", "-S", "-m", "fix: synthetic release-note policy refusal");
  git("push", "origin", "main");
  const releasesBeforeRefusal = releases.size;
  const checkedBeforeRefusal = git("rev-parse", "HEAD");
  const tagsBeforeRefusal = git("tag", "-l");
  const uploadsBeforeRefusal = uploads;
  await assert.rejects(
    releaseMain(source, git("rev-parse", "HEAD"), publisher),
    /credential/,
  );
  assert.equal(
    releases.size,
    releasesBeforeRefusal,
    "policy refusal must not create a GitHub release",
  );
  assert.equal(
    uploads,
    uploadsBeforeRefusal,
    "policy refusal must not upload release assets",
  );
  assert.equal(
    git("tag", "-l"),
    tagsBeforeRefusal,
    "policy refusal must not create a tag",
  );
  assert.equal(
    git("rev-parse", "HEAD"),
    checkedBeforeRefusal,
    "policy refusal must restore only its local release metadata",
  );
  assert.equal(
    git("rev-parse", "origin/main"),
    checkedBeforeRefusal,
    "policy refusal must not push a release commit",
  );
  writeFileSync(
    join(source, "changes/999998-synthetic-token-notes.md"),
    "# fix: redact synthetic credential prefixes\n",
  );
  git("add", ".");
  git("commit", "-S", "-m", "fix: correct synthetic release-note prose");
  git("push", "origin", "main");
  assert.match(
    await releaseMain(source, git("rev-parse", "HEAD"), publisher),
    /Released/,
  );
  assert.equal(
    releases.size,
    releasesBeforeRefusal + 1,
    "a corrected later source must still release",
  );
  const beforeStale = uploads;
  git("reset", "--hard", firstChecked);
  assert.equal(
    await releaseMain(source, firstChecked, publisher),
    "Skipped stale CI commit",
  );
  assert.equal(uploads, beforeStale);

  const extract = (tag: string) => {
    const name = `foreman-distribution-${tag.slice(1)}`;
    run("tar", ["-xpzf", join(lab, tag, `${name}.tar.gz`), "-C", lab], lab);

    return join(lab, name);
  };

  return {
    lab,
    source,
    git,
    firstTag,
    secondTag,
    firstChecked,
    secondChecked,
    first: extract(firstTag),
    second: extract(secondTag),
    cleanup: () => rmSync(lab, { recursive: true, force: true }),
  };
}
