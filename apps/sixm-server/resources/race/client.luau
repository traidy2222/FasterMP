-- Draws the race the server runs and tells it when this car reaches its next
-- checkpoint. The server checks every claim, keeps the standings and decides
-- the finish order; nothing here is trusted.
--
-- The checkpoints are the game's own map markers, made by the client host
-- through `race.marks`. A client without it still races, with the distance
-- to the next checkpoint in the HUD panel.
--
-- Out of a race, each saved race's start is on the map. Where the host has
-- `race.organizers`, a person stands at each race's organizer spot (races
-- whose spots are close share one): E there browses their races, and opens
-- one (or joins it, if it is the one open). The race's blip is then on the
-- organizer, who is the marker: nothing stands on the ground at the start.
-- Elsewhere (no organizer, or a host without them) the start is marked on
-- the ground as well as on the map, and E at it opens the race. In a race, `race.world` holds this
-- game's time, weather and traffic to the race's, `race.seat` puts the
-- player in the race's car (and keeps them in it until they finish),
-- `race.hold` keeps it still until GO, and `race.ghost` lets the racers' cars
-- (all made on the one grid spot) pass through each other until GHOST_FOR
-- seconds after the start and they are apart (a ghost race: the whole way). From GO, `race.respawn` gives
-- the host the last checkpoint passed: a racer who gets out (stuck, missed a
-- checkpoint, crashed) is put back there in the car, repaired, and a ghost
-- for RESET_GHOST seconds. The server can send a racer back the same way.

local PROMPT_REACH = 8     -- metres from a start where E opens the race
local ORGANIZER_REACH = 3  -- metres from an organizer where E talks to them
local BROWSE_REACH = 8     -- metres from an organizer their races stay open
local SHARED_DESK = 4      -- races whose organizers stand this close share one
local STAND_ASIDE = 3      -- metres beside the grid spot a racer is put, by their car's door
local NEAR_GRID = 120      -- metres from the grid spot where a racer is put in the car without a move
local MOVE_AGAIN = 2       -- seconds before a move to the grid that did not start is asked again
local MOVE_TRIES = 6
local SEAT_CHECK = 6       -- seconds after the car came before a racer not in it is moved to it
local NEAR_WAIT = 3        -- seconds a racer near the grid waits for the car before being moved to it
local engine = type(race) == "table" and type(race.marks) == "function"
local locks = type(race) == "table" and type(race.world) == "function"
-- A host with `race.seat` draws only the next checkpoint as a beam, so every
-- checkpoint can be on the map; an older one draws each as a beam.
local seats = type(race) == "table" and type(race.seat) == "function"
local ghosts = type(race) == "table" and type(race.ghost) == "function"
local holds = type(race) == "table" and type(race.hold) == "function"
local respawns = type(race) == "table" and type(race.respawn) == "function" and type(race.resets) == "function"
local RESET_GHOST = 3      -- seconds a racer put back is a ghost to the others
local notices = type(ui) == "table" and type(ui.game_notice) == "function"
-- A host with `race.hud` draws the count to the finish in the look of the
-- game's race HUD (progress, place, clock); the text panel stays for the
-- lobby, and for hosts without it.
local looks = type(race) == "table" and type(race.hud) == "function"
local organizing = type(race) == "table" and type(race.organizers) == "function"

-- Says something with the game's own notice of `kind` (big, toast, tip, card
-- or banner) where the game has them, else as `plain` (or the title) in
-- sixm's own.
local function say(kind, title, line, ms, plain)
    if notices then
        local ok, shown = pcall(ui.game_notice, kind, title, line, ms / 1000)
        if ok and shown then return end
    end
    ui.notify(plain or title, ms)
end
local GHOST_FOR = 10       -- seconds after GO the racers' cars stay ghosts
local current = nil
local shown = ""
local lastHud = -1
local lastCount = nil
local starts = {}          -- saved races' start lines: {name, x, y, z}
local lobby = nil          -- the name of the race open to join, if any
local near = nil           -- the start (or organizer) this player is standing at
local desks = {}           -- organizers: {x, y, z, heading, races = {start, ...}}
local stood = false        -- the host stands the organizers (race.organizers took them)
-- Whether a desk's organizer is known to work: standing, and with the game's
-- interaction on them where it is used. A host that does not say: as it stands.
local function working(desk)
    if desk == nil or not stood then return false end
    if type(race.organizer_states) ~= "function" then return true end
    return desk.state == "ready"
end
local deskMarks = true     -- the host takes "organizer" marks (false once it refused one)
local browsing = nil       -- talking to an organizer: {desk, pick}
local asked = -10          -- when E was last sent
local defining = nil       -- an admin's race being defined: {name, checkpoints, started}
local pointed = -10        -- when E (or D-pad left) last asked for a point

local function mine()
    local m = me()
    local p = m and player(m.id)
    return p and p.pos
end

local function flat(a, b)
    local dx, dy = a.x - b.x, a.y - b.y
    return math.sqrt(dx * dx + dy * dy)
end

