import { createHash, randomUUID } from "node:crypto";
import {
  mkdtempSync,
  readFileSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, isAbsolute, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const USAGE =
  "Usage: qa-mockup-shim.mjs render <page.html> --recipe <dir>#<check-id> --width <px> --height <px> [--scale <n>] --out <png> --playwright <dir> [--state-query <str>] [--seed-export <file> [--seed-record <path> --seed-state <state>]] [--json]";
const VALUE_FLAGS = new Set(
  "--recipe --width --height --scale --out --playwright --state-query --seed-export --seed-record --seed-state".split(
    " ",
  ),
);
const PROFILE_KEYS = new Set(
  "locale timezone theme fonts playwright_version browser_version".split(" "),
);

const refusal = (message, extra = {}) =>
  Object.assign(new Error(message), { refusal: true, ...extra });

const nonBlank = (value) => typeof value === "string" && value.trim() !== "";

const isPlainObject = (v) =>
  v !== null && typeof v === "object" && !Array.isArray(v);

const sha256 = (bytes) => createHash("sha256").update(bytes).digest("hex");

function parseRawFlags(flags, options) {
  const seen = new Set();
  for (let i = 0; i < flags.length; i++) {
    const flag = flags[i];
    if (seen.has(flag)) throw new Error(`Repeated flag: ${flag}`);
    seen.add(flag);
    if (flag === "--json") {
      options.json = true;
      continue;
    }
    if (!VALUE_FLAGS.has(flag)) throw new Error(`Unknown flag: ${flag}`);
    const value = flags[++i];
    if (!value || value.startsWith("--"))
      throw new Error(`Missing value for ${flag}`);
    options[flag.slice(2)] = value;
  }
}

function validateNumericOptions(options) {
  for (const key of ["width", "height", "scale"]) {
    const num = Number(options[key]);
    const valid =
      Number.isFinite(num) &&
      num > 0 &&
      (key === "scale" || Number.isSafeInteger(num));
    if (!valid)
      throw new Error(
        `--${key} must be a positive ${key === "scale" ? "number" : "integer"}`,
      );
    options[key] = num;
  }
}

const hasSeedRecordFlags = (o) => Boolean(o["seed-record"] || o["seed-state"]);

function validateSeedAndPaths(options) {
  const seedReady =
    Boolean(options["seed-export"]) &&
    Boolean(options["seed-record"]) &&
    nonBlank(options["seed-state"]);
  if (hasSeedRecordFlags(options) && !seedReady)
    throw new Error(
      "--seed-record and --seed-state require --seed-export and each other",
    );
  for (const key of ["seed-export", "seed-record"])
    if (options[key]) options[key] = resolve(options[key]);
  const inputs = [
    options.file,
    join(options.recipe, "checks.json"),
    options["seed-export"],
  ].filter(Boolean);
  const paths = [options.out, options["seed-record"]].filter(Boolean);
  if (
    paths.some((p) => inputs.includes(p)) ||
    options.out === options["seed-record"]
  )
    throw new Error(
      "Output and seed record paths must differ from each other and the inputs",
    );
}

function parseArgs(args) {
  const [command, file, ...flags] = args;
  if (command !== "render" || !file || file.startsWith("-"))
    throw new Error(USAGE);
  const options = { file: resolve(file), scale: 1, json: false };
  parseRawFlags(flags, options);
  validateNumericOptions(options);
  if (!options.out || !options.recipe || !options.playwright)
    throw new Error(USAGE);
  if (!isAbsolute(options.playwright))
    throw new Error("--playwright must be an absolute module directory");
  const match = /^(.*)#([a-z0-9]+(?:-[a-z0-9]+)*)$/.exec(options.recipe);
  if (!match?.[1]) throw new Error("--recipe must name <dir>#<check-id>");
  options.recipe = resolve(match[1]);
  options.check = match[2];
  options.out = resolve(options.out);
  validateSeedAndPaths(options);

  return options;
}

function isValidProfile(profile) {
  if (!isPlainObject(profile)) return false;
  const requiredText = [
    profile.locale,
    profile.timezone,
    profile.playwright_version,
    profile.browser_version,
  ];
  const validFonts =
    Array.isArray(profile.fonts) &&
    profile.fonts.length > 0 &&
    profile.fonts.every(nonBlank);

  return (
    requiredText.every(nonBlank) &&
    ["light", "dark", "no-preference"].includes(profile.theme) &&
    validFonts &&
    Object.keys(profile).every((key) => PROFILE_KEYS.has(key))
  );
}

function readRecipeProfile(options) {
  const recipe = JSON.parse(
    readFileSync(join(options.recipe, "checks.json"), "utf8"),
  );
  const matching = Array.isArray(recipe.checks)
    ? recipe.checks.filter((check) => check?.id === options.check).length
    : 0;
  if (recipe.version !== 1 || matching !== 1)
    throw new Error("Recipe must contain the selected check exactly once");
  if (!isValidProfile(recipe.profile))
    throw new Error(
      "Recipe must pin locale, timezone, theme, fonts, Playwright and browser versions",
    );

  return recipe.profile;
}

function loadSeedExport(seedPath) {
  const bytes = readFileSync(seedPath);
  let parsed;
  try {
    parsed = JSON.parse(bytes.toString("utf8"));
  } catch {
    throw refusal(
      "Invalid seed export: expected version 1, a values map and string rules",
    );
  }
  const valuesOk =
    isPlainObject(parsed?.values) &&
    Object.values(parsed.values).every((v) =>
      ["string", "number", "boolean"].includes(typeof v),
    );
  const rulesOk =
    isPlainObject(parsed?.rules) &&
    Object.values(parsed.rules).every((v) => typeof v === "string");
  if (!isPlainObject(parsed) || parsed.version !== 1 || !valuesOk || !rulesOk)
    throw refusal(
      "Invalid seed export: expected version 1, a values map and string rules",
    );

  return { seedExport: parsed, exportDigest: sha256(bytes) };
}

async function collectRenderedFonts(context, page) {
  const session = await context.newCDPSession(page);
  try {
    await session.send("DOM.enable");
    await session.send("CSS.enable");
    const { root } = await session.send("DOM.getDocument");
    const { nodeIds } = await session.send("DOM.querySelectorAll", {
      nodeId: root.nodeId,
      selector: "*",
    });
    const families = new Set();
    for (const nodeId of nodeIds) {
      const { fonts } = await session.send("CSS.getPlatformFontsForNode", {
        nodeId,
      });
      for (const font of fonts) families.add(font.familyName);
    }

    return [...families].sort();
  } finally {
    await session.detach();
  }
}

async function checkSeedCells(page, seedExport, exportDigest) {
  const cells = await page.evaluate(() =>
    [...document.querySelectorAll("[data-seed]")].map((element) => {
      const attribute = element.getAttribute("data-seed-attr");

      return {
        key: element.getAttribute("data-seed"),
        actual:
          attribute === null
            ? (element.textContent ?? "").replace(/\s+/g, " ").trim()
            : element.getAttribute(attribute),
      };
    }),
  );
  const mismatches = cells.flatMap(({ key, actual }) => {
    const present = Object.hasOwn(seedExport.values, key);
    const expected = present ? String(seedExport.values[key]) : null;

    return present && actual === expected ? [] : [{ key, expected, actual }];
  });
  if (mismatches.length)
    throw refusal(`Seed value mismatches: ${JSON.stringify(mismatches)}`, {
      mismatches,
    });

  return { checked: cells.length, export_sha256: exportDigest };
}

function readMatchingSeedStates(recordPath, mockupDigest, exportDigest) {
  try {
    const old = JSON.parse(readFileSync(recordPath, "utf8"));
    const entriesValid =
      Array.isArray(old.states) &&
      old.states.every(
        (e) =>
          nonBlank(e?.state) &&
          Number.isSafeInteger(e.checked) &&
          e.checked > 0,
      ) &&
      new Set(old.states.map((e) => e.state)).size === old.states.length;
    const digestsMatch =
      old.version === 1 &&
      old.mockup_sha256 === mockupDigest &&
      old.export_sha256 === exportDigest;

    return digestsMatch && entriesValid ? old.states : [];
  } catch (error) {
    if (error.code && error.code !== "ENOENT") throw error;

    return [];
  }
}

function writeSeedRecord(options, mockupDigest, seed) {
  const path = options["seed-record"];
  const states = readMatchingSeedStates(path, mockupDigest, seed.export_sha256)
    .filter((entry) => entry.state !== options["seed-state"])
    .concat([{ state: options["seed-state"], checked: seed.checked }]);
  const tmp = join(dirname(path), `.seed-check-${randomUUID()}.tmp`);
  const body = JSON.stringify({
    version: 1,
    mockup_sha256: mockupDigest,
    export_sha256: seed.export_sha256,
    states,
  });
  try {
    writeFileSync(tmp, `${body}\n`, { flag: "wx" });
    renameSync(tmp, path);
  } finally {
    rmSync(tmp, { force: true });
  }
}

async function openIsolatedContext(options, profile, problems) {
  const metadata = JSON.parse(
    readFileSync(join(options.playwright, "package.json"), "utf8"),
  );
  if (metadata.version !== profile.playwright_version)
    throw refusal("Playwright version differs from pinned profile");
  const playwright = await import(
    pathToFileURL(join(options.playwright, "index.mjs")).href
  );
  const scratch = mkdtempSync(join(tmpdir(), "pair-mockup-"));
  const context = await playwright.chromium.launchPersistentContext(scratch, {
    executablePath: playwright.chromium.executablePath(),
    headless: true,
    viewport: { width: options.width, height: options.height },
    deviceScaleFactor: options.scale,
    locale: profile.locale,
    timezoneId: profile.timezone,
    colorScheme: profile.theme,
    reducedMotion: "reduce",
    serviceWorkers: "block",
  });
  if (context.browser().version() !== profile.browser_version) {
    await context.close();
    rmSync(scratch, { recursive: true, force: true });
    throw refusal("Browser version differs from pinned profile");
  }
  await context.route("**/*", (route) => {
    if (["file:", "data:"].includes(new URL(route.request().url()).protocol))
      return route.continue();
    problems.push("Blocked request: only file: and data: URLs are allowed");

    return route.abort();
  });
  await context.routeWebSocket("**/*", (route) => {
    problems.push(
      "Blocked WebSocket request: only file: and data: URLs are allowed",
    );

    return route.close();
  });

  return { scratch, context };
}

async function captureMockup(context, options, ctx) {
  const page = context.pages()[0] ?? (await context.newPage());
  page.on("pageerror", (error) =>
    ctx.problems.push(`Page error: ${error.message}`),
  );
  const url = pathToFileURL(options.file);
  if (options["state-query"]) url.search = options["state-query"];
  await page.goto(url.href);
  await page.evaluate(() => document.fonts.ready);
  for (const font of ctx.profile.fonts) {
    const ok = await page.evaluate(
      (family) => document.fonts.check(`16px "${family}"`),
      font,
    );
    if (!ok) throw refusal(`Required font unavailable: ${font}`);
  }
  const seed = ctx.seedBundle
    ? await checkSeedCells(
        page,
        ctx.seedBundle.seedExport,
        ctx.seedBundle.exportDigest,
      )
    : undefined;
  const fonts = await collectRenderedFonts(context, page);
  const bytes = await page.screenshot({
    type: "png",
    fullPage: false,
    animations: "disabled",
  });

  return { bytes, fonts, seed };
}

function finalizeRender(options, mockupBytes, rendered) {
  if (rendered.seed?.checked && options["seed-record"])
    writeSeedRecord(options, sha256(mockupBytes), rendered.seed);

  return {
    width: options.width,
    height: options.height,
    scale: options.scale,
    pixel_width: Math.round(options.width * options.scale),
    pixel_height: Math.round(options.height * options.scale),
    out: options.out,
    fonts_rendered: rendered.fonts,
    ...(rendered.seed ? { seed: rendered.seed } : {}),
  };
}

async function renderPage(options) {
  const temporary = join(
    dirname(options.out),
    `.qa-mockup-${randomUUID()}.png`,
  );
  let scratch;
  let context;
  const problems = [];
  rmSync(options.out, { force: true });
  try {
    const profile = readRecipeProfile(options);
    const mockupBytes = readFileSync(options.file);
    const seedBundle = options["seed-export"]
      ? loadSeedExport(options["seed-export"])
      : null;
    ({ scratch, context } = await openIsolatedContext(
      options,
      profile,
      problems,
    ));
    const rendered = await captureMockup(context, options, {
      profile,
      seedBundle,
      problems,
    });
    writeFileSync(temporary, rendered.bytes, { flag: "wx" });
    await context.close();
    context = undefined;
    if (problems.length) throw refusal(problems.join("; "));
    renameSync(temporary, options.out);

    return finalizeRender(options, mockupBytes, rendered);
  } catch (error) {
    rmSync(options.out, { force: true });
    throw problems.length ? refusal(problems.join("; ")) : error;
  } finally {
    try {
      await context?.close();
    } finally {
      rmSync(temporary, { force: true });
      if (scratch) rmSync(scratch, { recursive: true, force: true });
    }
  }
}

async function main(args) {
  if (args.length === 1 && ["--help", "-h"].includes(args[0])) {
    process.stdout.write(`${USAGE}\n`);

    return 0;
  }
  try {
    const options = parseArgs(args);
    const r = await renderPage(options);
    const out = options.json
      ? JSON.stringify(r)
      : `Rendered ${r.out} (${r.pixel_width}x${r.pixel_height}); fonts: ${r.fonts_rendered.join(", ")}`;
    process.stdout.write(`${out}\n`);

    return 0;
  } catch (error) {
    if (error.mismatches && args.includes("--json"))
      process.stdout.write(
        `${JSON.stringify({ mismatches: error.mismatches })}\n`,
      );
    process.stderr.write(`qa-mockup: ${error.message}\n`);

    return error.refusal ? 1 : 2;
  }
}

process.exitCode = await main(process.argv.slice(2));
