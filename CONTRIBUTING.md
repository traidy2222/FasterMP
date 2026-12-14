# Contributing to SixM

Thanks for helping. Please read this first: **a push to `main` ships a release**, and the public servers
and every player's mod update themselves from it. So nothing goes straight to `main` except from the
maintainer. Everyone else works on a branch and opens a pull request.

## Build and test

Windows, Rust (the version in `rust-toolchain.toml` installs itself with rustup) and the Visual Studio C++
build tools.

```
cargo build --release -p sixm-server -p sixm -p sixm-host
cargo test -p larp-net -p sixm-script -p sixm-server -p sixm
```

To try your build in the game, copy both `sixm.dll` and `sixm_host.dll` from `target/release` into your runner's
mods folder.

The tests need no game. Anything that needs the running game (natives, spawning, replication) cannot be
tested in CI: say in your pull request what you checked in the game and what you did not.

## Making a change

1. Fork, or branch off `main`. One change per branch.
2. Keep it small and in the area you are fixing. `mods/sixm/src/puppets.rs` and `pose.rs` are large and
   busy: tell us before a big edit there so two people don't collide.
3. Add a test where the change can be tested without the game (the network code, the server, the Luau
   scripting layer and the parsers can).
4. Run the tests above and `cargo fmt`. A pull request must pass the test workflow.
5. Open the pull request and fill in the template. The maintainer merges; merging releases.

## Rules of the project

- **No Rockstar or Xbox Live connections and no ROS bypass.** SixM's multiplayer is its own.
- No game files, assets, keys or dumps in the repository. `*.key`, `*.pem`, `*.cert` and `.env*` are ignored
  on purpose: keep them out of commits.
- Natives and findings go in `crates/larp-mod-api/natives/ours.json` with `tested` set only once you have
  called the native in the game. See `docs/modding/native-mods.md`.
- Wire changes (anything in `crates/larp-net` that goes over the network) must keep old clients and servers
  working together, or negotiate by capability. Say how you checked.
- Don't put names, paths under your home folder, IP addresses or accounts in commits, logs or issues.

## Credits

SixM builds on other people's work, and that credit must stay.

- **Keep every licence notice and credit line.** Don't remove or shorten the licence beside the natives
  list (`crates/larp-mod-api/natives`, MIT), the jQuery notice in `crates/sixm-nui-host`, the `LICENSE`
  file, or the "What is shared" and licence sections of the README.
- **Anything you bring in from elsewhere** (code, data, an idea you copied closely) needs its source,
  author and licence written down: in the file's header, and in the README's licence section if it ships.
  Only bring in code whose licence is compatible with GPL-3.0-or-later. If you are not sure, ask first.
- **Your own work is credited to you** in the git history, so commit under the name you want shown. A
  `Co-Authored-By:` line is welcome when someone else helped.
- **Forks and mods built on SixM** must keep the same: the `LICENSE`, the credits above, and a note that
  they are modified.

## Reporting a bug

Use the bug report form under Issues. It asks for the build, the runner (stock larp or a fork), and the log
lines around the problem: those answer most questions at once.

## Licence

GPL-3.0-or-later. By contributing you agree your change is under it.
