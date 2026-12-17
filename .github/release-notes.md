# FasterMP 194

The first release as FasterMP, and the first a jailbroken PS5 can join. Cars and bodies show up when they should, there are fewer ghost cars, and servers get new things to do. Eleven people built it. **Servers need 194 too:** a server lets in only its own build.

## 🎮 PS5 (new)
- **A jailbroken PS5 can join FasterMP servers.** You need a jailbroken PS5 with an ELF loader, your own copy of the game at the exact version the README names, and the in-game payload (Leonida Duo) from the PS5 port's author, which we don't ship. Every release now carries `sixm-bridge-ps5.elf`, built from the same code, so it always matches the servers. Steps: the README, "On a PS5".
- **Everything from the controller:** the server browser (R1 + Up), the F3 menu, the player list and the voice map, on the TV.
- **The bridge updates itself** when a server moves to a newer build, and says plainly on the TV when it is out of date. The first real update will be 194 to 195.
- Not on PS5 yet: hitting PC players, voice and crouch.

## 🚗 Cars and traffic
- **Cars other players spawn show up.** On our server, 1 in 5 of them never appeared for the people watching. Street traffic took all three places the game makes cars through, so players' cars waited. Now one place is kept for players' cars.
- **Far street cars glide instead of jumping.** The game stops moving a copy past about 150 m. Street traffic was then put back every 2-3 s, jumping 12-22 m (9,762 times in a day on our server). Now up to 8 are carried smoothly, 4 times a second.
- **Fewer ghost cars.** An empty car still driving itself within 80 m after 6 s is taken away (about 9 a minute by a road in our test). `mod sixm ghosts off` turns it off.
- **The pilot keeps the helicopter.** A passenger boarding within a second of the pilot could take it, leaving the pilot stuck 1 m up. The server now refuses that while the owner sits at the wheel.
- **Someone else's new parked car sits on its wheels** instead of hanging at spawn height until someone drives it.
- **Police and taxi versions of cars** look that way for everyone when a server spawns them.

## 🏎️ Wheels
- **Force feedback you can feel.** One switch and a strength slider in the wheel settings: the road pushes back, grip fades when the tyres slide, and the wheel goes light in the air. **Reverse** is for a wheel that pulls the wrong way. If a wheel runs to its end against us, the push stops, and force feedback turns off after 3 s.
- **Setup without holding pedals.** Each step moves on by itself when you let go, and the pedal check runs once, not again on every car, menu or alt-tab.
- **Bind FasterMP's keys to your wheel.** F8 settings, Keybinds: a new column takes a wheel, button box or joystick button, hat or stick for every action, including F8 itself, chat and talk. The menus move with the wheel too, even with no pad plugged in.

## 🧍 Players
- **Fewer crashes on busy servers.** On busy servers the game could crash about ten minutes in when another player's body came without its model (a crash at 62569d, on every runner). That spot now treats the body as plain instead of crashing (#477).
- **Bodies show sooner on slow PCs.** On our server, 22 bodies showed up exactly 5 s late, all on games at 6-7 fps: a first look at a body the game hadn't finished spoiled the match. Copies of street people now wait in a capped line, so they can't hold up a player's body.
- **Clothes from 33-48 pieces are sent.** 117 times in a day a player's look was never sent, mostly on non-story characters, so friends saw a white tee. Now up to 48 pieces go. Over 48 still doesn't.
- **Punch and aim as another character.** As a cop you couldn't punch, and the gun stopped following the camera after half a turn. Swapped characters now get the story characters' fighting style.
- **People near you stay** when the game of the player who owns them drops them: the server hands them to a game that still sees them. `mod sixm handover off` turns it off.
- **Players under 10 fps move smoothly**, shown a little later between their real positions instead of guessed ahead and pulled back.
- **Less data for calm players.** A standing body was never thinned, since the idle animation moves its bones. Standing and seated players now send every other pose: 44% fewer pose bytes standing, 9% less server upload in our 30-player test.

## ⚡ Smoother frames
- **FasterMP takes about a fifth less time a frame with traffic around.** Stock street cars were read for their looks every frame (41 reads a frame with 20 players near, now 1), and your name was read from disk every frame. With 20 players our share of a frame went from 6.6 to 5.3 ms.

