const CONFIG: &str = include_str!("../../../resources/sixm-ipl/config.luau");
const CLIENT: &str = include_str!("../../../resources/sixm-ipl/client.luau");
const SERVER: &str = include_str!("../../../resources/sixm-ipl/server.luau");

#[test]
fn doors_apply_at_resource_start_and_bad_entries_leave_other_doors_usable() -> mlua::Result<()> {
    let lua = mlua::Lua::new();
    lua.load(CONFIG).exec()?;
    lua.load(
        r#"
        locked = {}
        notices = {}
        function print(message) table.insert(notices, message) end
        function on(name, callback) assert(name == "resource_started"); start = callback end
        SixM = {SetDoorLocked = function(id, value)
            if id == "busy" then error("already controlled") end
            locked[id] = value
        end}
        "#,
    )
    .exec()?;
    lua.load(SERVER).exec()?;
    lua.load(
        r#"
        start()
        assert(next(locked) == nil and #notices == 0)
        IPLConfig.doors = {front = true, back = false, busy = true, bad = 1}
        start()
        assert(locked.front == true and locked.back == false)
        assert(locked.busy == nil and locked.bad == nil and #notices == 2)
        "#,
    )
    .exec()
}

#[test]
fn map_pins_wait_for_empty_world_and_ipl_removal_keeps_running() -> mlua::Result<()> {
    let lua = mlua::Lua::new();
    lua.load(CONFIG).exec()?;
    lua.load(
        r#"
        IPLConfig.placements = {{hash = "0xDCF8_F998_364A_C4B7", remove = true}}
        IPLConfig.map_marks = {{x = 1, y = 2, z = 3, kind = "place", label = "Workshop"}}
        hooks, removed = {}, {}
        ready, restored, pins = false, false, 0
        function on(name, callback) hooks[name] = callback end
        function register_command() end
        function set_timeout(_, callback) once = callback end
        function set_interval(_, callback) repeat_apply = callback end
        ipl = {
            ready = function() return ready end,
            remove_configured = function(id) table.insert(removed, id); return false end,
            restore_configured = function() restored = true; return 0 end,
        }
        map = {marks = function(list)
            assert(#list == 1 and list[1].label == "Workshop")
            pins += 1
            return true
        end}
        "#,
    )
    .exec()?;
    lua.load(CLIENT).exec()?;
    lua.load(
        r#"
        hooks.resource_started()
        once()
        assert(pins == 0 and #removed == 0)
        ready = true
        repeat_apply()
        repeat_apply()
        assert(pins == 1 and #removed == 2 and removed[1] == "DCF8F998364AC4B7")
        hooks.resource_stopping()
        assert(restored)
        "#,
    )
    .exec()
}
