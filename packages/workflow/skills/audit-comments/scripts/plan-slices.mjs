import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, realpathSync, writeFileSync } from "node:fs";
import { dirname, isAbsolute, relative, resolve, sep } from "node:path";

function inside(path, parent) {
  const r = relative(parent, path);

  return (
    r === "" || (r !== ".." && !r.startsWith(`..${sep}`) && !isAbsolute(r))
  );
}

function canonical(path) {
  if (existsSync(path)) return realpathSync(path);

  return resolve(canonical(dirname(path)), relative(dirname(path), path));
}

try {
  const options = { rev: "HEAD", paths: [], max: 30 };
  const names = {
    "--checkout": "checkout",
    "--rev": "rev",
    "--out": "out",
    "--max-files": "max",
  };
  const args = process.argv.slice(2);
  for (let i = 0; i < args.length; i++) {
    const flag = args[i],
      value = args[++i];
    if (!value || value.startsWith("--"))
      throw new Error(`missing value: ${flag}`);
    if (flag === "--path") options.paths.push(value);
    else if (names[flag]) options[names[flag]] = value;
    else throw new Error(`unknown option: ${flag}`);
  }
  if (!options.checkout || !options.out)
    throw new Error("--checkout and --out are required");
  options.max = Number(options.max);
  if (!Number.isSafeInteger(options.max) || options.max < 1)
    throw new Error("--max-files must be a positive integer");
  const checkout = realpathSync(options.checkout);

  const git = (args, encoding = "utf8") =>
    execFileSync("git", args, {
      cwd: checkout,
      encoding,
      maxBuffer: 64 * 1024 * 1024,
    });

  const top = realpathSync(git(["rev-parse", "--show-toplevel"]).trim());
  const out = canonical(resolve(options.out));
  if (inside(out, top))
    throw new Error("output directory must be outside the audited checkout");
  const scope = [
    ...new Set(
      options.paths.map((path) => {
        if (isAbsolute(path) || path.split(/[\\/]/).includes(".."))
          throw new Error(`invalid scope path: ${path}`);

        return path.replace(/^\.\//, "").replace(/\/$/, "") || ".";
      }),
    ),
  ].sort();
  const sha = git([
    "rev-parse",
    "--verify",
    "--end-of-options",
    `${options.rev}^{commit}`,
  ]).trim();
  const entries = git(["ls-tree", "-rlz", "--full-tree", sha])
    .split("\0")
    .filter(Boolean);
  const files = [],
    excluded = [];
  const matched = new Set();
  let selected = 0;
  for (const entry of entries) {
    const [metadata, path] = entry.split(/\t(.*)/s);
    const matches = scope.filter(
      (s) => s === "." || path === s || path.startsWith(`${s}/`),
    );
    if (scope.length && !matches.length) continue;
    for (const path of matches) matched.add(path);
    selected++;
    const [, type, oid, size] = metadata.trim().split(/\s+/);
    if (type !== "blob") {
      excluded.push({ path, reason: "non-blob entry" });
      continue;
    }
    if (Number(size) > 256 * 1024) {
      excluded.push({ path, reason: "blob exceeds 256 KiB" });
      continue;
    }
    const bytes = git(["cat-file", "blob", oid], null);
    if (bytes.subarray(0, 8000).includes(0)) {
      excluded.push({ path, reason: "binary blob" });
      continue;
    }
    files.push({ path, size: bytes.length });
  }
  const unmatched = scope.filter((path) => !matched.has(path));
  if (unmatched.length)
    throw new Error(
      `scope paths match no tracked files: ${unmatched.join(", ")}`,
    );
  if (!selected)
    throw new Error(
      "resolved scope has no tracked files at the pinned revision",
    );
  files.sort(
    (a, b) =>
      dirname(a.path).localeCompare(dirname(b.path), "en") ||
      a.path.localeCompare(b.path, "en"),
  );
  const slices = [];
  let current,
    bytes = 0;
  for (const file of files) {
    if (
      !current ||
      current.files.length >= options.max ||
      bytes + file.size > 256 * 1024
    ) {
      current = { id: String(slices.length + 1), files: [] };
      slices.push(current);
      bytes = 0;
    }
    current.files.push(file.path);
    bytes += file.size;
  }
  if (slices.length > 20) {
    console.error(
      "scope too large: more than 20 slices; narrow with --path scopes",
    );
    process.exitCode = 1;
  } else {
    const plan = {
      version: 1,
      sha,
      rev: options.rev,
      scope,
      slices,
      excluded: excluded.sort((a, b) => a.path.localeCompare(b.path, "en")),
    };
    mkdirSync(out, { recursive: true, mode: 0o700 });
    const text = JSON.stringify(plan, null, 2) + "\n";
    writeFileSync(resolve(out, "plan.json"), text);
    process.stdout.write(text);
  }
} catch (error) {
  console.error(error.message);
  process.exitCode = 2;
}
