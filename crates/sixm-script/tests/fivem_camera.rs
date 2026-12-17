//! The FiveM camera getters give vector3s, like the other position getters,
//! when the game answers with three plain numbers.

use std::time::Duration;

use mlua::{Value, Variadic};
use sixm_script::fivem::Manifest;
use sixm_script::{Limits, Vm};

#[test]
fn camera_getters_give_vector3s() {
    let said = Manifest::read("fx_version 'cerulean'\ngame 'gta5'\nclient_script 'client.lua'\n").unwrap();
    let vm = Vm::new("camera", Limits { per_call: Duration::from_millis(500), ..Limits::CLIENT }, |_| {}).unwrap();
    vm.function("", "me", |_, ()| Ok(Value::Nil)).unwrap();
    vm.function("", "players", |lua, ()| lua.create_table()).unwrap();
    vm.function("", "player", |_, _: Value| Ok(Value::Nil)).unwrap();
    vm.function("__fivem", "others", |_, _: Variadic<Value>| Ok(())).unwrap();
    vm.set("CLIENT", true).unwrap();

    let g = vm.lua().create_table().unwrap();
    for (name, base) in [("GetGameplayCamCoord", 1.0), ("GetGameplayCamRot", 10.0), ("GetFinalRenderedCamCoord", 100.0), ("GetFinalRenderedCamRot", 1000.0)] {
        let f = vm.lua().create_function(move |_, _: Variadic<Value>| Ok((base, base * 2.0, base * 3.0))).unwrap();
        g.raw_set(name, f).unwrap();
    }
    vm.api("__fivem").raw_set("game", g).unwrap();
    vm.enable_fivem(&said.info("client")).unwrap();
    vm.load_fivem(
        "client.lua",
        r#"
        for name, base in pairs({ GetGameplayCamCoord = 1, GetGameplayCamRot = 10, GetFinalRenderedCamCoord = 100, GetFinalRenderedCamRot = 1000 }) do
            local v = _G[name](2)
            assert(v.x == base and v.y == base * 2 and v.z == base * 3, name .. " fields")
            local w = v + vector3(1, 1, 1)
            assert(w.x == base + 1 and w.z == base * 3 + 1, name .. " sum")
            assert(math.abs(#(v * 2) - 2 * #v) < 1e-6, name .. " length")
        end
        "#,
    )
    .unwrap();
}
