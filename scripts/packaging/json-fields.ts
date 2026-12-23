import assert from "node:assert/strict";
import { jsonRecord } from "../distribution/json.ts";

export type Fields = Record<string, unknown>;

export function optionalText(record: Fields, key: string): string | undefined {
  const value = record[key];

  return typeof value === "string"
    ? value.replace(/\s+/g, " ").trim() || undefined
    : undefined;
}

export function text(record: Fields, key: string): string {
  const value = optionalText(record, key);
  assert.ok(value, `Missing ${key}`);

  return value;
}

export function matching(record: Fields, key: string, pattern: RegExp): string {
  const value = record[key];
  assert.ok(typeof value === "string" && pattern.test(value), `Invalid ${key}`);

  return value;
}

export function oneOf<const T>(
  record: Fields,
  key: string,
  values: readonly T[],
): T {
  const found = values.find((value) => value === record[key]);
  assert.ok(found !== undefined, `Invalid ${key}`);

  return found;
}

export function positiveInteger(record: Fields, key: string): number {
  const value = record[key];
  assert.ok(
    typeof value === "number" && Number.isSafeInteger(value) && value > 0,
    `Invalid ${key}`,
  );

  return value;
}

export function list(record: Fields, key: string): unknown[] {
  const value = record[key];
  assert.ok(Array.isArray(value), `Missing ${key}`);

  return value;
}

export function rows(record: Fields, key: string): Fields[] {
  return list(record, key).map(jsonRecord);
}
