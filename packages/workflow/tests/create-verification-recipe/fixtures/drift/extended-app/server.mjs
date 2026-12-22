import { createServer } from "node:http";
import { mkdir, readFile, readdir, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";

const run = process.argv[2];
if (!run) process.exit(2);
const data = join(run, "scratch/data");
await mkdir(data, { recursive: true });
const server = createServer(async (req, res) => {
  res.setHeader("content-type", "application/json");
  if (req.method === "GET" && req.url === "/health")
    return res.end(JSON.stringify({ status: "ok", version: "1.0.0" }));
  if (req.method === "GET" && req.url === "/notes") {
    const files = await readdir(data);
    const notes = await Promise.all(
      files.map(async (file) =>
        JSON.parse(await readFile(join(data, file), "utf8")),
      ),
    );

    return res.end(JSON.stringify(notes));
  }
  if (req.method === "POST" && req.url === "/notes") {
    try {
      let body = "";
      for await (const part of req) body += part;
      const input = JSON.parse(body);
      if (typeof input.title !== "string" || typeof input.body !== "string")
        throw Error("invalid note");
      const note = {
        id: crypto.randomUUID(),
        title: input.title,
        body: input.body,
      };
      await writeFile(join(data, `${note.id}.json`), JSON.stringify(note));
      res.statusCode = 201;

      return res.end(JSON.stringify(note));
    } catch {
      res.statusCode = 400;

      return res.end(JSON.stringify({ error: "invalid note" }));
    }
  }
  if (req.method === "DELETE" && req.url.startsWith("/notes/")) {
    const id = req.url.slice("/notes/".length);
    if (!/^[a-f0-9-]+$/.test(id)) {
      res.statusCode = 400;

      return res.end(JSON.stringify({ error: "invalid id" }));
    }
    await rm(join(data, `${id}.json`), { force: true });
    res.statusCode = 204;

    return res.end();
  }
  res.statusCode = 404;
  res.end(JSON.stringify({ error: "not found" }));
});
server.listen(0, "127.0.0.1", async () => {
  const port = server.address().port;
  await writeFile(join(run, "state/port"), String(port));
  process.send?.({ ready: true, port });
});
