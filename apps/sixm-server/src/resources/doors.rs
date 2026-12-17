use super::{Handle, Json, Target, Value, Vm};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    rc::{Rc, Weak},
};

const LIMIT: usize = 256;
#[derive(Default)]
pub(super) struct Doors {
    entries: BTreeMap<String, (Weak<()>, bool)>,
    dirty: bool,
}

fn key(id: Value) -> mlua::Result<String> {
    if let Value::String(s) = id {
        let s = s.to_str()?;
        if s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()) && s != "0000000000000000" {
            return Ok(s.to_ascii_lowercase());
        }
    }
    Err(mlua::Error::runtime(
        "expected a nonzero door ID string of 16 hex digits",
    ))
}

impl Doors {
    fn prune(&mut self) {
        let n = self.entries.len();
        self.entries
            .retain(|_, (owner, _)| owner.strong_count() > 0);
        self.dirty |= self.entries.len() != n;
    }
    pub(super) fn send(&mut self, h: &Handle, player: Option<u32>) {
        self.prune();
        if !self.dirty && (player.is_none() || self.entries.is_empty()) {
            return;
        }
        let target = match player {
            Some(id) => Target::Player(id),
            None => {
                self.dirty = false;
                Target::All
            }
        };
        let rules = self
            .entries
            .iter()
            .map(|(id, (_, lock))| (id.clone(), Json::Bool(*lock)))
            .collect();
        h.emit_for_feature(target, larp_net::world::EMPTY_WORLD, "sixm:doors1", vec![Json::Object(rules)]);
    }
}
pub(super) fn bind(vm: &Vm, doors: Rc<RefCell<Doors>>, enabled: bool) -> Result<(), String> {
    let state = doors.clone();
    // The VM retains the only strong reference. Failed starts and reloads expire too.
    let token = Rc::new(());
    vm.function(
        "SixM",
        "SetDoorLocked",
        move |_, (id, value): (Value, Value)| {
            if !enabled {
                return Err(mlua::Error::runtime("door policy requires empty_world"));
            }
            let id = key(id)?;
            let mut d = state.borrow_mut();
            d.prune();
            if let Some((owner, _)) = d.entries.get(&id) {
                if !owner.ptr_eq(&Rc::downgrade(&token)) {
                    return Err(mlua::Error::runtime("another resource controls this door"));
                }
            }
            match value {
                Value::Nil => {
                    d.dirty |= d.entries.remove(&id).is_some();
                }
                Value::Boolean(lock) => {
                    if d.entries.get(&id).is_some_and(|(_, old)| *old == lock) {
                        return Ok(());
                    }
                    if d.entries.len() >= LIMIT && !d.entries.contains_key(&id) {
                        return Err(mlua::Error::runtime("door override limit reached"));
                    }
                    d.entries.insert(id, (Rc::downgrade(&token), lock));
                    d.dirty = true;
                }
                _ => return Err(mlua::Error::runtime("expected true, false or nil")),
            }
            Ok(())
        },
    )?;
    vm.function("SixM", "IsDoorLocked", move |_, id: Value| {
        if !enabled {
            return Err(mlua::Error::runtime("door policy requires empty_world"));
        }
        let id = key(id)?;
        let mut d = doors.borrow_mut();
        d.prune();
        Ok(d.entries.get(&id).is_some_and(|(_, lock)| *lock))
    })
}

#[test]
fn door_policy_lifetime() {
    let doors = Rc::new(RefCell::new(Doors::default()));
    let make = |enabled| {
        let vm = Vm::new("doors", sixm_script::Limits::SERVER, |_| {}).unwrap();
        bind(&vm, doors.clone(), enabled).unwrap();
        vm
    };
    let a = make(true);
    let b = make(true);
    let set = "SixM.SetDoorLocked('6812AB5A722AB8AD',true)";
    assert!(make(false).load("off", set).is_err());
    assert!(a.load("bad", "SixM.SetDoorLocked(42,true)").is_err());
    a.load("set", set).unwrap();
    b.load("read", "assert(SixM.IsDoorLocked('6812ab5a722ab8ad'))")
        .unwrap();
    assert!(b.load("conflict", set).is_err());
    drop(a);
    b.load(
        "released",
        "assert(not SixM.IsDoorLocked('6812ab5a722ab8ad'))",
    )
    .unwrap();
    b.load("set", set).unwrap();
    b.load("clear", "SixM.SetDoorLocked('6812ab5a722ab8ad',nil)")
        .unwrap();
    assert!(doors.borrow().entries.is_empty());
}
