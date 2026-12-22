### Founder pause or continue

**Founder pause or continue.** "Pause #N" uses `foreman stop <repo> <issue> --json`. "Continue #N" resumes the lane with `foreman resume <repo> <issue> --reason manual --json`. Record no issue Decision for a founder pause or continue.

The founder pauses a goal by adding `foreman: paused` to its parent issue and resumes it by removing the label. `plan` excludes descendants from `batch` and `refinable`; `handover` shows `goal_pauses`. When asked in session, name the parent issue for the founder to label.
