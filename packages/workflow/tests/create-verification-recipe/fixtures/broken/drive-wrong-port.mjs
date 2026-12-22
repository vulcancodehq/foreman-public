#!/usr/bin/env node
import { readFile } from "node:fs/promises";
import { isAbsolute, join } from "node:path";

const run = process.env.VERIFY_RUN_DIR;
if (!run || !isAbsolute(run)) process.exit(2);
const port = Number(await readFile(join(run, "state/missing-port"), "utf8"));
const response = await fetch(`http://127.0.0.1:${port}/notes`);
if (!response.ok) process.exit(1);
