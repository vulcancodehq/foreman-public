import { rm } from "node:fs/promises";
import { originFile } from "./runtime.mjs";

// The supervisor of the replay stops `launch.mjs` itself.
await rm(originFile, { force: true });
