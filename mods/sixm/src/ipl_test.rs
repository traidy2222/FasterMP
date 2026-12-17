//! IPL controls
use larp_mod_api::{Mod, script::streaming};
use sixm_script::Vm;

const MAX_CONFIGURED_REMOVALS: usize = 256;

fn hash(value: mlua::Value) -> mlua::Result<u64> {
    if let mlua::Value::String(s) = value {
        let s = s.to_str()?;
        if s.len() == 16 && s.bytes().all(|c| c.is_ascii_hexdigit()) {
            if let Ok(id @ 1..) = u64::from_str_radix(&s, 16) {
                return Ok(id);
            }
        }
    }
    Err(mlua::Error::runtime("expected 16 hex digits as a string"))
}

pub fn bind(
    vm: &Vm,
    m: &Mod,
    ready: impl Fn() -> bool + 'static,
    local: impl Fn() -> bool + 'static,
) -> Result<(), String> {
    let a = m.clone();
    let b = m.clone();
    vm.function("ipl", "nearby_hash", |_, number: usize| {
        Ok(crate::ipl_probe::nearby_hash(number))
    })?;
    register(
        vm,
        ready,
        local,
        move |id| {
            if crate::ipl_probe::registered(id) {
                streaming::is_ipl_active_hash(&a, id)
            } else {
                None
            }
        },
        move |id, on| {
            if on {
                streaming::request_ipl_hash(&b, id)
            } else {
                streaming::remove_ipl_hash(&b, id)
            }
            .is_some()
        },
    )
}

fn register(
    vm: &Vm,
    ready: impl Fn() -> bool + 'static,
    local: impl Fn() -> bool + 'static,
    active: impl Fn(u64) -> Option<bool> + 'static,
    change: impl Fn(u64, bool) -> bool + 'static,
) -> Result<(), String> {
    use std::{
        cell::{Cell, RefCell},
        collections::BTreeSet,
        rc::Rc,
    };
    let ready = Rc::new(ready);
    let r = ready.clone();
    vm.function("ipl", "ready", move |_, ()| Ok(r()))?;
    let active = Rc::new(active);
    let query = active.clone();
    let r = ready.clone();
    vm.function("ipl", "active", move |_, id: mlua::Value| {
        let id = hash(id)?;
        Ok(if r() { query(id) } else { None })
    })?;
    let change = Rc::new(change);
    let removed = Rc::new(RefCell::new(BTreeSet::new()));
    let configured = removed.clone();
    let access = ready.clone();
    let query = active.clone();
    let apply = change.clone();
    vm.function("ipl", "remove_configured", move |_, id: mlua::Value| {
        let id = hash(id)?;
        let mut configured = configured.borrow_mut();
        if (!configured.contains(&id) && configured.len() >= MAX_CONFIGURED_REMOVALS)
            || !access()
            || query(id) != Some(true)
            || !apply(id, false)
        {
            return Ok(false);
        }
        Ok(configured.insert(id))
    })?;
    let apply = change.clone();
    vm.function("ipl", "restore_configured", move |_, ()| {
        removed.borrow_mut().retain(|id| !apply(*id, true));
        Ok(removed.borrow().len())
    })?;
    let local = Rc::new(local);
    let can_trial = local.clone();
    vm.function("ipl", "can_trial", move |_, ()| Ok(can_trial()))?;

    // Only a matching undo can run after the connection goes away.
    let pending = Cell::new(None);
    vm.function(
        "ipl",
        "change",
        move |_, (id, on): (mlua::Value, mlua::Value)| {
            let id = hash(id)?;
            let mlua::Value::Boolean(on) = on else {
                return Err(mlua::Error::runtime("expected a boolean"));
            };
            if let Some(old) = pending.get() {
                if old != (id, on) || !change(id, on) {
                    return Ok(false);
                }
                pending.set(None);
            } else {
                if !ready() || !local() {
                    return Ok(false);
                }
                let Some(before) = active(id) else {
                    return Ok(false);
                };
                if before == on || !change(id, on) {
                    return Ok(false);
                }
                pending.set(Some((id, before)));
            }
            Ok(true)
        },
    )
}

#[cfg(test)]
const CONFIGURABLE_IPLS: [u64; 13] = [
    0x0eb3d3675309baaa,
    0x3dcaf3062f32be51,
    0x3fe9055c262684e0,
    0x4ece1a6c7d0e2ca3,
    0x57bf2809b9ac3204,
    0x6413162a32ae322d,
    0x6f532a92b61254e9,
    0x741dfccbca4877ad,
    0x786f74f7093824e3,
    0x7967ca033fc37d64,
    0xd6db29284d5742d2,
    0xdcf8f998364ac4b7,
    0xe14326e1b2167458,
];

