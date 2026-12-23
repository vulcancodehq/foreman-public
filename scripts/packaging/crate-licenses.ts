import assert from "node:assert/strict";
import { readdirSync, realpathSync } from "node:fs";
import { dirname, isAbsolute, join, posix } from "node:path";
import { jsonRecord } from "../distribution/json.ts";
import { text } from "./json-fields.ts";
import {
  decodeUtf8,
  findReviewed,
  noticeText,
  readContained,
  readPinned,
  type LockedCrate,
  type ReviewedNotices,
} from "./reviewed-notices.ts";
import {
  APPROVED_LICENSES,
  recognizedLicenses,
  selectLicenses,
} from "./spdx.ts";

export interface ShippedPackage extends LockedCrate {
  source: string;
  license: string | undefined;
  licenseFile: string | undefined;
  authors: string[];
  repository: string | undefined;
  manifestPath: string;
}

export interface Notice {
  kind: "File" | "Upstream file" | "Source header";
  label: string;
  text: string;
}

const NOTICE_FILE_RE =
  /^(licen[cs]e|copying|unlicense|notice|copyright|patents)/i;
/** A symlink that `cargo package` stored as its target path. */
const POINTER_RE = /^\.{1,2}\/[^\n]+$/;
const MAX_DEPTH = 3;
const SKIPPED_DIRECTORIES = new Set([
  ".git",
  ".github",
  "tests",
  "benches",
  "examples",
  "docs",
  "doc",
]);

function findNoticeFiles(root: string, directory = "", depth = 0): string[] {
  return readdirSync(join(root, directory), { withFileTypes: true }).flatMap(
    (entry) => {
      const path = posix.join(directory, entry.name);
      if (!entry.isDirectory())
        return NOTICE_FILE_RE.test(entry.name) ? [path] : [];
      if (depth === MAX_DEPTH || SKIPPED_DIRECTORIES.has(entry.name)) return [];

      return findNoticeFiles(root, path, depth + 1);
    },
  );
}

/** Refuses `texts` that lack the full terms of an approved license choice. */
export function assertLicensed(
  subject: string,
  license: string,
  texts: readonly string[],
): string[] {
  assert.ok(
    selectLicenses(license, APPROVED_LICENSES),
    `${subject} has an unapproved license: ${license}`,
  );
  const selected = selectLicenses(
    license,
    new Set(texts.flatMap(recognizedLicenses)),
  );
  assert.ok(selected, `${subject} lacks the full license text for ${license}`);

  return selected;
}

function upstreamNotices(
  crate: ShippedPackage,
  root: string,
  reviewed: ReviewedNotices,
): Notice[] {
  const entry = findReviewed(reviewed.upstreamLicenses, crate);
  if (!entry) return [];
  const vcs = jsonRecord(
    JSON.parse(decodeUtf8(readContained(root, ".cargo_vcs_info.json"))),
  );
  assert.equal(
    text(jsonRecord(vcs.git), "sha1"),
    entry.commit,
    `${crate.name}@${crate.version} was published from an unreviewed commit`,
  );

  return entry.files.map((file) => ({
    kind: "Upstream file",
    label: file.url,
    text: file.text,
  }));
}

function sourceNotices(
  crate: ShippedPackage,
  root: string,
  reviewed: ReviewedNotices,
): Notice[] {
  const entry = findReviewed(reviewed.sourceNotices, crate);

  return (entry?.files ?? []).map((file) => {
    const label = `${file.path}:${file.firstLine}-${file.lastLine}`;
    const header = readPinned(root, file)
      .split("\n")
      .slice(file.firstLine - 1, file.lastLine)
      .join("\n");

    return { kind: "Source header", label, text: noticeText(header, label) };
  });
}

function assertDeclaredFile(
  crate: ShippedPackage,
  root: string,
  reviewed: ReviewedNotices,
): string | undefined {
  const { license, licenseFile } = crate;
  const subject = `${crate.name}@${crate.version}`;
  assert.ok(license ?? licenseFile, `${subject} declares no license`);
  if (!licenseFile) return undefined;
  assert.ok(
    !isAbsolute(licenseFile),
    `${subject} has an absolute license_file`,
  );
  const declared = posix.normalize(licenseFile);
  const content = decodeUtf8(readContained(root, declared));
  if (license) {
    assert.ok(
      recognizedLicenses(content).length > 0,
      `${subject} declares ${declared}, which is not a license text`,
    );

    return declared;
  }
  const entry = findReviewed(reviewed.licenseFiles, crate);
  assert.ok(
    entry?.path === declared,
    `${subject} declares only ${declared}, which is not reviewed`,
  );
  readPinned(root, entry);

  return declared;
}

export function readCrateNotices(
  crate: ShippedPackage,
  reviewed: ReviewedNotices,
): Notice[] {
  const root = realpathSync(dirname(crate.manifestPath));
  const declared = assertDeclaredFile(crate, root, reviewed);
  const paths = new Set(findNoticeFiles(root));
  if (declared) paths.add(declared);
  const published = [...paths]
    .sort()
    .map((label): Notice => {
      const content = decodeUtf8(readContained(root, label));

      return { kind: "File", label, text: noticeText(content, label) };
    })
    .filter((notice) => !POINTER_RE.test(notice.text));
  const files = [...published, ...upstreamNotices(crate, root, reviewed)];
  if (crate.license) {
    const subject = `${crate.name}@${crate.version}`;
    const selected = assertLicensed(
      subject,
      crate.license,
      files.map((file) => file.text),
    );
    const own = files.filter(
      ({ kind, label }) =>
        kind === "Upstream file" || label === declared || !label.includes("/"),
    );
    assert.ok(
      own.some((file) =>
        recognizedLicenses(file.text).some((id) => selected.includes(id)),
      ),
      `${subject} has license texts only for the code it vendors`,
    );
  }

  return [...files, ...sourceNotices(crate, root, reviewed)];
}
