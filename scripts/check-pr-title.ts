const title = process.env.PR_TITLE ?? "";
if (
  !/^(feat|fix|docs|test|ci|chore|refactor|perf|build)(\([^)\r\n]+\))?!?: [^\r\n]+$/.test(
    title,
  )
) {
  console.error(
    "PR title must be a Conventional Commit header, such as feat(run): add a feature or feat(run)!: break an API.",
  );
  process.exitCode = 1;
}
