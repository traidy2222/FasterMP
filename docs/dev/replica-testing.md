# Replica consistency: review, plan and handoff

Status: planning complete; steps 1–4 and automated QUIC checks in step 5 implemented and validated in offline suites. In-game two-client and mixed-build checks remain open.
Review by GPT-6.3 Astra, 2026-12-18. Base: `90441043` on local `main`.
Working branch: `fix/replica-lifecycle`. The remote base has not been refreshed.

The goal is to catch replication faults with scripted events before launching the game.
Use the production state transitions and narrow fake engine adapters. Do not write a second
replication implementation just to test it. Keep real QUIC tests as a separate layer.
Game checks still establish physics, animation and native-call safety; a fake host cannot prove those.

## Verified code findings

| Finding | Evidence and consequence |
| --- | --- |
| Exact vehicle relationships already exist | `mods/sixm/src/net.rs` samples `seat_parent`; `crates/larp-net/src/proto.rs` encodes SP01. Reuse this identity. The old comment in `objects.rs::unbound_cars` does not describe the complete current protocol. |
| The server numbers relayed object movement | `crates/larp-net/src/server.rs` uses a continuous outgoing sequence for an object across owners. Keep that ordering baseline on handoff. The regression test is `observer_follows_new_object_owner_even_when_its_sender_sequence_is_lower`. |
| Client motion still reads wall time | `client.rs::heard_motion_at` accepts `now`, but `in_order` uses `at.elapsed()`. A scenario cannot control its one-second restart boundary. Add `in_order_at` and pass the supplied time. |
| Light reset uses a different ownership comparison | The receive loop compares only owner ID for lights, while `heard_object_owner` compares owner and epoch for pose and radio. The archived candidate unifies these, but no real game fault has been reproduced. |
| Handoff timestamps have multiple consumers | `mods/sixm/src/damage.rs`, `far_body.rs` and `tp_target.rs` read `View::object_handoff`. A light-reset change also affects their interpretation of a recent handoff. |
| Handoff timestamp retention needs a test | `owner_changed` prunes at 500 ms, while `far_body` reads a one-second window. Replay handoff X at 0 ms, Y at 600 ms, then query X at 700 ms. The timing mismatch is in the code; its gameplay effect is not established. |
| NPC pose ownership needs a replay | `encode_object_pose` carries object ID, sequence and pose. The server validates the sender, then relays the bytes. A delayed old pose may arrive after the new owner record resets the observer's pose ordering. Prove the accepted sequence before proposing a wire change. |
| Existing engine mocks are useful | `mods/sixm/src/damage/condition_tests.rs` and tests in `ride.rs` use `larp_mod_api::Api` and `Mod::new`. Extend that approach for a narrow production path. |
| Existing network tests are useful | `crates/larp-net/tests/net_sim.rs`, `tests/support/relay.rs` and `cull_handover.rs` already exercise QUIC and migration. They use real time; they are not the fast replay layer. |

The synthetic A0-to-A2 case does not show that the reliable stream loses an intermediate B record.
Normally A-to-B-to-A records reach the network `View` in order, even if a game frame sees only A.
Do not describe the candidate as a reproduced gameplay fix.

## Implementation sequence

### 1. Deterministic client event tests: first small PR

- Move the full application of `ServerMsg::Object` into private `View::apply_object_at(object, now)`.
  Include tag observation, ownership side effects and insertion. Keep locking, I/O and event delivery
  in the receive loop.
- Move `Removed` cleanup into private `View::remove_object`. Tests must exercise that cleanup directly.
- Pass one supplied `now` to handoff handling and motion ordering. Keep the existing live-clock
  wrapper for unrelated callers until their paths are explicitly converted.
- Add typed Rust replay events in a separate test module. Deliver motion through the actual
  `Datagram::encode/decode` and the production mutation methods. No sleeps, sockets or public test API.
- Keep this extraction separate from a behaviour fix. Store the earlier light-reset candidate in
  [replica-owner-epoch-candidate.patch](replica-owner-epoch-candidate.patch); it is not applied.

