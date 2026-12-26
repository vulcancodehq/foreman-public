import assert from "node:assert/strict";
import type { Notice } from "./crate-licenses.ts";
import type { ReleaseTarget } from "./homebrew.ts";

export const SHIPPED_CARGO_PACKAGES = [
  "foreman-cli",
  "foreman-roles-helper",
  "foreman-rundir-helper",
  "pair-cli",
  "foremand",
  "foreman-brokerd",
  "foreman-relayd",
  "foreman-reviewerd",
  "foreman-qad",
  "foreman-diagd",
  "foreman-coordinatord",
  "foreman-pane-bridge",
  "vps-observe",
] as const;

export interface NoticeEntry {
  name: string;
  version: string;
  license: string;
  details: string[];
  notices: Notice[];
}

export interface NoticesDocument {
  target: ReleaseTarget;
  toolchain: string;
  libraries: { name: string; details: string[]; text: string }[];
  rust: NoticeEntry[];
  crates: NoticeEntry[];
}

interface Section {
  heading: string;
  lines: string[];
  bodies: string[];
}

const TITLE = "# Third-Party Software Notices";
const BUNDLED = "## Bundled C Libraries";
const RUST = "## Rust Standard Library";
const CRATES = "## Shipped Third-Party Crates";
const TEXTS = "## License and Notice Texts";
const SHIPPED = [...SHIPPED_CARGO_PACKAGES].sort().join(", ");