#[test]
fn ipl_config_applies_only_selected_placements_and_restores() {
    use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
    let vm = Vm::new("sixm-ipl", sixm_script::Limits::CLIENT, |_| {}).unwrap();
    let discovered = 0x7382889258b29a16;
    let map = Rc::new(RefCell::new(
        CONFIGURABLE_IPLS
            .into_iter()
            .chain([discovered])
            .map(|id| (id, true))
            .collect::<BTreeMap<_, _>>(),
    ));
    let query = map.clone();
    let apply = map.clone();
    register(
        &vm,
        || true,
        || false,
        move |id| query.borrow().get(&id).copied(),
        move |id, active| {
            apply.borrow_mut().insert(id, active);
            true
        },
    )
    .unwrap();
    vm.load(
        "config",
        include_str!("../../../resources/sixm-ipl/config.luau"),
    )
    .unwrap();
    vm.load(
        "setup",
        r#"
        for _, placement in IPLConfig.placements do assert(placement.remove) end
        IPLConfig.placements[12].remove = false
        table.insert(IPLConfig.placements, { hash = "7382889258B29A16", remove = true })
        set_timeout = function(_, callback) ApplyIpls = callback end
    "#,
    )
    .unwrap();
    vm.load(
        "client",
        include_str!("../../../resources/sixm-ipl/client.luau"),
    )
    .unwrap();
    assert!(vm.fire("resource_started", &[]).is_empty());
    vm.load("initial", "ApplyIpls()").unwrap();
    assert_eq!(
        map.borrow()
            .iter()
            .filter(|(_, active)| **active)
            .map(|(&id, _)| id)
            .collect::<Vec<_>>(),
        vec![CONFIGURABLE_IPLS[11]]
    );
    map.borrow_mut().insert(CONFIGURABLE_IPLS[0], true);
    vm.load("reapply", "ApplyIpls()").unwrap();
    assert!(!map.borrow()[&CONFIGURABLE_IPLS[0]]);
    assert!(vm.fire("resource_stopping", &[]).is_empty());
    assert!(map.borrow().values().all(|active| *active));
}

#[test]
fn ipl_resource_trials() {
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };
    let vm = Vm::new("sixm-ipl", sixm_script::Limits::CLIENT, |_| {}).unwrap();
    let calls = Rc::new(RefCell::new(Vec::new()));
    let out = calls.clone();
    let connected = Rc::new(Cell::new(true));
    let live = connected.clone();
    let studio = 0xdcf8f998364ac4b7;
    let discovered = 0x7382889258b29a16;
    register(
        &vm,
        move || live.get(),
        || true,
        move |id| Some(id == studio || id == discovered),
        move |id, on| {
            out.borrow_mut().push((id, on));
            true
        },
    )
    .unwrap();
    vm.load(
        "config",
        include_str!("../../../resources/sixm-ipl/config.luau"),
    )
    .unwrap();
    vm.load(
        "client",
        include_str!("../../../resources/sixm-ipl/client.luau"),
    )
    .unwrap();
    assert!(vm.fire("resource_started", &[]).is_empty());
    vm.command("iplprobe", 1, &[], "iplprobe").unwrap().unwrap();
    let cmd = |line: &str| {
        vm.command(
            "ipl",
            1,
            &line
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
            line,
        )
        .unwrap()
        .unwrap()
    };
    cmd("request 12");
    cmd("remove 14");
    assert!(calls.borrow().is_empty());
    cmd("remove 0xDCF8_F998_364A_C4B7");
    cmd("request 1");
    cmd("restore");
    cmd("remove 7382889258B29A16");
    cmd("restore");
    vm.function("ipl", "nearby_hash", move |_, number: usize| {
        Ok((number == 1).then(|| format!("{discovered:016X}")))
    })
    .unwrap();
    let count = calls.borrow().len();
    cmd("remove #2");
    assert_eq!(calls.borrow().len(), count);
    cmd("remove #1");
    cmd("restore");
    cmd("request 1");
    connected.set(false);
    assert!(vm.fire("resource_stopping", &[]).is_empty());
    let first = 0x0eb3d3675309baaa;
    assert_eq!(
        *calls.borrow(),
        [
            (studio, false),
            (studio, true),
            (discovered, false),
            (discovered, true),
            (discovered, false),
            (discovered, true),
            (first, true),
            (first, false)
        ]
    );
}
