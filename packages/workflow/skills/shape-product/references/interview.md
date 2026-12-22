# Interview guide

Read before planning each question round. Begin with a freeform dump and any supplied artifacts. Reflect the understood product, preserving the founder's original proposition and naming alternatives separately. Identify known facts, hypotheses, settled decisions, and gaps. An assessment report may supply evidence with stated limits; its score does not control whether shaping proceeds.

Map each consequential decision to its prerequisites, roughly in coverage-row order. Ask only questions whose prerequisites are settled. Do not ask a downstream question based on an assumed answer. Use two to four related questions per round by default; a founder's cadence preference may change the size of one round, including one larger round when explicitly requested, but never permits several rounds without a response between them. For each question, say why it matters now, whether the choice is consequential, give useful options and trade-offs, make a recommendation with its basis when useful, and allow a freeform answer.

A round consists of related questions recorded as `Q-` rows, ending the agent's turn, receiving the founder's response, updating the specification and adding one `Change history` line for the session, and only then planning the next round. Record the asked questions before ending the turn. After presenting them, do not present another round or do work that assumes an answer: do not move to another stage, draft a plan or manifest, or accept a UX artifact. Advance agreement to continue later does not replace the response to this round.

Use answers to settle prerequisites. If the founder says “I don't know” or explicitly defers, keep the `Q-` row open and note the unknown; propose research or an investigation where allowed, without adopting the recommendation as a decision. A question left unanswered in a responded round also stays open; silence is not acceptance. Do not ask downstream questions that depend on an unknown. Choose the next round from the updated specification, not from an earlier question plan.

Research what is discoverable in supplied files, code, documents, or available web sources first. Record source, date where relevant, and limits. If research cannot be done, mark `research needed` and the missing capability in an open question; do not fabricate a fact. Ask the founder for preferences and private knowledge, rather than making them retrieve facts the agent can find.

Challenge the proposal with specific counterexamples: a failed flow and recovery, goals that conflict, a market claim lacking support, and the simplest competing solution. Recommend an investigation when conversation cannot resolve an unknown. A topic's presence in this table prompts consideration, not a required feature.

| Topic                      | Adaptive prompts                                                                                                       |
| -------------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| Purpose and audience       | User, payer, problem, alternatives, differentiation, expected outcome, evidence and limits.                            |
| Scope and economics        | First release, exclusions, later ideas, budget, monetization, operating burden, continued-investment signal.           |
| Experience                 | Acquisition entry, onboarding, core journey, navigation, content, visual direction, accessibility, empty/error states. |
| Behavior and domain        | Terms, entities, rules, state transitions, permissions, ownership, examples, failure and recovery.                     |
| Data and integrations      | Sources, contracts, retention, deletion, export, migration, offline/sync, external failure, credentials.               |
| Quality and operations     | Performance, reliability, abuse, privacy/security, observability, support, cost, backup and recovery.                  |
| Delivery and learning      | CI, environments, rollout/rollback, human launch work, analytics, experiments, post-launch checks.                     |
| Platform-specific concerns | Mobile permissions, purchases, lifecycle, devices/stores; web discovery, browsers, deployment; tenancy/admin.          |

Consequential choices include product choices and engineering choices with material effects on behavior, cost, privacy, or reversibility. Ask the founder and preserve an unresolved `Q-` row with affected requirements. Routine choices can be made within the recorded founder delegation bounds; record those that matter downstream with `agent (within D-xxx)`. Do not repeatedly reconfirm delegated details. No interview answer authorizes external publication, launch, spending, deployment, or outreach.
