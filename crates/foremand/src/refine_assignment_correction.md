# Correct the refinement draft

- Brief at `{{brief_path}}`
- Draft to correct at `{{draft}}`
- Checkout at `{{checkout}}`
- Default-branch commit `{{main}}`

Follow the disputed points with their evidence, the preview findings and the coordinator's rulings. A proposed ruling applies unless the coordinator replaces it, but a scope change, authority requirement or founder question needs the coordinator's explicit ruling. Read Git at the named commit. Write only the draft file and edit only the requested parts. Remove resolved questions and preserve the rest, including `Design needed:`. Only the coordinator fetches Git refs or writes to GitHub.

Before you finish, run this offline check and fix what it finds. Report a finding that needs an answer, authority or a design issue. Run no other Foreman command:

```sh
foreman refine validate-draft --brief "{{context_path}}" --draft "{{draft}}" --checkout "{{checkout}}"
```

Summarize the changes in at most ten lines. Include remaining open questions and redesign proposals verbatim after those lines.
