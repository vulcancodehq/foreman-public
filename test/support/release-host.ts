import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { jsonRecord } from "../../scripts/distribution/json.ts";
import { run, type Command } from "../../scripts/release.ts";
import { httpError, releaseStateRef, textField } from "./release-state-ref.ts";

const REPO = "repos/vulcancodehq/foreman/";

export const sha256 = (bytes: string | Buffer) =>
  createHash("sha256").update(bytes).digest("hex");

export interface HostAsset {
  id: number;
  name: string;
  state: string;
  size: number;
  digest: string | null;
}

export interface HostRelease {
  id: number;
  tag_name: string;
  draft: boolean;
  prerelease: boolean;
  immutable: boolean;
  published_at: string | null;
  assets: HostAsset[];
}

export const hostRelease = (
  release: Partial<HostRelease> & Pick<HostRelease, "id" | "tag_name">,
): HostRelease => ({
  draft: true,
  prerelease: false,
  immutable: false,
  published_at: null,
  assets: [],
  ...release,
});

export interface HostTag {
  type: "tag" | "commit";
  sha: string;
}

interface PartialRelease {
  tag_name: string;
  draft: boolean;
  assets: Omit<HostAsset, "id" | "digest">[];
}

/** Completes the fields the release projection reads for fakes that model fewer. */
export const projected = ({ tag_name, draft, assets }: PartialRelease) =>
  hostRelease({
    id: 1,
    tag_name,
    draft,
    assets: assets.map((asset, index) => ({
      id: index + 1,
      digest: null,
      ...asset,
    })),
  });

export interface HostFaults {
  uploaded?: (release: HostRelease) => void;
  downloaded?: (directory: string) => void;
  editing?: () => void;
  edited?: (release: HostRelease) => void;
  patched?: (release: HostRelease) => void;
  beforeWrite?: (endpoint: string) => void;
}

function releaseCatalog() {
  const releases: HostRelease[] = [];
  const contents = new Map<string, Buffer>();
  let nextId = 1000;

  const find = (tag: string) => {
    const release = releases.find(({ tag_name }) => tag_name === tag);
    assert.ok(release, `No release ${tag}`);

    return release;
  };

  return {
    releases,
    contents,
    find,
    latest: undefined as HostRelease | undefined,
    create: (tag: string) =>
      releases.push(hostRelease({ id: nextId++, tag_name: tag })),
    replace(release: HostRelease) {
      const index = releases.findIndex(
        ({ tag_name }) => tag_name === release.tag_name,
      );
      releases.splice(index < 0 ? releases.length : index, 1, release);
    },
    attach(tag: string, name: string, bytes: Buffer) {
      const release = find(tag);
      release.assets = release.assets.filter((asset) => asset.name !== name);
      release.assets.push({
        id: nextId++,
        name,
        state: "uploaded",
        size: bytes.length,
        digest: `sha256:${sha256(bytes)}`,
      });
      contents.set(`${tag}/${name}`, bytes);
    },
    promote(tag: string) {
      this.latest = find(tag);
      this.latest.prerelease = false;
    },
  };
}

type Catalog = ReturnType<typeof releaseCatalog>;
type Verb = (tag: string, args: string[]) => void;

const releaseVerbs = (
  catalog: Catalog,
  faults: HostFaults,
): Record<string, Verb> => ({
  create(tag, args) {
    assert.ok(args.includes("--draft"));
    catalog.create(tag);
  },
  upload(tag, args) {
    assert.ok(args.includes("--clobber"));
    assert.ok(catalog.find(tag).draft, "Published assets are immutable");
    for (const path of args.slice(0, args.indexOf("--repo")))
      catalog.attach(tag, basename(path), readFileSync(path));
    faults.uploaded?.(catalog.find(tag));
  },
  download(tag, args) {
    const directory = args[args.indexOf("--dir") + 1] ?? "";
    for (const [index, flag] of args.entries()) {
      const name = args[index + 1];
      const bytes = catalog.contents.get(`${tag}/${name}`);
      if (flag === "--pattern" && name && bytes)
        writeFileSync(join(directory, name), bytes);
    }
    faults.downloaded?.(directory);
  },
  edit(tag, args) {
    faults.editing?.();
    const release = catalog.find(tag);
    if (args.includes("--latest")) catalog.promote(tag);
    release.draft = false;
    release.prerelease = args.includes("--prerelease");
    release.published_at = "2026-12-23T10:00:00Z";
    faults.edited?.(release);
  },
});

