import assert from "node:assert/strict";
import { readApp } from "./runtime.mjs";

const SCREENS = new Map([
  ["dashboard", "/"],
  ["settings", "/settings"],
]);

const [screen] = process.argv.slice(2);
const path = SCREENS.get(screen);
assert.ok(path, "Expected dashboard or settings");
const html = await readApp(path);
assert.ok(html.includes(`data-testid="${screen}-screen"`));
console.log(JSON.stringify({ scenario: screen, id: "default" }));
