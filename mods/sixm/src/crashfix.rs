//! Guards for faults in the title itself. The first: a per-frame walk of a list of
//! entries re-reads an entry's pointer at +10h after acting on it and reads
//! through it even when it is gone (read of 0x28 at title+0x1EC8C3D; seen
//! twice in play with other players, 2026-12-08). The guard takes an entry
//! without one down the path the walk already has for a finished entry, which
//! checks every pointer.
//!
//! The patch jumps to a stub in memory of its own, so it stays good after the
//! mod is reloaded; it is made only over the exact bytes it expects.

use std::ffi::c_void;

use larp_mod_api::Mod;
use crate::native_guards as guards;

#[path = "drawable_health.rs"]
mod drawable_health;
pub(crate) fn admits_drawable(player: bool) -> bool { drawable_health::admits(player) }
pub(super) fn drawable_sample() -> Result<String, String> { drawable_health::sample() }

/// The title's image: the same name for every copy of this build.
const IMAGE: &[u8] = b"larp-image-b99f876b74d4a77f.dll\0";
/// `mov rax,[rdi+10h]; mov r12,0FFFFFFFF00000000h; cmp byte [rax+28h],0; js`
const AT: usize = 0x1EC_8C2F;
const EXPECT: [u8; 20] = [0x48, 0x8B, 0x47, 0x10, 0x49, 0xBC, 0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0x80, 0x78, 0x28, 0x00, 0x0F, 0x88];
/// The bytes replaced: those four instructions.
const LEN: usize = 24;
/// Where the walk lets an entry go, and where it moves to the next one.
const FINISHED: usize = 0x1EC_8C47;
const NEXT: usize = 0x1EC_8D53;

/// The head of the filter's walk over the seats (`mov rcx,[r14+8]; call;
/// cmp ebx,eax; jnb`), and what follows the walk.
const SEAT_AT: usize = 0x4AA_D563;
const SEAT_EXPECT: [u8; 17] = [0x49, 0x8B, 0x4E, 0x08, 0xE8, 0x14, 0x8D, 0x30, 0x00, 0x39, 0xC3, 0x0F, 0x83, 0x8A, 0x00, 0x00, 0x00];
const SEAT_DONE: usize = 0x4AA_D5FE;

/// A per-part update (`push rsi; push rdi; sub rsp,78h`, two register
/// saves) that reads through the part's pointer at +1180h without looking:
/// a read of 0x64 at title+0x506E177 (2026-12-09, with another player).
const PART_AT: usize = 0x506_E0A0;
const PART_EXPECT: [u8; 18] = [0x56, 0x57, 0x48, 0x83, 0xEC, 0x78, 0xC5, 0xF8, 0x29, 0x7C, 0x24, 0x60, 0xC5, 0xF8, 0x29, 0x74, 0x24, 0x50];

/// Another that reads through the same pointer at +1180h without looking
/// (`push r15; push r14; push rsi; push rdi; push rbp; push rbx; sub
/// rsp,0D8h`): a read of 0 at title+0x5CAEB72 (2026-12-09, many clones).
const PLACE_AT: usize = 0x5CA_E950;
const PLACE_EXPECT: [u8; 15] = [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xD8, 0x00, 0x00, 0x00];

/// A getter (`mov rax,[rcx+68h]; vmovss xmm0,[rax+40h]; ret`, then padding)
/// called with no object in a ped's update: a read of 0x68 at
/// title+0x4E3FA80, the commonest fault with other players' people about
/// (2026-12-09).
const GET_AT: usize = 0x4E3_FA80;
const GET_EXPECT: [u8; 16] = [0x48, 0x8B, 0x41, 0x68, 0xC5, 0xFA, 0x10, 0x40, 0x40, 0xC3, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC];