## 🧭 Menus and free roam
- **The player list has the F3 menu's clean look,** the server's name in its header, levels next to names where the server keeps them, and it grows on big screens.
- **Backtick is the key under Esc on any keyboard.** On a UK layout it did nothing, and the `'@` key opened the list.
- **Free roam starts fresh from the bundled save every time.** What lasts (your place, look and money) is the server's to keep.

## 🏙️ New on servers
- **Shipped with every server:** `/passive`, safe zones and a PvP switch; an event every 20 minutes (races, car meets, bounties); `/sprint` races to your map marker; crews and turf.
- **Optional `online` mode, off unless a server turns it on:** one wallet, taxi and delivery jobs, a car dealer and garage, XP, levels, three daily tasks, `/top` and a rank bar. Bounties pay $250 + 200 XP, plus $50 and 50 XP per kill behind them, and surviving one pays $500 + 300 XP.

## ❓ Please tell us
- **Wheel players:** does force feedback pull the right way, and is the strength right? Do your wheel's buttons bind and work in the menus? We have no wheel here, so it has only run in tests.
- **PS5 players:** how does it go? The chat box, the PS5 keyboard and the controller combos have not run on a console yet.
- Do bodies lag or snap after someone stood still or got out of a car?
- Do people near you vanish, pop or come back doubled?
- Do cars vanish in front of you where they shouldn't?
- Does punching or aiming as a cop or another character still feel wrong?
- At a low frame rate: do bodies still show up about 5 s late?
- Do far street cars hang in the air or stick in place?
- Does a friend still see you in the wrong clothes?

## ⚠️ Known problems
- Textures a server sends stay in use until you restart the game, also after you leave that server.
- `ped.set`'s walking pace (`move`) has no effect yet.
- `weapon.remove` and `take_weapon` don't take pistols yet.

## 💜 Thank you
**bell-jo** (twelve pull requests: car tuning, handling, key locks, camera, radio, your own character, stream files, taking weapons, start zones), **Doodoocaca** (outfits, still cameras, placed people, `seat.leave`), **RoxiiCz** (frame time and data savings), **Xeltax** (PostgreSQL, `ammo.count`), **Andy-P4** (the player list), **highwild** (police and taxi cars, hidden map parts), **therym1br** (car looks), **ElPistoleroDev** (direct teleports), **FauxSwan227** (empty worlds), and **the PS5 port's author** (the port itself), with neokuze's ps5-rust. Thanks to the player whose crash report and dump led to the 62569d fix. Four fixes build on SixMP's research notes (CC BY 4.0).

<!-- github only -->

