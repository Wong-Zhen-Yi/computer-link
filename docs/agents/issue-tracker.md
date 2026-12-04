# Issue tracker

Publish specs and tickets as GitHub issues in `Wong-Zhen-Yi/computer-link`. Use `gh` with `-R Wong-Zhen-Yi/computer-link` to target this repo explicitly.

- Create an issue with `gh issue create --title "<title>" --body-file <file>`.
- Read a ticket with `gh issue view <number> --json number,title,body,labels,comments`.
- List tickets with `gh issue list --state open --json number,title,body,labels`. Add `--label` to filter by label.
- Create a child issue with `gh issue create --parent <parent> ...` or attach an existing issue with `gh issue edit <parent> --add-sub-issue <child>`.
- Record dependencies with `gh issue edit <child> --add-blocked-by <blocker>`. A ticket becomes unblocked when all its blockers are closed. Use `gh issue view <number> --json blockedBy` to inspect blockers and their states.
- Apply or remove labels with `gh issue edit <number> --add-label "<label>"` or `--remove-label "<label>"`.
- Comment with `gh issue comment <number> --body-file <file>`. To close an issue, post the explanation, then run `gh issue close <number>`.

## Triage

**PRs as a request surface: no.**

## Wayfinding

Use an issue labelled `wayfinder:map` for the map and attach tickets as sub-issues. Label each ticket by type with `wayfinder:research`, `wayfinder:prototype`, `wayfinder:grilling`, or `wayfinder:task`. The next available ticket is the first open, unassigned child with no open blockers. Claim it with `gh issue edit <number> --add-assignee @me`. To resolve it, post the answer, close the ticket, and record the decision and issue link in the map.
