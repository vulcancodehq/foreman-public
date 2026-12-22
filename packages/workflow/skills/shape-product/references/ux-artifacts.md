# Selective UX artifacts

Read before proposing, creating, accepting, or walking through a wireframe or
prototype, when the founder supplies a design, or when an accepted answer,
acceptance with changes, or later correction alters behavior depicted in an
existing `ux/` artifact. The aim is to answer one
consequential UX question with the simplest useful visual or interactive artifact.
Do not make an artifact to fill a template.

## Choose the evidence needed

Name the exact uncertainty and affected requirements in a `Q-` row **before**
building. Recommend an artifact within the normal question round. Creating a
local file in the founder's planning home is a routine edit; it needs no separate
approval and authorizes no spend, deployment, or outreach.

| Question concerns                                            | Use                    |
| ------------------------------------------------------------ | ---------------------- |
| Layout, content hierarchy, density, or navigation structure  | A simple wireframe.    |
| Sequence, state transitions, feedback, or error and recovery | A clickable prototype. |

Skip an artifact when the question is not consequential; conversation, research,
or convention can settle it; a founder-supplied design already answers it; or the
concern is non-UI or backend-only. State the reason in Experience coverage or
Change history. A founder-supplied design is sourced evidence of intent, not
validated behavior. Use it instead of recreating it; make a new artifact only
for a consequential gap it leaves open. If the design cannot be read, name the
missing capability and ask for a readable export or description. Do not infer
what an inaccessible image or paid-account document contains.

## Make and walk through

Put product-specific artifacts in `ux/` beside `specification.md`, named for the
question: `ux/Q-00N-<slug>.html`, `.svg`, or `.md`. Use a low-fidelity HTML or SVG
wireframe, or text/ASCII when rendering is unavailable. For a clickable prototype,
use one self-contained HTML file with inline CSS and JavaScript. It must load no
network resources or CDNs and contain no credentials, analytics, or real personal
data. Use semantic, keyboard-operable markup; this is not an accessibility audit.
Show this visible banner in every prototype: **Prototype — simulated data, not a
product or production code**. Expose the states directly, for example through a
visible state switcher, rather than relying on fake backend logic.

Walk through the normal path and each relevant empty, failure, and recovery state
with the founder. If rendering or browser interaction is unavailable, write the
artifact and walk through its states in text; record `not rendered/not clicked`
as an evidence limit. Do not claim visual or interaction verification you could
not perform. Capture the artifact path, question, states, participants, observed
result, and limits in Evidence and assumptions, tagged `hypothesis` or
`assumption`. A scripted walkthrough or founder agreement is not customer
validation. Founder agreement becomes a `D-` decision. Put each established
behavior into a `REQ-` outcome or a behavior example citing its `REQ-` ID;
release planning relies on that specification, not the prototype code. Prototype
code is not presumed production-ready or an implementation input.

## Keep artifacts current

After an acceptance with changes or a later answer or correction, compare each
affected `ux/` artifact's visible states and text with accepted `D-` decisions,
active `REQ-` outcomes and behavior examples. Act when the artifact contradicts
accepted behavior, omits accepted visible behavior, or depicts an open `Q-`
choice as settled. Preserve the old artifact as a superseded hypothesis; do not
let it stand as the current discussion aid without a status note or revision.

An artifact is frozen once walked through or cited by evidence or a decision.
Never edit that file's bytes again. Its relative path identifies its exact
version; no digest is required. If it remains a discussion aid or will be
reviewed or reused, make a linked revision in a new file named
`ux/Q-00N-<slug>-r2.<ext>`, then `-r3`, and so on; the unsuffixed file counts as
the first revision. Keep the same self-contained format, no-network rule and
visible prototype banner. Show a visible revision notice naming the prior
file's path and its status as a superseded hypothesis, the `D-` and `REQ-` IDs
the revision reflects, and the `Q-` IDs left open. Depict an open choice as
explicitly undecided with its `Q-` ID, never as a selected outcome. If no
further use is expected, the specification may instead mark the original a
superseded hypothesis that must not be reused without a linked revision. In
either case, leave the original file byte-identical.

Use the specification's existing sections. Add a supersession note to the
original Evidence and assumptions item, naming the replacement path or
“superseded hypothesis” and the causing `D-` ID; retain its observed result.
Give a revision its own `hypothesis` or `assumption` evidence item with the exact
path, the prior version's observed parts that remain useful, the parts not
accepted with `D-` and `Q-` IDs, the states walked through, participants and
limits. Name the current revision in the `Q-` row and both paths in a dated
Change history line. Add no new section or evidence tag: “superseded” is a
status note. Walk through changed states with the founder; if rendering is
unavailable, do so in text and record `not rendered/not clicked`. A revision
that only depicts settled decisions needs no new `D-` row. Any new choice does,
and a revision never settles an open question.
