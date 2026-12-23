import assert from "node:assert/strict";
import { isDeepStrictEqual } from "node:util";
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

export function nonNegativeInteger(record: Fields, key: string): number {
  return record[key] === 0 ? 0 : positiveInteger(record, key);
}

export function list(record: Fields, key: string): unknown[] {
  const value = record[key];
  assert.ok(Array.isArray(value), `Missing ${key}`);

  return value;
}

export function rows(record: Fields, key: string): Fields[] {
  return list(record, key).map(jsonRecord);
}

/** Wraps a parser so that it also refuses every field it does not read. */
export function strict<T>(parse: (fields: Fields) => T): (value: unknown) => T {
  return (value) => {
    const record = parse(jsonRecord(value));
    assert.ok(
      isDeepStrictEqual(value, record),
      "Record has unexpected fields or values",
    );

    return record;
  };
}

/** Compares only the named fields and reports the first one that differs. */
export function expectFields<T extends object>(
  subject: string,
  actual: T,
  expected: { [K in keyof T]?: T[K] },
): void {
  for (const key in expected)
    assert.deepEqual(
      actual[key],
      expected[key],
      `${subject} has ${key} ${JSON.stringify(actual[key])}, expected ${JSON.stringify(expected[key])}`,
    );
}
