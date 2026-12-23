export const SYSTEM_PATH =
  "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin";

type Environment = Readonly<Record<string, string | undefined>>;

const INHERITED = ["USER", "LOGNAME", "TMPDIR"] as const;
const CREDENTIAL_RE =
  /TOKEN|SECRET|PASSWORD|CREDENTIAL|PRIVATE_KEY|API_KEY|ASKPASS|SSH_AUTH_SOCK/i;

/** Builds the environment of the offline phase from an allowlist, so unknown variables are dropped. */
export function offlineEnvironment(
  source: Environment,
  home: string,
): Record<string, string> {
  const inherited = INHERITED.flatMap((key) => {
    const value = source[key];

    return value === undefined ? [] : [[key, value] as const];
  });

  return {
    ...Object.fromEntries(inherited),
    HOME: home,
    PATH: SYSTEM_PATH,
    LC_ALL: "en_US.UTF-8",
    GIT_CONFIG_NOSYSTEM: "1",
    GIT_CONFIG_GLOBAL: "/dev/null",
    GIT_TERMINAL_PROMPT: "0",
    GH_PROMPT_DISABLED: "1",
  };
}

export function withoutCredentials(source: Environment): NodeJS.ProcessEnv {
  return Object.fromEntries(
    Object.entries(source).filter(([key]) => !CREDENTIAL_RE.test(key)),
  );
}

/** Replaces this process's environment, which every later child process inherits. */
export function enterOfflineEnvironment(home: string): void {
  const replacement = offlineEnvironment(process.env, home);
  for (const key of Object.keys(process.env))
    Reflect.deleteProperty(process.env, key);
  Object.assign(process.env, replacement);
}
