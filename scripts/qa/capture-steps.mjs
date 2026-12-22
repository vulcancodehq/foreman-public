export class ShimError extends Error {
  constructor(code, message) {
    super(message);
    this.code = code;
  }
}

function parseUrl(raw, base) {
  try {
    return new URL(String(raw), base);
  } catch {
    throw new ShimError("invalid_param", `invalid url: ${raw}`);
  }
}

function isAllowedUrl(url, origin) {
  if (url.startsWith("data:")) return true;
  try {
    const u = new URL(url);
    if (u.protocol === "blob:") return u.origin === origin;
    if (u.protocol !== "http:" && u.protocol !== "https:") return false;

    return u.origin === origin;
  } catch {
    return false;
  }
}

function resolveSameOrigin(target, origin) {
  if (typeof target !== "string" || !target || target !== target.trim())
    throw new ShimError("cross_origin", "invalid url");
  if (target.startsWith("//") || target.includes("\\"))
    throw new ShimError("cross_origin", "invalid url");
  const u = parseUrl(target, origin);
  if (u.origin !== origin)
    throw new ShimError("cross_origin", `${u.origin} !== ${origin}`);

  return u.href;
}

const globTokens = new Map([
  ["**/", "(?:.*/)?"],
  ["**", ".*"],
  ["*", "[^/]*"],
]);

function regexPart(token) {
  if (token.startsWith("{") && token.endsWith("}")) {
    return `(?:${token.slice(1, -1).split(",").map(RegExp.escape).join("|")})`;
  }

  return globTokens.get(token) ?? RegExp.escape(token);
}

function routeMatcher(pattern) {
  const path =
    pattern.startsWith("**/") && !/[*{}]/.test(pattern.slice(3))
      ? pattern.slice(2)
      : pattern;
  const pathOnly = path.startsWith("/") && !path.includes("?");
  if (!/[*{}]/.test(path) && pathOnly) {
    return (url) =>
      url.pathname === path ||
      (path.endsWith("/") && url.pathname.startsWith(path));
  }
  const match = new RegExp(
    `^${path
      .split(/(\*\*\/|\*\*|\*|\{[^{}]*\})/)
      .map(regexPart)
      .join("")}$`,
  );
  if (pathOnly) return (url) => match.test(url.pathname);
  if (path.startsWith("/"))
    return (url) => match.test(url.pathname + url.search);

  return (url) => match.test(url.href);
}

async function forward(route, url, appOrigin) {
  if (!url.startsWith("http:") && !url.startsWith("https:"))
    return route.continue();
  const response = await route.fetch({ maxRedirects: 0 });
  const loc = response.headers().location;
  if (
    response.status() >= 300 &&
    response.status() < 400 &&
    loc &&
    !isAllowedUrl(new URL(loc, url).href, appOrigin)
  ) {
    return route.abort("blockedbyclient");
  }

  return route.fulfill({ response });
}

async function serveRoute(route, rule, origin) {
  rule.matched++;
  if (rule.held) {
    if (!(await rule.held.promise)) return route.abort("aborted");
    if (rule.body == null) return forward(route, route.request().url(), origin);
  }
  if (rule.abort) return route.abort("failed");

  return route.fulfill({
    status: rule.status,
    contentType: rule.content_type || "application/json",
    body: rule.body || "",
  });
}

export async function interceptRoute(route, origin, rules) {
  const url = route.request().url();
  try {
    if (!isAllowedUrl(url, origin)) {
      await route.abort("blockedbyclient");

      return;
    }
    const parsed = new URL(url);
    const rule = [...rules.values()].findLast((rule) => rule.matches(parsed));
    await (rule
      ? serveRoute(route, rule, origin)
      : forward(route, url, origin));
  } catch {
    await route.abort("failed").catch(() => {});
  }
}

export async function closeTab(tab) {
  for (const rule of tab.routes.values()) rule.held?.resolve(false);
  tab.routes.clear();
  await tab.context.close().catch(() => {});
}

function moveScroll({ selector, x, y, block, intoView, viewport }) {
  const target = selector
    ? document.querySelector(selector)
    : document.scrollingElement;
  if (!target) throw new Error("Scroll target is unavailable");
  const prior = {
    x: target.scrollLeft,
    y: target.scrollTop,
    viewport: [window.scrollX, window.scrollY],
  };
  if (intoView) {
    target.scrollIntoView({ block: "nearest", behavior: "instant" });
  } else {
    const end = target.scrollHeight - target.clientHeight;
    const positions = new Map([
      ["start", 0],
      ["center", end / 2],
      ["end", end],
    ]);
    target.scrollTo({
      left: x ?? prior.x,
      top: y ?? positions.get(block) ?? prior.y,
      behavior: "instant",
    });
  }
  if (viewport) window.scrollTo(...viewport);

  return prior;
}

async function scrollPage(tab, { selector, x, y, block, restore }) {
  const intoView =
    selector && x == null && y == null && (!block || block === "nearest");
  const previous = await tab.page.evaluate(moveScroll, {
    selector,
    x,
    y,
    block,
    intoView,
  });
  if (restore)
    tab.restoreScroll = () =>
      tab.page.evaluate(moveScroll, { selector, ...previous });

  return {};
}

