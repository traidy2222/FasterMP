use super::*;
use std::cell::RefCell;
use std::ffi::{c_char, c_void};
use larp_mod_api::{Api, CommandFn, RawPad, RawRow, ScriptStartFn, TickFn, VERSION};

struct Host {
    ped_exists: Option<bool>,
    occupied: Option<bool>,
    vehicle: Option<Guid>,
    vehicle_exists: Option<bool>,
    passengers: i32,
    occupied_seat: Option<i32>,
    failed_seat: Option<i32>,
    held_driver: bool,
    local_player_seated: bool,
    consume_delete: bool,
    calls: Vec<u64>,
}
impl Default for Host {
    fn default() -> Self {
        Self {
            ped_exists: Some(true),
            occupied: Some(false),
            vehicle: Some(Guid { low: 50, high: 60 }),
            vehicle_exists: Some(true),
            passengers: 6,
            occupied_seat: None,
            failed_seat: None,
            held_driver: false,
            local_player_seated: false,
            consume_delete: true,
            calls: Vec::new(),
        }
    }
}
thread_local! { static HOST: RefCell<Host> = RefCell::new(Host::default()); }

extern "C" fn invoke(hash: u64, args: *const u64, count: u32, out: *mut u64) -> bool {
    HOST.with_borrow_mut(|h| {
        h.calls.push(hash);
        let args = unsafe { std::slice::from_raw_parts(args, count as usize) };
        unsafe { std::ptr::write_bytes(out, 0, 4); }
        match hash {
            n::PLAYER_PED_ID => unsafe { out.write(100); out.add(1).write(200); },
            n::IS_PED_IN_ANY_VEHICLE => {
                let Some(value) = h.occupied else { return false };
                unsafe { out.write(u64::from(value)); }
            }
            n::GET_VEHICLE_PED_IS_USING => {
                let Some(veh) = h.vehicle else { return false };
                unsafe { out.write(veh.low); out.add(1).write(veh.high); }
            }
            n::GET_VEHICLE_MAX_NUMBER_OF_PASSENGERS => unsafe { out.write(h.passengers as u64); },
            n::GET_PED_IN_VEHICLE_SEAT => {
                let seat = args[2] as i32;
                if h.failed_seat == Some(seat) { return false; }
                if seat == -1 && h.held_driver {
                    unsafe { out.write(3); out.add(1).write(4); }
                } else if h.occupied_seat == Some(seat) {
                    let (low, high) = if h.local_player_seated { (100, 200) } else { (1, 2) };
                    unsafe { out.write(low); out.add(1).write(high); }
                }
            }
            n::GET_ENTITY_COORDS | n::GET_ENTITY_HEADING => {}
            n::SET_ENTITY_COORDS => {
                if h.held_driver && args[0] == 3 { return false; }
                h.occupied = Some(false);
                h.occupied_seat = None;
            }
            n::DELETE_PED | n::DELETE_VEHICLE => {
                if h.consume_delete { unsafe { (args[0] as *mut Guid).write(Guid::NONE); } }
            }
            // An accepted request can still exist in the deferred destroy queue.
            n::DOES_ENTITY_EXIST => {
                let g = Guid { low: args[0], high: args[1] };
                let exists = if h.vehicle == Some(g) {
                    h.vehicle_exists
                } else if (g == (Guid { low: 10, high: 20 }) || g == (Guid { low: 110, high: 120 })) && h.occupied_seat.is_none() && h.occupied != Some(false) {
                    h.ped_exists
                } else {
                    Some(true)
                };
                match exists {
                    Some(v) => unsafe { out.write(u64::from(v)); },
                    None => return false,
                }
            }
            _ => return false,
        }
        true
    })
}

macro_rules! unused {
    ($name:ident($($arg:ident: $ty:ty),*) -> $result:ty) => {
        extern "C" fn $name($($arg: $ty),*) -> $result { unreachable!("unexpected host callback") }
    };
}
unused!(log(_module: *const c_char, _text: *const c_char) -> ());
unused!(register(_tick: TickFn, _user: *mut c_void) -> ());
unused!(key(_key: u32) -> bool);
unused!(native(_hash: u64) -> bool);
unused!(ticks() -> u64);
unused!(command(_name: *const c_char, _command: CommandFn, _user: *mut c_void) -> ());
unused!(reply(_text: *const c_char) -> ());
unused!(panel(_surface: u32, _columns: u16, _rows: *const RawRow, _count: u32) -> bool);
unused!(hide(_surface: u32) -> ());
unused!(notify(_text: *const c_char, _ms: u32) -> ());
unused!(toggle(_on: bool) -> ());
unused!(pad(_out: *mut RawPad) -> bool);
unused!(data() -> *const c_char);
unused!(seconds() -> f64);
unused!(script(_filter: ScriptStartFn, _user: *mut c_void) -> ());
unused!(typed(_out: *mut u32, _max: u32) -> u32);
static API: Api = Api {
    size: std::mem::size_of::<Api>() as u32, version: VERSION, log, on_tick: register,
    invoke, key_pressed: key, key_down: key, native_exists: native, tick_count: ticks,
    on_command: command, reply, show_panel: panel, hide_panel: hide, notify,
    capture_input: toggle, pad, pad_pressed: key, data_dir: data, on_unload: register,
    seconds, on_script_start: script, bare_content: toggle, want_text: toggle, typed,
};

