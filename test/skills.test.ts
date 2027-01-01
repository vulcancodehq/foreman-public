import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { join, relative } from "node:path";
import { test } from "node:test";
import {
  pairCliSpanFlags,
  rustCliSpanFlags,
} from "./support/rust-inventory.ts";
import { renderSkill } from "./support/skill-text.ts";

const directory = "skills/foreman-investigate";
const source = new Map(
  readdirSync(directory, { recursive: true, withFileTypes: true })
    .filter((entry) => entry.isFile())
    .map((entry): [string, string] => {
      const path = join(entry.parentPath, entry.name);

      return [relative(directory, path), readFileSync(path, "utf8")];
    }),
);

const readOnlyGithub =
  /^gh (?:(?:issue|pr) (?:view|list)|repo view|api repos\/<repo>\/commits\/<(?:default|commit)>)(?= |$)/;
const createPullRequest = /^gh pr create(?= |$)/;
const completeLandingWrite =
  /`gh pr (?:merge <pr> --repo <repo> (?:--auto --(?:squash|merge|rebase) --match-head-commit <head>|--disable-auto)|edit <pr> --repo <repo> --body-file <file>)`/g;
const landingWrites = [
  "gh pr merge <pr> --repo <repo> --auto --squash --match-head-commit <head>",
  "gh pr merge <pr> --repo <repo> --auto --merge --match-head-commit <head>",
  "gh pr merge <pr> --repo <repo> --auto --rebase --match-head-commit <head>",
  "gh pr merge <pr> --repo <repo> --disable-auto",
  "gh pr edit <pr> --repo <repo> --body-file <file>",
];
const handoffReference = "references/rfc-handoff.md";
const apiWriteFlag = /[\s"'](?:-[XfF]|--(?:method|field|raw-field|input)\b)/;

function commandsIn(text: string, binary: "foreman" | "gh" | "pair"): string[] {
  const joined = text.replace(/\\\r?\n[ \t]*/g, " ");
  const occurrence = new RegExp(
    `(?<![\\w.-])(?=(${binary}(?=\\s)[^\`\\n]*))`,
    "g",
  );

  return [...joined.matchAll(occurrence)].map(([, command = ""]) => command);
}

function fencesWithBackticks(text: string): string[] {
  const fence =
    /^(?:[ \t>]|[-*+] |\d+[.)] )*(`{3,}|~{3,})[ \t]*([^\s`]*)[^\n]*\n([\s\S]*?)(?:^[ \t>]*\1[`~]*[ \t]*$|(?![\s\S]))/gm;

  return [...text.matchAll(fence)]
    .filter(
      ([, , language, body = ""]) =>
        language !== "markdown" && body.includes("`"),
    )
    .map(([block]) => block);
}

function disallowedGithubCommands(text: string, file: string): string[] {
  const checked =
    file === handoffReference ? text.replace(completeLandingWrite, " ") : text;

  return commandsIn(checked, "gh").filter(
    (command) =>
      apiWriteFlag.test(command) ||
      !(
        readOnlyGithub.test(command) ||
        (file === handoffReference && createPullRequest.test(command))
      ),
  );
}

function validateNativeCommands(text: string): void {
  for (const command of commandsIn(text, "foreman")) rustCliSpanFlags(command);
  for (const command of commandsIn(text, "pair")) pairCliSpanFlags(command);
}