Acceptance: a trace covers samples before creation, creation, motion, ownership updates, repeated
updates, removal, late samples and reuse of the ID. It asserts the relevant state after each step.
Clock boundaries and sequence wraparound run without waiting for wall time. Compare baseline and
changed results once the required toolchain and dependencies are available.

Implemented checkpoint: private `apply_object_at` and `remove_object` are used by the receive loop;
motion ordering uses `in_order_at`; `client_replay.rs` contains 13 virtual-time tests. The
light-reset candidate is still not applied. The fake engine and broader pose/radio replay remain
future steps. Astra reviewed the extraction statically; the review's cleanup and legacy-light
coverage suggestions were incorporated. This does not substitute for compiling the tests.

### 2. Broader replay coverage

- Add NPC poses, radio, membership and zone transitions, using the same clock in every tested filter,
  including `save_pose` and `heard_radio`.
- Trace fields: relative time, stable event ordinal, observer, event kind and synthetic data.
  Keep reliable delivery ordered; reorder, drop or duplicate datagrams separately.
- Represent `Frame` separately from network receipt. Several receipts may precede one game frame.
- Start with explicit traces. Later add seeded schedules and always retain the exact failing order.
- Compare sorted summaries of selected state and report the first divergent event. Do not serialize
  the entire `View`, system timestamps or personal data from live logs.

### 3. Fake engine for a real mod path

- Start with `objects.rs::reconcile`, following the existing mock-API examples.
- Script model, position, heading and seat readbacks. Record the native calls and their order.
  Test missing or delayed readbacks and model mismatch. A retained replica must not publish before
  both pose readbacks confirm its new grant.
- Next extract a narrow publication boundary with a command sink and controlled clock from the
  active object update path. Avoid running the entire mod tick against an empty mock host.
- Add controlled adapters for pool access and asynchronous creation only when the scenario needs
  them. Tests of the disabled prototype in `direct_create.rs` do not cover the active creation queue.
- Reset global registries between tests. Initially use one local fake engine per test.

### 4. Local replica lifecycle

Exercise the actual `puppets.rs::Slot`, `promote_driver_car`, `objects.rs::{grant_ready,current_motion}`,
`ride.rs`, and then `npcs.rs`. Preserve the production ordering of `net.rs` and its `frame_view`.
Cover pending creation, delayed callbacks, retirement, zone departure, recycled handles, same-model
cars, passengers and teleport. Announce large edits to `puppets.rs` or `pose.rs` before making them.

### 5. QUIC integration and short game checks

Extend `shared_drive_on_a_bad_link` with settled owner/epoch agreement and unique received sequences.
Its current sample counter includes repeated reads of the same snapshot. The relay's input profile
is seeded, but QUIC and runtime scheduling still use real time. Retain the NPC migration tests.

After the automated layers, run a focused local two-client check for native safety, physics,
animation and visibility. For network changes, test old and new builds in both directions. Measure
bandwidth changes with the crowd meter, three baseline and three changed runs, including loss,
latency and dry time. Do not bump the protocol or BUILD as part of this test infrastructure.

## Scenario matrix

| Scenario | Required assertion |
| --- | --- |
| Sample before `Object`, after `Removed`, ID reuse | A datagram cannot create membership; old sample maps are not inherited. |
| A to B to A, duplicate B, synthetic A0 to A2 | Ownership side effects occur at their intended boundary; repeated records do not extend quiet time. |
| 499/500 ms, legacy sender with no lights | Quiet-window behaviour matches the boundary; stale lights are not held forever. |
| 999/1000 ms, duplicate sequence, `u32` wrap | Restart and order depend on scenario time alone. |
| Old NPC pose after handoff, new pose with lower sequence | Report the accepted sequence and blocking interval before changing the protocol. |
| X handoff at 0, Y at 600, X query at 700 ms | Unrelated handoff pruning must be evaluated against the reader's actual window. |
| Same-model cars, pending registration, occupied seat | No arbitrary binding, duplicate creation or passenger eviction. |
| Ownership changes between frames, missing pose readback | No publication from an unconfirmed local body. |
| Disconnect, reconnect, zone departure | No stale session bindings; eligible observers converge. |

