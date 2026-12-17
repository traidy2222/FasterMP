on("resource_started", function()
    local doors = IPLConfig.doors or {}
    if next(doors) == nil then return end
    if not SixM or not SixM.SetDoorLocked then
        print("[sixm-ipl] Door rules require an empty-world server with the door API.")
        return
    end
    for id, locked in doors do
        if type(locked) ~= "boolean" then
            print("[sixm-ipl] Door " .. tostring(id) .. " needs true or false.")
        else
            local ok, err = pcall(SixM.SetDoorLocked, id, locked)
            if not ok then
                print("[sixm-ipl] Door " .. tostring(id) .. ": " .. tostring(err))
            end
        end
    end
end)
