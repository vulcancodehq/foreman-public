import { readFile } from "node:fs/promises";
import { createServer } from "node:http";

const SCREENS = {
  "/": ["index.html", "text/html; charset=utf-8"],
  "/settings": ["settings.html", "text/html; charset=utf-8"],
  "/styles.css": ["styles.css", "text/css; charset=utf-8"],
};

const routes = new Map([
  ["/healthz", { type: "text/plain; charset=utf-8", body: "ok" }],
]);
for (const [path, [file, type]] of Object.entries(SCREENS))
  routes.set(path, {
    type,
    body: await readFile(new URL(`./public/${file}`, import.meta.url)),
  });

export function createApp() {
  return createServer((request, response) => {
    const route = routes.get(request.url.split("?", 1)[0]);
    response.writeHead(route ? 200 : 404, {
      "cache-control": "no-store",
      "content-type": route?.type ?? "text/plain; charset=utf-8",
    });
    response.end(route?.body ?? "Not found");
  });
}