#[test]
fn deletion_waits_after_detach_covers_rear_seats_and_consumes_each_request_once() {
    let m = Mod::new(&API, "retirement-test").unwrap();
    let entity = Guid { low: 10, high: 20 };
    let veh = Guid { low: 50, high: 60 };
    let reset = |host| {
        super::DELETES.lock().unwrap_or_else(|e| e.into_inner()).asked.retain(|(g, _)| *g != entity && *g != veh);
        HOST.with_borrow_mut(|h| *h = host);
    };
    let deletions = || HOST.with_borrow(|h| h.calls.iter().filter(|&&n| n == n::DELETE_PED || n == n::DELETE_VEHICLE).count());

    reset(Host { occupied: None, ..Host::default() });
    assert!(!delete(&m, entity, false));
    assert_eq!(deletions(), 0); // unknown occupancy is never treated as empty

    reset(Host { occupied: Some(true), ..Host::default() });
    assert!(!delete(&m, entity, false));
    assert_eq!(deletions(), 0);
    assert!(HOST.with_borrow(|h| h.calls.contains(&n::SET_ENTITY_COORDS)));
    assert!(delete(&m, entity, false)); // only a subsequent grace may submit it
    assert_eq!(deletions(), 1);
    assert!(!HOST.with_borrow(|h| h.calls.iter().skip_while(|&&n| n != n::DELETE_PED).skip(1).any(|&n| n == n::DOES_ENTITY_EXIST)));

    reset(Host { occupied_seat: Some(5), ..Host::default() });
    assert!(!delete(&m, entity, true)); // rear seat beyond the old -1..4 scan
    assert_eq!(deletions(), 0);
    assert!(delete(&m, entity, true));
    assert_eq!(deletions(), 1);

    reset(Host { held_driver: true, occupied_seat: Some(5), ..Host::default() });
    assert_eq!(try_delete(&m, entity, true), None); // not charged against the delete limit
    assert!(HOST.with_borrow(|h| h.occupied_seat.is_none())); // passenger still moved
    assert_eq!(try_delete(&m, entity, true), None);
    assert_eq!(deletions(), 0);
    HOST.with_borrow_mut(|h| h.held_driver = false);
    assert_eq!(try_delete(&m, entity, true), Some(true));
    assert_eq!(deletions(), 1);

    reset(Host { occupied_seat: Some(5), local_player_seated: true, ..Host::default() });
    assert!(!delete(&m, entity, true)); // player entered after an earlier clear snapshot
    assert_eq!(deletions(), 0);
    assert!(!HOST.with_borrow(|h| h.calls.contains(&n::SET_ENTITY_COORDS)));

    reset(Host { failed_seat: Some(0), ..Host::default() });
    assert!(!delete(&m, entity, true));
    assert_eq!(deletions(), 0);
    reset(Host { passengers: -1, ..Host::default() });
    assert!(!delete(&m, entity, true));
    assert_eq!(deletions(), 0);

    reset(Host { consume_delete: false, ..Host::default() });
    assert_eq!(try_delete(&m, entity, false), Some(false)); // declined but charged
    assert_eq!(deletions(), 1);
}

#[test]
fn unseat_guard_covers_every_precondition_and_bounds_retries() {
    assert_eq!(check_unseat(Some(false), Some(true), true, Some(true), false, false), UnseatCheck::Refuse(UnseatReason::PedMissing));
    assert_eq!(check_unseat(None, Some(true), true, Some(true), false, false), UnseatCheck::Refuse(UnseatReason::PedUnreadable));
    assert_eq!(check_unseat(Some(true), None, true, Some(true), false, false), UnseatCheck::Refuse(UnseatReason::OccupancyUnreadable));
    assert_eq!(check_unseat(Some(true), Some(false), false, None, false, false), UnseatCheck::NotSeated);
    assert_eq!(check_unseat(Some(true), Some(true), false, Some(true), false, false), UnseatCheck::Refuse(UnseatReason::VehicleMissing));
    assert_eq!(check_unseat(Some(true), Some(true), true, Some(true), true, false), UnseatCheck::Refuse(UnseatReason::VehicleRetired));
    assert_eq!(check_unseat(Some(true), Some(true), true, Some(true), false, true), UnseatCheck::Refuse(UnseatReason::VehicleDeletePending));
    assert_eq!(check_unseat(Some(true), Some(true), true, Some(false), false, false), UnseatCheck::Refuse(UnseatReason::VehicleGone));
    assert_eq!(check_unseat(Some(true), Some(true), true, None, false, false), UnseatCheck::Refuse(UnseatReason::VehicleUnreadable));
    assert_eq!(check_unseat(Some(true), Some(true), true, Some(true), false, false), UnseatCheck::Allow);

    assert_eq!(unseat_ending(UnseatReason::PedMissing, 0), UnseatEnding::DropGone);
    assert_eq!(unseat_ending(UnseatReason::LocalPlayerSeated, MAX_UNSEAT_TRIES + 5), UnseatEnding::Retry);
    for r in [
        UnseatReason::VehicleMissing,
        UnseatReason::VehicleGone,
        UnseatReason::VehicleRetired,
        UnseatReason::VehicleDeletePending,
        UnseatReason::VehicleUnreadable,
        UnseatReason::OccupancyUnreadable,
        UnseatReason::PedUnreadable,
        UnseatReason::NoCoords,
        UnseatReason::LimpHeld,
        UnseatReason::TeleportFailed,
    ] {
        assert_eq!(unseat_ending(r, 0), UnseatEnding::Retry);
        assert_eq!(unseat_ending(r, MAX_UNSEAT_TRIES - 1), UnseatEnding::Retry);
        assert_eq!(unseat_ending(r, MAX_UNSEAT_TRIES), UnseatEnding::Release);
    }
}