local function clock(ms)
    local t = math.max(0, math.floor(ms / 100))
    return string.format("%d:%02d.%d", t // 600, (t // 10) % 60, t % 10)
end

local function ordinal(n)
    local tail = if n % 100 >= 11 and n % 100 <= 13 then "th"
        else ({"st", "nd", "rd"})[n % 10] or "th"
    return tostring(n) .. tail
end

-- What the map should show: before the start, your grid spot and the first
-- checkpoint; while racing, the next checkpoint and the one after it.
local function wanted(r)
    local out = {}
    local pts = r.points
    local function add(i, kind)
        local p = pts[i]
        if p then
            -- The finish stands as a beam only once it is the one to drive to.
            table.insert(out, {x = p.x, y = p.y, z = p.z, kind = if i == #pts and kind == "next" then "finish" else kind,
                label = if i == #pts then "Finish" else string.format("Checkpoint %d", i - 1)})
        end
    end
    if r.finished then return out end
    if r.state ~= "running" then
        if r.grid then table.insert(out, {x = r.grid.x, y = r.grid.y, z = r.grid.z, kind = "grid", label = "Your grid spot"}) end
        if #pts >= 2 then add(2, "next") elseif pts[1] then
            table.insert(out, {x = pts[1].x, y = pts[1].y, z = pts[1].z, kind = "grid", label = "Start line"})
        end
        if seats then for i = 3, #pts do add(i, "after") end end
    else
        add(r.next, "next")
        local last = if seats then #pts else math.min(#pts, r.next + 1)
        for i = r.next + 1, last do add(i, "after") end
    end
    return out
end

-- Out of a race, where the races are: at each organizer standing (`at_desks`)
-- its races' blip, nothing on the ground; at each other race's start, the
-- start's blip and marker.
local function start_marks(list, at_desks)
    if at_desks then
        for _, d in desks do
            if d.state ~= "failed" then
                table.insert(list, {x = d.x, y = d.y, z = d.z, kind = "organizer",
                    label = if #d.races == 1 then "Race: " .. d.races[1].name else string.format("Races: %d", #d.races)})
            end
        end
    end
    for _, s in starts do
        -- Marked at its organizer unless they could not be stood there.
        if not (at_desks and s.desk and s.desk.state ~= "failed") then
            table.insert(list, {x = s.x, y = s.y, z = s.z, kind = "start", label = "Race: " .. s.name})
        end
    end
    return list
end

local function key_of(list)
    local key = ""
    for _, m in list do key ..= string.format("%s %.1f %.1f %.1f;", m.kind, m.x, m.y, m.z) end
    return key
end

local function draw_marks()
    if not engine then return end
    local function now(at_desks)
        local list = if current then wanted(current) else {}
        return if current then list else start_marks(list, at_desks)
    end
    local list = now(stood and deskMarks)
    local key = key_of(list)
    if key == shown then return end
    local ok, done = pcall(race.marks, list)
    if not ok and stood and deskMarks and not current then
        -- A host from before organizer marks: each start marked, as before.
        deskMarks = false
        list = now(false)
        key = key_of(list)
        ok, done = pcall(race.marks, list)
    end
    -- A host from before race starts takes four marks and no "start".
    if not ok then
        local four = {}
        for _, m in list do
            if #four < 4 and m.kind ~= "start" and m.kind ~= "organizer" then table.insert(four, m) end
        end
        ok, done = pcall(race.marks, four)
    end
    if ok and done then shown = key end
end

local function lock_world(settings)
    if not locks then return end
    if type(settings) == "table" then
        pcall(race.world, {hour = settings.hour, minute = settings.minute, weather = settings.weather,
            traffic = settings.traffic == true})
    else
        pcall(race.world, nil)
    end
end

-- How far along the track this racer is, 0 to 1: the checkpoints passed
-- and the way to the next, by the straight lines between them.
local function progress(r)
    if r.finished then return 1 end
    if r.state ~= "running" then return 0 end
    local total, done = 0, 0
    for i = 2, #r.points do
        local leg = flat(r.points[i - 1], r.points[i])
        total += leg
        if i < r.next then done += leg end
    end
    if total <= 0 then return 0 end
    local from, to, pos = r.points[r.next - 1], r.points[r.next], mine()
    if from and to and pos then
        local leg = flat(from, to)
        done += math.clamp(leg - flat(pos, to), 0, leg)
    end
    return math.clamp(done / total, 0, 1)
end

-- This racer's place and how many race, from the server's standings.
local function standing(r)
    if r.finished then return r.finished.place, if r.rows then math.max(#r.rows, r.finished.place) else r.finished.place end
    if not r.rows or #r.rows == 0 then return 1, 1 end
    for _, row in r.rows do
        if row.id == r.me then return row.place, #r.rows end
    end
    return #r.rows, #r.rows
end

-- The count to the finish in the game's look; false where the host has
-- none (or no longer draws it), for the text panel to show instead.
local function look(r)
    if not looks then return false end
    if r.state ~= "countdown" and r.state ~= "running" then
        pcall(race.hud, nil)
        return false
    end
    local place, racers = standing(r)
    local ms, running = 0, false
    if r.finished then
        ms = r.finished.ms
    elseif r.state == "running" and r.goAt then
        ms, running = math.max(0, (now() - r.goAt) * 1000), true
    end
    local ok, shown = pcall(race.hud, {progress = progress(r), place = place, racers = racers, ms = ms, running = running})
    return ok and shown == true
end

-- The lobby in a box in the game's look at the top right: the race, how many
-- racers are in, and a meter filling to the start. False where the host has
-- none.
local lobbies = type(race) == "table" and type(race.lobby) == "function"
local function lobby_look(r)
    if not lobbies then return false end
    local racers = if r.rows and #r.rows > 0 then #r.rows else 1
    local ms = if r.closesAt then math.max(0, (r.closesAt - now()) * 1000) else nil
    local ok, shown = pcall(race.lobby, {title = r.name or "Race", racers = racers, ms = ms,
        total = if r.lobbyFor then r.lobbyFor * 1000 else nil})
    return ok and shown == true
end

local function hud()
    local r = current
    if not r then
        if looks then pcall(race.hud, nil) elseif lobbies then pcall(race.lobby, nil) end
        return ui.hide("hud")
    end
    if r.state == "lobby" and lobby_look(r) then return ui.hide("hud") end
    if look(r) then return ui.hide("hud") end
    local rows = {{band = "title", spans = {{0, "Race", "heading"}, {14, r.state, "dim"}}}}
    local total = math.max(0, #r.points - 1)
    if r.state == "running" and not r.finished then
        table.insert(rows, {spans = {{0, "Time", "dim"}, {14, clock((now() - r.goAt) * 1000), "value"}}})
    end
    if r.finished then
        table.insert(rows, {spans = {{0, "Finished", "good"}, {14, string.format("%s %s", ordinal(r.finished.place), clock(r.finished.ms)), "good"}}})
    else
        table.insert(rows, {spans = {{0, "Checkpoint", "dim"}, {14, string.format("%d/%d", math.max(0, math.min(r.next - 2, total)), total), "value"}}})
        local pos, target = mine(), r.points[if r.state == "running" then r.next else 2]
        if pos and target then
            table.insert(rows, {spans = {{0, "Next", "dim"}, {14, string.format("%d m", math.floor(flat(pos, target))), "value"}}})
        end
    end
    if r.rows then
        table.insert(rows, {band = "rule", spans = {}})
        for i, row in r.rows do
            if i > 8 then break end
            local right = if row.done then clock(row.ms) else string.format("cp %d", row.cp)
            local who = if row.id == r.me then "accent" else "text"
            table.insert(rows, {spans = {{0, string.format("%d %s", row.place, row.name), who}, {22, right, "dim"}}})
        end
    end
    ui.show("hud", 30, rows)
end

local function seat(car)
    if seats then pcall(race.seat, car) end
end

local function ghost(on)
    if ghosts then pcall(race.ghost, on) end
end

local function hold(on)
    if holds then pcall(race.hold, on) end
end

-- The race's cars, the only ones made ghosts (nil: any car here).
local function ghost_only(cars)
    if type(race) == "table" and type(race.ghost_only) == "function" then pcall(race.ghost_only, cars) end
end

-- Where this racer goes back to with `next` as their next checkpoint: the
-- last one passed, facing the next; before the first, the grid. As the
-- server's `back_point`.
local function back_place(r, next)
    local a, b = r.points[next - 1], r.points[next]
    if next <= 2 or not a then
        a, b = r.grid, r.points[2]
        if not a then return nil end
        local s0 = r.points[1]
        if s0 and b and flat(s0, b) > 0.001 then
            return {x = a.x, y = a.y, z = a.z, heading = math.deg(math.atan2(-(b.x - s0.x), b.y - s0.y)) % 360}
        end
        return {x = a.x, y = a.y, z = a.z, heading = 0}
    end
    local h = 0
    if b and flat(a, b) > 0.001 then h = math.deg(math.atan2(-(b.x - a.x), b.y - a.y)) % 360 end
    return {x = a.x, y = a.y, z = a.z, heading = h}
end

-- The host's reset point, from the next checkpoint the server has agreed;
-- `now` puts the racer there at once.
local function respawn(r, now)
    if not respawns then return end
    if r then
        local at = back_place(r, r.back or 2)
        if at then pcall(race.respawn, at, now == true) end
    else
        pcall(race.respawn, nil)
    end
end

-- A host with the game's own prompts, focus and list menu: the organizer is
-- talked to as the game's people are. Off for good once any of it fails.
local native_failed = false
local function natively()
    return organizing and not native_failed and type(race.focused) == "function" and type(race.prompt) == "function"
        and type(race.prompt_pressed) == "function" and type(race.menu) == "function"
        and type(race.menu_pressed) == "function" and type(race.menu_ok) == "function" and race.menu_ok()
end

-- A host with the game's own interactions on people: each organizer has one
-- ("Browse races"), shown by the game as on its own people, and pressing it
-- opens their races. Off for good once setting it fails.
local interaction_failed = false
local function interacting()
    return organizing and not interaction_failed and type(race.organizer_prompt) == "function"
        and type(race.organizer_pressed) == "function"
end

-- The interaction's words asked for, set only when they change.
local offered = nil
local function offer(words)
    if words == offered or not interacting() then return end
    local ok, done = pcall(race.organizer_prompt, words)
    if ok and done then offered = words else interaction_failed = true end
end

-- The game prompt asked for ("words|button"), set only when it changes.
local prompting = nil
local function game_prompt(words, button)
    local key = if words then words .. "|" .. (button or "use") else nil
    if key == prompting then return true end
    local ok, done = pcall(race.prompt, words, button)
    if ok and done then
        prompting = key
        return true
    end
    native_failed = true
    return false
end

-- The chosen race's details in the game's tip, posted when they change.
local tipped = nil
local function tip(chosen, verb)
    local parts = {}
    if chosen.checkpoints then table.insert(parts, chosen.checkpoints .. " checkpoints") end
    if chosen.car and not string.match(chosen.car, "^%x+$") then table.insert(parts, chosen.car) end
    if chosen.time then table.insert(parts, chosen.time .. (if chosen.weather then ", " .. chosen.weather else "")) end
    if chosen.ghost then table.insert(parts, "no collisions") end
    if not verb then table.insert(parts, "another race is on") end
    local line = table.concat(parts, " · ")
    if tipped == chosen.name .. line then return end
    tipped = chosen.name .. line
    if notices then pcall(ui.game_notice, "tip", chosen.name, line, 30) end
end

-- Stops browsing an organizer's races, giving the game its keys back.
local function stop_browsing()
    if browsing then
        if browsing.shown then pcall(race.menu, nil) end
        if tipped then
            tipped = nil
            if notices then pcall(ui.game_notice, "tip", "", nil) end
        end
        if not browsing.native then input.capture(false) end
        browsing = nil
    end
end

-- Away from organizers: no browsing, and no game prompt.
local function leave_desk()
    stop_browsing()
    if prompting then game_prompt(nil) end
end

local function clear()
    leave_desk()
    if current then seat(nil) ghost(false) ghost_only(nil) hold(false) respawn(nil) end
    current, lastCount = nil, nil
    lock_world(nil)
    draw_marks()
    if looks then pcall(race.hud, nil) elseif lobbies then pcall(race.lobby, nil) end
    ui.hide("hud")
end

-- Defining a race (admins): what it has so far, and E (or D-pad left on a
-- pad sixm can read) adds a point where the car is, as /race cp does.
local function define()
    local d = defining
    local rows = {{band = "title", spans = {{0, "Defining", "heading"}, {14, d.name, "value"}}}}
    if d.started then
        table.insert(rows, {spans = {{0, "Checkpoints", "dim"}, {14, tostring(d.checkpoints), "value"}}})
        table.insert(rows, {spans = {{0, "E: add a checkpoint", "accent"}}})
    else
        table.insert(rows, {spans = {{0, "E: set the start line", "accent"}}})
    end
    table.insert(rows, {spans = {{0, "/race save when done", "dim"}}})
    ui.show("hud", 30, rows)
    if now() - pointed > 0.5 and not input.overlay_busy()
        and (input.pressed("e") or type(input.pad_pressed) == "function" and input.pad_pressed("left")) then
        pointed = now()
        net.emit("race:cp")
    end
end

local function pressed(key, pad)
    return input.pressed(key) or (type(input.pad_pressed) == "function" and input.pad_pressed(pad))
end

-- The game's list menu shows this many rows: an organizer with more lists
-- them in sixm's panel, which shows them all.
local MENU_ROWS = 12

-- In the game's menu one press can reach us twice: as its button and as the
-- key, on the same frame or the next. Each action counts once in that time.
local DOUBLE_WITHIN = 0.15
local acted = {}
local function act(action, button, key)
    if not (button or key) then return false end
    local t = now()
    if acted[action] and t - acted[action] < DOUBLE_WITHIN then return false end
    acted[action] = t
    return true
end

-- Whether a desk's races fit the game's menu.
local function fits_menu(desk)
    return #desk.races <= MENU_ROWS
end

-- Browsing in the game's menu, but the organizer's races no longer fit it
-- (more saved while it was open): on in sixm's panel instead, which takes
-- the keys.
local function to_panel()
    local b = browsing
    if not b or not b.native or fits_menu(b.desk) then return end
    if b.shown then pcall(race.menu, nil) end
    if tipped then
        tipped = nil
        if notices then pcall(ui.game_notice, "tip", "", nil) end
    end
    b.native, b.shown, b.lit = false, nil, nil
    input.capture(true)
end

-- What can be done with a race from its organizer, now.
local function verb_for(name)
    return if lobby == name then "join" elseif lobby then nil else "start"
end

-- Talking to an organizer: their races, one chosen with its details, and
-- E (or A) to start or join it.
local function browse(desk)
    local b = browsing
    local count = #desk.races
    if count == 0 then return stop_browsing() end
    if pressed("escape", "b") or pressed("backspace", "b") then
        stop_browsing()
        return
    end
    if pressed("up", "up") then b.pick = (b.pick - 2) % count + 1 end
    if pressed("down", "down") then b.pick = b.pick % count + 1 end
    b.pick = math.clamp(b.pick, 1, count)
    local chosen = desk.races[b.pick]
    local verb = verb_for(chosen.name)
    -- The races in the game's own list menu where this build has it, with
    -- the chosen one's details beside it; else all of it in the panel.
    if not b.panel and type(race.menu) == "function" and count <= MENU_ROWS then
        local names = {}
        for _, s in desk.races do
            table.insert(names, if lobby == s.name then s.name .. " (open)" else s.name)
        end
        local shown = table.concat(names, "\n")
        if shown ~= b.shown then
            if race.menu(names, b.pick) then b.shown, b.lit = shown, b.pick else b.panel = true end
        elseif b.pick ~= b.lit then
            race.menu_highlight(b.pick)
            b.lit = b.pick
        end
        if type(race.menu_ok) == "function" and not race.menu_ok() then
            b.panel, b.shown = true, nil
        end
    end
    local rows = {{band = "title", spans = {{0, if b.shown then chosen.name else "Race organizer", "heading"}}}}
    if not b.shown then
        for i, s in desk.races do
            local open = if lobby == s.name then "open" else ""
            table.insert(rows, {spans = {{0, (if i == b.pick then "> " else "  ") .. s.name, if i == b.pick then "accent" else "value"},
                {24, open, "dim"}}})
        end
        table.insert(rows, {spans = {{0, "", "dim"}}})
    end
    table.insert(rows, {spans = {{0, "Checkpoints", "dim"}, {14, tostring(chosen.checkpoints or "?"), "value"}}})
    if chosen.car then table.insert(rows, {spans = {{0, "Car", "dim"}, {14, chosen.car, "value"}}}) end
    if chosen.time then
        table.insert(rows, {spans = {{0, "Time", "dim"}, {14, chosen.time .. (if chosen.weather then ", " .. chosen.weather else ""), "value"}}})
    end
    if chosen.ghost then table.insert(rows, {spans = {{0, "No collisions", "dim"}}}) end
    table.insert(rows, {spans = {{0, "", "dim"}}})
    table.insert(rows, {spans = {{0, if verb then "E to " .. verb .. " it" else "Another race is on", if verb then "accent" else "dim"}}})
    table.insert(rows, {spans = {{0, if count > 1 then "Up/Down to choose, Esc to leave" else "Esc to leave", "dim"}}})
    ui.show("hud", 30, rows)
    if verb and now() - asked > 0.3 and pressed("e", "a") then
        asked = now()
        stop_browsing()
        net.emit("race:open", chosen.name)
    end
end

-- Talking to an organizer the game's way: their races in the game's list
-- menu, chosen with its menu buttons (or the arrows, Enter and Esc), the
-- chosen one's details in its tip.
local function browse_natively(desk)
    local b = browsing
    local count = #desk.races
    if count == 0 then return stop_browsing() end
    local button = race.menu_pressed()
    local names = {}
    for _, s in desk.races do
        table.insert(names, if lobby == s.name then s.name .. " (open)" else s.name)
    end
    local shown = table.concat(names, "\n")
    -- This menu holds no keys itself: while a panel of another resource does,
    -- what is pressed is for that one.
    local ours = not input.overlay_busy()
    -- Other rows than those on the screen: the same race stays chosen, and
    -- what was pressed was meant for the old ones.
    local fresh = b.shown ~= nil and shown ~= b.shown
    if fresh then
        for i, s in desk.races do
            if s.name == b.name then b.pick = i end
        end
    end
    if ours and act("back", button == "back", pressed("escape", "b") or pressed("backspace", "b")) then return stop_browsing() end
    if ours and not fresh then
        if act("up", button == "up", pressed("up", "up")) then b.pick = (b.pick - 2) % count + 1 end
        if act("down", button == "down", pressed("down", "down")) then b.pick = b.pick % count + 1 end
    end
    b.pick = math.clamp(b.pick, 1, count)
    if shown ~= b.shown then
        if not race.menu(names, b.pick) then native_failed = true return stop_browsing() end
        b.shown, b.lit = shown, b.pick
    elseif b.pick ~= b.lit then
        race.menu_highlight(b.pick)
        b.lit = b.pick
    end
    if not race.menu_ok() then native_failed = true return stop_browsing() end
    local chosen = desk.races[b.pick]
    b.name = chosen.name
    local verb = verb_for(chosen.name)
    tip(chosen, verb)
    if ours and not fresh and verb and now() - asked > 0.3 and act("accept", button == "accept", pressed("return", "a")) then
        asked = now()
        stop_browsing()
        net.emit("race:open", chosen.name)
    end
end

-- At an organizer the game's way: their interaction (or, on a host without
-- those, the game's prompt to focus on them, then, focused, to browse their
-- races).
local function organizer_natively(at)
    if near ~= at then ui.hide("hud") end
    near = at
    if browsing then
        if prompting then game_prompt(nil) end
        return browse_natively(at)
    end
    if interacting() then
        if prompting then game_prompt(nil) end
        return
    end
    local hit = race.prompt_pressed()
    local focus = race.focused()
    local focused = focus ~= nil and desks[focus] == at
    local was = prompting
    if focused then game_prompt("Browse races") else game_prompt("Race organizer", "focus") end
    if focused and hit and was == "Browse races|use" and now() - asked > 0.5 then
        asked = now()
        browsing = {desk = at, pick = 1, native = fits_menu(at)}
        for i, s in at.races do
            if lobby == s.name then browsing.pick = i end
        end
        if not browsing.native then input.capture(true) end
    end
end

-- At an organizer, out of a race: the prompt to talk to them, then their
-- races.
local function organizer_prompt(pos)
    offer("Browse races")
    -- An organizer's interaction pressed: their races, in the game's menu
    -- where it has one, else in sixm's panel.
    if interacting() then
        local ok, hit = pcall(race.organizer_pressed)
        local d = if ok and type(hit) == "number" then desks[hit] else nil
        if d and not browsing and now() - asked > 0.5 then
            asked = now()
            browsing = {desk = d, pick = 1, native = natively() and fits_menu(d)}
            for i, s in d.races do
                if lobby == s.name then browsing.pick = i end
            end
            if not browsing.native then input.capture(true) end
        end
    end
    local at = nil
    if pos then
        for _, d in desks do
            local reach = if browsing and browsing.desk == d then BROWSE_REACH else ORGANIZER_REACH
            if working(d) and flat(pos, d) <= reach and math.abs(pos.z - d.z) <= 4 then at = d break end
        end
    end
    if not at or (browsing and browsing.desk ~= at) then
        stop_browsing()
    end
    if not at then
        if prompting then game_prompt(nil) end
        return false
    end
    if (natively() or interacting()) and not (browsing and not browsing.native) then organizer_natively(at) return true end
    if prompting then game_prompt(nil) end
    near = at
    if browsing then browse(at) return true end
    local open = nil
    for _, s in at.races do
        if lobby == s.name then open = s.name end
    end
    local rows = {{band = "title", spans = {{0, "Race organizer", "heading"}}}}
    table.insert(rows, {spans = {{0, "Press E to browse races", "accent"}}})
    table.insert(rows, {spans = {{0, if open then "The " .. open .. " race is open"
        elseif #at.races == 1 then "1 race here" else #at.races .. " races here", "dim"}}})
    ui.show("hud", 30, rows)
    if now() - asked > 0.5 and not input.overlay_busy() and pressed("e", "a") then
        asked = now()
        browsing = {desk = at, pick = 1}
        for i, s in at.races do
            if lobby == s.name then browsing.pick = i end
        end
        input.capture(true)
    end
    return true
end

-- The host's word on each organizer ("ready", "failed", "waiting"); the map
-- is drawn again when it changes.
local function read_desk_states()
    if not organizing or type(race.organizer_states) ~= "function" or #desks == 0 then return end
    local ok, states = pcall(race.organizer_states)
    if not ok or type(states) ~= "table" then return end
    local changed = false
    for i, d in desks do
        local st = if type(states[i]) == "string" then states[i] else "waiting"
        if d.state ~= st then d.state, changed = st, true end
    end
    if changed then draw_marks() end
end

-- At a race's start, out of a race: the prompt to open or join it. Where the
-- race's organizer works, they are the way in instead; until then (or a
-- server from before organizers, which sends none) E at the start line.
local function prompt()
    local pos = mine()
    read_desk_states()
    if organizing and #desks > 0 and organizer_prompt(pos) then return end
    local at = nil
    if pos then
        for _, s in starts do
            if not working(s.desk) and flat(pos, s) <= PROMPT_REACH and math.abs(pos.z - s.z) <= 10 then at = s break end
        end
    end
    if not at then
        if near then near = nil ui.hide("hud") end
        return
    end
    near = at
    local verb = verb_for(at.name)
    local rows = {{band = "title", spans = {{0, "Race", "heading"}, {14, at.name, "value"}}}}
    if verb then
        table.insert(rows, {spans = {{0, "Press E to " .. verb .. " it", "accent"}}})
    else
        table.insert(rows, {spans = {{0, "Another race is on", "dim"}}})
    end
    ui.show("hud", 30, rows)
    if verb and now() - asked > 2 and not input.overlay_busy() and input.pressed("e") then
        asked = now()
        net.emit("race:open", at.name)
    end
end

local function points(list)
    local out = {}
    if type(list) ~= "table" then return out end
    for i, p in list do
        if type(p) ~= "table" then return {} end
        out[i] = {x = p[1], y = p[2], z = p[3]}
    end
    return out
end

-- Each race's organizer spot, races sharing one where they are close; the
-- host told who stands where.
local function place_organizers()
    desks = {}
    for _, s in starts do
        local o = s.organizer
        if o then
            local desk = nil
            for _, d in desks do
                if flat(d, o) <= SHARED_DESK and math.abs(d.z - o.z) <= 4 then desk = d break end
            end
            if not desk then
                desk = {x = o.x, y = o.y, z = o.z, heading = o.heading, races = {}}
                table.insert(desks, desk)
            end
            table.insert(desk.races, s)
            s.desk = desk
        end
    end
    if browsing then
        -- Still there, by place: the list may have changed under it.
        local was = browsing.desk
        browsing.desk = nil
        for _, d in desks do
            if flat(d, was) <= 0.1 then browsing.desk = d end
        end
        if not browsing.desk then stop_browsing() else to_panel() end
    end
    if organizing then
        local list = {}
        for _, d in desks do table.insert(list, {x = d.x, y = d.y, z = d.z, heading = d.heading}) end
        local ok, took = pcall(race.organizers, list)
        stood = ok and took == true
    end
end

local function number(v) return type(v) == "number" and v == v and math.abs(v) < 1e7 end

net.on("race:starts", function(list, open)
    starts = {}
    if type(list) == "table" then
        for _, s in list do
            if type(s) == "table" and type(s.name) == "string" and type(s.x) == "number"
                and type(s.y) == "number" and type(s.z) == "number" then
                local o = s.organizer
                local organizer = if type(o) == "table" and number(o.x) and number(o.y) and number(o.z)
                    then {x = o.x, y = o.y, z = o.z, heading = if number(o.heading) then o.heading else 0} else nil
                table.insert(starts, {name = s.name, x = s.x, y = s.y, z = s.z, organizer = organizer,
                    checkpoints = if type(s.checkpoints) == "number" then s.checkpoints else nil,
                    car = if type(s.car) == "string" then s.car else nil,
                    time = if type(s.time) == "string" then s.time else nil,
                    weather = if type(s.weather) == "string" then s.weather else nil,
                    ghost = s.ghost == true})
            end
        end
    end
    lobby = if type(open) == "string" then open else nil
    place_organizers()
    draw_marks()
end)

net.on("race:draft", function(name, checkpoints, started)
    if type(name) == "string" then
        defining = {name = name, checkpoints = if type(checkpoints) == "number" then checkpoints else 0,
            started = started == true}
    elseif defining then
        defining = nil
        if not current then ui.hide("hud") end
    end
end)

-- Beside the racer's grid spot, by the car's door. Asked again from the
-- tick while it does not start (a move is refused while, say, the game has
-- not confirmed the seat of a car the racer is in).
local function move_to_grid(r)
    local a, b = r.points[1], r.points[2]
    local dx, dy = 0, 1
    if a and b and flat(a, b) > 0.001 then dx, dy = (b.x - a.x) / flat(a, b), (b.y - a.y) / flat(a, b) end
    r.moveTo = {x = r.grid.x - dy * STAND_ASIDE, y = r.grid.y + dx * STAND_ASIDE, z = r.grid.z}
    r.movedAt, r.moves = now(), (r.moves or 0) + 1
    teleport.to(r.moveTo.x, r.moveTo.y, r.moveTo.z)
end

net.on("race:track", function(serial, list, radius, grid, name, settings)
    local m = me()
    if not current or current.serial ~= serial then
        current = {serial = serial, state = "lobby", next = 2, me = m and m.id}
        near = nil
        leave_desk()
        -- The racers' cars are all made on one spot: ghosts until the start.
        ghost(true)
        local joined = string.format("You joined the %s race.", tostring(name))
        say("tip", joined .. " Get out of the car to go back to your last checkpoint.", nil, 6000, joined)
    end
    current.name = tostring(name)
    current.points = points(list)
    current.radius = if type(radius) == "number" then radius else 12
    current.grid = if type(grid) == "table" then {x = grid[1], y = grid[2], z = grid[3]} else nil
    -- Once: the race's car comes on the grid spot, facing up the track.
    -- Near it (as from the organizer), the racer is put in it where they
    -- are: a move would hold the car back until it settles (6 s), as their
    -- game makes no shared car meanwhile. Further away, they are moved
    -- beside it first (the driver's side).
    if current.grid and not current.placed and current.state == "lobby" then
        current.placed = true
        local pos = mine()
        if pos and flat(pos, current.grid) <= NEAR_GRID and math.abs(pos.z - current.grid.z) <= 40 then
            current.near, current.nearAt = true, now()
            net.emit("race:here", serial)
        else
            move_to_grid(current)
        end
    end
    -- A ghost race: the cars pass through each other the whole way.
    current.ghostAll = type(settings) == "table" and settings.ghost == true
    lock_world(settings)
    draw_marks()
end)

net.on("race:car", function(serial, car)
    local r = current
    if not r or r.serial ~= serial or type(car) ~= "number" or r.car == car then return end
    r.car, r.awaitingCar, r.carAt = car, nil, now()
    -- In it as soon as it is here: the game waits for a move to the grid
    -- to land, and makes no shared car before (one from before this build
    -- makes none until the move has settled).
    seat(car)
    -- Still until GO: no jumping the start.
    if r.state ~= "running" then hold(true) end
end)

-- The server could not make the car this far off (a server program from
-- before): moved to the grid now.
net.on("race:move", function(serial)
    local r = current
    if not r or r.serial ~= serial or r.car or r.moveTo or r.state == "running"
        or (r.goAt and now() >= r.goAt) then return end
    r.near = nil
    move_to_grid(r)
end)

net.on("race:cars", function(serial, cars)
    local r = current
    if not r or r.serial ~= serial or type(cars) ~= "table" then return end
    local ids = {}
    for _, c in cars do
        if type(c) == "number" then table.insert(ids, c) end
    end
    ghost_only(ids)
end)

net.on("race:countdown", function(serial, ms)
    local r = current
    if not r or r.serial ~= serial or type(ms) ~= "number" then return end
    -- The server started counting half a round trip before this arrived.
    local session = roster_session()
    local late = if session and type(session.latency) == "number" then session.latency / 2000 else 0
    r.state, r.goAt, r.next = "countdown", now() + ms / 1000 - late, 2
    draw_marks()
end)

net.on("race:progress", function(serial, n, ok)
    local r = current
    if not r or r.serial ~= serial or type(n) ~= "number" then return end
    -- What the server has agreed is where a reset goes back to.
    if ok and n > (r.back or 2) then
        r.back = n
        if r.going then respawn(r) end
    end
    -- An accepted hit only ever moves us on; a refused one puts us back.
    if ok and n <= r.next then return end
    r.next = n
    draw_marks()
end)

-- The server sent us back (a teleport, or out of the race's car).
net.on("race:back", function(serial, n)
    local r = current
    if not r or r.serial ~= serial or type(n) ~= "number" or r.finished then return end
    r.next, r.back = n, n
    respawn(r, true)
    draw_marks()
end)

net.on("race:standings", function(serial, state, rows, closes)
    local r = current
    if not r or r.serial ~= serial then return end
    if type(rows) == "table" then r.rows = rows end
    -- A server from before it sends no time: the lobby shows none.
    if state == "lobby" and type(closes) == "number" and closes == closes then
        r.closesAt = now() + math.clamp(closes, 0, 600)
        -- How long it is open: the most left that was ever said.
        r.lobbyFor = math.max(r.lobbyFor or 0, math.clamp(closes, 0, 600))
    end
    if state == "running" and r.state ~= "running" then
        r.state = "running"
        r.goAt = r.goAt or now()
        draw_marks()
    end
end)

net.on("race:finish", function(serial, id, name, place, ms)
    local r = current
    if not r or r.serial ~= serial then return end
    if id == r.me then
        r.finished = {place = place, ms = ms}
        -- Done: free to get out.
        seat(nil)
        draw_marks()
        say("big", ordinal(place), clock(ms), 8000, string.format("You finished %s in %s!", ordinal(place), clock(ms)))
    else
        say("toast", string.format("%s finished %s.", tostring(name), ordinal(place)), nil, 3000)
    end
end)

net.on("race:end", function(serial, reason)
    if not current or current.serial ~= serial then return end
    clear()
    if type(reason) == "string" and reason ~= "" then say("toast", reason, nil, 5000) end
end)

on("tick", function()
    local r = current
    if not r then
        if defining then offer(nil) return define() end
        return prompt()
    end
    offer(nil)
    local t = now()
    -- A move to the grid ends on arrival, settled or not (seated, the racer
    -- may drive off before it settles), and at GO: one asked again later
    -- would put them back at the start mid-race. GO counts from its moment,
    -- before this tick switches the count to running further down.
    local going = r.state == "running" or (r.state == "countdown" and r.goAt ~= nil and t >= r.goAt)
    if r.moveTo and going then r.moveTo, r.seatLater = nil, nil end
    if r.moveTo then
        local pos = mine()
        local there = pos and flat(pos, r.moveTo) <= 8 and math.abs(pos.z - r.moveTo.z) <= 5
        if there then
            r.moveTo = nil
            if not r.here then
                -- Landed: the server makes the car now, not when our
                -- position next reaches it.
                r.here = true
                net.emit("race:here", r.serial)
                if not r.car then say("toast", "Your car is on its way.", nil, 4000) end
            end
            -- Into the car again, if moved to it (the game waits for the
            -- move to land).
            if r.seatLater then
                r.seatLater = nil
                seat(r.car)
            end
        elseif not (type(teleport.busy) == "function" and teleport.busy()) and t - r.movedAt >= MOVE_AGAIN then
            if r.moves < MOVE_TRIES then
                move_to_grid(r)
            else
                r.moveTo = nil
                say("tip", "You could not be moved to the grid. Type /race leave, get out of any car, then /race join again.", nil, 8000)
            end
        end
    end
    -- Near the grid with no car yet: a server from before 2026-12-14 makes
    -- one only within 30 m of the racer, so they are moved to it.
    if r.near and not r.car and r.nearAt and t - r.nearAt >= NEAR_WAIT and not going then
        r.near = nil
        move_to_grid(r)
    end
    -- Near the grid and put in the car where they were: if they are still
    -- not in it a while after it came, moved to it after all.
    if r.near and r.car and r.carAt and t - r.carAt >= SEAT_CHECK then
        r.near = nil
        local pos = mine()
        if pos and r.grid and flat(pos, r.grid) > 10 and not going then
            r.seatLater = true
            move_to_grid(r)
        end
    end
    if r.state == "countdown" and r.goAt then
        local left = math.ceil(r.goAt - t)
        if left <= 0 then
            r.state = "running"
            say("big", "GO!", r.name, 1500)
            draw_marks()
        elseif left ~= lastCount and left <= 10 then
            lastCount = left
            say("big", tostring(left), nil, 900)
        end
    end
    if r.state == "running" and not r.going then
        r.going = true
        hold(false)
        -- From now a racer who gets out is put back, repaired.
        respawn(r)
    end
    if r.going and respawns and not r.finished then
        local ok, done, wrecked = pcall(race.resets)
        if ok and type(done) == "number" then
            if r.resets and done > r.resets then
                -- Put back: a ghost a moment, so it can't land in another car.
                r.ghostUntil = t + RESET_GHOST
                ghost(true)
                say("toast", "Back at your last checkpoint.", nil, 2000)
            end
            if r.wrecks and type(wrecked) == "number" and wrecked > r.wrecks
                and not (r.awaitingCar and t - r.awaitingCar < 10) then
                r.awaitingCar = t
                net.emit("race:wrecked", r.serial)
                say("toast", "Your car is wrecked: a new one is coming.", nil, 3000)
            end
            r.resets, r.wrecks = done, wrecked
        end
    end
    if r.state == "running" and r.goAt and not r.solid and not r.ghostAll and t >= r.goAt + GHOST_FOR then
        -- Each car turns solid once it is out of the others.
        r.solid = true
        if not r.ghostUntil then ghost(false) end
    end
    if r.ghostUntil and t >= r.ghostUntil then
        r.ghostUntil = nil
        if r.solid then ghost(false) end
    end
    if r.state == "running" and not r.finished then
        local target = r.points[r.next]
        local pos = target and mine()
        if pos and flat(pos, target) <= r.radius and math.abs(pos.z - target.z) <= 15 then
            net.emit("race:hit", r.serial, r.next)
            -- Through a checkpoint: the game's tip, for its sound (the
            -- finish has its own notice). Nothing where there are none.
            if notices and r.next < #r.points then
                pcall(ui.game_notice, "tip", string.format("Checkpoint %d / %d", r.next - 1, #r.points - 2), nil, 2)
            end
            r.next += 1
            draw_marks()
        end
    end
    if t - lastHud >= 0.2 then
        lastHud = t
        hud()
    end
end)

on("resource_stopping", clear)

-- The starts were sent to everyone when races started; this script may
-- have started after that.
net.emit("race:ask")
