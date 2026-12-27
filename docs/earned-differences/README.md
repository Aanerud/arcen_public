# Earned-difference records

The public release is the baseline, and every difference from it must be
earned (root [`AGENTS.md`](../../AGENTS.md), "Earned differences"). A Fix or a
Repair needs no record. A Rewrite (a whole path or a feature) does.

A user's report is evidence. How one becomes a change, and which changes need an
independent review, is in root [`AGENTS.md`](../../AGENTS.md), "When a user
reports a problem".

A Rewrite needs a record here, `ED-NNNN-short-name.md`, agreed with the
maintainers before any code is written, and named in the change's
`Earned-Difference:` trailer. Copy this template:

```markdown
# ED-NNNN: <the path that changes>

- Status: proposed | agreed (maintainers, date) | done | withdrawn
- Baseline: <public tag> and what that release does on this path (file:line)

## Evidence that the baseline path is the cause
Field reports, lab runs, logs; how often; what users lose.

## Minimal fixes tried
Each Fix or Repair attempted, its size, and why it did not hold.

## The difference
What changes, what stays exactly as in the baseline, every contract that changes
and every caller of it.

## Baseline pinned first
The tests that describe the baseline's behaviour, merged before the change.

## Lab plan
Platforms, scenarios, what proves it, who runs it.

## The way back
The flag or capability that turns it off, or the revert, and how a field
machine returns to the baseline.
```
