# feat(pair): write failing tests first for features and review added tests

## What changed

Feature evidence plans require a test-only red commit before implementation and record failing and passing evidence in the PR. Pair reviews judge issue acceptance by behaviour and report proven repeated or instruction-breaking added tests as low, nonblocking findings. Both host READMEs describe the rules.

## Why

Feature tests need evidence that they detect the missing behaviour. Review should protect useful coverage without enforcing issue-named test layouts or adding repeated cases.
