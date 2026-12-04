# Contributing

1. Fork and branch from `main`.
2. `scripts/check.sh`: format, clippy, tests, crate boundaries and changesets, the same gate CI runs
3. Add a changeset (see below)

Using a coding agent? It reads `AGENTS.md`, which holds the same rules plus the ones agents get wrong.

You can work on the UI without a Teams account: `cargo run -p snak-app -- --demo` uses an in-memory workspace. Keep Teams-specific code in `crates/snak-teams`; the app only talks to the `snak-chat` traits.

## Changesets

Every PR that changes behavior needs a changeset file in `.changeset/`. Create a markdown file with this format:

```markdown
---
default: patch
---

#### Short title

What changed and why.
```

Use `patch` for fixes, `minor` for new features. The package name is always `default`. [changesetter](https://github.com/Saturate/changesetter) consumes these at release time to bump the version and generate the changelog; `changesetter add` writes one for you.

For internal changes that don't affect users (CI, tooling, docs), use `none` instead of `patch`/`minor`.

CI blocks the PR if the changeset is missing (once the check is required in branch protection).

## Releases

Merging to `main` updates a "Next Release" PR. Merging that PR bumps the version, writes `CHANGELOG.md`, tags `vX.Y.Z` and attaches `Snak.app` builds for Apple Silicon and Intel to the GitHub release.

## Commits

Use [Conventional Commits](https://www.conventionalcommits.org): `feat(scope):`, `fix(scope):`, `docs:`, `chore:`, etc. Scope is optional but appreciated.

## Security

Message HTML is written by other people. Anything that fetches, opens or renders from it goes through an allowlist: see `classify_media_url` and `is_safe_link`. Never log tokens or message text.