test("the GitHub check rejects writes wherever gh appears, except creating, editing and head-locked landing of a PR in the RFC handoff", () => {
  const create =
    "`gh pr create --repo <repo> --base <default> --body-file <file>`";
  const rejected = [
    "`gh pr merge <n>`",
    "`gh issue create --repo <repo>`",
    "`gh issue view <n> && gh pr merge <n>`",
    "`gh api repos/<repo>/commits/<default> -X POST`",
    "`gh api repos/<repo>/commits/<default> -XPOST`",
    "`gh api repos/<repo>/issues`",
    "`echo ready && gh pr merge <n>`",
    "`echo $(gh pr merge <n>)`",
    "`gh pr create --fill && gh pr merge <n>`",
    "`gh pr create -F <file>`",
    "```sh\ngh api repos/<repo>/commits/<default> \\\n  -X POST\n```",
    "```powershell\ngh pr merge 123\n```",
    "`gh pr merge <pr> --repo <repo> --auto --squash`",
    "`gh pr merge <pr> --repo <repo> --squash --match-head-commit <head>`",
    "`gh pr merge <pr> --repo <repo> --admin --squash --match-head-commit <head>`",
    "`gh pr merge <pr> --repo <repo> --auto --squash --match-head-commit <head> --admin`",
    "`gh pr merge <pr> --repo <repo> --auto --squash --match-head-commit <head> && gh pr merge <n>`",
    "```sh\ngh pr merge <pr> --repo <repo> --auto --squash --match-head-commit <head> \\\n  --delete-branch\n```",
    "`gh pr merge <pr> --repo <repo> --disable-auto --admin`",
    "`gh pr edit <pr> --repo <repo> --body-file <file> --add-label <label>`",
    "`gh pr edit <pr> --repo <repo> --title <title>`",
    ...landingWrites.flatMap((write) => [
      `\`gh pr create --fill && ${write}\``,
      `\`echo ready; ${write}\``,
      `\`\`\`sh\ngh pr create --fill &&\n${write}\n\`\`\``,
    ]),
  ];
  const rejectedOutsideHandoff = [
    create,
    '`gh pr view "$(gh pr create --fill)"`',
    "```sh\ngh pr create\n```",
    ...landingWrites.map((write) => `\`${write}\``),
  ];
  for (const [file, texts, refused] of [
    [handoffReference, rejected, true],
    [handoffReference, rejectedOutsideHandoff, false],
    ...[...source.keys()]
      .filter((file) => file !== handoffReference)
      .map(
        (file) =>
          [file, [...rejected, ...rejectedOutsideHandoff], true] as const,
      ),
  ] as const)
    for (const text of texts)
      assert.equal(
        disallowedGithubCommands(text, file).length > 0,
        refused,
        `${file}: ${text}`,
      );
});

test("the native command check rejects unknown flags wherever foreman or pair appears", () => {
  for (const [valid, invalid] of [
    [
      "foreman context --skill investigate --json",
      "foreman context --unknown-context-flag",
    ],
    ["pair wait --job <id> --json", "pair wait --unknown-wait-flag"],
  ] as const)
    for (const wrap of [
      (command: string) => `\`${command}\``,
      (command: string) => `\`echo ready && ${command}\``,
      (command: string) => `\`\`\`markdown\nRun \`${command}\`.\n\`\`\``,
      (command: string) => `\`\`\`powershell\n${command}\n\`\`\``,
      (command: string) =>
        `\`\`\`sh\n${command.replace(" --", " \\\n  --")}\n\`\`\``,
    ]) {
      assert.doesNotThrow(() => validateNativeCommands(wrap(valid)));
      assert.throws(() => validateNativeCommands(wrap(invalid)), wrap(invalid));
    }
});

test("fenced commands reject backticks that would hide later arguments", () => {
  for (const command of [
    "foreman context --args-file `mktemp` --unknown-context-flag",
    'gh api repos/<repo>/commits/<default> -H "X: `id`" -X POST',
  ])
    for (const text of [
      `\`\`\`sh\n${command}\n\`\`\``,
      `\`\`\`\n${command}\n\`\`\``,
      `~~~powershell\n${command}\n~~~`,
      `1. \`\`\`sh\n   ${command}\n   \`\`\``,
      `\`\`\`sh\n${command}`,
      `\`\`\`markdown\nRun \`foreman state\`.\n\`\`\`\n\n\`\`\`sh\n${command}\n\`\`\``,
    ])
      assert.equal(fencesWithBackticks(text).length, 1, text);

  for (const text of [
    "```sh\nforeman state\n```\n\nRun `foreman state`.\n\n```sh\nforeman plan\n```",
    "```markdown\nRun `foreman state`.\n```",
  ])
    assert.deepEqual(fencesWithBackticks(text), [], text);
});

for (const host of ["claude", "codex", "agy"] as const)
  test(`investigation ${host} commands use supported Foreman and Pair CLI flags and permitted GitHub operations`, () => {
    const rendered = renderSkill(source, host);
    for (const [file, text] of rendered) {
      assert.deepEqual(fencesWithBackticks(text), [], file);
      assert.doesNotThrow(() => validateNativeCommands(text), file);
      assert.deepEqual(disallowedGithubCommands(text, file), [], file);
    }

    for (const file of [
      "SKILL.md",
      "references/rfc-workflow.md",
      "references/rfc-template.md",
      "references/rfc-verify.md",
      "references/rfc-briefs.md",
      handoffReference,
    ])
      assert.ok(rendered.has(file), `missing rendered file: ${file}`);
  });
