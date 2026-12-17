# Models, sounds and clothes from a server, safely

A server's files reach every player who joins it. Anyone can run a server, so a
file from a server is a file from a stranger. This is how FasterMP lets servers
send models, sounds and clothes without giving a stranger a way into a
player's PC.

## The rule

**A file from a server is read only by code that was written to read files from
strangers.** The game's own parsers were not. A game model, fragment or sound
bank (`.zdr`, `.zft`, `.zdd`, `.awc`) is full of offsets and counts that the
game follows without checking. A crafted one can crash every player's game, and
crafted well enough, run code on their PC. A check of its header can't prevent
that, and a full check would need every structure of every kind mapped and kept
up to date with game updates.

So a server sends FasterMP's own plain formats. They are short, they hold
numbers only (no offsets, no pointers), and they are read by small checkers in
`crates/larp-net/src/streams/` with `#![forbid(unsafe_code)]`, all of each file,
before it is used:

| Kind | Read by | What becomes of it |
|---|---|---|
| `.ztd` texture | The game (header checked) | Replaces a game texture of the same name. The one exception, kept from before: textures are simple and needed for liveries. |
| `.s6mo` model | `streams::model` | FasterMP writes its corners and triangles into the stock part it names (own models). |
| `.opus` sound | `streams::sound`, then the Opus decoder voice chat uses | FasterMP plays it through its own audio output. |

Every check runs twice: on the server when the resource starts (so the host sees
the reason) and in the player's game before use (a server can be modified).
Downloads stay as they were: the player agrees first, every file is pinned by
SHA-256 in a catalogue sent over the server's TLS session, and the cache lives
in FasterMP's data folder.

## Old and new games

Models go only to a game that offers `world::STREAM_MODELS`, and sounds only to
one that offers `world::STREAM_SOUNDS`. Every other game is offered the kinds it
takes, at least the textures, as before, so an older game never sees a kind it
doesn't know (it would refuse the whole catalogue). Servers accept both bits
now. A game withholds each until it uses that kind.

## What each kind needs before games take it

1. **Models.** Done: `stream_models` hands staged `.s6mo` files to
   `own_models::serve` (as `models =` files are), under an owner of their own
   (`<resource> (files)`), and games offer `STREAM_MODELS`. They stay while the
   player is on the server. `tools/s6mo.py` turns a `models =` file into one.
2. **Clothes.** Clothes are models of a person's parts. They use `.s6mo` with
   people's stock parts as targets, plus `.ztd` for their textures. The loader
   must first learn the layout of a person's parts (they are bound to bones),
   the same work car parts need. Until then the loader refuses them, as it
   refuses car parts.
3. **Sounds.** Done: `stream_sounds` keeps the staged `.opus` files of each
   resource, reads and checks one again when it first plays, decodes it with
   the Opus decoder voice chat uses and mixes it on a thread of its own into
   the default output (as the server radio plays). Client scripts call
   `sound.play` (at a place, heard from the camera, or as it is), `sound.stop`,
   `sound.move` and `sound.playing`; only a resource's own files, for this
   player only. At most 8 play at once, 10 starts in 5 seconds a resource. The
   player's `sounds off` stops them and withholds `STREAM_SOUNDS` from the next
   join; `sounds volume` sets how loud.

Each one is its own pull request, and each turns on only its own bit.

## Not covered

- New model names, larger models and own collision: own models change stock
  parts only.
- The game's own sound banks. Sounds play beside the game's audio, not inside it.
