# Draft the refinement

- Brief at `{{brief_path}}`
- Draft to write at `{{draft}}`
- Checkout at `{{checkout}}`
- Default-branch commit `{{main}}`

Follow the brief and read Git at the named commit. Write only the draft file. If one is already there, an earlier attempt left it: reuse what still holds, but rewrite it for this brief.

Before you finish, run this offline check and fix what it finds:

```sh
foreman refine validate-draft --brief "{{context_path}}" --draft "{{draft}}" --checkout "{{checkout}}"
```

Leave a finding that needs an answer, authority or a design issue, and report it. Run no other Foreman command. Only the coordinator fetches Git refs or writes to GitHub.

Reply in at most ten lines with the draft path, the refinement path and a short summary. Include open questions and redesign proposals verbatim after those lines.
