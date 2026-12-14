# SixM resources

Each folder here is a resource. Start with [writing a resource](https://github.com/traidy2222/sixm/blob/main/docs/modding/README.md), then use the **[script and manifest reference](https://github.com/traidy2222/sixm/blob/main/docs/modding/reference.md)** or [eight complete examples](https://github.com/traidy2222/sixm/blob/main/docs/modding/recipes.md).

The [chat resource](chat) has scripts on both sides. The server decides who receives messages; the client draws the chat box. For browser pages see [NUI](https://github.com/traidy2222/sixm/blob/main/NUI.md). For a folder containing a Lua manifest see [porting](https://github.com/traidy2222/sixm/blob/main/docs/modding/fivem.md); check the author's licence before sharing a port.

The server's resources directory defaults to `resources`. Use `resources` in its console to list them, `refresh` to discover folders, and `start <name>`, `stop <name>` or `restart <name>` to manage one. Restart distributes changed client scripts to connected players. See [hosting](../HOSTING.md) for setup.

The [race resource](race/server.luau) runs car races: `/race new` to host, `/race join` to take part. The server owns the race and checks every checkpoint; see the [design](https://github.com/traidy2222/sixm/blob/main/docs/dev/races.md). Tracks saved with `/race save` go in its `store.json`; the ones that come with the server (the `gellhorn` race at Gellhorn Raceway) are in [races.luau](race/races.luau).

The [bug resource](bug/server.luau) accepts `/bug <what happened>` once every 20 seconds per player, taking the first 300 bytes of text. It saves numbered reports in its own `store.json` with location when available, nearby context, a status initially set to `new` and identifying details. Keep the file private. Use `bugs` in the server console for the latest ten.
