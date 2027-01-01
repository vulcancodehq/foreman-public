const object = (value) =>
  value !== null && typeof value === "object" && !Array.isArray(value);

export const slug = (value) =>
  typeof value === "string" &&
  value.length <= 64 &&
  /^[a-z0-9]+(?:-[a-z0-9]+)*$/u.test(value);

export const repo = (value) =>
  typeof value === "string" &&
  /^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/u.test(value) &&
  value.split("/").every((part) => part !== "." && part !== "..");

const req = (value) => typeof value === "string" && /^REQ-\d+$/u.test(value);

const question = (value) => typeof value === "string" && /^Q-\d+$/u.test(value);

const nonempty = (value) =>
  typeof value === "string" && value.trim().length > 0;

const revision = (value) =>
  typeof value === "string" &&
  /^(?:[a-fA-F0-9]{40}|sha256:[a-fA-F0-9]{64})$/u.test(value);

function shape(value, path, required, optional, errors) {
  if (!object(value)) {
    errors.push({ path, message: "expected object" });

    return false;
  }
  for (const key of required)
    if (!(key in value))
      errors.push({
        path: path ? `${path}.${key}` : key,
        message: "missing field",
      });
  for (const key of Object.keys(value))
    if (![...required, ...optional].includes(key))
      errors.push({
        path: path ? `${path}.${key}` : key,
        message: "unknown field",
      });

  return true;
}

function value(check, input, path, errors, message = "invalid value") {
  if (!check(input)) errors.push({ path, message });
}

function list(input, path, errors, check) {
  if (!Array.isArray(input)) {
    errors.push({ path, message: "expected array" });

    return [];
  }
  input.forEach((entry, index) => check(entry, `${path}[${index}]`, index));

  return input;
}

function cycle(items, field, errors) {
  const byKey = new Map(items.filter(object).map((item) => [item.key, item]));
  const color = new Map(),
    stack = [];

  function visit(key) {
    if (color.get(key) === 2 || !byKey.has(key)) return;
    if (color.get(key) === 1) {
      const first = byKey.get(stack[stack.indexOf(key)]),
        next = stack[stack.indexOf(key) + 1] ?? key;
      const path =
        field === "parent"
          ? `items[${items.indexOf(first)}].parent`
          : `items[${items.indexOf(first)}].blocked_by[${(first.blocked_by ?? []).findIndex((edge) => edge.key === next)}].key`;
      errors.push({
        path,
        message: `cycle: ${[...stack.slice(stack.indexOf(key)), key].join(" -> ")}`,
      });

      return;
    }
    color.set(key, 1);
    stack.push(key);
    const item = byKey.get(key);
    const targets =
      field === "parent"
        ? [item.parent]
        : (Array.isArray(item.blocked_by) ? item.blocked_by : []).map(
            (edge) => edge?.key,
          );
    for (const next of targets) if (typeof next === "string") visit(next);
    stack.pop();
    color.set(key, 2);
  }

  for (const key of byKey.keys()) visit(key);
}

