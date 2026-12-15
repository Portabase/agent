<!--
Title: Conventional Commit form, one clear sentence that says what changes,
for example "fix(database): refuse Db2 and Supabase sources on agents older than 1.29.0".
Write for a reviewer who has not seen the work. Remove the sections that do not apply.
-->

## Summary

<!-- What changes and why, in two or three plain sentences. Link the issue: Closes #123. -->

## Changes

-

## Before / after

<!-- Behaviour, output or screenshots before and after. For a bug: how it was reproduced. -->

| Before | After |
|---|---|
|  |  |

## Risk

<!-- What could break, who is affected (new installs, upgrades, older agents), how to roll back. -->

## How it was checked

- [ ] `cargo test -- --skip tests::domain --skip tests::storage` passes
- [ ] `just test` passes (changes to a source or a storage)
- [ ] Tested with a source declared in `databases.json` and with one configured from the dashboard
- [ ] Tested manually: <!-- what, where -->

## Cross-repo impact

<!-- Changes needed in other Portabase repositories (dashboard, agent, CLI, documentation, e2e-tests), with links to their pull requests. Write "None" if there are none. -->

## AI assistance

<!-- Mandatory. Tick one. -->

- [ ] No AI assistance
- [ ] AI-assisted: <!-- tool and model, and what it did: code, tests, documentation, review, this description -->

## Checklist

- [ ] The title follows Conventional Commits and says what changes
- [ ] The pull request targets `dev`
- [ ] Documentation updated (EN + FR), or the page change described under "Cross-repo impact", if user-visible behaviour changed
- [ ] New fields received from the dashboard are optional (`Option`, `#[serde(default)]`)
- [ ] No secret on a command line or in logs
- [ ] I reviewed every change, including the parts written by an AI
