# FasterMP Online

FasterMP's own public server game mode, **not** a requirement for other hosts.
It replaces the old jobs, garage, progress and sprint pay. One wallet and
one XP total per player key. The generic save resource owns only place and look.

## Turn it on

Set this at the top level of server.toml, before any table headers:

```toml
optional = ["online"]
```

The server embeds the files. On startup it installs them under resources/online;
host edits stay in place, with upstream changes in the resource update staging
area. Remove the option to stop loading Online without deleting its files.
Use an enabled, private database for online (default SQLite; no shared group).
A fresh installation needs no import. Do not run a second wallet alongside it.

## Upgrading an existing economy

Stop the server and back up both resources and database before enabling.
The resource sandbox cannot read other resources' private stores. From a source
checkout, run the following **once, before the first Online start** with paths
to the stopped server's resources folder and a new private backup directory
outside it (examples relative to the working directory):

```text
python tools/stage_online.py server/resources server/legacy.backup
```

The helper reads jobs, garage and progress store.json, copies their original
bytes into the backup and atomically stages the union in online/store.json.
If one resource genuinely never had a store, explicitly add e.g. --empty garage.
It refuses an existing destination, invalid amounts, or a snapshot above
3,900,000 bytes to leave room for admin edits under the 4 MiB store limit.
Do not start on failure. Keep the backup private. Before starting, move the three
legacy folders intact outside the server's auto-start resources directory.
The updater does not do this for you. Keep the old server stopped.

On startup, Online imports one owner per transaction, including cars, saved
looks, original purchase prices, total XP, streak and daily counters. A source
fingerprint and cursor in imports advance with those rows. Interrupted imports
resume; completed imports do not replace subsequent balances. A mismatch or
database error blocks activation; investigate before restarting. Retain the
staged store alongside the database, including on future restores. Do not
replace it with a new export. Points and dealer overrides remain in the store.
No host files are removed. Do not commit or publish server data.

## Play and configure

- Admins set two or more road stops at least 300 metres apart with /job point
  add NAME. Use /job taxi, /job delivery, /job quit, /money.
- /dealer, /buy NAME, /garage, /garage NAME, /garage save, /sell NAME.
  Change DEALER in config.luau. Default radius 60 m, buy_anywhere false.
  Admin /dealer add NAME, remove NAME, list, reset. Stored overrides including
  an empty list take precedence; no dealers means purchase anywhere.
  Reset clears that override for everyone. Six default map pins are approximate,
  not verified in-game. Coordinates adapted from [GTA VI Landmarks Data](https://map.gtadb.org)
  by gtadb.org and contributors, [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).
  Heights are display placeholders only.
- /level, /daily (UTC), /top, /rank (shows the rank bar). Rank uses the existing progress curve so old
  levels survive. RP and XP are the same total. Tune PROGRESS in config.luau.
- The player list (backtick) shows each player's level next to their name. The roster
  resource asks `level` every 5 s and sends what changed to everyone, one message per check.

## Server API and events

Use call("online", "balance", id), rank(id) (level and total XP), pay(id,
amount, why), charge(id, amount, why), give_xp(id, amount, why) and
did(id, activity, count). Amounts are nonnegative whole numbers. Reads are
committed state or nil while unavailable. A true mutation result means
**accepted**, not durable confirmation. Charge refuses busy or short accounts;
never deliver goods on queue acceptance. Dealer changes and cash commit
together. A database write failure stops that account pending investigation.

Only server events award prizes: race:finished(id,place,starters,name,token),
sprint:finished(id,place,starters,distance,token), bounty:claimed(id,kills),
bounty:survived(id,kills), turf:taken(id), turf:held(id,name). A bounty pays
more for each kill it was set for (PROGRESS.bounty). Race and sprint run
tokens prevent repeated awards during the session. Solo races do not pay. The original solo sprint
prize remains. No other prize resource is needed.

The client sends online:hello. wallet:balance sends the current whole-dollar
balance; online:notice carries rank and toast data. wallet:spent(amount,what)
reports a deduction from the sender only. It never grants an item, credits
any account, or accepts an owner ID. Reports require 1..5,000,000 whole
dollars, at most 5,000,000 per fixed 60-second window per key. Refusals are
logged and the last confirmed balance is resent when available. This protocol
has no purchase proof or transaction ID: duplicate reports can debit twice.
Do not use reports as proof of a server purchase.

## Checks

Run python tools/test_stage_online.py and cargo test -p sixm-server
optional_online_fixture. The latter uses scratch SQLite and loopback clients,
not the game. Before deployment, check dealer markers, saved looks, admin
reset, wallet notices and both job types in a private test server.
