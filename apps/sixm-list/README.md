# sixm-list: the server browser

Live at **https://sixm-servers.vercel.app** (Vercel project `sixm-servers`, Upstash Redis for the
listings). `sixm-server --list` and the game use it by default. Redeploy with `vercel deploy
--prod` from this folder. `.env.local` here holds the project's tokens: never commit or show it.

The FasterMP website: servers list themselves here and players find and join them, plus the API
both use. It is a Next.js app (App Router, static pages):

- `/`: the landing page, with live numbers and the busiest servers.
- `/servers`: the server browser. `/index.html` and `/welcome.html` redirect to these.
- `/docs`: playing, hosting and the scripting reference. The functions and events come from
  `app/docs/scripting/reference.js`, which also feeds the searchable index at
  `/docs/scripting/functions`; keep it in step with `docs/modding/reference.md`.
- `routes/heartbeat.js`, `routes/servers.js` and `routes/fluxer.js`: the API handlers (Web
  `Request`/`Response`), served by `app/api/[name]/route.js` and `app/api/fluxer/route.js`.
  `lib/`: checks and storage.

The site doesn't name the game it runs on or any other trademark; keep it that way.

## How it works

- A server started with `sixm-server --list <site> --name "..."` sends a heartbeat every 30 s:
  its name, description, tags, players, max players, port, protocol and certificate fingerprint,
  signed (Ed25519) with the server's own key (`sixm-server.key`). Only that key can change its
  listing. While Redis sync is paused, copies can display rows for 6 minutes from the original
  heartbeat instead of 3. On Vercel production, the first list GET per minute in this state
  tries the deployment's own public list (VERCEL_PROJECT_PRODUCTION_URL, 400 ms, 1 MiB).
  This is best effort: it may reach the same copy. Preview, local and unconfigured hosts
  do not fetch. Display hints confer no ownership and are discarded on successful sync.
  Normally a server is dropped 3 minutes after its last heartbeat, or at once when it stops
  (`gone`). A server sends up to 256 names. When the roster is shortened, `player_count`
  gives the total, bounded by the names shown and `max_players`. Without that field,
  clients count the names as before.
- A server is listed at the address its heartbeats come from, unless it gives
  `--public host[:port]` (a tunnel's address, such as playit.gg's).
- `GET /api/servers` returns the list (cached 5 s at the edge). The page reads it every 15 s.
- A server may have an icon (`list.icon` in its `server.toml`): see [Server icons](#server-icons).
- **Join** opens `sixm://join/<host:port>?fp=<fingerprint>`. With `sixm-server links install`
  done once (Windows, this user only), that runs `sixm-server open <link>`, which checks the link
  strictly and sends `mod sixm join <host:port> <fingerprint>` to the running game. **Copy** puts
  that command on the clipboard instead.
- The game checks the server's certificate against the listed fingerprint on every connection to
  it, so a listing can't send players to a server that stands in for another. A server keeps its
  certificate (`sixm-server.cert`) so the fingerprint stays the same across restarts.
- Limits: one heartbeat per server every 10 s (`HEARTBEAT_MIN_INTERVAL_SECS`), heartbeats timed
  within 5 minutes of the list's clock, a replayed heartbeat is refused; 32 KiB heartbeat body cap
  (`MAX_BODY_BYTES`), per-IP token-bucket rate limits (`HEARTBEAT_RATE_PER_MIN`, `HEARTBEAT_BURST`,
  `LIST_RATE_PER_MIN`, `LIST_BURST`; icons `ICON_RATE_PER_MIN`, `ICON_BURST`, 600 a minute and 300 at
  once by default, so a page of icons comes in one go), at most 20 active servers per IP (`MAX_SERVERS_PER_IP`) and
  2,000 globally (`MAX_SERVERS`); client IP is taken from Vercel's headers or the rightmost
  untrusted `X-Forwarded-For` hop (`TRUSTED_PROXY`); names up to 48 characters, descriptions up to
  300, 8 tags, 256 player names. All text a server sends is shown as text, never as markup.

## Server icons

A host can give a server a picture, shown instead of the initials tile: a still PNG, square, at
most 256×256 and 16 KiB (`ICON_MOST`); 128×128 is what hosts are told to make
(`docs/hosting/server-toml.md`, "Server icon"), since the F8 page draws it at most 44 px wide. A game hands an icon to the F8 page in a message of its own
(at most 32 KiB, base64 included), hence the small cap.

- **The heartbeat** names it by its SHA-256 (`icon`, 64 lower-case hex digits, in the signed
  payload). A value that isn't a hash is dropped; the listing is still taken. When the instance
  doesn't know that the database has the icon, the answer says `"icon": "send"`.
- **`POST /api/icon`** (body: the PNG, `Content-Type: image/png`): the server gives it. The list
  checks it again (`lib/icons.js`, the same rules as `larp_net::list::icon::check`), hashes it, and
  takes it only if a listed server names that hash, so nobody can keep other pictures here (409
  otherwise; the server tries again on its next heartbeat). Rate limited per IP like the list.
- **`GET /api/icon?h=<sha256>`**: the PNG, `Cache-Control: public, max-age=31536000, immutable`
  (the bytes never change for a hash), `nosniff`, a `sandbox` CSP. 404 for one the list hasn't got
  (kept a minute at the edge), 400 for anything that isn't a hash.
- **`/api/servers`** rows carry `icon` (the hash) when the server has one. Clients build the URL
  from it and check that the bytes they get hash to it.
- **Storage:** the same Upstash database, one key per icon (`sixm:icon:<hash>`, base64, kept
  7 days from when it was last given). An instance keeps up to 512 in memory. Giving one is one
  command; reading one this instance hasn't is one more, and the edge keeps what it served, so
  most reads never reach the function. An instance trusts the database has an icon for a day,
  then asks the server for it again, which renews it, so a server listed for weeks keeps it.
  While the database is paused, icons are kept and served from the instance's memory.
- **Hiding one:** put its hash in `blocked-icons.json` (`"icons": [...]`) and redeploy. Its
  servers stay listed, without `icon`, so games and the site show their initials; `/api/icon`
  answers 404 for it and refuses it as an upload. A deploy empties Vercel's edge, so the edge's
  copy goes too. A game that fetched it already keeps it until it restarts. Taking the hash out
  shows the icon again; the host does nothing.
- **Older servers and games:** an older server sends no `icon` and never reads `"icon"` in the
  answer. Older games ignore the field. An older list drops it from the listing, as it does any
  field it doesn't know.

## Fluxer sign-in

`POST /api/fluxer` finishes a game's Fluxer sign-in (`lib/fluxer.js`). The game signs in in the
player's browser (OAuth2 with PKCE, Fluxer sends the code back to `http://127.0.0.1:5368x/fluxer`
on the player's PC) and posts `{ code, verifier, redirect_uri, key, signature }`, signed with its
sixm key. The list swaps the code for a token with the application's secret, reads the account,
revokes the token at once, and answers `{ pass: { data, signature } }`: the account and the
game's key, signed with the list's pass key. Game servers check passes against that key's public
half (`larp_net::fluxer::ISSUER`) and need no secret. At most 6 sign-ins a minute per IP.
`GET /api/fluxer` says whether it is set up, and the pass key's public half.

Both secrets are only in the Vercel project's environment variables, never in a file here:

- `SIXM_FLUXER_CLIENT_SECRET`: the Fluxer application's secret (application
  1581318667008737280).
