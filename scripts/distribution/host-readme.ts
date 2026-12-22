export type HostReadmeRow =
  | { kind: "keep"; text: string }
  | { kind: "replace"; name: string; from: string; to: string; count: number };

const SHARED_KEEP_ROWS: readonly HostReadmeRow[] = [
  { kind: "keep", text: "`$pair:config show` or `/pair:config show`" },
  {
    kind: "keep",
    text: "`$pair:config set max_rounds 3` or `/pair:config set max_rounds 3`",
  },
  {
    kind: "keep",
    text: "`$pair:config set auto_merge squash` or `/pair:config set auto_merge squash`",
  },
  { kind: "keep", text: "Claude Code's built-in read-only commands" },
  { kind: "keep", text: "Claude Code's env scrub" },
  { kind: "keep", text: "Claude Code 2.1.280" },
  { kind: "keep", text: "[Claude Code model configuration]" },
];

/**
 * Turns the Claude Code host README into the Codex one. Rows apply in order.
 * A `keep` passage occurs exactly once and no later row changes it; a `replace`
 * row occurs exactly `count` times in the text the earlier rows left.
 */
export const CODEX_README_ROWS: readonly HostReadmeRow[] = [
  ...SHARED_KEEP_ROWS,
  {
    kind: "replace",
    name: "wait command",
    from: "In Claude Code it runs the wait as a background command and continues when Claude Code notifies it that the command exited.",
    to: "In Codex it runs the wait in the foreground with a `--timeout-ms` below its command time limit and repeats it while the review is still running.",
    count: 1,
  },
  {
    kind: "replace",
    name: "status and result skills",
    from: "The status and result commands forward those operations.",
    to: "The status and result skills forward those operations.",
    count: 1,
  },
  {
    kind: "replace",
    name: "closing skills wording",
    from: "The review, status, result, and config commands are",
    to: "The review, status, result, and reviewer skills are",
    count: 1,
  },
  {
    kind: "replace",
    name: "skill selection hint",
    from: "in Claude Code. For example,",
    to: "in Codex. Type `$` to select a plugin skill. For example,",
    count: 1,
  },
  {
    kind: "replace",
    name: "skill prefix",
    from: "/pair:",
    to: "$pair:",
    count: 15,
  },
  {
    kind: "replace",
    name: "host name",
    from: "Claude Code",
    to: "Codex",
    count: 3,
  },
];

/**
 * Turns the Claude Code host README into the Antigravity (`agy`) one.
 */
export const AGY_README_ROWS: readonly HostReadmeRow[] = [
  ...SHARED_KEEP_ROWS,
  {
    kind: "replace",
    name: "install source",
    from: "After installing `pair@vulcancode-local`",
    to: "After installing the `pair` plugin (`agy plugin install <release>/agy/plugins/pair`)",
    count: 1,
  },
  {
    kind: "replace",
    name: "wait command",
    from: "In Claude Code it runs the wait as a background command and continues when Claude Code notifies it that the command exited.",
    to: "In Antigravity it runs the wait with `run_command` (using a bounded `--timeout-ms` if needed) and continues when the command exits.",
    count: 1,
  },
  {
    kind: "replace",
    name: "status and result skills",
    from: "The status and result commands forward those operations.",
    to: "The status and result skills forward those operations.",
    count: 1,
  },
  {
    kind: "replace",
    name: "closing skills wording",
    from: "The review, status, result, and config commands are",
    to: "The review, status, result, and config skills are",
    count: 1,
  },
  {
    kind: "replace",
    name: "skill selection hint",
    from: "in Claude Code. For example,",
    to: "in Antigravity. For example,",
    count: 1,
  },
  {
    kind: "replace",
    name: "session article",
    from: "start a Claude Code session",
    to: "start an Antigravity session",
    count: 1,
  },
  {
    kind: "replace",
    name: "host name",
    from: "Claude Code",
    to: "Antigravity",
    count: 2,
  },
];

const placeholder = (index: number) => `\u0000${index}\u0000`;

function renderHostReadme(
  claudeReadme: string,
  rows: readonly HostReadmeRow[],
  hostName: string,
): string {
  let text = claudeReadme;
  rows.forEach((row, index) => {
    const step =
      row.kind === "keep"
        ? {
            name: `keep ${row.text}`,
            from: row.text,
            to: placeholder(index),
            count: 1,
          }
        : row;
    const parts = text.split(step.from);
    if (parts.length - 1 !== step.count)
      throw new Error(
        `${hostName} README row "${step.name}" expected ${step.count} match(es) in the Claude Code README, found ${parts.length - 1}`,
      );
    text = parts.join(step.to);
  });
  rows.forEach((row, index) => {
    if (row.kind === "keep")
      // A function, because `$` in a replacement string is a pattern.
      text = text.replaceAll(placeholder(index), () => row.text);
  });

  return text;
}

export function codexReadme(
  claudeReadme: string,
  rows: readonly HostReadmeRow[] = CODEX_README_ROWS,
): string {
  return renderHostReadme(claudeReadme, rows, "Codex");
}

export function agyReadme(
  claudeReadme: string,
  rows: readonly HostReadmeRow[] = AGY_README_ROWS,
): string {
  return renderHostReadme(claudeReadme, rows, "Antigravity");
}
