#!/usr/bin/env node
import { rm } from "node:fs/promises";
import { join } from "node:path";
if (!process.env.VERIFY_RUN_DIR) process.exit(2);
await rm(join(process.env.VERIFY_RUN_DIR, "evidence"), {
  recursive: true,
  force: true,
});