Metrics: invariant violations, time to first new sample, time to owner/epoch agreement, binding and
removal latency, maximum sample age, unique sample count, creation attempts, duplicate bindings and
forbidden engine calls. Report wall-clock test duration separately from simulated time. QUIC tests
also report positional error, correction steps, loss, delay and bytes.

## Current validation and environment

- On 2026-12-18 (resumed): `tools/test_replication.ps1 -Offline -Integration` passed 17 `replay` tests, 9 `ordering` tests, 1 `npc-pose-compatibility` test (including real QUIC cull handoff with lower sequence `1 < 901` across modern and legacy observers), 2 `cull_handover` tests and 4 `net_sim` tests (with `unique_samples` and `(owner, owner_epoch)` agreement in `shared_drive_on_a_bad_link`); 1 40-client stress test ignored, zero failures.
- `cargo test --locked --offline --no-fail-fast -p sixm --lib objects::reconcile_tests`: passed 6 fake-engine and lifecycle tests (`reconcile`, `publish_owned_at`, `grant_ready`, `current_motion`, `binding_audit`).
- `cargo test --locked --offline --no-fail-fast -p sixm --lib puppets::promote_tests`: passed 1 fake-engine lifecycle test for `promote_driver_car` (pending creation, driver/model match, missing handle).
- `cargo test --locked --offline --no-fail-fast -p sixm --lib ride::` and `npcs::`: passed 27 `ride` tests and 25 `npcs` tests.
- `python tools/check_docs.py`: passed after adding this document, 88 Markdown files and 5 inventories.
- `git diff --check`: passed for the current extraction and replay changes.
- The candidate regression test was written first, but Cargo could not resolve dependencies; neither
  its expected pre-fix failure nor a post-fix pass was observed.
- Rust 1.98.1 and rustfmt are available. The replay module was formatted with the pinned formatter.
- The pinned Rust toolchain compiled the offline replica suite in a Visual Studio developer shell.
  On 2026-12-18, tools/test_replication.ps1 -Offline -Integration passed 13 replay tests,
  9 ordering tests, 2 NPC handover tests and 4 network simulation tests. No failures.
  The 40-client stress case was ignored by default. Full workspace and in-game checks remain open.
  The runner counts listed tests, including ignored ones. Use Cargo results for executed totals.
- A user-requested installation of the latest stable toolchain was attempted through rustup. It
  also failed to resolve the toolchain download host. No stable update was installed.
- No changes have been pushed. No PR exists. Refresh and compare remote `main` before publishing.
- Staging was attempted with explicit task paths, but writing `.git/index.lock` was denied by the
  session's repository permissions. No files were staged and no commit was created. Run the
  checkpoint commands below in a normal developer shell with write access to this checkout.

Update this section after each executed check. Record a summary, not raw logs containing local paths.

## Resume commands

Run from the repository root. Start with the short suite, then integration and required checks.

From a Windows C++ developer shell, the single entry point is:

```powershell
./tools/test_replication.ps1
./tools/test_replication.ps1 -Integration
```

The default uses the project's pinned toolchain. `-Toolchain stable` explicitly selects the user's
stable toolchain for additional checks; it does not replace pinned-version validation. `-Offline`
requires dependencies to be cached already. The script refuses an empty test selection, returns
failure if a suite fails or cannot build, and saves a portable summary under `target/replica-lab`.

```powershell
git status --short --branch
git diff -- crates/larp-net/src/client.rs
cargo test --no-fail-fast -p larp-net --lib client::order_tests
cargo test --no-fail-fast -p larp-net --lib client::replica_replay
cargo test --no-fail-fast -p larp-net --lib observer_follows_new_object_owner_even_when_its_sender_sequence_is_lower
cargo test --no-fail-fast -p larp-net --test net_sim --test cull_handover
cargo test --no-fail-fast -p sixm --lib a_grant_needs_both_pose_readbacks_before_a_retained_copy_can_publish
cargo test --no-fail-fast -p sixm --lib handover_needs_new_owner_proof_before_repair
cargo fmt
cargo build --release -p sixm-server -p sixm -p sixm-host
cargo test --no-fail-fast -p larp-net -p sixm-script -p sixm-server -p sixm
python tools/check_docs.py
git diff --check
git diff --staged
```

