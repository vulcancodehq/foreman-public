---
name: develop-product
description: Guide a founder from a rough product idea through shaping, release planning, reviewed backlog preview, and separately authorized publication; resume or enter any stage directly.
metadata:
  author: vulcancodehq
  status: draft
---

# Develop a product

Guide the founder through Shape → Plan → Preview and semantic review → Apply → Verify → Release, or enter a requested stage directly. Preview is the guided path's default endpoint. This package contains the complete stage methods and publisher helper; never require installation of another skill or access to this package's source repository.

Read [guided flow](references/guided-flow.md) on every entry, on resume, and before moving to another stage. It defines discovery, prerequisites, progress reporting, and authorization at each boundary. Use the founder's named planning home, specification, plan, manifest, reviewed report, and receipt as evidence; do not create a separate progress file.

When entering a stage, read its embedded instructions: [Shape](stages/shape-product/STAGE.md), [Plan](stages/plan-release/STAGE.md), or [Preview, Apply, Verify and Release](stages/publish-backlog/STAGE.md). Follow the embedded stage's reading conditions for references and assets. Relative paths in an embedded `STAGE.md` resolve against that stage's own folder. For example, run the publisher with `node <absolute path to this package>/stages/publish-backlog/scripts/publish-backlog.mjs ...` from any working directory. Node 22 or newer and the capabilities named in that stage are needed for publication; explain the limit when a capability is missing.

All embedded stage rules for capability gaps, uncertainty, changed answers, semantic review, and authorization remain in force unchanged. The guide does not authorize tracker writes, launch, spending, outreach, `foreman init`, starting a coordinator, or marking lanes ready. Preserve founder decisions and stop at unresolved consequential choices instead of inventing answers.
