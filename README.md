# SixM

Multiplayer for **Larp**, as a mod. Join a server, see each other, drive, fight and talk together. Each server's game is made of **resources**: Luau scripts the server sends its players. So anyone can host a server and make their own game mode.

**Community:** join us on Fluxer at **https://fluxer.gg/5G405E0X** for help, bug reports, servers to play on and news of new builds.

SixM needs Larp to run, and Larp isn't part of this repository. SixM is independent and not affiliated with Rockstar Games, Take-Two Interactive or FiveM.

## Download and play

**Players: download [sixm-mod-p11.zip](https://github.com/traidy2222/sixm/releases/latest/download/sixm-mod-p11.zip).** It holds both DLLs you need.

1. Close the game.
2. Copy **both** `sixm.dll` and `sixm_host.dll` from the ZIP straight into your Larp runner's mods folder (typically `bin/mods`). Keep only one copy of each.
3. Start Larp with mods enabled, press **F8** in the game and choose a server.

`p11` is the network protocol: a game and a server must have the same one. After that SixM updates itself. New here? Read [getting started](docs/players/getting-started.md). Something doesn't work? See [troubleshooting](docs/players/troubleshooting.md).

## What next?

| I want to | Start here |
|---|---|
| play | [Getting started](docs/players/getting-started.md), [playing together](docs/players/playing.md), [all commands](docs/players/commands.md), [what is sent about you](docs/players/privacy.md) |
| host a server | [Hosting guide](apps/sixm-server/HOSTING.md), with `sixm-server-p11.zip` from [Releases](https://github.com/traidy2222/sixm/releases/latest) |
| make mods | [Your first resource](docs/modding/README.md), [script reference](docs/modding/reference.md), [recipes](docs/modding/recipes.md), [porting a FiveM script](docs/modding/fivem.md) |
| work on SixM | [Contributing](CONTRIBUTING.md), [architecture](docs/dev/architecture.md), [building](docs/dev/building.md), [code map](docs/dev/code-map.md) |

**[All guides on one page](docs/README.md)**

## Licence

SixM is [GPL-3.0-or-later](LICENSE). Some of it is ported from [GotTwoApples](https://github.com/TideOPL/GotTwoApples) by TideOPL. All [third-party notices](docs/dev/attribution.md).