const COPYRIGHT_RE =
  /^[\s/*#]*((?:portions )?(?:copyright\s*(?:\(c\)|©|\d{4}|the\s)|©|\(c\)\s*\d{4}).*)$/gim;
const PLACEHOLDER_RE = /[[{<](?:yyyy|year)/i;
const REFERENCE_RE = /\[TEXT-\d{3,}\]/g;

function fenced(text: string): string {
  const runs = [...text.matchAll(/`+/g)].map(([run]) => run.length);
  const fence = "`".repeat(Math.max(2, ...runs) + 1);

  return `${fence}text\n${text}\n${fence}`;
}

function copyrightLines(notices: readonly Notice[]): string[] {
  const lines = notices.flatMap(({ text }) =>
    [...text.matchAll(COPYRIGHT_RE)].map((match) => match[1]?.trim() ?? ""),
  );

  return [...new Set(lines)].filter((line) => !PLACEHOLDER_RE.test(line));
}

class TextIndex {
  readonly #texts = new Map<string, { id: string; users: string[] }>();

  reference(text: string, user: string): string {
    const entry = this.#texts.get(text) ?? {
      id: `[TEXT-${String(this.#texts.size + 1).padStart(3, "0")}]`,
      users: [],
    };
    entry.users.push(user);
    this.#texts.set(text, entry);

    return entry.id;
  }

  render(): string[] {
    return [...this.#texts].map(([text, { id, users }]) =>
      [
        `### ${id}`,
        users.map((user) => `- ${user}`).join("\n"),
        fenced(text),
      ].join("\n\n"),
    );
  }
}

function renderEntry(entry: NoticeEntry, texts: TextIndex): string {
  const subject = `${entry.name}@${entry.version}`;
  const details = [
    `- License: ${entry.license}`,
    ...entry.details.map((detail) => `- ${detail}`),
    ...entry.notices.map(
      ({ kind, label, text }) =>
        `- ${kind}: \`${label}\` ${texts.reference(text, `${subject} \`${label}\``)}`,
    ),
    ...copyrightLines(entry.notices).map((line) => `- Copyright: ${line}`),
  ];
  const inline = entry.notices
    .filter(({ label }) => /(?:^|\/)notice[^/]*$/i.test(label))
    .map(({ label, text }) => `Contents of \`${label}\`:\n\n${fenced(text)}`);

  return [`### ${subject}`, details.join("\n"), ...inline].join("\n\n");
}

export function renderNoticesDocument(document: NoticesDocument): string {
  const { target, toolchain, libraries } = document;
  const texts = new TextIndex();
  const rust = document.rust.map((entry) => renderEntry(entry, texts));
  const crates = document.crates.map((entry) => renderEntry(entry, texts));
  const bundled = libraries.map(({ name, details, text }) =>
    [
      `### ${name}`,
      details.map((detail) => `- ${detail}`).join("\n"),
      fenced(text),
    ].join("\n\n"),
  );

  return `${[
    TITLE,
    `Target: ${target}`,
    `Toolchain: ${toolchain}`,
    `Shipped Packages: ${SHIPPED}`,
    `Third-Party Crates: ${crates.length}`,
    `Bundled C Libraries: ${bundled.length}`,
    BUNDLED,
    ...(bundled.length ? bundled : ["None."]),
    RUST,
    ...rust,
    CRATES,
    ...crates,
    TEXTS,
    ...texts.render(),
  ].join("\n\n")}\n`;
}

function parseSections(content: string): Section[] {
  const sections: Section[] = [];
  let fence: { marker: string; lines: string[] } | undefined;
  for (const line of content.split("\n")) {
    const current = sections.at(-1);
    if (fence && line !== fence.marker) {
      fence.lines.push(line);
    } else if (fence) {
      current?.bodies.push(fence.lines.join("\n"));
      fence = undefined;
    } else if (/^#+ /.test(line)) {
      sections.push({ heading: line, lines: [], bodies: [] });
    } else {
      const marker = /^(`{3,})text$/.exec(line)?.[1];
      if (marker) fence = { marker, lines: [] };
      else current?.lines.push(line);
    }
  }
  assert.equal(
    fence,
    undefined,
    "Third-party notices end inside a license text",
  );

  return sections;
}

function groupSections(sections: readonly Section[]) {
  const groups: { heading: string; entries: Section[] }[] = [];
  for (const section of sections) {
    if (section.heading.startsWith("### "))
      groups.at(-1)?.entries.push(section);
    else groups.push({ heading: section.heading, entries: [] });
  }
  assert.deepEqual(
    groups.map(({ heading }) => heading),
    [BUNDLED, RUST, CRATES, TEXTS],
    "Third-party notices lack a required section",
  );

  return groups.map(({ entries }) => entries);
}

function hasText({ bodies }: Section): boolean {
  return bodies.length > 0 && bodies.every((body) => body.trim() !== "");
}

function references(entries: readonly Section[]): Set<string> {
  const found = entries.map(({ heading, lines }) => {
    const ids = lines.flatMap((line) => line.match(REFERENCE_RE) ?? []);
    assert.ok(
      ids.length > 0 && lines.some((line) => line.startsWith("- License: ")),
      `Third-party notices give no license for ${heading}`,
    );

    return ids;
  });

  return new Set(found.flat());
}

/** Refuses notices for another target and notices that are incomplete. */
export function validateThirdPartyNotices(
  content: string,
  expectedTarget: ReleaseTarget,
): void {
  const [title, ...sections] = parseSections(content);
  assert.equal(title?.heading, TITLE, "Third-party notices lack their title");
  const header = new Map(
    title.lines.flatMap((line) => {
      const [, key, value] = /^([^:]+): (.+)$/.exec(line) ?? [];

      return key && value ? [[key, value] as const] : [];
    }),
  );
  assert.equal(header.get("Target"), expectedTarget, "Wrong notices target");
  assert.equal(
    header.get("Shipped Packages"),
    SHIPPED,
    "Wrong shipped packages in third-party notices",
  );
  const [bundled = [], rust = [], crates = [], texts = []] =
    groupSections(sections);
  assert.ok(
    crates.length > 0 &&
      header.get("Third-Party Crates") === String(crates.length),
    "Third-party notices do not list every crate they count",
  );
  assert.ok(
    header.get("Bundled C Libraries") === String(bundled.length) &&
      bundled.every(hasText),
    "Third-party notices do not list every bundled library they count",
  );
  assert.ok(
    rust.some(
      ({ heading }) => heading === `### rust-std@${header.get("Toolchain")}`,
    ),
    "Third-party notices do not cover the Rust standard library",
  );
  assert.ok(texts.every(hasText), "Third-party notices have an empty text");
  assert.deepEqual(
    texts.map(({ heading }) => heading.slice("### ".length)),
    [...references([...rust, ...crates])],
    "Third-party notices do not include every license text they reference",
  );
}
