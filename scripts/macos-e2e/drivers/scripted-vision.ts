/** Stands in for the `claude` executable that `foreman-qad` runs. It passes any real replay capture. */
import { readdirSync, readFileSync } from "node:fs";
import { claudeResult } from "./scripted-reviewer.ts";

const PNG_SIGNATURE = Buffer.from("89504e470d0a1a0a", "hex");

JSON.parse(readFileSync("input.json", "utf8"));
const captures = readdirSync(".").filter((name) => name.endsWith(".png"));

const isPng = (name: string) =>
  readFileSync(name).subarray(0, PNG_SIGNATURE.length).equals(PNG_SIGNATURE);

if (!captures.includes("actual.png") || !captures.every(isPng))
  throw new Error("The replay staged no valid actual.png");
console.log(
  claudeResult({
    answered: true,
    blocked: false,
    incomplete: false,
    limitations: false,
    unresolved_prior: false,
    decision_requested: false,
    findings: [],
  }),
);
