/** Stands in for the `claude` executable that `foreman-qad` runs. It passes any small change. */
import { readdirSync, readFileSync } from "node:fs";
import { claudeResult } from "./scripted-reviewer.ts";

const PNG_SIGNATURE = Buffer.from("89504e470d0a1a0a", "hex");
/** A replaced line of text changes less than 1% of a screen. */
const REJECTED_RATIO = 0.05;

const input: unknown = JSON.parse(readFileSync("input.json", "utf8"));
const captures = readdirSync(".").filter((name) => name.endsWith(".png"));

const isPng = (name: string) =>
  readFileSync(name).subarray(0, PNG_SIGNATURE.length).equals(PNG_SIGNATURE);

if (!captures.includes("actual.png") || !captures.every(isPng))
  throw new Error("The replay staged no valid actual.png");

const field = (value: unknown, key: string): unknown =>
  typeof value === "object" && value !== null ? Reflect.get(value, key) : null;

const diff = field(input, "diff_summary");
const ratio = field(diff, "changed_ratio");
const regions = field(diff, "regions");
if (typeof ratio !== "number" || !Array.isArray(regions))
  throw new Error("The input holds no measured change");
/** The input names no pull request, so only the size of the change can ask for a rejection. */
const isRejected = ratio >= REJECTED_RATIO;
if (isRejected && !regions.length) throw new Error("The change has no region");

/** `foreman-qad` blocks on a region only if its pixels also differ from those of the base. */
const discrepancy = (region: unknown, index: number) => ({
  id: `finding-${String(index + 1)}`,
  detail_id: "synthetic-detail",
  kind: "content",
  severity: "high",
  expected: "The approved text",
  actual: "Text that fills the screen",
  correction: "Restore the approved text",
  reference_region: region,
  actual_region: region,
  superseded: false,
  declared: true,
  check_status: { status: "verified" },
  tolerated: false,
  missed_earlier: false,
  pre_existing: false,
});

console.log(
  claudeResult({
    answered: true,
    blocked: false,
    incomplete: false,
    limitations: false,
    unresolved_prior: false,
    decision_requested: false,
    findings: isRejected ? regions.map(discrepancy) : [],
  }),
);
