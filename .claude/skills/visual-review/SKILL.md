---
name: visual-review
description: Checks a visible UI change in Snak by screenshotting the demo workspace and having a fresh subagent judge the image against a goal written before looking. Use after changing anything in crates/snak-app that renders, before committing or opening a PR, and for before/after screenshots in a PR.
---

# Visual review

The agent that built a view is a poor judge of how it looks: it sees what it meant to draw. So the goal is written first and judged by someone who only gets the picture.

## Steps

1. **Write the goal before taking any screenshot.** Two to five sentences: which conversation, what should be visible, what must not change. Make a temp dir for the review (`dir=$(mktemp -d)`) and save the goal there as `goal.md`, never in the repo.
2. **Take the screenshots** from the demo, never a real account:

   ```sh
   git worktree add "$dir/base" origin/main
   (cd "$dir/base" && scripts/screenshot.sh eng-backend 1024x704) && cp "$dir/base/docs/screenshot.png" "$dir/before.png"
   git worktree remove --force "$dir/base"
   scripts/screenshot.sh eng-backend 1024x704 "$dir/after.png"
   ```

   The worktree builds from scratch, so the first "before" takes a few minutes. Never `git stash` for this: a failed run leaves the user's work stashed.

   Pick the conversation that shows the change: `eng-backend`, `eng-general`, `eng-releases`, `dm-maja`, `dm-jonas`. If the change needs a state the demo can't reach (a dialog, a hover), say so in the report instead of skipping the review.
3. **Hand it to a fresh subagent.** Give it the goal and the image paths only: no diff, no code, no summary of what you did. Ask it to list what matches the goal, what doesn't, and anything that looks broken (clipping, overlap, misalignment, unreadable contrast, empty areas).
4. **Act on the findings.** Fix real problems and review again with a new subagent. Small issues you won't fix go into a new issue, not a TODO.
5. **Report** the goal, the verdict, and the image paths. In a PR, put before and after side by side in a table.

## Limits

`scripts/screenshot.sh` needs the window to have focus, so it briefly takes over the screen. Warn the user before running it if they might be typing.
