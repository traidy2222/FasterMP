# Map data (preview, no world changes)

Declare `maps = ["maps/yard.map.json"]` in resource.toml. This is **public data**
sent with the resource even without a client script. Use only paths below
`maps/` ending in `.map.json`, with ordinary UI asset filenames. Do not list
them again as scripts, files or UI pages. Without client scripts or a UI page,
a resource declaring maps cannot also declare `files`.

Example format (illustrative hashes, not verified game models):

```json
{"version":1,
 "objects":[{"model":"0x1111111111111111","pos":[10,20,30],"rotation":[0,0,90],
             "solid":true,"frozen":true,"distance":150}],
 "hide":[{"model":"0x2222222222222222","pos":[10,20,30],"radius":1}]}
```

The resource's server scripts can read the validated text with
`maps.read("maps/yard.map.json")`; client scripts use `files.read("maps/yard.map.json")`.
Reload by restarting the resource. No map data is executed or automatically
mounted as a UI asset. These records do **not** spawn or hide anything.

Up to 16 maps, 512 KiB total, 2048 entries total per resource. Each map needs
at least one entry; unused arrays can be omitted. Hashes are nonzero strings
with 16 hex digits after 0x, never Lua numbers. Position: XYZ in metres
(±100000 each), rotation: XYZ in degrees (±360 each), distance: 1–1000 m,
hide radius: 0.1–25 m. These are format bounds, not engine limits.
