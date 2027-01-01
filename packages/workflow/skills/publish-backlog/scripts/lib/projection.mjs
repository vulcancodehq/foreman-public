import { contentDigest, marker } from "./canonical.mjs";

const significant = (title) =>
  new Set(title.toLowerCase().match(/[a-z0-9]{3,}/gu) ?? []);

export function project(manifest, snapshot, spec) {
  const start =
    Math.max(0, ...snapshot.issues.map((issue) => issue.number)) + 1;
  const numbers = new Map(
    manifest.items.map((item, i) => [item.key, start + i]),
  );
  const newMilestones = manifest.milestones.map((m) => ({
    ...m,
    state: snapshot.milestones.some(
      (old) => old.title === m.title && old.state === "OPEN",
    )
      ? "exists open"
      : "created by apply",
  }));
  const issues = manifest.items.map((item, i) => {
    const digest = contentDigest(item);
    const body = `${item.body.replace(/\s+$/u, "")}\n\n${marker(manifest.batch.key, item.key, digest)}`;
    const blockers = (item.blocked_by ?? []).map((edge) =>
      edge.key ? numbers.get(edge.key) : edge.issue,
    );

    return {
      ...item,
      number: start + i,
      projected: true,
      body,
      content_digest: digest,
      parent_number: item.parent ? numbers.get(item.parent) : null,
      blocked_by_numbers: blockers,
    };
  });
  const references = [
    ...new Set(
      issues.flatMap(
        (i) => i.blocked_by?.filter((e) => e.issue).map((e) => e.issue) ?? [],
      ),
    ),
  ].map((number) => {
    const issue = snapshot.issues.find((i) => i.number === number);

    return { number, title: issue?.title, state: issue?.state };
  });
  const overlaps = issues.flatMap((item) =>
    snapshot.issues
      .filter((existing) => {
        if (existing.state !== "OPEN") return false;
        const a = significant(item.title),
          b = significant(existing.title);
        const shared = [...a].filter((word) => b.has(word)).length;

        return (
          item.title.trim().toLowerCase() ===
            existing.title.trim().toLowerCase() ||
          (a.size > 0 && shared / a.size >= 0.5)
        );
      })
      .map((existing) => ({
        planned: item.key,
        existing: existing.number,
        title: existing.title,
      })),
  );
  const found = [...new Set(spec.match(/REQ-\d+/gu) ?? [])].sort();
  const coverage = found.map((id) => ({
    requirement: id,
    items: issues
      .filter((item) => item.requirements.includes(id))
      .map((item) => ({
        key: item.key,
        done_when: item.body.match(/^- \[ \].+$/gmu) ?? [],
      })),
    disposition: issues.some((item) => item.requirements.includes(id))
      ? "covered"
      : "confirm disposition (later/withdrawn/uncovered)",
  }));

  return {
    delegations: manifest.delegations.map((d) => ({
      decision: d.decision,
      actions: d.actions,
      grant: d.grant ?? null,
      authority: "not granted by publication",
    })),
    milestones: newMilestones,
    issues,
    references,
    warnings: references
      .filter((ref) => ref.state === "CLOSED")
      .map(
        (ref) =>
          `Existing blocker #${ref.number} is closed and already satisfied.`,
      ),
    overlaps,
    coverage,
    enabling: issues
      .filter((item) => item.requirements.length === 0)
      .map((item) => ({ key: item.key, rationale: item.enabling })),
    note: "Apply will add staging foreman: hold labels; this projection shows the post-release graph.",
  };
}

export function toForeman(manifest, snapshot, projection, liveBase = null) {
  const all = [
    ...snapshot.issues.map((i) => ({
      ...i,
      blocked_by_numbers: i.blocked_by,
      parent_number: i.parent,
    })),
    ...projection.issues,
  ];
  const byNumber = new Map(all.map((i) => [i.number, i]));
  const milestoneStates = new Map(
    snapshot.milestones.map((m) => [m.title, m.state]),
  );
  const normalized = all
    .filter((i) => i.state === undefined || i.state === "OPEN")
    .map((i) => ({
      number: i.number,
      title: i.title,
      body: i.body,
      type: i.type,
      labels: i.labels,
      milestone: i.milestone
        ? {
            title: i.milestone,
            state: milestoneStates.get(i.milestone) ?? "OPEN",
          }
        : null,
      parent: i.parent_number ?? null,
      subIssues: all
        .filter((child) => child.parent_number === i.number)
        .map((child) => ({
          number: child.number,
          state: child.state ?? "OPEN",
        })),
      hierarchyComplete: true,
      selectionComplete: true,
      blockedBy: (i.blocked_by_numbers ?? []).map((number) => ({
        number,
        state: byNumber.get(number)?.state ?? "OPEN",
      })),
    }));
  const cfg = {
    contract: 2,
    areas: snapshot.config.areas,
    merge: snapshot.config.merge ?? {
      method: "squash",
      auto: true,
      required_checks: ["Pair review", "check"],
    },
    ...(snapshot.config.milestones
      ? { milestones: snapshot.config.milestones }
      : {}),
    ...(snapshot.config.control_issue
      ? { control_issue: snapshot.config.control_issue }
      : {}),
    ...(snapshot.config.observations_issue
      ? { observations_issue: snapshot.config.observations_issue }
      : {}),
  };
  const labels = [
    ...new Set([
      ...snapshot.labels,
      ...projection.issues.flatMap((i) => i.labels),
    ]),
  ];
  const generated = {
    config: cfg,
    snapshot: {
      formatVersion: 1,
      repo: manifest.repository,
      fetchedAt: new Date(0).toISOString(),
      defaultBranch: "main",
      baseComparisons: {},
      settings: {
        autoMergeAllowed: true,
        mergeMethodsAllowed: [cfg.merge.method ?? "squash"],
      },
      requiredChecks: cfg.merge.required_checks ?? [],
      issueTypes: snapshot.issue_types,
      labels,
      milestones: [
        ...snapshot.milestones.map((m, i) => ({
          number: i + 1,
          title: m.title,
          state: m.state,
        })),
        ...projection.milestones
          .filter((m) => m.state === "created by apply")
          .map((m, i) => ({
            number: snapshot.milestones.length + i + 1,
            title: m.title,
            state: "OPEN",
          })),
      ],
      pinnedIssues: snapshot.config.control_issue
        ? [snapshot.config.control_issue]
        : [],
      config: JSON.stringify(cfg),
      issues: normalized,
      pullRequests: [],
    },
  };
  if (!liveBase) return generated;
  const nextMilestone =
    Math.max(0, ...liveBase.milestones.map((m) => m.number)) + 1;

  return {
    config: liveBase.config,
    snapshot: {
      ...liveBase,
      milestones: [
        ...liveBase.milestones,
        ...projection.milestones
          .filter((m) => m.state === "created by apply")
          .map((m, i) => ({
            number: nextMilestone + i,
            title: m.title,
            state: "OPEN",
          })),
      ],
      issues: [
        ...liveBase.issues,
        ...generated.snapshot.issues.filter((issue) =>
          projection.issues.some((planned) => planned.number === issue.number),
        ),
      ],
    },
  };
}