const EXECUTE_READWRITE: u32 = 0x40;
const COMMIT_RESERVE: u32 = 0x3000;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleA(name: *const u8) -> usize;
    fn Sleep(ms: u32);
    fn VirtualAlloc(at: *const c_void, len: usize, kind: u32, protect: u32) -> *mut u8;
    fn VirtualProtect(at: *const u8, len: usize, protect: u32, old: *mut u32) -> i32;
    fn FlushInstructionCache(process: isize, at: *const u8, len: usize) -> i32;
    fn VirtualFree(at: *mut u8, len: usize, kind: u32) -> i32;
}

/// `jmp [rip]` to `to`.
fn jump(to: usize) -> [u8; 14] {
    let mut j = [0xFF, 0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    j[6..].copy_from_slice(&(to as u64).to_le_bytes());
    j
}

pub fn apply(m: &Mod) {
    // SAFETY: a lookup of a loaded module by a NUL-terminated name.
    let base = unsafe { GetModuleHandleA(IMAGE.as_ptr()) };
    if base == 0 {
        return m.log("crashfix: another build of the title; no guards");
    }
    let mut entry = vec![
        0x49, 0xBC, 0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, // mov r12, 0FFFFFFFF00000000h
        0x48, 0x8B, 0x47, 0x10, // mov rax, [rdi+10h]
        0x48, 0x85, 0xC0, // test rax, rax
        0x74, 0x06, // jz finished
        0x80, 0x78, 0x28, 0x00, // cmp byte [rax+28h], 0
        0x78, 0x0E, // js next
    ];
    entry.extend_from_slice(&jump(base + FINISHED));
    entry.extend_from_slice(&jump(base + NEXT));
    patch(m, "list walk", base + AT, &EXPECT, LEN, &entry);

    // GET_CLOSEST_VEHICLE's filter looks at who is in each vehicle, and
    // faults on some (no seat list, or a seat it can't read). The look is
    // skipped: sixm checks the seats itself.
    patch(m, "vehicle search", base + SEAT_AT, &SEAT_EXPECT, SEAT_EXPECT.len(), &jump(base + SEAT_DONE));

    patch(m, "part update", base + PART_AT, &PART_EXPECT, PART_EXPECT.len(), &guard_part(base + PART_AT, &PART_EXPECT));
    let get = [
        0x48, 0x85, 0xC9, // test rcx, rcx
        0x74, 0x13, // jz none
        0x48, 0x8B, 0x41, 0x68, // mov rax, [rcx+68h]
        0x48, 0x85, 0xC0, // test rax, rax
        0x74, 0x0A, // jz none
        0xC5, 0xFA, 0x10, 0x40, 0x40, // vmovss xmm0, [rax+40h]
        0xC3, // ret
        0x90, 0x90, 0x90, 0x90, // (none is at +24)
        0xC5, 0xF8, 0x57, 0xC0, // vxorps xmm0, xmm0, xmm0
        0xC3, // ret
    ];
    patch(m, "empty getter", base + GET_AT, &GET_EXPECT, GET_EXPECT.len(), &get);
    patch(m, "part place", base + PLACE_AT, &PLACE_EXPECT, PLACE_EXPECT.len(), &guard_part(base + PLACE_AT, &PLACE_EXPECT));
    patch(m, "vehicle update lookup", base + guards::VEHICLE_AT, &guards::VEHICLE_BYTES, guards::VEHICLE_BYTES.len(),
        &guards::vehicle(base + guards::VEHICLE_AT + guards::VEHICLE_BYTES.len(), base + 0x35F_650E));
    // Setup can leave a partial allocation. Take the original failure path,
    // which releases any owned record/array and resets the update state.
    patch(m, "update allocation", base + guards::SETUP_AT, &guards::SETUP_BYTES, guards::SETUP_BYTES.len(),
        &guards::setup(base + guards::SETUP_AT + guards::SETUP_BYTES.len(), base + 0x153_75A8));
    // Recheck after the intervening title helper as well.
    patch(m, "update record", base + guards::RECORD_AT, &guards::RECORD_BYTES, guards::RECORD_BYTES.len(),
        &guards::record(base + guards::RECORD_AT + guards::RECORD_BYTES.len(), base + 0x153_75A8));
    patch(m, "update array", base + guards::ARRAY_AT, &guards::ARRAY_BYTES, guards::ARRAY_BYTES.len(),
        &guards::array(base + guards::ARRAY_AT + guards::ARRAY_BYTES.len(), base + 0x153_74E7));
    patch(m, "update array scan", base + guards::ARRAY_SCAN_AT, &guards::ARRAY_SCAN_BYTES, guards::ARRAY_SCAN_BYTES.len(),
        &guards::array_scan(base + guards::ARRAY_SCAN_AT + guards::ARRAY_SCAN_BYTES.len(), base + 0x153_74E7));
    // The early exit also depends on the original completed stack prologue,
    // not just the displaced call instructions. Refuse a modified frame.
    let boundary_frame=unsafe {std::slice::from_raw_parts((base+guards::BOUNDARY_PROLOGUE_AT) as *const u8,guards::BOUNDARY_PROLOGUE.len())};
    if boundary_frame==guards::BOUNDARY_PROLOGUE {
        patch(m, "vehicle update boundary", base + guards::BOUNDARY_AT, &guards::BOUNDARY_BYTES, guards::BOUNDARY_BYTES.len(),
            &guards::boundary(base + guards::BOUNDARY_AT + guards::BOUNDARY_BYTES.len(), base + 0x4DA_0DF0, base + 0x4FC_FF50, base + 0x4E4_F2E0));
    } else {
        m.log("crashfix: vehicle update boundary: prologue changed; no guard");
    }
    patch(m, "vehicle later consumer", base + guards::SECOND_VEHICLE_AT, &guards::SECOND_VEHICLE_BYTES, guards::SECOND_VEHICLE_BYTES.len(),
        &guards::second_vehicle(base + guards::SECOND_VEHICLE_AT + guards::SECOND_VEHICLE_BYTES.len(), base + 0x388_9FCE, base + 0x4DA_0DF0));
    patch(m, "vehicle motion boundary", base + guards::MOTION_ENTRY_AT, &guards::MOTION_ENTRY_BYTES, guards::MOTION_ENTRY_BYTES.len(),
        &guards::motion_entry(base + guards::MOTION_ENTRY_AT + guards::MOTION_ENTRY_BYTES.len(), base + 0x4DA_0DF0));
    patch(m, "vehicle motion consumer", base + guards::MOTION_AT, &guards::MOTION_BYTES, guards::MOTION_BYTES.len(),
        &guards::motion(base + guards::MOTION_AT + guards::MOTION_BYTES.len(), base + 0x3D0_3966, base + 0x4DA_0DF0));
    patch(m, "vehicle part set", base + guards::PARTS_AT, &guards::PARTS_BYTES, guards::PARTS_BYTES.len(),
        &guards::parts(base + guards::PARTS_AT + guards::PARTS_BYTES.len()));
    patch(m, "vehicle collision target", base + guards::COLLISION_AT, &guards::COLLISION_BYTES, guards::COLLISION_BYTES.len(),
        &guards::collision(base + guards::COLLISION_AT + guards::COLLISION_BYTES.len(), base + 0x505_AC46, base + 0x4DA_0DF0));
    let steer_entry = unsafe { std::slice::from_raw_parts((base + guards::STEER_ENTRY_AT) as *const u8, guards::STEER_ENTRY.len()) };
    let steer_exit = unsafe { std::slice::from_raw_parts((base + guards::STEER_EXIT_AT) as *const u8, guards::STEER_EXIT.len()) };
    if steer_entry == guards::STEER_ENTRY && steer_exit == guards::STEER_EXIT {
        patch(m, "vehicle part physics", base + guards::STEER_AT, &guards::STEER_BYTES, guards::STEER_BYTES.len(),
            &guards::steer(base + guards::STEER_AT + guards::STEER_BYTES.len(), base + guards::STEER_EXIT_AT));
    } else {
        m.log("crashfix: vehicle part physics: frame changed; no guard");
    }
    let link_gone = unsafe { std::slice::from_raw_parts((base + guards::LINK_GONE) as *const u8, guards::LINK_GONE_BYTES.len()) };
    if link_gone == guards::LINK_GONE_BYTES {
        patch(m, "linked object", base + guards::LINK_AT, &guards::LINK_BYTES, guards::LINK_BYTES.len(),
            &guards::link(base + guards::LINK_AT + guards::LINK_BYTES.len(), base + guards::LINK_GONE));
    } else {
        m.log("crashfix: linked object: the way out changed; no guard");
    }
    let no_ground = unsafe { std::slice::from_raw_parts((base + guards::GROUND_NONE) as *const u8, guards::GROUND_NONE_BYTES.len()) };
    if no_ground == guards::GROUND_NONE_BYTES {
        patch(m, "ground check", base + guards::GROUND_AT, &guards::GROUND_BYTES, guards::GROUND_BYTES.len(),
            &guards::ground(base + guards::GROUND_AT + guards::GROUND_BYTES.len(), base + guards::GROUND_NONE));
    } else {
        m.log("crashfix: ground check: the way out changed; no guard");
    }
    patch(m, "world unload", base + guards::DESTROY_AT, &guards::DESTROY_BYTES, guards::DESTROY_BYTES.len(),
        &guards::destroy(base + guards::DESTROY_AT + guards::DESTROY_BYTES.len(), base + guards::REGISTERED));
    later_guards(base, &|what, at, bytes, stub| patch(m, what, at, bytes, bytes.len(), stub));
    // Keep the original missing-contact continuation: it writes the loop's
    // zero vector, then runs the normal per-part cleanup and next iteration.
    let empty_contact = unsafe { std::slice::from_raw_parts(
        (base + guards::CONTACT_EMPTY) as *const u8, guards::CONTACT_EMPTY_BYTES.len()) };
    let contact_args = unsafe { std::slice::from_raw_parts(
        (base + guards::CONTACT_ARGS_AT) as *const u8, guards::CONTACT_ARGS.len()) };
    let contact_zero = unsafe { std::slice::from_raw_parts(
        (base + guards::CONTACT_ZERO_AT) as *const u8, guards::CONTACT_ZERO.len()) };
    if empty_contact == guards::CONTACT_EMPTY_BYTES
        && contact_args == guards::CONTACT_ARGS && contact_zero == guards::CONTACT_ZERO {
        patch(m, "vehicle contact surface", base + guards::CONTACT_AT,
            &guards::CONTACT_BYTES, guards::CONTACT_BYTES.len(),
            &guards::contact(base + guards::CONTACT_AT + guards::CONTACT_BYTES.len(),
                base + guards::CONTACT_EMPTY, base + 0x26_E850));
    } else {
        m.log("crashfix: vehicle contact surface: context changed; no guard");
    }
}

/// Found from crash reports on 2026-12-12; each at its own place in
/// `native_guards.rs`.
fn later_guards(base: usize, put: &dyn Fn(&str, usize, &[u8], &[u8])) {
    let after = |at: usize, bytes: &[u8]| base + at + bytes.len();
    // SAFETY: memory of our own, zeroed, for as long as the game runs.
    let locks = unsafe { VirtualAlloc(std::ptr::null(), guards::CONTACTS_LOCKS * 4, COMMIT_RESERVE, 4) } as usize;
    if locks != 0 {
        put("contacts given back", base + guards::CONTACTS_AT, &guards::CONTACTS_BYTES,
            &guards::contacts(after(guards::CONTACTS_AT, &guards::CONTACTS_BYTES), base + guards::CONTACTS_FIRST, locks, Sleep as *const () as usize));
    }
    put("held object", base + guards::HELD_AT, &guards::HELD_BYTES,
        &guards::held(after(guards::HELD_AT, &guards::HELD_BYTES)));
    put("vehicle piece", base + guards::PIECE_AT, &guards::PIECE_BYTES,
        &guards::piece(after(guards::PIECE_AT, &guards::PIECE_BYTES), base + guards::PIECE_OTHER));
    put("missing list", base + guards::LIST_AT, &guards::LIST_BYTES,
        &guards::list(after(guards::LIST_AT, &guards::LIST_BYTES), base + guards::LIST_EMPTY));
    put("model part", base + guards::MODEL_PART_AT, &guards::MODEL_PART_BYTES,
        &guards::model_part(after(guards::MODEL_PART_AT, &guards::MODEL_PART_BYTES), base + guards::MODEL_PART_SKIP));
    put("driver's animation", base + guards::SUBJECT_AT, &guards::SUBJECT_BYTES,
        &guards::subject(after(guards::SUBJECT_AT, &guards::SUBJECT_BYTES), base + guards::SUBJECT_NONE, base + guards::SUBJECT_OTHER));
    put("handbrake", base + guards::HANDBRAKE_AT, &guards::HANDBRAKE_BYTES,
        &guards::handbrake(after(guards::HANDBRAKE_AT, &guards::HANDBRAKE_BYTES), base + guards::HANDBRAKE_FIRST));
    put("vehicle controls", base + guards::CONTROL_AT, &guards::CONTROL_BYTES,
        &guards::nothing(&guards::CONTROL_BYTES, after(guards::CONTROL_AT, &guards::CONTROL_BYTES)));
    put("blip lookup", base + guards::BLIP_AT, &guards::BLIP_BYTES,
        &guards::nothing(&guards::BLIP_BYTES, after(guards::BLIP_AT, &guards::BLIP_BYTES)));
}

/// A stub for a function at `at` that returns 0 when its part has no pointer
/// at +1180h, and else runs its first instructions (`head`) and goes on.
fn guard_part(at: usize, head: &[u8]) -> Vec<u8> {
    let mut stub = vec![
        0x48, 0x83, 0xB9, 0x80, 0x11, 0x00, 0x00, 0x00, // cmp qword [rcx+1180h], 0
        0x75, 0x03, // jnz on
        0x31, 0xC0, // xor eax, eax
        0xC3, // ret
    ];
    stub.extend_from_slice(head);
    stub.extend_from_slice(&jump(at + head.len()));
    stub
}

/// Puts a jump to `stub` over the `len` bytes at `at`, which start `expect`.
fn patch(m: &Mod, what: &str, at: usize, expect: &[u8], len: usize, stub: &[u8]) {
    m.log(&format!("crashfix: {what}: {}", install(at, expect, len, stub)));
}

/// The same; what came of it.
fn install(at: usize, expect: &[u8], len: usize, stub: &[u8]) -> String {
    let at = at as *mut u8;
    // SAFETY: inside the title's code, which is mapped and readable.
    let now = unsafe { std::slice::from_raw_parts(at, len) };
    if now[..2] == [0xFF, 0x25] {
        return "the guard is already in".into();
    }
    if now[..expect.len()] != *expect {
        return "the code is not as expected; no guard".into();
    }
    // SAFETY: new memory of our own, large enough for the stub; then `len`
    // bytes of the title's code, checked above, made writable and put back.
    unsafe {
        let mem = VirtualAlloc(std::ptr::null(), stub.len(), COMMIT_RESERVE, EXECUTE_READWRITE);
        if mem.is_null() {
            return "no memory for the guard".into();
        }
        std::ptr::copy_nonoverlapping(stub.as_ptr(), mem, stub.len());
        let mut over = vec![0x90u8; len];
        over[..14].copy_from_slice(&jump(mem as usize));
        let original=now.to_vec();
        if FlushInstructionCache(-1,mem,stub.len())==0 {
            VirtualFree(mem,0,0x8000);
            return "could not flush the stub; no guard".into();
        }
        let mut old=0;
        if VirtualProtect(mem,stub.len(),0x20,&mut old)==0 {
            VirtualFree(mem,0,0x8000);
            return "could not protect the stub; no guard".into();
        }
        if let Err(reason)=crate::code_patch::replace(at,&original,&over) {
            // It may have installed before a final protection/cache failure.
            // Keep the process-lifetime stub alive in either case.
            return reason.into();
        }
    }
    "the guard is in".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The guards in the title's own code, run: `SIXM_TITLE_IMAGE=<the image
    /// larp keeps> cargo test -p sixm title_image -- --ignored`.
    #[test]
    #[ignore = "needs the title's image"]
    fn guards_run_in_the_title_image() {
        let file = std::fs::read(std::env::var("SIXM_TITLE_IMAGE").unwrap()).unwrap();
        let word = |at: usize| u32::from_le_bytes(file[at..at + 4].try_into().unwrap()) as usize;
        let pe = word(0x3C);
        let (sections, optional) = (word(pe + 6) & 0xFFFF, word(pe + 20) & 0xFFFF);
        // SAFETY: the image laid out in memory of our own; only code that
        // needs nothing else of the title is run, with its helpers emptied.
        unsafe {
            let p = VirtualAlloc(std::ptr::null(), word(pe + 24 + 56), COMMIT_RESERVE, EXECUTE_READWRITE);
            assert!(!p.is_null());
            for i in 0..sections {
                let s = pe + 24 + optional + 40 * i;
                let (va, size, raw) = (word(s + 12), word(s + 16), word(s + 20));
                std::ptr::copy_nonoverlapping(file[raw..raw + size].as_ptr(), p.add(va), size);
            }
            for helper in [0x4E7_1130usize, 0x4EC_6720, 0x4EC_6670, 0x4D9_C130, 0x4B40, 0x4D9_DAB0] {
                p.add(helper).write(0xC3);
            }
            extern "system" fn fill(to: *mut u8, with: u8, n: usize) {
                // SAFETY: as the title's own call of memset asks.
                unsafe { std::ptr::write_bytes(to, with, n) }
            }
            p.add(0x5F4_0580).copy_from_nonoverlapping(jump(fill as *const () as usize).as_ptr(), 14);
            let base = p as usize;
            later_guards(base, &|what, at, bytes, stub| {
                assert_eq!(install(at, bytes, bytes.len(), stub), "the guard is in", "{what}");
            });
            let call = |at: usize, a: usize, b: usize| {
                eprintln!("title+{at:X}");
                let f: extern "system" fn(usize, usize) -> usize = std::mem::transmute(base + at);
                f(a, b)
            };
            assert_eq!(call(guards::HANDBRAKE_AT, 0, 1), 0);
            assert_eq!((call(guards::CONTROL_AT, 0, 5 << 32), call(guards::BLIP_AT, 0, 16)), (0, 0));
            // What an animation works on: none without a context or a number.
            let context = [0usize, 0, 0, 0, 7, 8, 9];
            let c = context.as_ptr() as usize;
            assert_eq!([(0, 0), (0, 2), (c, 0xFFFF_FFFF), (c, 0), (c, 2)].map(|(c, i)| call(guards::SUBJECT_AT, c, i)), [0, 0, 0, 7, 9]);
            p.add(guards::SUBJECT_OTHER).copy_from_nonoverlapping([0xB8u8, 5, 0, 0, 0, 0xC3].as_ptr(), 6); // mov eax,5; ret
            assert_eq!([3, 4].map(|i| call(guards::SUBJECT_AT, c, i)), [5, 5]);
            let nothing = [0usize; 32];
            let mut controls = [0usize; 32];
            controls[2] = nothing.as_ptr() as usize;
            assert_eq!(call(guards::CONTROL_AT, controls.as_ptr() as usize, 5 << 32), 0);

            // A list of three contacts, given back once and then empty.
            let mut entries = [7u8; 3 * 64];
            let mut list = [entries.as_mut_ptr() as usize, 0, 0, 3 << 32, 1 << 32];
            let l = list.as_mut_ptr();
            for _ in 0..2 {
                call(guards::CONTACTS_AT, l as usize, 0);
                assert_eq!((l.read_volatile(), l.add(4).read_volatile()), (0, 0));
            }
            assert_eq!(entries[0x20..0x28], [0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF]);

            // What an object holds: destroyed once.
            static DESTROYED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            extern "system" fn destroy(_: usize, _: u32) {
                DESTROYED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            let table = [0, destroy as *const () as usize];
            let held = [table.as_ptr() as usize];
            let mut object = [0usize; 64];
            object.as_mut_ptr().add(0xC0 / 8).write_volatile(held.as_ptr() as usize);
            for _ in 0..2 {
                call(guards::HELD_AT, object.as_mut_ptr() as usize, 0);
            }
            assert_eq!(DESTROYED.load(std::sync::atomic::Ordering::SeqCst), 1);

            // Into the middle of the two others, in the frames they have.
            let run = |frame: &[u8], at: usize, a: usize| {
                let code = VirtualAlloc(std::ptr::null(), 4096, COMMIT_RESERVE, EXECUTE_READWRITE);
                let bytes = [frame, &jump(base + at)].concat();
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), code, bytes.len());
                eprintln!("into title+{at:X}");
                let f: extern "system" fn(usize) -> usize = std::mem::transmute(code);
                f(a)
            };
            // push r15..r12,rsi,rdi,rbp,rbx; sub rsp,48h; mov rax,rcx
            let frame = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x48, 0x48, 0x89, 0xC8];
            assert_eq!(run(&frame, guards::LIST_AT, 0), 0);
            let empty = [0usize; 2];
            run(&frame, guards::LIST_AT, empty.as_ptr() as usize);
            // push r15,r14,rsi,rdi,rbx; sub rsp,20h; mov rsi,[rcx+8];
            // mov rcx,[rcx]; xor edi,edi; xor r15d,r15d
            let frame = [
                0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20,
                0x48, 0x8B, 0x71, 8, 0x48, 0x8B, 9, 0x31, 0xFF, 0x45, 0x31, 0xFF,
            ];
            let pass = [0u8; 0x400];
            let door = [0usize, 0, 7];
            for part in [0, door.as_ptr() as usize] {
                let parts = [part];
                let both = [parts.as_ptr() as usize, pass.as_ptr() as usize];
                run(&frame, guards::PIECE_AT, both.as_ptr() as usize);
            }
            // Part 6 of a model: skipped with no model or no list, else found.
            // push rsi; push r15; mov rsi,rcx; mov r15d,6
            let frame = [0x56, 0x41, 0x57, 0x48, 0x89, 0xCE, 0x41, 0xBF, 6, 0, 0, 0];
            let back = [0x41, 0x5F, 0x5E, 0xC3]; // pop r15; pop rsi; ret
            let after = guards::MODEL_PART_AT + guards::MODEL_PART_BYTES.len();
            p.add(after).copy_from_nonoverlapping(back.as_ptr(), back.len());
            let skipped = [&[0xB8, 1, 0, 0, 0][..], &back].concat(); // mov eax,1
            p.add(guards::MODEL_PART_SKIP).copy_from_nonoverlapping(skipped.as_ptr(), skipped.len());
            let (bare, full) = ([0usize; 4], [0usize, 0, 0, 0x10_0000]);
            for (model, part) in [(0, 1), (bare.as_ptr() as usize, 1), (full.as_ptr() as usize, 0x10_0000 + 6 * 0x1B0)] {
                let car = [0, 0, 0, 0, 0, 0, model];
                assert_eq!(run(&frame, guards::MODEL_PART_AT, car.as_ptr() as usize), part);
            }
        }
    }
}
