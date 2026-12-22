import { readFileSync } from "node:fs";

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function jsonRecord(value: unknown): Record<string, unknown> {
  if (!isRecord(value)) throw new Error("Expected a JSON object");

  return value;
}

export function readJsonRecord(path: string): Record<string, unknown> {
  return jsonRecord(JSON.parse(readFileSync(path, "utf8")));
}