## 🎮 PS5 in detail
- **Each release attaches `sixm-bridge-ps5.elf` and its `.sha256`**, built from the release's own commit. The release signs the bridge's hash, and the bridge only installs an update the release key signed, for exactly the build the server asked for. A failed PS5 build doesn't stop the PC release (#443, #459, #463).
- **Setup:** put the server and your name in `/data/sixm-bridge/args.txt`, load into the world, send Leonida Duo, then the bridge. See `apps/ps5-bridge/README.md` (#456).
- **Out of date:** the TV, the companion page and `bridge.log` say which build the bridge is for, which the server runs, and which file to get. It asks again once a minute instead of every 3 s (#458).
- **Controls (the port's M15c):** every FasterMP action has a controller combo, the F3 menu lists every script's page, the server browser opens on R1 + Up and Cross joins (#462).
- **Fixes from our read of the code:** the companion page's token is now 16 random bytes, compared whole; requests are capped at 8 KB; a push-to-talk hold from the page runs out after 500 ms unless renewed (#443, #444).
- **Known and not fixed yet:** the game link from Leonida Duo has no per-session secret, so someone on the same LAN could fake states, hits or chat for the PS5 player. That needs a protocol change on both sides. The companion page listens on every address by default; `--no-companion` turns it off.
- **Not run on a PS5 by us.** The port's earlier version joined our EU server on 12-15. PS5 players: please check that the bridge's self-update starts the new bridge and that Leonida Duo reconnects when 195 comes out.

## 🖥️ For hosts
- **`[console]` in `server.toml`** keeps families of the F9 console's tools (`cars`, `people`, `moves`, `code`, `tests`) for admins (`"admin"`) or turns them off (`"off"`). The default, `"all"`, is as before. The server refuses closed tools too, so a changed game can't get past it, and a player can never drop a car a server script made (#400).
- **The `online` mode is optional.** Add `optional = ["online"]` to `server.toml` to turn it on. Jobs, garage and progress are no longer shipped resources: new servers don't get them, and servers that already have them keep their folders. `tools/stage_online.py` moves their stores into `online`, offline and with a backup. See `optional/online/README.md` (#419). Our public server moves over after the release.
- **Shipped resources only report what happened** (`race:finished`, `sprint:finished`, `turf:taken`, `turf:held`, `bounty:claimed`, `bounty:survived`); `online` pays for them (#419, #422).
- **`empty_world = true`** (or `SIXM_EMPTY_WORLD=1`): no bundled defaults, and games get free roam with the stock map icons, story tabs, cash and shop hidden. Off by default (#454, from FauxSwan227's #448).
- **PostgreSQL** in place of SQLite files with `[database] url`. Each resource gets its own schema and login role. TLS is required for any address that isn't this machine. `db` console commands and daily backups stay SQLite-only (#377).
- **Stream files:** `stream = true` in a resource's `resource.toml` offers the `.ztd` texture files under `stream/` to players. Each player is asked first. Files are checked by hash and by header (128 MB at most), on the server at start and in the game before use. `stream_required` does not refuse an older game. A file that passes every check can still crash the game (#395).
- **No more `429 Too Many Requests` from the server list every minute** on a VPS. The failed router check sent an extra heartbeat right after the regular one; now heartbeats keep 12 s apart (#439).
- **`idle_heartbeat = false`** also turns off the new thinning of standing and seated players (#386).
- **The shipped game modes:**
  - `passive`: `/passive` (holds after 10 s, refused within 60 s of hitting a player), `/safezone add <metres> <name>` (10-500 m, up to 20), `/pvp off` for a peaceful server (#407).
  - `events`: an event every 20 minutes; `/event`, and for admins `/event now`, `/event every <minutes>`, `/event spot add <name>` (#408).
  - `sprint`: `/sprint` to your map marker (0.4-8 km), players within 150 m have 30 s to `/sprint join` (#413).
  - `crews`: `/crew create`, `invite`, `join`, `leave`, `kick`, up to 12 members, no friendly fire, `/c` for crew chat. Admins mark turf with `/turf add <metres> <name>` (30-400 m, up to 12); a crew takes it by holding it alone for 60 s (#412).
  - The game has 20 map marks shared by all resources. Many turfs, crew-mates and other marks can run out.
- **The `online` mode:** wallet, `/job taxi` and `/job delivery` (admins add job points with `/job point add`), `/dealer`, `/buy`, `/garage`, `/garage save`, `/sell`, `/level`, `/daily`, `/top`, `/rank`. Every account change goes through one database transaction (#409, #411, #416, #419, #422, #423).
- **Crash and log reports:** a graphics card stop now reports Windows' reason instead of `unknown` (#406). Low-fps reports count every thread's frames: before, every player was reported at 2 to 7 fps, 6,240 times in 3.5 hours (#405). New log lines: `pose change:` each minute (#404), `ev=carspawn_why` (#452) and `ev=create_line` (#383).

### Server owners, please tell us
- Bounties need 3 players, so we never paid one in the game: tell us if a bounty pays wrong.
- Set `[console]` to `"admin"` and check that players get the one-line refusal and admins don't.
- Pilot gets in, a second player boards within a second: does the helicopter climb for the pilot, with the rotor spinning on the passenger's screen?
- `take_weapon` answering "not carried" while the player still has the weapon (it can happen after a rejoin).
- A passenger moved to the wheel by a server command (`seat.put(car, -1)`): do they get it at once?
- A server's stream textures that don't show, or a game that stops when joining one.

## 📜 For script makers
Client:
- `car.tune({power, top})` and `car.tuned()`: more or less power (0.5-3.0) and top speed (-50% to +100%) for the car you drive, road cars and motorbikes only. In bell-jo's test, power 2 took 0 to 100 km/h from 5.03 s to 2.97 s. Tell us how it feels (#424).
- `car.handling()`: the handling numbers of the car you are in, read only (#399).
- `car.key_locked()`, `car.unlock_keys()`, `car.lock_keys()`: the game's key lock ("Clone Key") on the car you drive. Checked in the game: lock on reads locked, unlock clears it within 5 s. Refused off your own car, in a race and in the story (#431).
- `ped.set({frozen, invincible, move})`: hold your own character still or keep it from harm. `move` has no effect yet and says so as a second value (#432).
- `camera.get()`: where the camera is and where it looks. FiveM's `GetGameplayCamCoord`, `GetGameplayCamRot`, `GetFinalRenderedCamCoord` and friends now give vector3s (#426).
- `camera.set()`, `camera.clear()`, `camera.held()`: a still camera of your own. `ped.face(heading)` turns your player (#378).
- `voice.radio_held()`: true while the player talks on the radio. A read only: it can't open the microphone (#433).
- `seat.leave()`: take your own player out of a car (#380).
- `ammo.count()`: bullets for the weapon in hand, and the most you may carry (#379).
- `skin.outfit({items, replace = true})`: the look is all you wear, a street character's own clothes off too, and put back after (#442, #455). A borrowed model is no longer left bare after a death (#376).
- `peds.place` takes `preset`, `items` and `variants` per person; `peds.presets()` reads their looks (#381, #446).
- `map.load()`, `map.unload()`, `map.loaded()`: show map parts the game keeps hidden, like the UFO (#451).
- `car.looks()`, `car.fit()`, `car.model()`: read a car's parts and fit them on another (#430).
- `teleport.to(..., {direct = true})`: a move without the sky camera, landing in one cut (#453, #457).
- `seat.put(car, -1)`: a passenger can now move to the wheel of a car only they sit in (#397).
- `console_access()`: which F9 tool families this player may use (#400).
- FiveM: `VehToNet`, `NetToVeh`, `NetworkGetNetworkIdFromEntity`, `NetworkGetEntityFromNetworkId` (#398).

Server:
- `take_weapon(id, hash)`, answered on `weapons:taken` (#396).
- `set_join_zone(zone, own?)`: where new players start, for character screens and lobbies (#394).
- `spawn_car(id, model, {version = "..."})`: a car's police or taxi version, for everyone and late joiners (#353).
- `console_access(id)` (#400), `car_model(obj)` (#419).
- Docs: how one Radio key serves several radios (#393).

## 🔧 Under the hood
- CI runs build, unit tests and long-line tests side by side, about half the wait (#385).
- Comments and docs say "the game" or "FiveM" (#445).
- Review fixes for ghost cars and the people hand-over (#435, #436) and for player list levels (#449, #450).

## 🧪 How it was tested
Every pull request passed CI, and main passed its full test run with all of them in. bell-jo's script functions were finished by us (review points, main merged) with one game check on one PC. What needs a second real player, a PS5 or a busy server is listed above for you to report.

Not in this release: #425 (car grip). It crashed the game twice while cornering and waits for an open-road run.

## 🔗 Pull requests
- **PS5:** #443 #444 #456 #458 #459 #462 #463
- **Cars and traffic:** #452 #403 #429 #435 #436 #402 #401 #353
- **Frames:** #460 #410
- **Wheels:** #469 #471 #473 #474 #475
- **Players:** #477 #384 #383 #382 #428 #434 #386
- **Menus and free roam:** #437 #440 #447 #449 #450 #417
- **Game modes:** #407 #408 #409 #411 #412 #413 #416 #419 #422 #423
- **Hosts:** #400 #454 #377 #439 #395 #406 #405 #404
- **Scripts:** #424 #399 #426 #431 #432 #433 #378 #380 #379 #381 #446 #442 #455 #376 #451 #430 #453 #457 #396 #394 #397 #398 #393
- **Project:** #385 #445
