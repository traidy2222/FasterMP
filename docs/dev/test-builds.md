# Test builds of pull requests

Testers can try a pull request without anyone building or uploading it by hand. The tester's side is in
[Testing a pull request](../players/test-builds.md).

## How it works

1. **Every pull request's build is a test build.** The `build` job of the `test` workflow
   (`.github/workflows/test.yml`) sets `SIXM_TEST_BUILD=<number>-<short commit>` before building. The
   build is the pull request merged onto its base, as CI always builds it. `sixm.dll` then:
   - never updates itself, neither to a release nor to the build a server asks for
     (`update::TEST_BUILD`), so a release can't replace it while someone tests;
   - shows **TEST BUILD PR #N · commit** at the bottom left of every frame and in both settings pages;
   - adds `test=<number>-<commit>` to its `ev=crash_place` and `ev=join` lines, so a crash report says
     which test build it came from.

   The job zips `sixm.dll`, `sixm_host.dll`, `sixm-server.exe`, `build.txt` and the files in
   `tools/test-build/` (the tester's `README.txt` and `test-install.bat`) and keeps the zip as the
   artifact `test-build` for 7 days. Nothing is handed to anyone yet.
2. **A maintainer puts the `test-build` label on the pull request.** Only people who can triage the
   repository can label, so nobody hands testers code that no maintainer looked at.
3. **`.github/workflows/test-build.yml` publishes it** (`tools/test_build_publish.py`):
   - the pre-release `test-pr-<N>` (never marked latest, so no updater, launcher or website takes it)
     with `FasterMP-test-pr<N>.zip`, a download that needs no GitHub sign-in and keeps its link;
   - one comment on the pull request with the link, edited in place;
   - one post in Fluxer's test-builds channel with the title, the pull request's **What to test**
     section and the link, edited when a newer commit is published. Mentions are taken out.
4. **New commits.** For a branch in this repository, each new commit whose `test` run passes is
   published while the label stays on. For a pull request from a fork, only the commit that was the head
   when the label went on: a newer one waits until a maintainer takes the label off and puts it on again.
5. **Taking the label off or closing the pull request** deletes the pre-release and its tag.

## Safety

`test-build.yml` runs with this repository's token and secrets (`workflow_run` and
`pull_request_target`), so it never checks out or runs anything from the pull request: it takes the
script from the default branch, checks the artifact is a zip of exactly the files above whose
`build.txt` names the pull request and commit, and uploads it unopened. The title and description are
only text: never put them into a shell command.

## Setting up

- The `test-build` label (any colour).
- The repository secret `FLUXER_TEST_BUILDS_WEBHOOK`: a webhook of Fluxer's test-builds channel. Without
  it, everything but the Fluxer post works.
- A server that takes any build for testers (`same_build = false`, `min_build = 0`).

## Checking it

`python3 tools/test_test_build_publish.py` tests the decisions (label, fork, closed), the comment and
post text, and the zip check without GitHub.
