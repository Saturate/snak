# Decisions

One file per decision that shapes how Snak works and that someone could undo by accident: crate boundaries, the data model, how a backend talks to the app, patterns others will copy. Bug fixes and small choices belong in the commit message instead.

Name files `NNNN-short-title.md`, numbered in order. Never reuse a number. When a decision is replaced, set the old one's status to `superseded by NNNN` and leave the file.

## Template

```markdown
# NNNN: Title

Status: accepted | open | superseded by NNNN

## Context

What forced a choice, with the facts that mattered.

## Decision

What we do, stated so it can be checked.

## Consequences

What gets easier, what gets harder, and what would make us revisit it.
```
