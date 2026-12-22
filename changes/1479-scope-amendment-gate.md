# fix(coordinator): gate Done-when amendments on fresh authority

## What changed

Refine, issue-write and decide refuse detected Done-when amendments without current scope-amendment authority. Verified live writes return founder notices, including every item affected by a shared Decision key, and lint warns on existing amendments without authority evidence. The coordinator playbook quotes the amended requirement and delivers those notices.

## Why

Dated Decisions could defer or narrow filed acceptance without an authority check or founder notification.

## Decisions

Share a deterministic body detector across lint and writers. Match quoted item text with the contract's bounded amendment vocabulary, and detect edited or removed requirements. Founder evidence passes only through decide's founder basis. Identified-Decision notice keys include a normalized content digest so changed amendments notify again while identical retries deduplicate. Optional result fields retain output format 1; the warning retains contract version 2.
