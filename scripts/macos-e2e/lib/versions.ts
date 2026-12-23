import { PublicFailure } from "./failure.ts";

/** Each part has at most nine digits, so it converts to an exact number. */
export const SEMVER_RE =
  /^(0|[1-9]\d{0,8})\.(0|[1-9]\d{0,8})\.(0|[1-9]\d{0,8})$/;

export interface VersionPair {
  previous: string;
  current: string;
}

export function compareVersions(a: string, b: string): number {
  const parse = (version: string) => {
    if (!SEMVER_RE.test(version)) throw new PublicFailure("Invalid semver");

    return version.split(".").map(Number);
  };

  const right = parse(b);
  const difference = parse(a)
    .map((part, index) => part - (right[index] ?? 0))
    .find((part) => part !== 0);

  return difference ?? 0;
}

/** Pairs the workspace version with a synthetic one that every real release exceeds. */
export function planVersions(current: string): VersionPair {
  const previous = ["0.1.0", "0.0.1"].find(
    (candidate) => compareVersions(candidate, current) < 0,
  );
  if (!previous)
    throw new PublicFailure(
      "No synthetic version is lower than the current one",
    );

  return { previous, current };
}