- `SIXM_FLUXER_PASS_KEY`: the pass key (Ed25519, PKCS#8 DER, base64). Its public half must be
  `ISSUER` in `crates/larp-net/src/fluxer.rs`; a new key means a new sixm release, and passes
  signed with the old one stop working.

The Fluxer application has the redirect URIs `http://127.0.0.1:53682/fluxer`,
`http://127.0.0.1:53683/fluxer` and `http://127.0.0.1:53684/fluxer` registered.

## Run it locally

```
npm ci
node dev.js            # http://127.0.0.1:3000, the site and the API, listings in memory
npm test               # the API's tests
npm run build          # what Vercel runs
```

In the game: `mod sixm site http://127.0.0.1:3000`, `mod sixm servers`, `mod sixm join 1`.


The listings are answered from the function's memory (`app/api/[name]/route.js` serves both
`/api/servers` and `/api/heartbeat`, so that they share it). Rate limits are per instance. Active listing and per-address
caps are enforced locally and again at the shared copy. Run the same limits on every instance.
A request triggers a copy at most once a minute, except that a goodbye copies immediately.
Each copy uses one EVAL with HGETALL and batched changes (internal commands also count).
Goodbyes stay for ten minutes. The hash holds at most MAX_SERVERS plus the larger of 2000 or
MAX_SERVERS records, including goodbyes; at capacity, new keys wait for expiry.

This is best effort while the database refuses requests: each instance uses its own memory and
waits 15 minutes before trying again. Different instances may show different lists. An instance
stopping before a copy can lose a heartbeat; the next normally comes in 30 seconds.

## Deploy to Vercel

1. Create a Vercel project from this folder (`apps/sixm-list` as the root directory), or run
   `vercel deploy` here. `vercel.json` sets the framework to Next.js, which builds with
   `npm run build`; the API routes become functions.
2. Add a database: in the project's **Storage** tab, add **Upstash for Redis** (free plan) and
   connect it to the project. It sets `KV_REST_API_URL` and `KV_REST_API_TOKEN` (or the
   `UPSTASH_REDIS_REST_*` pair); either works. Without it the list lives in memory, which Vercel
   doesn't share between requests, so listings come and go.
3. Redeploy, then check `https://<project>.vercel.app/api/servers` says `"store":"upstash"`.
4. Hosts list there with `sixm-server --list https://<project>.vercel.app ...`; players set
   `mod sixm site https://<project>.vercel.app` once.

## Hosting a public server (the way the first one runs)

1. Install the playit.gg agent (`winget install DevelopedMethods.playit`), claim it with
   `playit setup`, and make a free **UDP** tunnel ("Other software") to local port 30120.
2. `sixm-server --list --public <tunnel address:port> --name "..." --description "..." --tags a,b`.
   Players see the tunnel's address, not the host's.

## Not here yet

- Getting through home routers without port forwarding (UDP hole punching and a relay): that
  needs a machine that speaks UDP, not Vercel. Until then a host forwards UDP to their server's
  port, or uses a UDP tunnel such as playit.gg with `--public`.
- Ping in the browser (browsers can't send UDP); the game could measure it.