Check the reported test count so a misspelled filter cannot be mistaken for success. Before applying the candidate
patch, inspect it and use `git apply --check`; later refactoring may require a manual port.

## Commits and Antigravity

Keep the plan and handoff in this repository. Read [AGENTS.md](../../AGENTS.md) and
[CONTRIBUTING.md](../../CONTRIBUTING.md) before resuming. Use explicit file paths when staging.
`tools/prepare_local.ps1` predates this task and is untracked; review it separately and do not silently
include it in the replication change. Never stage game files, local reports, secrets or personal data.

Suggested checkpoints: planning and archived candidate; deterministic client extraction and replay;
each demonstrated behaviour fix; fake engine adapter; additional lifecycle scenarios. One focused
change per branch and PR. Do not mark the PR ready until the required checks pass and its limits
are stated. Maintainers merge and release.

For the current local checkpoint, inspect and stage just these task files. Keep this commit local
and unfinished until the remaining project checks pass; it is not ready to push or mark ready for review.

```powershell
git branch --show-current
git status --short
git add -- ANTIGRAVITY.md docs/dev/replica-testing.md docs/dev/replica-owner-epoch-candidate.patch crates/larp-net/src/client.rs crates/larp-net/src/client_replay.rs crates/larp-net/src/server.rs crates/larp-net/src/world.rs crates/larp-net/src/lib.rs tools/test_replication.ps1
git diff --staged --check
git diff --staged
git commit -m "Add deterministic replica replay tests and handoff plan"
```

Use the existing `fix/replica-lifecycle` branch. Review any already staged work before running these
commands; do not include unrelated changes in this checkpoint. The archived patch is retained as
review material, not enabled behaviour. Preserve it until the separate proposal is accepted or dropped.


## Handoff retention regression

An unrelated transfer pruned a timestamp at 600 ms. The first fix protected far_body
through 1000 ms, but the next replay failed at 1002 ms. During pruning, keep timestamps
younger than two seconds. Teleport considers samples under two seconds old. Parked damage
accepts samples up to 1500 ms old and rejects the first 500 ms after transfer. Lights still
resume at 500 ms. Removal clears the entry immediately. Test coverage includes 1999 ms
and expiry on a subsequent transfer. Game effects have not been measured.

The offline suites passed 13 replay, 9 ordering, 1 compatibility, 2 migration and 4 network tests.
One 40-client test was ignored. Three targeted sixm tests passed for teleport, repair
and grant readbacks. The following full-library results predate the latest changes.

The full larp-net library run passed 486 tests, failed 3 and skipped 3.
On a serial retry the certificate join passed. Two checks still failed at
host_release.rs line 128 and update.rs line 869 in host receipt verification.
The cause is unconfirmed. Signing and release files were left untouched.
Remote main has moved since the local base. Recheck before publishing.


## NPC pose relay checkpoint

ORDERED_NPC_POSE (bit 28) selects per-object server numbering for each observer.
The server checks owner, grant epoch and connection for the input ordering baseline.
It accepts a restarted input after one second of silence. Removing the object clears
the relay. Pose payloads and datagram sizes are unchanged. Motion has its own counter.

The old sender sequence 901 used to block a new owner's sequence 1 for one second.
The relay replay accepts the first new pose with the old packet delivered either
before or after it. An old packet can still be displayed before the first new pose.
No epoch is transmitted in the pose itself. Legacy observers keep sender numbers.

The offline runner passed 29 tests with the 40-client scenario ignored. The QUIC test
uses two feature offers on the current binary. A released client and in-game animation
remain unchecked. The full library run had 490 passes, 5 failures and 3 ignored.
After updating two feature lists, both wanted tests, the certificate join and the
mixed pose test passed serially. The two host receipt failures remain unresolved.
Review this change separately from timestamp retention before publishing.
