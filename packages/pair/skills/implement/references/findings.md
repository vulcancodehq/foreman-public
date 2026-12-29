# Lane result

When `$FOREMAN_RESULT` is set, write one JSON object to that path before exiting. Only `outcome` is required, and only these values are valid:

```json
{
  "outcome": "merged|hand_back|ask_user|not_actionable|failed",
  "cause": "base_failure|lane_load|missing_environment|spec_gap|review_finding|founder_step|host_failure|other",
  "pr": 123,
  "rounds": 2,
  "followups": [456],
  "notes": "text",
  "questions": [
    {
      "owner": "coordinator|founder|investigation",
      "question": "text",
      "options": ["first", "second"],
      "recommendation": "text"
    }
  ],
  "findings": ["text"]
}
```

Omit fields that do not apply, and `cause` when merged. `followups` holds issue numbers. The limits for `questions` and `findings` are below. Never report a park as an outcome: Foreman records it.

# Non-blocking findings

When `$FOREMAN_RESULT` is set, report non-blocking out-of-scope observations in that file's `findings` array instead of filing issues. The optional array holds at most 20 trimmed, non-empty strings of at most 500 characters each. The result field is the reporting channel; Pair review checks the lane's filing decision. Foreman stores these findings in its local ledger and handover for founder selection. Only blocking regressions or founder-requested issues are filed under Foreman's rule; existing result `followups` remains available for permitted blocking issues the lane filed.

Otherwise, follow the consumer repository's own follow-up and filing rules. Report observations in the PR body or final response when no lane result file exists. Standalone Pair does not assume a Foreman ledger or handover.

When `$FOREMAN_RESULT` is set and a question needs coordinator or founder input, include it in that result's optional `questions` array, with outcome `ask_user` or the applicable hand-back outcome. Do not edit the issue body or apply `needs: decision` from the lane. Each entry is `{owner: "coordinator"|"founder"|"investigation", question, options, recommendation}`; use `investigation` for an experiment. At most 3 entries; question and recommendation are trimmed non-empty strings of at most 1000 characters, and options holds 2 to 6 trimmed non-empty strings of at most 300 characters. For example:

```json
{
  "outcome": "ask_user",
  "questions": [
    {
      "owner": "coordinator",
      "question": "Which storage should the adapter use?",
      "options": ["Local files", "Object storage"],
      "recommendation": "Local files"
    }
  ]
}
```

Foreman validates and persists these requests; reconcile returns the append-only issue-write command and section text for the coordinator to dry run and execute through existing authority checks. A founder-owned request requires coordinator classification. The lane supplies no authority class. Without `$FOREMAN_RESULT`, use the direct issue-body question workflow in the implement skill.
