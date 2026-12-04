---
name: tidy
description: Cleans up the current branch's diff before a commit or PR in Snak by grepping added lines for debug leftovers, panicking calls, unexplained allows and untracked TODOs. Use before committing, before opening a PR, or when asked to tidy or clean up a change.
---

# Tidy

Only touch lines this branch adds. Old code is out of scope unless the branch already changes it.

## Steps

1. List the added lines:

   ```sh
   git diff "$(git merge-base HEAD origin/main)" -U0 -- '*.rs' | grep '^+' | grep -v '^+++'
   ```

2. Check each hit below and fix it, or say in the report why it stays.

   | Pattern | Why |
   |---|---|
   | `dbg!`, `println!`, `eprintln!` | Debug leftovers; use `tracing` at the right level |
   | `.unwrap()`, `.expect(` outside `#[cfg(test)]` and `examples/` | Panics take down the app; return or log the error |
   | `todo!()`, `unimplemented!()` | Same, and they hide unfinished work |
   | `#[allow(` without a `reason = "..."` | The next reader can't tell if it's still needed |
   | `TODO` / `FIXME` without `(#123)` | Untracked; open an issue and name it |
   | Comments that narrate history ("used to", "now", "changed to") | Belongs in the commit message |
   | Logging of message text, names or tokens | Logs get pasted into public issues |
   | `snak_teams::` / `snak_demo::` outside `crates/snak-app/src/main.rs` | Crate boundary; `scripts/check.sh` fails on it |

3. Check the changeset: one per user-visible change, written for users, `--no-bump` for tooling.
4. Run `scripts/check.sh` and report what it printed.
