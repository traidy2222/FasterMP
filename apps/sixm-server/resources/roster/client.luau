-- Client-only list: no new requests go to the game server.
local PAGE_SIZE = 64
local open = false
local next_update = 0
local refresh_id = 0
local previous = nil
-- Holding Shift shows the list without taking focus, so it never steals the
-- game's input and has no buttons; the key above still opens the full list.
local PEEK_DELAY = 0.3
local peek = false
local held_since = nil
-- Older builds can still use the command without calling an unknown key.
local supports_grave = type(input.has_key) == "function" and input.has_key("grave")

-- Who this player muted, by ID; nil where there is no voice, or the game's
-- SixM is too old to say.
local function muted_players()
    if type(voice) ~= "table" or type(voice.mutes) ~= "function" then return nil end
    local ids = voice.mutes()
    if not ids then return nil end
    local muted = {}
    for _, id in ids do muted[id] = true end
    return muted
end

local function close()
    if not open then return end
    open = false
    previous = nil
    SendNUIMessage({type="sixm-roster-close"})
    SetNuiFocus(false, false)
end

local function stop_peek()
    if not peek then return end
    peek = false
    previous = nil
    SendNUIMessage({type="sixm-roster-close"})
end

local function shift_held()
    return type(input.down) == "function" and input.down("shift") == true
end

local function can_open()
    if type(input.overlay_busy) == "function" and input.overlay_busy() then return false end
    return type(IsNuiReady) == "function" and IsNuiReady() and type(RegisterNUICallback) == "function"
end

local function snapshot()
    local self = me()
    if not self then return nil end
    local members = {}
    local muted = if peek then nil else muted_players()
    for _, p in players() do
        table.insert(members, {id=p.id, name=p.name, self=p.id == self.id, muted=muted and muted[p.id]})
    end
    table.sort(members, function(a, b)
        if a.self ~= b.self then return a.self end
        return a.id < b.id
    end)
    local info = if type(roster_session) == "function" then roster_session() else {}
    return {members=members, mode=info.mode, latency=info.latency, voice=muted and true or nil}
end

local function update()
    local data = snapshot()
    if not data then close(); stop_peek(); return end
    local keys = {tostring(data.latency), tostring(data.mode), tostring(data.voice)}
    for _, p in data.members do
        table.insert(keys, tostring(p.id) .. ":" .. tostring(p.self) .. ":" .. tostring(p.muted) .. ":" .. tostring(p.name))
    end
    local fingerprint = table.concat(keys, "\0")
    if fingerprint == previous then return end
    refresh_id += 1
    local token = refresh_id
    local total = #data.members
    local ok = SendNUIMessage({type="sixm-roster-start", id=token, total=total, mode=data.mode, latency=data.latency, voice=data.voice, peek=peek or nil, closeKey=type(input.action_key)=="function" and input.action_key("roster") or nil})
    if not ok then return end
    for first = 1, total, PAGE_SIZE do
        local batch = {}
        for i = first, math.min(first + PAGE_SIZE - 1, total) do
            local p = data.members[i]
            local stop = utf8.offset(p.name, 41)
            table.insert(batch, {id=p.id, name=if stop then p.name:sub(1, stop - 1) else p.name, self=p.self, muted=p.muted})
        end
        if not SendNUIMessage({type="sixm-roster-part", id=token, first=first, rows=batch}) then return end
    end
    if SendNUIMessage({type="sixm-roster-commit", id=token}) then previous = fingerprint end
end

local function toggle()
    if open then close(); return end
    stop_peek()
    if not me() then
        ui.notify("Join a SixM session to see its players.", 2500)
        return
    end
    if not can_open() then return end
    SetNuiFocusKeepInput(false)
    if SetNuiFocus(true, true) ~= true then return end
    open = true
    next_update = now() + 1
    update()
end

if type(RegisterNUICallback) == "function" then
    RegisterNUICallback("roster-close", function(_, reply)
        reply({ok=true})
        close()
    end)
    RegisterNUICallback("roster-mute", function(data, reply)
        local ok = open and muted_players() ~= nil and type(data) == "table"
            and type(data.id) == "number" and data.id >= 1 and data.id <= 4294967295 and data.id % 1 == 0
            and type(data.muted) == "boolean" and voice.mute(data.id, data.muted)
        reply({ok=ok == true})
        if ok then update() end
    end)
end
register_command("roster", toggle, {help="shows players and IDs in this session"})
on("tick", function()
    if open then
        if type(IsNuiFocused) == "function" and not IsNuiFocused() then close(); return end
        if now() >= next_update then
            next_update = now() + 1
            update()
        end
        return
    end
    if shift_held() and me() and can_open() then
        held_since = held_since or now()
        if not peek and now() - held_since >= PEEK_DELAY then
            peek = true
            previous = nil
            next_update = now() + 1
            update()
        elseif peek and now() >= next_update then
            next_update = now() + 1
            update()
        end
    else
        held_since = nil
        stop_peek()
    end
    if type(input.action_pressed) == "function" then
        if input.action_pressed("roster") then toggle() end
    elseif (supports_grave and input.pressed("grave"))
        or (type(input.pad_pressed) == "function" and input.pad_pressed("rb+down")) then
        toggle()
    end
end)
