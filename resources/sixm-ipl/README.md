# SixM empty-world configuration resource

Copy this resource to `resources/sixm-ipl/` and set `empty_world = true` in
`server.toml`. Keep the folder name `sixm-ipl` because the client exposes the
IPL API to that resource. Edit `config.luau` and run `restart sixm-ipl` in the
server console. Existing configs with only a `placements` list still work.
The server sends the client config to each player, including late joiners.

## Doors and map pins

- Fill `doors` with door IDs from `doorprobe`. A value of `true` locks the
  door and `false` forces it unlocked. Leave a door out of the table so it
  follows the empty-world default or a different resource's policy.
- Fill `map_marks` with `{ x, y, z, kind = "place", label }` entries to mark
  your own locations. SixM shares up to 100 map marks across resources on
  each client. A mark can also have an `icon` name or hash.

Both lists start empty. Door rules and map pins go away when the resource stops.

## IPLs

Every entry in config.luau defaults to `remove = true`. Set `remove = false`
to let the game manage that IPL. The San 4 San studio boards are entry 12.
Other entries are candidates and may affect unrelated map placements.
Restart the resource to apply config edits. The client applies configured
removals on join and checks every five seconds for IPLs becoming active again.
On resource stop it requests placements that the resource removed while active.

Use `iplnear` in F9 to find IPL hashes with cached map bounds within 100 metres.
Pass a radius such as `iplnear 50` to narrow the scan. Results can include
inactive IPLs and IDs outside this config. Distance is to approximate map
chunk bounds. A result at 0m covers your current position.

On localhost, use a result number from the latest scan. For example,
`execute ipl remove #1` removes the first result. Numbers change with each
scan and reset on reconnect. A hash works too, as in
`execute ipl remove DCF8F998364AC4B7`.
Use `execute ipl restore` to undo the trial. You can also use a config index
such as `12`. A trial pauses automatic removal for that hash.

For automatic removal, add `{ hash = "DCF8F998364AC4B7", remove = true },`
to the placements table in config.luau and run `restart sixm-ipl` in the
server console. The updated client accepts up to 256 registered
placements that require removal. Run `execute iplprobe` to check the list.