async function measureFonts(page, selector) {
  await page.evaluate(() => document.fonts.ready);
  const session = await page.context().newCDPSession(page);
  try {
    await session.send("DOM.enable");
    await session.send("CSS.enable");
    const { root } = await session.send("DOM.getDocument");
    const { nodeIds } = await session.send("DOM.querySelectorAll", {
      nodeId: root.nodeId,
      selector,
    });
    if (nodeIds.length > 64)
      throw new Error("Font measurement matches more than 64 elements");
    const used = new Map();
    for (const nodeId of nodeIds) {
      const { fonts } = await session.send("CSS.getPlatformFontsForNode", {
        nodeId,
      });
      for (const { familyName, isCustomFont } of fonts) {
        used.set(JSON.stringify([familyName, isCustomFont]), {
          family: familyName,
          web_font: isCustomFont,
        });
      }
    }
    if (!used.size) throw new Error("Measurement target is unavailable");

    return [...used.values()].sort(
      (a, b) => a.family.localeCompare(b.family) || a.web_font - b.web_font,
    );
  } finally {
    await session.detach();
  }
}

async function measurement(page, { selector, property, expression }) {
  if (!selector || !property) {
    if (!expression)
      throw new ShimError("invalid_param", "measurement target required");

    return (await page.evaluate(String(expression))) ?? null;
  }
  const locator = page.locator(String(selector));
  if (property === "count") return locator.count();
  if (property === "texts") {
    return locator.evaluateAll((elements) => {
      if (elements.length > 64)
        throw new Error("Text measurement matches more than 64 elements");

      return elements.map((element) => element.innerText);
    });
  }
  if (property === "fonts") return measureFonts(page, selector);

  return locator.first().evaluate((element, property) => {
    if (["x", "y", "width", "height"].includes(property)) {
      return element.getBoundingClientRect()[property];
    }
    if (property === "text") return element.innerText;
    if (["textContent", "scrollWidth", "scrollHeight"].includes(property))
      return element[property];

    return getComputedStyle(element).getPropertyValue(property);
  }, property);
}

export const STEPS = {
  route: async ({ routes }, step) => {
    const pattern = String(step.url_pattern || "");
    if (!pattern) throw new ShimError("invalid_param", "url_pattern required");
    const matches = routeMatcher(pattern);
    routes.get(pattern)?.held?.resolve(false);
    routes.delete(pattern);
    routes.set(pattern, {
      ...step,
      matches,
      matched: 0,
      held: step.hold ? Promise.withResolvers() : null,
    });

    return {};
  },
  release: async ({ routes }, step) => {
    const rule = routes.get(step.url_pattern);
    routes.delete(step.url_pattern);
    rule?.held?.resolve(true);
    if (rule?.held && rule.matched === 0)
      throw new ShimError(
        "unmatched_route",
        `Route ${step.url_pattern} matched no request`,
      );

    return {};
  },
  wait: async ({ page }, s) => {
    const timeout = Number(s.timeout_ms || 15_000);
    if (s.selector)
      await page.waitForSelector(String(s.selector), {
        state: s.state || "visible",
        timeout,
      });
    else await page.waitForLoadState(s.state || "networkidle", { timeout });

    return {};
  },
  hover: async ({ page }, s) => (await page.hover(String(s.selector)), {}),
  focus: async ({ page }, s) => (await page.focus(String(s.selector)), {}),
  click: async ({ page }, s) => (
    await page.locator(String(s.selector)).click(),
    {}
  ),
  scroll: scrollPage,
  press: async ({ page }, s) => (
    s.selector
      ? await page.press(String(s.selector), String(s.key))
      : await page.keyboard.press(String(s.key)),
    {}
  ),
  navigate: async ({ page, appOrigin, routes }, s) => {
    const hasHeldRoutes = [...routes.values()].some((rule) => rule.held);
    await page.goto(resolveSameOrigin(s.url, appOrigin), {
      waitUntil: hasHeldRoutes ? "domcontentloaded" : "load",
    });
    if (!isAllowedUrl(page.url(), appOrigin))
      throw new ShimError("cross_origin", `redirected to ${page.url()}`);

    return {};
  },
  screenshot: async (tab, s) => {
    const { page, restoreScroll } = tab;
    tab.restoreScroll = null;
    try {
      await page.evaluate(() => document.fonts.ready);
      const buf = s.selector
        ? await page
            .locator(String(s.selector))
            .screenshot({ animations: "disabled" })
        : await page.screenshot({
            fullPage: Boolean(s.full_page),
            animations: "disabled",
          });

      return { screenshot_png_b64: buf.toString("base64") };
    } finally {
      if (restoreScroll) await restoreScroll();
    }
  },
  measurement: async ({ page }, s) => {
    const value = await measurement(page, s);

    return {
      measurement: s.name
        ? { name: s.name, property: s.property, value }
        : value,
    };
  },
};
