## What this changes and why

## What to test

<!-- For testers: what to try in the game and what should happen. A maintainer can put the
`test-build` label on this pull request; testers then get a download of it, and this section is
posted with it. See docs/dev/test-builds.md. -->

## How it was checked

- [ ] `cargo test -p larp-net -p sixm-script -p sixm-server -p sixm` passes
- [ ] Checked in the game (say what, and on which runner), or not checked in the game
- [ ] Docs match what the code does (stubs marked "script-only (no game effect yet)")
- [ ] No rebase or merge of `main` unless a review or a conflict asked for it
- [ ] Wire change? Old and new builds still work together (say how it was checked)

Merging this releases it to every player. Nothing in it should contain names, home paths, IPs, keys or tokens.
