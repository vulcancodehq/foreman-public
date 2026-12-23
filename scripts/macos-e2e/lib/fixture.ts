/** Every name the suite publishes is synthetic. The slug doubles as the release repository. */
export const FIXTURE_REPO = "acme/foreman-e2e-fixture";
export const EVIDENCE_REPO = "acme/foreman-e2e-evidence";
export const ROUTED_ROUTE = "e2e-routed";

export const BROKER_APPS = [
  "control",
  "lanes",
  "reviewer",
  "qa",
  "evidence",
] as const;

export const CONTRACT_YAML = `contract: 2
areas: [fixture]
implementer:
  skill: pair:implement
  fallbacks:
    - name: ${ROUTED_ROUTE}
      provider: openrouter
      harness: claude
      model: synthetic/scripted
      effort: medium
      min_credits_usd: 0
merge:
  required_checks: [CI]
`;

/** A lockfile gives `diagd` a dependency manifest, which keys its seed cache. */
export const REPOSITORY_FILES: Readonly<Record<string, string>> = {
  ".github/foreman.yml": CONTRACT_YAML,
  "package.json": `${JSON.stringify({ name: "foreman-e2e-fixture", version: "1.0.0", private: true })}\n`,
  "package-lock.json": `${JSON.stringify({ name: "foreman-e2e-fixture", version: "1.0.0", lockfileVersion: 3, packages: {} })}\n`,
  "src/a.txt": "synthetic\n",
};

export function readyIssueBody(base: string, refreshedAt: string): string {
  return `## Goal
Exercise a synthetic lane.

## Done when
- [ ] The scripted lane runs.

## Out of scope
Everything else.

## Choices made
Use the scripted harness.

## Foreman
\`\`\`yaml
lane:
  base: ${base}
  refreshed_at: ${refreshedAt}
  touches: []
\`\`\`
`;
}
