import { createHash } from "node:crypto";

// The manifest uses only this subset of RFC 8785. Reject numbers outside it.
export function canonical(value) {
  if (value === null || typeof value === "boolean" || typeof value === "string")
    return JSON.stringify(value);
  if (typeof value === "number" && Number.isSafeInteger(value))
    return JSON.stringify(value);
  if (Array.isArray(value)) return `[${value.map(canonical).join(",")}]`;
  if (
    value &&
    typeof value === "object" &&
    Object.getPrototypeOf(value) === Object.prototype
  ) {
    return `{${Object.keys(value)
      .sort()
      .map((key) => `${JSON.stringify(key)}:${canonical(value[key])}`)
      .join(",")}}`;
  }
  throw new TypeError(
    "canonical JSON accepts only objects, arrays, strings, safe integers, booleans and null",
  );
}

export const sha256 = (value) =>
  createHash("sha256").update(value).digest("hex");

export const manifestDigest = (manifest) =>
  `sha256:${sha256(canonical(manifest))}`;

export function contentDigest(item) {
  const body = item.body
    .replace(/\r\n/g, "\n")
    .replace(/(?:\r?\n)?<!-- publish-backlog:v1 batch=[^\n]* -->\s*$/u, "")
    .replace(/\s+$/u, "");

  return `sha256:${sha256(canonical({ title: item.title, type: item.type, labels: [...new Set(item.labels.filter((label) => !item.stagingHoldAdded || label !== "foreman: hold"))].sort(), milestone: item.milestone ?? null, body }))}`;
}

export function marker(batch, item, digest) {
  return `<!-- publish-backlog:v1 batch=${batch} item=${item} digest=${digest} -->`;
}