function project(json: string, filter: string): string {
  const directory = mkdtempSync(join(tmpdir(), "foreman-release-host-"));
  try {
    const file = join(directory, "response.json");
    writeFileSync(file, json);

    return execFileSync("jq", ["-c", filter, file], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    });
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}

const releasePatcher =
  (catalog: Catalog, faults: HostFaults, log: string[]) =>
  (id: number, body: Record<string, unknown>) => {
    log.push(`PATCH releases/${id} ${JSON.stringify(body)}`);
    const release = catalog.releases.find((entry) => entry.id === id);
    if (!release) throw httpError("Not Found", 404);
    assert.equal(body.prerelease, false);
    release.prerelease = false;
    if (body.make_latest === "true") catalog.latest = release;
    faults.patched?.(release);

    return release;
  };

/** GitHub releases and release state for one repository, driven through `gh` arguments. */
export function releaseHost(faults: HostFaults = {}) {
  const log: string[] = [];
  const state = releaseStateRef(log);
  const tags = new Map<string, HostTag>();
  const catalog = releaseCatalog();
  const verbs = releaseVerbs(catalog, faults);
  const patchRelease = releasePatcher(catalog, faults, log);

  const read = (path: string): unknown => {
    const page = /^releases\?per_page=100&page=(\d+)$/.exec(path)?.[1];
    if (page) return page === "1" ? catalog.releases : [];
    const object = tags.get(path.replace("git/ref/tags/", ""));
    if (object) return { object };
    const release =
      path === "releases/latest"
        ? catalog.latest
        : catalog.releases.find(({ id }) => path === `releases/${id}`);
    const found = release ?? state.read(path);
    if (!found) throw httpError("Not Found", 404);

    return found;
  };

  const write = ([, method, path = "", flag, input = ""]: string[]) => {
    assert.equal(flag, "--input");
    const endpoint = `${method} ${path.slice(REPO.length)}`;
    faults.beforeWrite?.(endpoint);
    const body = jsonRecord(JSON.parse(readFileSync(input, "utf8")));
    const id = /^PATCH releases\/(\d+)$/.exec(endpoint)?.[1];

    return JSON.stringify(
      id ? patchRelease(Number(id), body) : state.write(endpoint, body),
    );
  };

  const api = (args: string[]) => {
    if (args[0] === "--method") return write(args);
    const [path = "", flag, filter] = args;
    assert.ok(path.startsWith(REPO));
    const json = JSON.stringify(read(path.slice(REPO.length)));
    if (!filter) return json;
    assert.equal(flag, "--jq");

    return project(json, filter);
  };

  const command: Command = (file, args, cwd) => {
    if (file === "node" && args[0] === "--input-type=module")
      return stubDistribution(args[2] ?? "");
    if (file !== "gh") return run(file, args, cwd);
    const [scope, verb = "", tag = "", ...rest] = args;
    if (scope === "api") return api(args.slice(1));
    const flags = rest.filter((arg) =>
      /^--(?:draft|latest|prerelease|clobber)/.test(arg),
    );
    if (verb !== "download") log.push([verb, tag, ...flags].join(" "));
    verbs[verb]?.(tag, rest);

    return "";
  };

  return { command, log, state, tags, catalog };
}

function stubDistribution(script: string): string {
  const options = /generateDistribution\((.+)\);$/.exec(script)?.[1];
  assert.ok(options);
  const destination = textField(jsonRecord(JSON.parse(options)), "destination");
  mkdirSync(destination);
  writeFileSync(join(destination, "release.json"), "{}\n");

  return "";
}
