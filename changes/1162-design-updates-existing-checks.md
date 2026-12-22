# feat(design): let design lanes update existing Visual QA checks

## What changed

Design issues include existing scenario declarations for policy recipes in their lane touches. Design lanes update selectors that their markup would break to match both current and designed markup, and re-pin affected declarations in the acceptance-only PR.

The design note names changed checks and re-pinned declarations and tells the implementing lane to leave acceptance inputs unedited.

Already self-pinned declarations reorder existing recipe keys so their pin advances with the design merge, without changing their parsed values.

## Why

Implementation PRs cannot mix application code with acceptance inputs. Updating checks and pins with the design keeps current screens certifiable and avoids a separate acceptance repair issue before implementation.
