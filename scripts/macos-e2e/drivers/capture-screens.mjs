/** Renders the approved reference of each fixture screen with the browser that Visual QA uses. */
import { once } from "node:events";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const [playwrightPackage, application, output, width, height] =
  process.argv.slice(2);

const load = (path) => import(pathToFileURL(path).href);

const { chromium } = await load(join(playwrightPackage, "index.mjs"));
const { createApp } = await load(application);

const server = createApp();
server.listen(0, "127.0.0.1");
await once(server, "listening");
const browser = await chromium.launch();
try {
  const page = await browser.newPage({
    viewport: { width: Number(width), height: Number(height) },
    locale: "en-US",
    timezoneId: "UTC",
    colorScheme: "light",
  });
  for (const [name, path] of [
    ["dashboard", "/"],
    ["settings", "/settings"],
  ]) {
    await page.goto(`http://127.0.0.1:${server.address().port}${path}`);
    await page.screenshot({ path: join(output, `${name}.png`) });
  }
} finally {
  await browser.close();
  server.close();
}
