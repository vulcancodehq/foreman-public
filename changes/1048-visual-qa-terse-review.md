# feat(pair): make the Visual QA review terse, as in the approved review design

## What changed

The published Visual QA review now leads with a plain summary line and one status
row per screen, and gives a section only to screens with validated findings or an
undecided criterion. A section holds the approved-design and PR image pair and one
numbered line per finding; unverified findings appear only as a per-screen count.
Notes, coverage reasoning, limitations, decision requests and full finding text
stay in the private report and the markers. The folded block keeps report and
video links, commit, scenario names, reference identities, reviewer model and
effort, captures of passed screens once, and the hidden markers. The review's
severity set is closed to `major` and `minor`; publication maps older or unknown
stored labels, and read-back still accepts them.

## Why

The review design asked for a terse, image-led review, but reasons, notes and
decision requests had returned to the body. A review had grown to about 53,000
characters and 39 images, with validated findings buried among unverified notes.
The private report and markers already carry the long version.

## Decisions

Stored results keep accepting any non-empty severity label so existing reports
still validate; only publication folds them into the closed set. Unknown labels
map to `major` so a label is never shown as a lesser severity. Rows and sections are per
screen (`screenVerdicts`), not per round, and a row carries no run or review id.
