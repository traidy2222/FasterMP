-- Players' levels for the list, from the `online` game mode (its `level`).
-- Nothing without it: a server not running `online` sends no levels, and the
-- list shows none. Only changes go to everyone, a pass's in one message
-- (`roster:changed`, a list of `{id, level}`); the whole table goes only to a
-- game that asks as its list starts (`roster:levels`).
local EVERY = 5000
-- The highest level shown; past it a number is taken as a mistake.
local TOP = 9999

local levels = {} -- id -> level, as last sent
local asked = {}  -- id -> when that game last asked
local gone = {}   -- ids that left holding a level: a new player may get the id

local function list()
    local out = {}
    for id, level in levels do table.insert(out, {id=id, level=level}) end
    return out
end

local function level_of(id)
    local level = call("online", "level", id)
    if type(level) == "number" and level >= 1 and level <= TOP and level % 1 == 0 then return level end
    return nil
end

-- An interval, not a timeout set again at the end: it is set again before it
-- runs, so an error or a slow `online` can't stop the updates.
-- One message a pass however many changed: when `online` (re)starts, every
-- level changes at once.
set_interval(EVERY, function()
    local here, changed = {}, {}
    for _, p in players() do
        here[p.id] = true
        local level = level_of(p.id)
        if levels[p.id] ~= level then
            table.insert(changed, {id=p.id, level=level})
        end
    end
    -- Stored only once sent: a pass cut short (an error, the time limit)
    -- stores nothing, so the next one finds the same changes and sends them.
    if #changed > 0 then
        net.emit(-1, "roster:changed", changed)
        for _, c in changed do levels[c.id] = c.level end
    end
    -- Left: nothing to send, their row goes with them.
    for id in levels do
        if not here[id] then levels[id] = nil; gone[id] = true end
    end
end)

-- A game's list starting (it joined, or the resource restarted): the levels
-- as they are, to that game only, at most once a second each.
net.on("roster:hello", function(from)
    local t = now()
    if asked[from] and t - asked[from] < 1 then return end
    asked[from] = t
    net.emit(from, "roster:levels", list())
end)
-- A new player with the ID of one who left with a level: others still hold
-- it until this one's own arrives.
on("player_joined", function(p)
    if gone[p.id] then
        gone[p.id] = nil
        net.emit(-1, "roster:changed", {{id=p.id}})
    end
end)
on("player_left", function(p)
    asked[p.id] = nil
    if levels[p.id] then levels[p.id] = nil; gone[p.id] = true end
end)
