-- Copy this folder to the server resources directory as notes.
db.run("CREATE TABLE IF NOT EXISTS notes(id INTEGER PRIMARY KEY, owner TEXT NOT NULL, body TEXT NOT NULL)")
register_command("note", function(src, args)
    local original = player(src)
    if not original or type(original.key) ~= "string" or original.key == "" then return end
    local owner = original.key
    local function reply(message)
        local current = player(src)
        if current and current.key == owner then notice(src, message) end
    end
    if args[1] == "add" and #args > 1 then
        local body = table.concat(args, " ", 2)
        if #body > 160 then reply("Maximum 160 bytes per note."); return end
        db.run("INSERT INTO notes(owner,body) VALUES(?,?)", {owner,body}, function(_,reason)
            reply(if reason then "Note not saved." else "Note saved.")
        end)
    elseif args[1] == "list" then
        db.all("SELECT body FROM notes WHERE owner=? ORDER BY id DESC LIMIT 10", {owner}, function(rows,reason)
            if reason then reply("Cannot read notes."); return end
            if #rows == 0 then reply("No notes yet.") end
            for _, row in rows do reply(row.body) end
        end)
    else
        reply("/note add <text> or /note list")
    end
end, {help="Add a note or read your ten newest notes."})
