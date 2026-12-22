# fix(refine): refuse HTML-escaped drafts in refine --apply

## What changed

Refuse drafts containing `&lt;`, `&gt;`, or `&amp;` outside code, including during dry runs. Tell the coordinator to unescape drafter output before applying it.

## Why

Escaped placeholders copied from a drafter could otherwise be written verbatim into an issue body.
