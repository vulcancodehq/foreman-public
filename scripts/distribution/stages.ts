import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  realpathSync,
  statSync,
} from "node:fs";
import { dirname, isAbsolute, join, relative, resolve, sep } from "node:path";

/** Stage skills that the guided `develop-product` skill carries under `stages/`. */
const stages = ["shape-product", "plan-release", "publish-backlog"];

function inside(parent: string, target: string) {
  const path = relative(parent, target);

  return (
    path === "" ||
    (path !== ".." && !path.startsWith(`..${sep}`) && !isAbsolute(path))
  );
}

function files(directory: string, prefix = ""): string[] {
  return readdirSync(join(directory, prefix), { withFileTypes: true })
    .flatMap((entry) => {
      const name = join(prefix, entry.name);
      const location = join(directory, name);
      if (entry.isSymbolicLink())
        throw new Error(`Symlink is not allowed: ${location}`);
      if (entry.isDirectory()) return files(directory, name);
      if (!entry.isFile()) throw new Error(`Unsupported entry: ${location}`);

      return [name];
    })
    .sort();
}

function dynamicImportViolations(name: string, source: string): string[] {
  return [...source.matchAll(/\bimport\s*\(\s*([^)]*)\)/g)]
    .filter(([, argument = ""]) => !/^(["'`])[^"'`$]+\1\s*$/.test(argument))
    .map(() => `${name}: dynamic import must use a literal package path`);
}

function specifierViolation(
  packageRoot: string,
  file: string,
  specifier: string,
): string | undefined {
  if (!specifier.startsWith("./") && !specifier.startsWith("../"))
    return `external package import ${specifier}`;
  const target = resolve(dirname(file), specifier);
  if (!inside(packageRoot, target))
    return `import leaves develop-product: ${specifier}`;
  if (!existsSync(target)) return `missing import target ${specifier}`;
  if (!inside(packageRoot, realpathSync(target)))
    return `import resolves outside develop-product: ${specifier}`;

  return undefined;
}

function importViolations(packageRoot: string): string[] {
  const violations: string[] = [];
  for (const name of files(packageRoot).filter((path) =>
    path.endsWith(".mjs"),
  )) {
    const file = join(packageRoot, name);
    const source = readFileSync(file, "utf8");
    violations.push(...dynamicImportViolations(name, source));
    for (const match of source.matchAll(
      /\b(?:import|export)\s+[^;]*?\bfrom\s*(["'`])([^"'`]+)\1|\bimport\s*(?:\(\s*)?(["'`])([^"'`]+)\3/g,
    )) {
      const specifier = match[2] ?? match[4] ?? "";
      if (specifier.startsWith("node:")) continue;
      const violation = specifierViolation(packageRoot, file, specifier);
      if (violation) violations.push(`${name}: ${violation}`);
    }
  }

  return violations;
}

/**
 * Copies each stage skill in `skillsRoot` to
 * `develop-product/stages/<stage>`, renaming `SKILL.md` to `STAGE.md` and
 * keeping every other file and its mode, then requires every `.mjs` module in
 * `develop-product` to import only `node:` modules or files inside it.
 */
export function embedStages(skillsRoot: string): void {
  const packageRoot = realpathSync(join(skillsRoot, "develop-product"));
  const stagesRoot = join(packageRoot, "stages");
  if (existsSync(stagesRoot))
    throw new Error(`Embedded stages already exist: ${stagesRoot}`);
  for (const stage of stages) {
    const canonical = join(skillsRoot, stage);
    for (const name of files(canonical)) {
      const destination = join(
        stagesRoot,
        stage,
        name === "SKILL.md" ? "STAGE.md" : name,
      );
      mkdirSync(dirname(destination), { recursive: true });
      copyFileSync(join(canonical, name), destination);
      chmodSync(destination, statSync(join(canonical, name)).mode & 0o777);
    }
  }
  const violations = importViolations(packageRoot);
  if (violations.length) throw new Error(violations.join("\n"));
}
