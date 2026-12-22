#!/usr/bin/env node
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { isAbsolute, join } from "node:path";

const run = process.env.VERIFY_RUN_DIR;
if (!run || !isAbsolute(run)) process.exit(2);
const port = Number(await readFile(join(run, "state/port"), "utf8"));
const url = `http://127.0.0.1:${port}`;
const request = { title: "Proof note", body: "Created through the API" };
const evidence = join(run, "evidence/create-note");
await mkdir(evidence, { recursive: true });
await writeFile(join(evidence, "request.json"), JSON.stringify(request));
const response = await fetch(`${url}/notes`, {
  method: "POST",
  headers: { "content-type": "application/json" },
  body: JSON.stringify(request),
});
if (response.status !== 201) process.exit(1);
const created = await response.json();
await writeFile(join(evidence, "response.json"), JSON.stringify(created));
const notes = await (await fetch(`${url}/notes`)).json();
await writeFile(join(evidence, "read-back.json"), JSON.stringify(notes));
const stored = JSON.parse(
  await readFile(join(run, `scratch/data/${created.id}.json`), "utf8"),
);
await writeFile(join(evidence, "stored-note.json"), JSON.stringify(stored));
if (
  !notes.some((note) => note.id === created.id) ||
  stored.title !== request.title
)
  process.exit(1);
