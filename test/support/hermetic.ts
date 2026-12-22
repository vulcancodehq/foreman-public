import {
  accessSync,
  constants,
  mkdtempSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, dirname, join, resolve } from "node:path";

const git = (process.env.PATH ?? "")
  .split(delimiter)
  .map((dir) => resolve(dir, "git"))
  .find((path) => {
    try {
      accessSync(path, constants.X_OK);

      return true;
    } catch {
      return false;
    }
  });
if (!git) throw new Error("Tests require git on the initial PATH");
const home = realpathSync(mkdtempSync(join(tmpdir(), "foreman-test-home-")));
const path = [
  dirname(process.execPath),
  dirname(realpathSync(git)),
  "/usr/bin",
  "/bin",
  "/usr/sbin",
  "/sbin",
].join(delimiter);
Object.assign(process.env, {
  HOME: home,
  XDG_CONFIG_HOME: join(home, ".config"),
  XDG_STATE_HOME: join(home, ".state"),
  XDG_CACHE_HOME: join(home, ".cache"),
  XDG_DATA_HOME: join(home, ".local", "share"),
  GIT_CONFIG_GLOBAL: join(home, ".gitconfig"),
  GIT_CONFIG_NOSYSTEM: "1",
  GH_CONFIG_DIR: join(home, ".config", "gh"),
  PATH: path,
  ZDOTDIR: home,
  BASH_ENV: join(home, "shell-env"),
  ENV: join(home, "shell-env"),
});
for (const key of [
  "GIT_DIR",
  "GIT_WORK_TREE",
  "GIT_INDEX_FILE",
  "GIT_CONFIG_COUNT",
  "GIT_CONFIG_PARAMETERS",
  "GH_TOKEN",
  "GITHUB_TOKEN",
  "GH_ENTERPRISE_TOKEN",
  "GH_HOST",
  "ANTHROPIC_BASE_URL",
  "ANTHROPIC_AUTH_TOKEN",
  "ANTHROPIC_MODEL",
  "ANTHROPIC_DEFAULT_OPUS_MODEL",
  "ANTHROPIC_DEFAULT_SONNET_MODEL",
  "ANTHROPIC_DEFAULT_HAIKU_MODEL",
  "ANTHROPIC_DEFAULT_FABLE_MODEL",
  "CLAUDE_CODE_SUBAGENT_MODEL",
  "ENABLE_TOOL_SEARCH",
  "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
  "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
  "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
  "OPENROUTER_API_KEY",
])
  delete process.env[key];
for (const key of Object.keys(process.env))
  if (/^GIT_CONFIG_(KEY|VALUE)_\d+$/.test(key)) delete process.env[key];
writeFileSync(
  join(home, ".gitconfig"),
  "[user]\n name = Synthetic Test\n email = test@example.com\n[commit]\n gpgsign = false\n[tag]\n gpgsign = false\n[init]\n defaultBranch = main\n",
);
const startup = `export PATH='${path.replaceAll("'", "'\\''")}'\n`;
for (const file of [
  ".profile",
  ".bash_profile",
  ".zprofile",
  ".zshenv",
  "shell-env",
])
  writeFileSync(join(home, file), startup);
process.on("exit", () => rmSync(home, { recursive: true, force: true }));
