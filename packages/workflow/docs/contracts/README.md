# V0 product and publication contracts

These draft contracts describe the handoff between product shaping,
release planning, and backlog publication. Read the
[product specification](product-specification.md) when recording or changing
product intent; read the [manifest](backlog-manifest-v2.md) when proposing a batch;
read [publication](publication-v1.md) before implementing preview, apply, recovery,
or release. The [synthetic examples](examples/README.md) show the intended
interpretation and manual traces.

The contracts are repository-level design inputs. Each future installable skill
must copy the instructions it needs into its own portable package. The
specification and publication contracts are version-1 drafts for the first pilot.
The [publication helper](../../skills/publish-backlog/SKILL.md)
validates manifest intent and tracker fixtures; its Node tests run with
`npm run check`. Live preview and held batch creation are implemented; native
native relation verification and explicit release are implemented as a draft.

The [backlog manifest](backlog-manifest-v2.md) is version 2, the only version
publication accepts. It defines identified questions, delegation intent and the
migration of legacy specifications and trackers.
