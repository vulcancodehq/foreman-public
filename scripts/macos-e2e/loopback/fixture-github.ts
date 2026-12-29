import { FakeGithub, type FakeGithubOptions } from "./fake-github.ts";
import {
  CONTROL_ISSUE,
  FIXTURE_LABELS,
  REQUIRED_CHECKS,
} from "./fixture-repository.ts";
import { MAINTAINER } from "./identities.ts";

/**
 * Starts the fake GitHub with the state that the fixture's contract refers to. Its webhooks stay
 * paused until the caller resumes them, because no `foremand` listens for them yet.
 */
export async function startFixtureGithub(
  options: Omit<FakeGithubOptions, "requiredChecks">,
): Promise<FakeGithub> {
  const github = await FakeGithub.start({
    ...options,
    requiredChecks: REQUIRED_CHECKS,
    labels: FIXTURE_LABELS,
    pinnedIssues: [CONTROL_ISSUE],
  });
  github.pauseWebhooks();
  const { number } = github.product.issues.create(
    {
      title: "Control the synthetic fixture",
      body: "Foreman's control issue.",
      labels: [],
      milestone: null,
      type: "Task",
    },
    MAINTAINER,
  );
  if (number !== CONTROL_ISSUE)
    throw new Error("The control issue must be the first issue");

  return github;
}
