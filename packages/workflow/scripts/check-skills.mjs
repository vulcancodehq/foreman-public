import { readdir, readFile, realpath, stat } from "node:fs/promises";
import path from "node:path";
import { parseArgs } from "node:util";
import { parseDocument } from "yaml";

const { values, positionals } = parseArgs({
  allowPositionals: true,
  options: { "skip-skill": { type: "string", multiple: true, default: [] } },
});
if (positionals.length > 1) {
  console.error("Usage: check-skills [<root>] [--skip-skill <name>]...");
  process.exit(2);
}
const root = await realpath(path.resolve(positionals[0] ?? "."));
const ignored = new Set([
  ".git",
  "node_modules",
  ".worktrees",
  ".scratch",
  ".venv",
]);
const skippedFolders = values["skip-skill"].map((name) =>
  path.join(root, "skills", name),
);
const allowedFields = new Set([
  "name",
  "description",
  "license",
  "compatibility",
  "metadata",
  "allowed-tools",
]);
const errors = [];
const names = new Set();
const skillRoots = [];

function inside(parent, target) {
  const relative = path.relative(parent, target);

  return (
    relative === "" ||
    (!relative.startsWith(`..${path.sep}`) &&
      relative !== ".." &&
      !path.isAbsolute(relative))
  );
}

function error(file, message) {
  errors.push(`${path.relative(root, file)}: ${message}`);
}

async function markdownFiles(directory) {
  const files = [];
  for (const entry of await readdir(directory, { withFileTypes: true })) {
    if (ignored.has(entry.name)) continue;
    const location = path.join(directory, entry.name);
    if (skippedFolders.includes(location)) continue;
    if (entry.isDirectory()) files.push(...(await markdownFiles(location)));
    else if (entry.isFile() && entry.name.endsWith(".md")) files.push(location);
  }

  return files;
}

const files = await markdownFiles(root);
const skillFiles = files.filter(
  (file) =>
    path.basename(file) === "SKILL.md" &&
    inside(path.join(root, "skills"), file),
);
if (skillFiles.length === 0)
  errors.push("No skills/<name>/SKILL.md files found.");

for (const file of skillFiles) {
  const folder = path.dirname(file);
  skillRoots.push(folder);
  const text = await readFile(file, "utf8");
  const match = text.match(/^---\r?\n([\s\S]*?)\r?\n---(?:\r?\n|$)/);
  if (!match) {
    error(file, "Missing YAML frontmatter.");
    continue;
  }
  const document = parseDocument(match[1], { uniqueKeys: true });
  if (document.errors.length) {
    error(
      file,
      `Invalid YAML: ${document.errors.map((item) => item.message).join("; ")}`,
    );
    continue;
  }
  const data = document.toJS();
  if (!data || typeof data !== "object" || Array.isArray(data)) {
    error(file, "Frontmatter must be a mapping.");
    continue;
  }
  for (const key of Object.keys(data)) {
    if (!allowedFields.has(key))
      error(file, `Unsupported frontmatter field: ${key}`);
  }
  const name = data.name;
  if (
    typeof name !== "string" ||
    !/^[a-z0-9]+(?:-[a-z0-9]+)*$/.test(name) ||
    name.length > 64
  ) {
    error(
      file,
      "Name must be 1–64 lowercase letters/digits with single separating hyphens.",
    );
  } else {
    if (path.basename(folder) !== name)
      error(file, "Name must match its directory.");
    if (names.has(name)) error(file, `Duplicate skill name: ${name}`);
    names.add(name);
  }
  if (
    typeof data.description !== "string" ||
    !data.description.trim() ||
    data.description.length > 1024
  ) {
    error(
      file,
      "Description must be a non-empty string of at most 1024 characters.",
    );
  }
  if (
    data.compatibility !== undefined &&
    (typeof data.compatibility !== "string" ||
      !data.compatibility.trim() ||
      data.compatibility.length > 500)
  ) {
    error(
      file,
      "Compatibility must be a non-empty string of at most 500 characters.",
    );
  }
  for (const key of ["license", "allowed-tools"]) {
    if (data[key] !== undefined && typeof data[key] !== "string")
      error(file, `${key} must be a string.`);
  }
  if (
    data.metadata !== undefined &&
    (!data.metadata ||
      typeof data.metadata !== "object" ||
      Array.isArray(data.metadata) ||
      Object.values(data.metadata).some((value) => typeof value !== "string"))
  ) {
    error(file, "Metadata must map keys to string values.");
  }
  if (data.metadata && Object.hasOwn(data.metadata, "version"))
    error(
      file,
      "metadata.version is forbidden; releases are identified by vX.Y.Z tags.",
    );
  if (!text.slice(match[0].length).trim())
    error(file, "Skill instructions are empty.");
}

let checkedLinks = 0;
for (const file of files) {
  const text = await readFile(file, "utf8");
  const skillRoot = skillRoots.find((folder) => inside(folder, file));
  const links = text.matchAll(
    /\[[^\]\n]*\]\((?:<([^>\n]+)>|([^\s)]+))(?:\s+"[^"\n]*")?\)/g,
  );
  for (const link of links) {
    const href = link[1] ?? link[2];
    if (/^[a-z][a-z0-9+.-]*:/i.test(href) || href.startsWith("#")) continue;
    let target;
    try {
      target = path.resolve(
        path.dirname(file),
        decodeURIComponent(href.split(/[?#]/, 1)[0]),
      );
    } catch {
      error(file, `Invalid link encoding: ${href}`);
      continue;
    }
    if (href.startsWith("/") || !inside(root, target)) {
      error(file, `Local link must stay relative to the repository: ${href}`);
      continue;
    }
    try {
      await stat(target);
      const resolved = await realpath(target);
      if (!inside(root, resolved))
        error(file, `Link resolves outside the repository: ${href}`);
      if (skillRoot && !inside(skillRoot, resolved))
        error(file, `Skill depends on a file outside its package: ${href}`);
      checkedLinks++;
    } catch {
      error(file, `Missing local link target: ${href}`);
    }
  }
}

if (errors.length) {
  for (const message of errors) console.error(message);
  process.exitCode = 1;
} else {
  console.log(
    `Checked ${skillFiles.length} skill(s), ${files.length} Markdown files, and ${checkedLinks} local file links.`,
  );
  console.log(
    "Frontmatter and package references pass. Assessment quality requires separate evaluation.",
  );
}
