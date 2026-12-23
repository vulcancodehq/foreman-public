/** The edits that lanes and outside changes make to the fixture repository. */

/** Changes one line of `path` to `note`, so two notes for one file always conflict. */
export function changedFixture(
  path: string,
  contents: string,
  note: string,
): string {
  if (path.endsWith(".html"))
    return contents.replace("Draft release notes", note);
  if (path.endsWith(".json"))
    return contents.replace(
      /"revision": "fixture-[^"]*"/,
      () => `"revision": ${JSON.stringify(note)}`,
    );

  return `# Synthetic target\n${note}\n`;
}

export interface PullText {
  issue: number;
  head: string;
  evidence?: "pass" | "fail";
  screens?: boolean;
  /** Extra lines, such as the marker that makes the scripted reviewer refuse a round. */
  notes?: readonly string[];
}

/** A body that Pair accepts: it closes the issue and records evidence for the head. */
export const pullBody = ({
  issue,
  head,
  evidence = "pass",
  screens = false,
  notes = [],
}: PullText) =>
  [
    `Closes #${String(issue)}`,
    "",
    "## What",
    "Change the synthetic fixture.",
    "",
    "No flow change.",
    ...(screens ? ["", "## Screens", "The replay captures the screen."] : []),
    "",
    "## Decisions",
    "Use the fixture.",
    ...notes,
    "",
    "## Checks",
    `Evidence result: ${evidence} ${head} node app/test.mjs`,
  ].join("\n");
