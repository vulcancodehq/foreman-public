import { once } from "node:events";
import { rename, writeFile } from "node:fs/promises";
import { createApp } from "../../app/server.mjs";
import { originFile } from "./runtime.mjs";

const server = createApp();
server.listen(Number(process.env.QA_PORT ?? 0), "127.0.0.1");
await once(server, "listening");
const origin = `http://127.0.0.1:${server.address().port}\n`;
await writeFile(`${originFile}.tmp`, origin, { mode: 0o600 });
await rename(`${originFile}.tmp`, originFile);
for (const signal of ["SIGINT", "SIGTERM"])
  process.once(signal, () => server.close());