function section(body, name) {
  const start = body.indexOf(`## ${name}\n`);
  if (start < 0) return null;
  const rest = body.slice(start + name.length + 4);

  return rest.split(/\n## /u)[0];
}

const hasExistingIssueBlockerForSnapshot = (item) =>
  Array.isArray(item.blocked_by) && item.blocked_by.some((edge) => edge?.issue);

export function validateManifest(manifest) {
  if (object(manifest) && manifest.version !== 2)
    return [{ path: "version", message: "only version 2 is supported" }];
  const errors = [];
  if (
    !shape(
      manifest,
      "",
      [
        "version",
        "repository",
        "foreman_contract",
        "batch",
        "source",
        "milestones",
        "open_questions",
        "delegations",
        "items",
      ],
      [],
      errors,
    )
  )
    return errors;
  value(repo, manifest.repository, "repository", errors, "expected owner/name");
  value(
    (v) => v === 2,
    manifest.foreman_contract,
    "foreman_contract",
    errors,
    "supported Foreman contract is 2",
  );
  if (shape(manifest.batch, "batch", ["key", "title"], [], errors)) {
    value(slug, manifest.batch.key, "batch.key", errors);
    value(nonempty, manifest.batch.title, "batch.title", errors);
  }
  if (
    shape(manifest.source, "source", ["specification", "revision"], [], errors)
  ) {
    value(
      nonempty,
      manifest.source.specification,
      "source.specification",
      errors,
    );
    value(revision, manifest.source.revision, "source.revision", errors);
  }
  const titles = new Set();
  list(manifest.milestones, "milestones", errors, (m, p) => {
    if (!shape(m, p, ["title"], ["description"], errors)) return;
    value(nonempty, m.title, `${p}.title`, errors);
    if (titles.has(m.title))
      errors.push({ path: `${p}.title`, message: "duplicate milestone title" });
    titles.add(m.title);
    if ("description" in m)
      value(
        (v) => typeof v === "string",
        m.description,
        `${p}.description`,
        errors,
      );
  });
  const questions = new Map();
  list(manifest.open_questions, "open_questions", errors, (q, p) => {
    if (
      !shape(
        q,
        p,
        ["id", "summary", "requirements", "owner"],
        ["delegation"],
        errors,
      )
    )
      return;
    value(
      (v) => ["founder", "coordinator", "investigation"].includes(v),
      q.owner,
      `${p}.owner`,
      errors,
    );
    if (q.owner === "coordinator") {
      if (!manifest.delegations?.some?.((d) => d?.decision === q.delegation))
        errors.push({
          path: `${p}.delegation`,
          message: "coordinator question needs a declared delegation",
        });
    } else if ("delegation" in q)
      errors.push({
        path: `${p}.delegation`,
        message: "only coordinator questions carry delegation",
      });
    value(question, q.id, `${p}.id`, errors);
    value(nonempty, q.summary, `${p}.summary`, errors);
    if (questions.has(q.id))
      errors.push({ path: `${p}.id`, message: "duplicate question ID" });
    questions.set(q.id, q);
    list(q.requirements, `${p}.requirements`, errors, (r, rp) =>
      value(req, r, rp, errors),
    );
  });
  validateDelegations(manifest, errors);
  const items = list(manifest.items, "items", errors, (item, p) => {
    if (
      !shape(
        item,
        p,
        ["key", "title", "type", "labels", "body", "requirements"],
        ["milestone", "enabling", "parent", "blocked_by", "questions"],
        errors,
      )
    )
      return;
    value(slug, item.key, `${p}.key`, errors);
    value(nonempty, item.title, `${p}.title`, errors);
    value(nonempty, item.type, `${p}.type`, errors);
    value((v) => typeof v === "string", item.body, `${p}.body`, errors);
    const labels = list(item.labels, `${p}.labels`, errors, (label, lp) => {
      value(nonempty, label, lp, errors);
      if (label === "spec: ready")
        errors.push({ path: lp, message: "lane-ready output is forbidden" });
    });
    if (
      item.type !== "Epic" &&
      !labels.includes("needs: human") &&
      labels.filter((label) => label === "spec: draft").length !== 1
    )
      errors.push({
        path: `${p}.labels`,
        message: "agent item must carry exactly one spec: draft",
      });
    if (item.type !== "Epic" && !("milestone" in item))
      errors.push({
        path: `${p}.milestone`,
        message: "non-Epic needs a declared milestone",
      });
    if ("milestone" in item) {
      value(nonempty, item.milestone, `${p}.milestone`, errors);
      if (!titles.has(item.milestone))
        errors.push({
          path: `${p}.milestone`,
          message: "milestone is not declared",
        });
    }
    if ("parent" in item) value(slug, item.parent, `${p}.parent`, errors);
    const requirements = list(
      item.requirements,
      `${p}.requirements`,
      errors,
      (r, rp) => value(req, r, rp, errors),
    );
    if (!requirements.length && !nonempty(item.enabling))
      errors.push({
        path: `${p}.enabling`,
        message: "empty requirements need enabling rationale",
      });
    if ("enabling" in item)
      value(nonempty, item.enabling, `${p}.enabling`, errors);
    const qs =
      "questions" in item
        ? list(item.questions, `${p}.questions`, errors, (q, qp) => {
            value(question, q, qp, errors);
            if (!questions.has(q))
              errors.push({ path: qp, message: "unknown question" });
          })
        : [];
    if ("blocked_by" in item)
      list(item.blocked_by, `${p}.blocked_by`, errors, (edge, ep) => {
        if (
          !object(edge) ||
          Object.keys(edge).length !== 1 ||
          !("key" in edge || "issue" in edge)
        ) {
          errors.push({
            path: ep,
            message: "expected exactly one key or issue",
          });

          return;
        }
        if ("key" in edge) value(slug, edge.key, `${ep}.key`, errors);
        else
          value(
            (v) => Number.isSafeInteger(v) && v > 0,
            edge.issue,
            `${ep}.issue`,
            errors,
          );
      });
    if (typeof item.body !== "string") return;
    if (item.body.includes("publish-backlog:v1"))
      errors.push({
        path: `${p}.body`,
        message: "manifest body already contains a publication marker",
      });
    validateDecisionBody(manifest, item, p, errors);
    const block = section(item.body, "Foreman");
    if (block) {
      const fence = /```ya?ml\n([\s\S]*?)\n```/u.exec(block);
      if (
        !fence ||
        fence[1]
          .split("\n")
          .some(
            (line) =>
              line.trim() && !/^(?:not_before|deadline):\s*\S+/u.test(line),
          )
      )
        errors.push({
          path: `${p}.body`,
          message:
            "Foreman block may contain only top-level not_before and deadline",
        });
    }
    const text = section(item.body, "Requirements");
    const lines =
      text?.split("\n").filter((line) => line.startsWith("- ")) ?? [];
    const listed = lines.flatMap((line) => line.match(/REQ-\d+/gu) ?? []);
    if (
      !text ||
      !text.includes(
        `${manifest.source?.specification} @ ${manifest.source?.revision}`,
      ) ||
      [...listed].sort().join() !== [...requirements].sort().join() ||
      (requirements.length === 0 &&
        !lines.some((line) => line.includes("None; see enabling rationale")))
    )
      errors.push({
        path: `${p}.body`,
        message: "Requirements section must match IDs and source path/revision",
      });
    for (const [id, q] of questions)
      if (
        Array.isArray(q.requirements) &&
        q.requirements.some((r) => requirements.includes(r))
      ) {
        if (!qs.includes(id))
          errors.push({ path: `${p}.questions`, message: `missing ${id}` });
        const gated =
          labels.includes("needs: decision") &&
          identifiedQuestions(item.body).length > 0;
        const blocker =
          Array.isArray(item.blocked_by) &&
          item.blocked_by.some(
            (edge) =>
              edge?.key &&
              manifest.items
                ?.find((x) => x?.key === edge.key)
                ?.questions?.includes?.(id),
          );
        if (!gated && !blocker && !hasExistingIssueBlockerForSnapshot(item))
          errors.push({ path: `${p}.labels`, message: `${id} is ungated` });
      }
  });
  const keys = new Set();
  for (const [i, item] of items.entries())
    if (object(item)) {
      if (keys.has(item.key))
        errors.push({ path: `items[${i}].key`, message: "duplicate item key" });
      keys.add(item.key);
    }
  for (const [i, item] of items.entries())
    if (object(item)) {
      if (item.parent !== undefined && !keys.has(item.parent))
        errors.push({
          path: `items[${i}].parent`,
          message: "parent must name a batch key",
        });
      for (const [j, edge] of (Array.isArray(item.blocked_by)
        ? item.blocked_by
        : []
      ).entries())
        if (edge?.key && !keys.has(edge.key))
          errors.push({
            path: `items[${i}].blocked_by[${j}].key`,
            message: "unresolved batch blocker",
          });
    }
  cycle(items, "parent", errors);
  cycle(items, "blocked_by", errors);

  return errors;
}

export function validateSnapshot(snapshot, manifest, options = {}) {
  const errors = [];
  if (
    !shape(
      snapshot,
      "snapshot",
      ["repository", "config", "issue_types", "labels", "milestones", "issues"],
      [],
      errors,
    )
  )
    return errors;
  if (
    options.caseInsensitiveRepository
      ? snapshot.repository?.toLowerCase() !==
        manifest.repository?.toLowerCase()
      : snapshot.repository !== manifest.repository
  )
    errors.push({
      path: "snapshot.repository",
      message: "repository mismatch",
    });
  if (
    !shape(
      snapshot.config,
      "snapshot.config",
      ["contract", "areas"],
      ["milestones", "merge", "control_issue", "observations_issue"],
      errors,
    )
  )
    return errors;
  if (
    snapshot.config.contract !== manifest.foreman_contract ||
    snapshot.config.contract !== 2
  )
    errors.push({
      path: "snapshot.config.contract",
      message: "incompatible Foreman contract",
    });
  if ("observations_issue" in snapshot.config)
    value(
      (v) =>
        Number.isInteger(v) && v >= 1 && v !== snapshot.config.control_issue,
      snapshot.config.observations_issue,
      "snapshot.config.observations_issue",
      errors,
    );
  list(snapshot.config.areas, "snapshot.config.areas", errors, (area, p) =>
    value(nonempty, area, p, errors),
  );
  if ("milestones" in snapshot.config) {
    if (
      shape(
        snapshot.config.milestones,
        "snapshot.config.milestones",
        [],
        ["pattern"],
        errors,
      ) &&
      "pattern" in snapshot.config.milestones
    )
      value(
        (v) => typeof v === "string",
        snapshot.config.milestones.pattern,
        "snapshot.config.milestones.pattern",
        errors,
      );
  }
  if (
    !Array.isArray(snapshot.issue_types) ||
    ["Task", "Bug", "Feature", "Epic"].some(
      (t) => !snapshot.issue_types.includes(t),
    )
  )
    errors.push({
      path: "snapshot.issue_types",
      message: "required native issue types missing",
    });
  if (!Array.isArray(snapshot.labels))
    errors.push({ path: "snapshot.labels", message: "expected array" });
  if (!Array.isArray(snapshot.milestones))
    errors.push({ path: "snapshot.milestones", message: "expected array" });
  if (!Array.isArray(snapshot.issues))
    errors.push({ path: "snapshot.issues", message: "expected array" });
  if (errors.length) return errors;
  for (const [i, m] of snapshot.milestones.entries())
    if (
      shape(
        m,
        `snapshot.milestones[${i}]`,
        ["title", "state"],
        ["description"],
        errors,
      )
    ) {
      value(nonempty, m.title, `snapshot.milestones[${i}].title`, errors);
      value(
        (v) => v === "OPEN" || v === "CLOSED",
        m.state,
        `snapshot.milestones[${i}].state`,
        errors,
      );
    }
  for (const [i, issue] of snapshot.issues.entries()) {
    const p = `snapshot.issues[${i}]`;
    if (
      !shape(
        issue,
        p,
        [
          "number",
          "state",
          "title",
          "type",
          "labels",
          "milestone",
          "body",
          "parent",
          "blocked_by",
        ],
        ["sub_issues"],
        errors,
      )
    )
      continue;
    value(
      (v) => Number.isSafeInteger(v) && v > 0,
      issue.number,
      `${p}.number`,
      errors,
    );
    value(
      (v) => v === "OPEN" || v === "CLOSED",
      issue.state,
      `${p}.state`,
      errors,
    );
    value(nonempty, issue.title, `${p}.title`, errors);
    value(
      (v) => typeof v === "string" || v === null,
      issue.type,
      `${p}.type`,
      errors,
    );
    value((v) => typeof v === "string", issue.body, `${p}.body`, errors);
    value(
      (v) => v === null || (Number.isSafeInteger(v) && v > 0),
      issue.parent,
      `${p}.parent`,
      errors,
    );
    value(
      (v) => v === null || typeof v === "string",
      issue.milestone,
      `${p}.milestone`,
      errors,
    );
    list(issue.labels, `${p}.labels`, errors, (label, lp) =>
      value(nonempty, label, lp, errors),
    );
    list(issue.blocked_by, `${p}.blocked_by`, errors, (number, np) =>
      value((v) => Number.isSafeInteger(v) && v > 0, number, np, errors),
    );
  }
  if (errors.length) return errors;
  const numbers = new Set();
  for (const [i, issue] of snapshot.issues.entries()) {
    if (numbers.has(issue.number))
      errors.push({
        path: `snapshot.issues[${i}].number`,
        message: "duplicate issue number",
      });
    numbers.add(issue.number);
  }
  const labels = new Set(snapshot.labels);
  const names = new Map(snapshot.milestones.map((m) => [m.title, m]));
  let pattern;
  try {
    pattern = new RegExp(
      snapshot.config.milestones?.pattern ?? "^(v\\d+|M\\d+)",
    );
  } catch {
    errors.push({
      path: "snapshot.config.milestones.pattern",
      message: "invalid regex",
    });
  }
  for (const [i, item] of manifest.items.entries()) {
    if (!snapshot.issue_types.includes(item.type))
      errors.push({
        path: `items[${i}].type`,
        message: "issue type missing from target",
      });
    for (const [j, label] of item.labels.entries())
      if (!labels.has(label))
        errors.push({
          path: `items[${i}].labels[${j}]`,
          message: "label missing from target",
        });
  }
  for (const [i, m] of manifest.milestones.entries()) {
    if (!options.skipMilestonePattern && pattern && !pattern.test(m.title))
      errors.push({
        path: `milestones[${i}].title`,
        message: "milestone title does not match pattern",
      });
    if (names.get(m.title)?.state === "CLOSED")
      errors.push({
        path: `milestones[${i}].title`,
        message: "milestone exists only closed",
      });
  }
  const issues = new Map(snapshot.issues.map((issue) => [issue.number, issue]));
  for (const [i, item] of manifest.items.entries()) {
    for (const [j, edge] of (item.blocked_by ?? []).entries())
      if (edge.issue && !issues.has(edge.issue))
        errors.push({
          path: `items[${i}].blocked_by[${j}].issue`,
          message: "existing issue missing",
        });
    for (const q of manifest.open_questions)
      if (
        q.requirements.some((id) => item.requirements.includes(id)) ||
        item.questions?.includes(q.id)
      ) {
        const source = `${manifest.source.specification}#${q.id}`;

        const asks = (body) =>
          identifiedQuestions(body).some((h) => h.source === source);

        const own = item.labels.includes("needs: decision") && asks(item.body);
        const batch = (item.blocked_by ?? []).some((edge) => {
          const blocker = manifest.items.find(
            (other) => other.key === edge.key,
          );

          return (
            blocker?.labels.includes("needs: decision") && asks(blocker.body)
          );
        });
        const existing = (item.blocked_by ?? []).some(
          (edge) =>
            edge.issue &&
            issues.get(edge.issue)?.state === "OPEN" &&
            (options.postApply ||
              issues.get(edge.issue)?.labels.includes("needs: decision")) &&
            asks(issues.get(edge.issue)?.body ?? ""),
        );
        if (!own && !batch && !existing)
          errors.push({
            path: `items[${i}].labels`,
            message: `${q.id} has no question-bearing blocker`,
          });
      }
  }
  for (const [i, issue] of snapshot.issues.entries())
    if (
      typeof issue.body === "string" &&
      issue.body.includes(`publish-backlog:v1 batch=${manifest.batch.key} `)
    )
      errors.push({
        path: `snapshot.issues[${i}].body`,
        message: "batch marker already exists",
      });

  return errors;
}

export const grantableActions = [
  "acceptance-change",
  "design-approval",
  "design-adoption",
  "visual-qa-override",
  "pr-closure",
  "implementation-choice",
  "product-choice",
  "issue-intake",
  "organization-issue-intake",
  "issue-closure",
  "issue-closure-not-planned",
  "issue-reclassification",
  "recovery-followup",
  "scope-amendment",
  "retry-extension",
  "production-measurement",
  "staged-verification",
];
export const reservedActions = ["product", "external", "spend", "credential"];

const decision = (v) => typeof v === "string" && /^D-\d+$/u.test(v);

function headingLines(body) {
  let fenced = false;

  return body
    .replace(/\r\n?/gu, "\n")
    .split("\n")
    .flatMap((raw) => {
      if (/^\s*(```|~~~)/u.test(raw)) fenced = !fenced;
      if (fenced) return [];
      const match = /^(#{2,3})\s+(.*?)\s*#*\s*$/u.exec(raw);

      return match ? [`${match[1]} ${match[2].trim()}`] : [];
    });
}

function identifiedQuestions(body) {
  return headingLines(body).flatMap((line) => {
    const match =
      /^#{2,3} Decision needed, \d{4}-\d{2}-\d{2} \((Q[1-9]\d*); (founder|coordinator|investigation); source: ([^\s;)#]+#Q-\d+)\)$/u.exec(
        line,
      );

    return match
      ? [{ id: match[1], owner: match[2], source: match[3], line }]
      : [];
  });
}

function validateDelegations(manifest, errors) {
  const seen = new Set();
  list(manifest.delegations, "delegations", errors, (d, p) => {
    if (!shape(d, p, ["decision", "summary", "actions"], ["grant"], errors))
      return;
    value(decision, d.decision, `${p}.decision`, errors);
    value(nonempty, d.summary, `${p}.summary`, errors);
    if (seen.has(d.decision))
      errors.push({
        path: `${p}.decision`,
        message: "duplicate delegation decision",
      });
    seen.add(d.decision);
    if ("grant" in d) value(slug, d.grant, `${p}.grant`, errors);
    const actions = list(d.actions, `${p}.actions`, errors, (a, ap) =>
      value(
        (v) => grantableActions.includes(v),
        a,
        ap,
        errors,
        reservedActions.includes(a)
          ? "reserved for the founder"
          : "unknown action class",
      ),
    );
    if (!actions.length)
      errors.push({
        path: `${p}.actions`,
        message: "expected non-empty actions",
      });
  });
}

function validateDecisionBody(manifest, item, p, errors) {
  const fail = (message) => errors.push({ path: `${p}.body`, message });

  const labels = Array.isArray(item.labels) ? item.labels : [];
  const headings = headingLines(item.body),
    questions = identifiedQuestions(item.body);
  if (
    headings.filter((h) => /^#{2,3} Decision needed\b/iu.test(h)).length !==
    questions.length
  )
    fail("v2 forbids unidentified or malformed Decision needed headings");
  if (labels.includes("needs: decision") && !questions.length)
    fail("needs: decision requires an identified question heading");
  if (questions.length && !labels.includes("needs: decision"))
    fail("published questions require needs: decision");
  const carried = Array.isArray(item.questions) ? item.questions : [];
  if (new Set(carried).size !== carried.length)
    fail("duplicate carried question");
  const local = [];
  for (const [i, id] of carried.entries()) {
    const q = manifest.open_questions?.find?.((q) => q?.id === id);
    const matches = questions.filter(
      (h) => h.source === `${manifest.source?.specification}#${id}`,
    );
    if (
      !matches.length &&
      (Array.isArray(item.blocked_by) ? item.blocked_by : []).some((edge) => {
        if (edge.issue) return true;
        const blocker = manifest.items.find((other) => other.key === edge.key);

        return (
          blocker?.labels?.includes("needs: decision") &&
          identifiedQuestions(blocker.body ?? "").some(
            (h) => h.source === `${manifest.source?.specification}#${id}`,
          )
        );
      })
    )
      continue;
    local.push(id);
    if (
      matches.length !== 1 ||
      matches[0].owner !== q?.owner ||
      matches[0].id !== `Q${i + 1}` ||
      !matches[0].line.startsWith("## ")
    )
      fail(
        `${id} needs exactly one heading with matching identity, owner and source`,
      );
  }
  if (questions.length !== local.length)
    fail("question headings must match item questions");
  if (
    /<!-- foreman-decide:|Authority: grant |Authority: founder in session/u.test(
      item.body,
    )
  )
    fail("forged decide evidence is forbidden");
  const decisions = headings.filter((h) =>
    /^#{2,3} Decision\b(?!\s+needed)/iu.test(h),
  );
  for (const h of decisions)
    if (/;\s*(?:answers|supersedes)\b/iu.test(h))
      fail("publication decisions cannot contain answers or supersedes");
  const delegated = [
    ...new Set(
      local
        .map(
          (id) =>
            manifest.open_questions?.find?.((q) => q?.id === id)?.delegation,
        )
        .filter(Boolean),
    ),
  ];
  for (const [i, id] of delegated.entries()) {
    const d = manifest.delegations?.find?.((d) => d?.decision === id);
    const expected = ` (founder; D${i + 1}; source: ${manifest.source?.specification}#${id}): ${d?.summary}`;
    if (
      decisions.filter(
        (h) =>
          /^## Decision, \d{4}-\d{2}-\d{2}/u.test(h) && h.endsWith(expected),
      ).length !== 1
    )
      fail(
        `${id} needs one founder delegation heading with matching summary and source`,
      );
  }
}

function tableRows(spec, name) {
  const body = section(spec.replaceAll("\r\n", "\n"), name) ?? "";
  const lines = body.split("\n").filter((line) => line.startsWith("|"));
  if (!lines.length) return [];

  const cells = (line) =>
    line
      .split("|")
      .slice(1, -1)
      .map((c) => c.trim());

  const columns = cells(lines[0]);

  return lines
    .slice(2)
    .map((line) =>
      Object.fromEntries(cells(line).map((cell, i) => [columns[i], cell])),
    );
}

export function validateSpecification(manifest, specText) {
  const errors = [],
    questions = tableRows(specText, "Open questions"),
    decisions = tableRows(specText, "Decisions");
  for (const [i, q] of manifest.open_questions.entries()) {
    const rows = questions.filter((r) => r.ID === q.id);
    const owner =
      q.owner === "coordinator"
        ? `coordinator (within ${q.delegation})`
        : q.owner;
    if (
      rows.length !== 1 ||
      rows[0].Consequential !== "yes" ||
      rows[0].Owner !== owner
    )
      errors.push({
        path: `open_questions[${i}]`,
        message:
          "specification needs one consequential question with matching Owner",
      });
  }
  for (const [i, d] of manifest.delegations.entries()) {
    const rows = decisions.filter((r) => r.ID === d.decision);
    const actions =
      /Delegates:\s*([a-z-]+(?:\s*,\s*[a-z-]+)*)/u
        .exec(rows[0]?.Rationale ?? "")?.[1]
        .split(/\s*,\s*/u) ?? [];
    if (
      rows.length !== 1 ||
      rows[0].Decider !== "founder" ||
      !d.actions.every((a) => actions.includes(a))
    )
      errors.push({
        path: `delegations[${i}]`,
        message:
          "specification founder decision must list every action in Delegates:",
      });
  }

  return errors;
}
