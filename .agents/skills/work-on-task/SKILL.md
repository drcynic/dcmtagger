---
name: work-on-task
description: Workflow for picking up and finishing a task from dcmtagger's TODO.md - claim it on main, work in a dedicated git worktree, get plan approval for larger tasks, then squash-merge into main; push main in batches. Use whenever starting work on a TODO.md entry.
---

# Work on a Task

Tasks live in `TODO.md` on `main`. Several agents may work in parallel, each in its own worktree. `TODO.md` is only edited on `main`, never on a task branch.

Paths below assume the main repo at `../dcmtagger` relative to a worktree; `<short>` is a short kebab-case name for the task (e.g. `ds-store-crash`).

## 1. Pick and Claim

1. In the main repo (branch `main`), read `TODO.md` and pick an open item that is not marked `(in progress: …)`. If the user named a task, take that one.
2. Mark it in `TODO.md`:
   ```md
   - [ ] No crash/panic on invalid files ... (in progress: dcmtagger-ds-store-crash)
   ```
3. Commit only `TODO.md` on `main` right away so other agents see the claim:
   ```sh
   git add TODO.md && git commit -m "Claim task: <short>"
   ```

## 2. Create the Worktree

From the main repo:

```sh
git worktree add ../dcmtagger-<short> -b task/<short> main
```

Do all code changes in `../dcmtagger-<short>`. Gitignored data (`local_testdata/`, `spine-phantom/`) only exists in the main repo; reference it from there (read-only), do not copy it into the worktree.

## 3. Plan (larger tasks)

For anything beyond a small, local fix (new feature, new key binding or UI, changes across several modules, data model changes, unclear requirements):

1. Read the relevant code and post a short plan in the chat: approach, affected files, tests, open questions.
2. Wait for the user's explicit approval before changing code. If the task turns out larger than planned, stop and re-plan.
3. If the task should be split, propose sub-items; after approval add them to `TODO.md` on `main` (commit there).

Small fixes can start directly.

## 4. Implement

- Follow `AGENTS.md` (conventions, `AppCmd` for data changes, key binding + `help.rs` + `README.md`).
- Commit on `task/<short>` as often as useful; these commits are squashed later.
- Newly found issues unrelated to the task: add them to `TODO.md` on `main` (separate commit there), do not fix them on the side.

## 5. Finish

1. In the worktree, apply all quality skills: `rust-fmt-clean`, `rust-clippy-clean`, `rust-tests-pass`, `minimal-comments`.
2. Bring in the latest `main` and resolve conflicts, then re-run the quality checks:
   ```sh
   git rebase main
   ```
3. In the main repo (clean working tree on `main`), squash-merge and update `TODO.md` in the same commit:
   ```sh
   git merge --squash task/<short>
   # move the item to "## Done" in TODO.md (check it off, remove the "in progress" marker)
   git add -A && git commit -m "<Concise English summary of the task>"
   ```
4. Do not push after every task. Push `main` in batches to keep GitHub Actions usage low (CI runs on every push):
   - when a round of parallel tasks is merged and no merge of another running task is imminent,
   - before handing back to the user for a longer pause or at the end of a session,
   - or when the user asks for it.
   ```sh
   git push origin main
   ```
   If the push is rejected because `origin/main` moved, `git pull --rebase origin main`, re-run the quality checks, then push again.
   Claim commits are not pushed on their own; they go out with the next batch.
5. Clean up:
   ```sh
   git worktree remove ../dcmtagger-<short>
   git branch -D task/<short>
   ```
6. Report to the user: commit hash, summary of changes, test results, anything left open.

## Rules

- Push only `main`, in batches (see step 4), never after every single commit. Never push task branches, never force-push.
- Commit messages in English, without `Co-Authored-By` or any other AI attribution.
- Never edit `TODO.md` on a task branch; all `TODO.md` changes are committed on `main`.
- If a task is abandoned, remove the `(in progress: …)` marker on `main`, and delete the worktree and branch only after telling the user.
