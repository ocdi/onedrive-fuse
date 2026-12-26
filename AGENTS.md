# Commits and pull requests

## Commit subjects and PR titles

Use Conventional Commits for every new commit and PR title:
`type(scope): message`. Use `type(scope)!: message` for a breaking change
and explain the migration in the body.

- Choose `feat`, `fix`, `perf`, `refactor`, `docs`, `test`, `chore`, `ci`
  or `build`. Use a lowercase scope with letters, digits or hyphens, such
  as `cache`, `sync`, `sharing`, `nautilus`, `tray` or `packaging`.
- Keep the message short and omit emoji. For user-visible changes, describe
  the outcome so the title can serve as a release note.
- Keep each commit focused. Use the PR title as the squash commit subject.

Examples:

```text
fix(sync): preserve unrelated folder badges after a OneDrive change
feat(sharing): change direct access from the People tab
perf(cache): reuse cached listings when reopening folders
```

## Before opening a PR

Run these steps without waiting for a reminder, including for draft PRs.

1. Commit the proposed changes and fetch the target branch (`git fetch origin`
   for the default remote). Check `git diff origin/main...HEAD`, substituting
   the actual PR base when different. Record the base and head commit IDs.
2. Start **two fresh, independent review subagents in parallel**. Neither
   reviewer may have written the change. Give both the same base and head
   IDs, the intended behavior and the full three-dot diff to review. Each
   should inspect the surrounding code independently, without seeing the
   other's findings. Ask for read-only reviews with file and line references,
   impact and suggested fixes, or an explicit statement of no findings.
   - Reviewer 1: correctness, data integrity, failure recovery and privacy.
   - Reviewer 2: regressions, responsiveness, user experience and test gaps.
3. Wait for both reviews. Check each finding, fix valid issues or explain why
   they remain open, and run the relevant tests. If fixes materially change
   the diff, repeat both reviews on the updated commits. If two independent
   reviews cannot be completed, stop before opening the PR and tell the user.
4. Use the [PR template](.github/pull_request_template.md). In **Review**,
   identify each reviewer and the commits reviewed. List each finding and
   its resolution. In **Tests**, report what ran, the results and any gaps.

Use disposable fixtures for checks. Keep real account data, file paths,
sharing links and credentials out of review prompts, logs and PRs. Do not
alter live mounts or cloud data without explicit authorization.
