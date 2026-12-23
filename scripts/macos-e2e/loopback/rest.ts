import type { Caller, Permission } from "./identities.ts";
import { HttpError, notFound } from "./model.ts";
import type { FakeRepository } from "./repository.ts";

export interface RestRequest {
  repository: FakeRepository;
  caller: Caller;
  /** The captured parts of the path, already decoded. */
  parts: readonly string[];
  query: URLSearchParams;
  body: Record<string, unknown>;
  /** Whether the caller accepts the raw media type, which returns the bytes of a file. */
  raw: boolean;
}

export interface RestReply {
  status: number;
  body: unknown;
  /** The media type of a body that is a buffer. */
  type?: string;
}

type Handler = (request: RestRequest) => unknown;

export interface Route {
  method: string;
  path: RegExp;
  permission?: Permission;
  status?: number;
  handle: Handler;
}

export const textOf = (value: unknown, fallback = ""): string =>
  typeof value === "string" ? value : fallback;

export const optional = (value: unknown): string | undefined =>
  typeof value === "string" ? value : undefined;

export const numberOf = (part: string | undefined) => Number(part);

/** Drops the keys that the request did not send, so they keep their value. */
export function present<T extends object>(patch: T): T {
  for (const [key, value] of Object.entries(patch))
    if (value === undefined) Reflect.deleteProperty(patch, key);

  return patch;
}

export const byUpdate = (a: { updatedAt: string }, b: { updatedAt: string }) =>
  b.updatedAt.localeCompare(a.updatedAt);

export const inState = (query: URLSearchParams) => {
  const wanted = query.get("state") ?? "open";

  return ({ state }: { state: string }) => wanted === "all" || state === wanted;
};

/** Keeps what `key` dates at or after the `since` parameter, in any ISO 8601 form. */
export const since = <K extends "createdAt" | "updatedAt">(
  query: URLSearchParams,
  key: K,
) => {
  const raw = query.get("since");
  const from = raw === null ? -Infinity : Date.parse(raw);
  if (Number.isNaN(from)) throw new HttpError(422, "Validation Failed");

  return (entry: Record<K, string>) => Date.parse(entry[key]) >= from;
};

export function openOrClosed(value: unknown): "open" | "closed" {
  if (value !== "open" && value !== "closed")
    throw new HttpError(422, "Validation Failed");

  return value;
}

/** Runs the first route that matches, after it checks the App's permission. */
export async function route(
  routes: readonly Route[],
  method: string,
  request: Omit<RestRequest, "parts"> & { path: string },
): Promise<RestReply> {
  for (const { path, permission, status = 200, handle, ...entry } of routes) {
    const match = path.exec(request.path);
    if (!match || entry.method !== method) continue;
    if (permission && !request.caller.writes.has(permission))
      throw new HttpError(403, "Resource not accessible by integration");
    const parts = match
      .slice(1)
      .map((part: string | undefined) => decodeURIComponent(part ?? ""));

    return { status, body: await handle({ ...request, parts }) };
  }
  throw notFound();
}
