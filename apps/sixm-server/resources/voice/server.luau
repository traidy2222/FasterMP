-- Server-owned proximity policy; distances live in the manifest.
-- Other resources put a player on a channel with emit("voice:join", id, channel)
-- and take them off with emit("voice:leave", id, channel). `on` hears only the
-- server's own scripts, never a player's client. A third word says how they
-- are on it: "talk" (the default), "radio", "radio2", "listen" or "phone".
on("voice:join", function(id, channel, how) voice.join(id, channel, how) end)
on("voice:leave", function(id, channel) voice.leave(id, channel) end)
local modes = {whisper = 0, normal = 1, shout = 2}
register_command("voicerange", function(src, args)
    if src == 0 then return end
    local label = string.lower(args[1] or "")
    local mode = modes[label]
    if mode == nil then
        notice(src, "Usage: /voicerange whisper | normal | shout")
        return
    end
    local metres = voice.set_mode(src, mode)
    if metres ~= nil then
        notice(src, string.format("Voice range: %s (%g m). Hold your talk key to speak.", label, metres))
    end
end, {help = "proximity voice distance: /voicerange whisper | normal | shout", usage = "/voicerange <whisper | normal | shout>",
    details = {"whisper, normal, shout: how far your voice carries"}, complete = {{"whisper", "normal", "shout"}}})

-- Each player's client reports who they muted locally so the muted player and
-- staff (/voicemutes) can see it; muting itself stays on the listener's side.
local mutes_by_player = {}

local function player_label(id)
    local p = player(id)
    if p and p.name then return string.format("%s (%d)", p.name, id) end
    return string.format("Player %d", id)
end

net.on("voice:mutes", function(src, ids)
    if src == 0 or type(ids) ~= "table" then return end
    local next_set = {}
    local count = 0
    for _, raw in ids do
        local id = tonumber(raw)
        if id and id > 0 and id == math.floor(id) and id ~= src and player(id) ~= nil then
            if not next_set[id] then
                next_set[id] = true
                count = count + 1
                if count >= 256 then break end
            end
        end
    end
    local prev_set = mutes_by_player[src] or {}
    local src_label = player_label(src)
    for id in next_set do
        if not prev_set[id] then
            notice(id, string.format("%s muted you.", src_label))
        end
    end
    for id in prev_set do
        if not next_set[id] and player(id) ~= nil then
            notice(id, string.format("%s unmuted you.", src_label))
        end
    end
    mutes_by_player[src] = next_set
end)

on("player_left", function(p)
    local id = p.id
    mutes_by_player[id] = nil
    for _, set in mutes_by_player do
        set[id] = nil
    end
end)

register_command("voicemutes", function(src, args)
    local reply = if src == 0 then print else function(msg) notice(src, msg) end
    local target = tonumber(args[1])
    local lines = {}
    if target then
        local by = {}
        for muter, set in mutes_by_player do
            if set[target] then table.insert(by, player_label(muter)) end
        end
        if #by > 0 then
            table.sort(by)
            table.insert(lines, string.format("%s is muted by: %s", player_label(target), table.concat(by, ", ")))
        end
        local muted = {}
        for id in (mutes_by_player[target] or {}) do
            table.insert(muted, player_label(id))
        end
        if #muted > 0 then
            table.sort(muted)
            table.insert(lines, string.format("%s muted: %s", player_label(target), table.concat(muted, ", ")))
        end
        if #lines == 0 then
            reply(string.format("No active voice mutes for %s.", player_label(target)))
            return
        end
    else
        for muter, set in mutes_by_player do
            local muted = {}
            for id in set do
                table.insert(muted, player_label(id))
            end
            if #muted > 0 then
                table.sort(muted)
                table.insert(lines, string.format("%s muted: %s", player_label(muter), table.concat(muted, ", ")))
            end
        end
        if #lines == 0 then
            reply("No active voice mutes.")
            return
        end
        table.sort(lines)
    end
    for _, line in lines do reply(line) end
end, {help = "list active voice mutes (optionally for one player ID)", usage = "/voicemutes [id]",
    details = {"id: optional player ID to inspect"}})