#[test]
fn detach_ped_and_empty_vehicle_refuse_without_teleporting_on_unsafe_vehicle() {
    let m = Mod::new(&API, "unseat-guard-test").unwrap();
    let ped = Guid { low: 110, high: 120 };
    let veh = Guid { low: 150, high: 160 };
    let reset = |host| {
        super::DELETES.lock().unwrap_or_else(|e| e.into_inner()).asked.retain(|(g, _)| *g != ped && *g != veh);
        HOST.with_borrow_mut(|h| *h = host);
    };
    let teleported = || HOST.with_borrow(|h| h.calls.contains(&n::SET_ENTITY_COORDS));

    // Ped says in vehicle, but GET_VEHICLE_PED_IS_USING returned None.
    reset(Host { occupied: Some(true), vehicle: None, ..Host::default() });
    assert_eq!(detach_ped(&m, ped, |_| false).outcome, DetachOutcome::Refused(UnseatReason::VehicleMissing));
    assert!(!teleported());

    // Vehicle handle is already gone.
    reset(Host { occupied: Some(true), vehicle: Some(veh), vehicle_exists: Some(false), ..Host::default() });
    assert_eq!(detach_ped(&m, ped, |_| false).outcome, DetachOutcome::Refused(UnseatReason::VehicleGone));
    assert!(!teleported());

    // Vehicle handle is already retired by us.
    reset(Host { occupied: Some(true), vehicle: Some(veh), vehicle_exists: Some(true), ..Host::default() });
    assert_eq!(detach_ped(&m, ped, |g| g == veh).outcome, DetachOutcome::Refused(UnseatReason::VehicleRetired));
    assert!(!teleported());

    // Vehicle handle was already handed to DELETE_VEHICLE by us.
    reset(Host { occupied: Some(true), vehicle: Some(veh), vehicle_exists: Some(true), ..Host::default() });
    super::DELETES.lock().unwrap_or_else(|e| e.into_inner()).may_ask(veh, std::time::Instant::now());
    assert_eq!(detach_ped(&m, ped, |_| false).outcome, DetachOutcome::Refused(UnseatReason::VehicleDeletePending));
    assert!(!teleported());
    assert_eq!(empty_vehicle_checked(&m, veh), DetachOutcome::Refused(UnseatReason::VehicleDeletePending));
    assert!(!teleported());

    // Valid vehicle -> unseats.
    reset(Host { occupied: Some(true), vehicle: Some(veh), vehicle_exists: Some(true), ..Host::default() });
    assert_eq!(detach_ped(&m, ped, |_| false).outcome, DetachOutcome::Unseated);
    assert!(teleported());
    super::DELETES.lock().unwrap_or_else(|e| e.into_inner()).asked.retain(|(g, _)| *g != ped && *g != veh);
}

#[test]
fn delete_ledger_has_does_not_record_and_expires() {
    use std::time::{Duration, Instant};
    let mut l = DeleteLedger::new();
    let t = Instant::now();
    let a = Guid { low: 9, high: 1 };
    assert!(!l.has(a, t));
    assert!(l.may_ask(a, t));
    assert!(l.has(a, t + Duration::from_secs(1)));
    assert!(!l.has(a, t + DeleteLedger::AGAIN_AFTER));
}

#[test]
fn unseat_stats_line_stays_under_400_chars() {
    unseat_stats::note_refusal(UnseatReason::VehicleRetired);
    let line = unseat_stats::take_line().expect("dirty after refusal");
    assert!(line.starts_with("ev=retire_unseat_counts "));
    assert!(line.len() < 400, "line too long: {} bytes: {line}", line.len());
}
