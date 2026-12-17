//! Position-independent guards for the b99f876b74d4a77f title. The failure
//! targets belong to the original functions, including their cleanup/unwind.

// A vehicle-part contact pass reloads the surface after testing its handle.
// That slot can already be empty; the sampler dereferences RDX at +38h after
// entering its TLS lock bookkeeping (the 26EA7A crash on 2026-12-10).
pub(super) const CONTACT_AT: usize = 0x2C_7B4C;
pub(super) const CONTACT_ARGS_AT: usize = 0x2C_7B38;
pub(super) const CONTACT_ARGS: [u8; 20] = [
    0x48, 0x8B, 0x14, 0x08, // mov rdx,[rax+rcx]
    0x8B, 0x4C, 0x24, 0x30, 0x89, 0x4C, 0x24, 0x20,
    0x48, 0x8D, 0x8C, 0x24, 0xC0, 0, 0, 0,
];
pub(super) const CONTACT_ZERO_AT: usize = 0x2C_75AE;
pub(super) const CONTACT_ZERO: [u8; 4] = [0xC5, 0xC8, 0x57, 0xF6];
pub(super) const CONTACT_BYTES: [u8; 14] = [
    0xE8, 0xFF, 0x6C, 0xFA, 0xFF, // call 26E850
    0xC5, 0xF8, 0x28, 0x84, 0x24, 0xC0, 0, 0, 0, // vmovaps xmm0,[rsp+C0h]
];
pub(super) const CONTACT_EMPTY: usize = 0x2C_7808;
pub(super) const CONTACT_EMPTY_BYTES: [u8; 18] = [
    0xC4, 0xC1, 0x78, 0x29, 0xB4, 0x3E, 0x50, 0x24, 0, 0, // zero current contact vector
    0x4D, 0x8D, 0x8C, 0x3E, 0x10, 0x1C, 0, 0, // normal per-part continuation
];

/// A state machine's running update uses the object at its +780h, calls four
/// helpers, then uses it again without looking: a read of 0 at title+0x812893
/// (2026-12-12, in a car as ~30 shared people and cars went away).
pub(super) const LINK_AT: usize = 0x81_2884;
pub(super) const LINK_BYTES: [u8; 24] = [
    0x48, 0x8B, 0x8E, 0x80, 7, 0, 0, // mov rcx,[rsi+780h]
    0x48, 0x8D, 0x7C, 0x24, 0x20, // lea rdi,[rsp+20h]
    0x48, 0x89, 0xFA, // mov rdx,rdi
    0x48, 0x8B, 0x01, // mov rax,[rcx]
    0xFF, 0x90, 0xB0, 0, 0, 0, // call [rax+B0h]
];
/// Where the same update goes when the object is gone before it starts: it
/// clears its flag, moves to its last state and returns. It needs RSI only.
pub(super) const LINK_GONE: usize = 0x81_299C;
pub(super) const LINK_GONE_BYTES: [u8; 26] = [
    0x80, 0xA6, 4, 8, 0, 0, 0xDF, 0x48, 0x89, 0xF1, 0x66, 0xBA, 4, 0,
    0xE8, 0xB1, 0x0C, 0, 0, 0x31, 0xFF, 0xE9, 0x52, 0xFF, 0xFF, 0xFF,
];

/// A person's model flags read for a second object (sub at title+625430):
/// its model info, looked up by the archetype id at +9Ch, is used without a
/// check and faults (read of 15h at title+62569D) when the id has none.
/// Fluxer ticket 20, builds 192-193, about ten minutes into busy servers.
/// Its sibling lookup (title+62545B) is checked; with no model info the
/// guard takes the way the code goes when neither flag is set.
pub(super) const MODEL_FLAGS_AT: usize = 0x62_568F;
pub(super) const MODEL_FLAGS_BYTES: [u8; 14] = [
    0x48, 0x89, 0xCB, // mov rbx,rcx
    0x8B, 0x89, 0x9C, 0, 0, 0, // mov ecx,[rcx+9Ch]
    0xE8, 0xE3, 0x0B, 0x8D, 0x04, // call title+4EF6280 (model info)
];
/// Where the code goes with neither flag set, `mov rcx,rbx` done first.
pub(super) const MODEL_FLAGS_NONE: usize = 0x62_54D2;
pub(super) const MODEL_FLAGS_NONE_BYTES: [u8; 5] = [0xE8, 0x89, 0x0C, 0x8D, 0x04];
pub(super) const MODEL_INFO: usize = 0x4EF_6280;

/// [`MODEL_FLAGS_AT`]: the lookup, then on to the flag tests only with an answer.
pub(super) fn model_flags(resume: usize, none: usize, lookup: usize) -> Vec<u8> {
    let mut code = MODEL_FLAGS_BYTES[..9].to_vec();
    code.extend_from_slice(&call(lookup));
    code.extend_from_slice(&[0x48, 0x85, 0xC0, 0x74, 0]); // test rax,rax; jz none
    let branch = code.len() - 1;
    code.extend_from_slice(&jump(resume));
    code[branch] = u8::try_from(code.len() - branch - 1).expect("short guard branch");
    code.extend_from_slice(&[0x48, 0x89, 0xD9]); // mov rcx,rbx
    code.extend_from_slice(&jump(none));
    code
}

pub(super) const VEHICLE_AT: usize = 0x35F_43BA;
pub(super) const COLLISION_AT: usize = 0x505_AC22;
pub(super) const COLLISION_BYTES: [u8; 19] = [
    0x8B, 0xAB, 0x9C, 0, 0, 0, 0x89, 0xE9, 0xE8, 0xC1, 0x61, 0xD4, 0xFF,
    0xF6, 0x40, 0x28, 6, 0x75, 0x11,
];
pub(super) const PARTS_AT: usize = 0x518_D3C0;
pub(super) const PARTS_BYTES: [u8; 19] = [
    0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53,
    0x48, 0x81, 0xEC, 0x98, 2, 0, 0,
];
pub(super) const STEER_AT: usize = 0x513_64AE;
pub(super) const STEER_BYTES: [u8; 14] = [
    0x4C, 0x8B, 0x81, 0x80, 0x11, 0, 0, 0x48, 0x8B, 0x91, 0x68, 0x11, 0, 0,
];
pub(super) const STEER_ENTRY_AT: usize = 0x513_6380;
pub(super) const STEER_ENTRY: [u8; 35] = [
    0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x60,
    0xC5, 0x78, 0x29, 0x4C, 0x24, 0x50, 0xC5, 0x78, 0x29, 0x44, 0x24, 0x40,
    0xC5, 0xF8, 0x29, 0x7C, 0x24, 0x30, 0xC5, 0xF8, 0x29, 0x74, 0x24, 0x20,
];
pub(super) const STEER_EXIT_AT: usize = 0x513_66C5;
pub(super) const STEER_EXIT: [u8; 36] = [
    0xC5, 0xF8, 0x28, 0x74, 0x24, 0x20, 0xC5, 0xF8, 0x28, 0x7C, 0x24, 0x30,
    0xC5, 0x78, 0x28, 0x44, 0x24, 0x40, 0xC5, 0x78, 0x28, 0x4C, 0x24, 0x50,
    0x48, 0x83, 0xC4, 0x60, 0x5B, 0x5F, 0x5E, 0x41, 0x5E, 0x41, 0x5F, 0xC3,
];
pub(super) const MOTION_ENTRY_AT: usize = 0x3CF_ED30;
// Only pushes and a stack adjustment: no relative operands to relocate.
pub(super) const MOTION_ENTRY_BYTES: [u8; 19] = [
    0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53,
    0x48, 0x81, 0xEC, 0x28, 8, 0, 0,
];
pub(super) const MOTION_AT: usize = 0x3D0_3745;
pub(super) const MOTION_BYTES: [u8; 17] = [
    0x89, 0xD9, 0xE8, 0xA4, 0xD6, 9, 1, 0xF6, 0x40, 0x28, 4,
    0x0F, 0x85, 0x10, 2, 0, 0,
];
pub(super) const BOUNDARY_AT: usize = 0x3D0_12A9;
pub(super) const BOUNDARY_PROLOGUE_AT: usize = 0x3D0_1280;
pub(super) const BOUNDARY_PROLOGUE: [u8; 41] = [
    0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0x88,
    0, 0, 0, 0xC5, 0xF8, 0x29, 0x74, 0x24, 0x70, 0x8B, 0xB1, 0x9C, 0, 0, 0, 0x48, 0x89, 0xCB, 0xC5,
    0xF8, 0x28, 0xF2, 0x49, 0x89, 0xD6,
];
pub(super) const BOUNDARY_BYTES: [u8; 17] = [
    0x89, 0xF1, 0xE8, 0xA0, 0xEC, 0x2C, 1, 0x89, 0xF1, 0x49, 0x89, 0xC5, 0xE8, 0x26, 0xE0, 0x14, 1,
];
pub(super) const SECOND_VEHICLE_AT: usize = 0x388_9977;
pub(super) const SECOND_VEHICLE_BYTES: [u8; 18] = [
    0x89, 0xD9, 0xE8, 0x72, 0x74, 0x51, 1, 0x8B, 0x40, 0x28, 0xA8, 4, 0x0F, 0x84, 0x45, 6, 0, 0,
];
pub(super) const VEHICLE_BYTES: [u8; 16] = [
    0xF6, 0x40, 0x28, 4, 0x0F, 0x84, 0x4A, 0x21, 0, 0, 0x8A, 0x46, 0x31, 0x8A, 0x4E, 0x36,
];
pub(super) const SETUP_AT: usize = 0x153_7542;
pub(super) const SETUP_BYTES: [u8; 16] = [
    0xC5, 0xFA, 0x10, 0x8F, 0x6C, 6, 0, 0, 0xC5, 0xFA, 0x10, 0x97, 0x70, 6, 0, 0,
];
pub(super) const RECORD_AT: usize = 0x153_7562;
pub(super) const RECORD_BYTES: [u8; 16] = [
    0x48, 0x8B, 0x87, 0x90, 5, 0, 0, 0x8B, 0x40, 0x20, 0x83, 0xC0, 0xFD, 0x83, 0xF8, 2,
];
pub(super) const ARRAY_AT: usize = 0x153_73FA;
pub(super) const ARRAY_BYTES: [u8; 19] = [
    0x44, 0x8B, 0x44, 0x10, 0x20, 0x41, 0x83, 0xC0, 0xFD, 0x41, 0x83, 0xF8, 2, 0x0F, 0x83, 0xDA, 0,
    0, 0,
];
pub(super) const ARRAY_SCAN_AT: usize = 0x153_744C;
pub(super) const ARRAY_SCAN_BYTES: [u8; 18] = [
    0x48, 0x8B, 0x86, 0x98, 5, 0, 0, 0x01, 0xD1, 0x31, 0xD2, 0xC1, 0xE1, 3, 0x48, 0x8D, 0x0C, 0x89,
];

pub(super) fn jump(to: usize) -> [u8; 14] {
    let mut bytes = [0u8; 14];
    bytes[..2].copy_from_slice(&[0xFF, 0x25]);
    bytes[6..].copy_from_slice(&(to as u64).to_le_bytes());
    bytes
}

/// Indirect CALL with an embedded target and a jump over its data on return.
/// This preserves the title's existing 32-byte call shadow space.
fn call(to: usize) -> [u8; 16] {
    let mut bytes = [0xFF, 0x15, 2, 0, 0, 0, 0xEB, 8, 0, 0, 0, 0, 0, 0, 0, 0];
    bytes[8..].copy_from_slice(&(to as u64).to_le_bytes());
    bytes
}

/// Missing contact surfaces take the caller's existing zero-contact path.
/// Check before the sampler acquires its TLS locks, and leave its output
/// scratch unread on failure. Valid calls retain all five original arguments,
/// shadow space, stack alignment, and the subsequent SIMD load/store.
pub(super) fn contact(resume: usize, empty: usize, sampler: usize) -> Vec<u8> {
    let mut code = vec![0x48, 0x85, 0xD2]; // test rdx,rdx
    let absent = conditional(&mut code, 0x84);
    code.extend_from_slice(&call(sampler));
    code.extend_from_slice(&CONTACT_BYTES[5..]);
    code.extend_from_slice(&jump(resume));
    let fallback = code.len();
    near_target(&mut code, absent, fallback);
    code.extend_from_slice(&jump(empty));
    code
}

/// The linked object, looked at again after the helpers ([`LINK_AT`]).
pub(super) fn link(resume: usize, gone: usize) -> Vec<u8> {
    let mut code = LINK_BYTES[..7].to_vec();
    code.extend_from_slice(&[0x48, 0x85, 0xC9]); // test rcx,rcx
    let absent = conditional(&mut code, 0x84);
    code.extend_from_slice(&LINK_BYTES[7..]);
    code.extend_from_slice(&jump(resume));
    let fallback = code.len();
    near_target(&mut code, absent, fallback);
    code.extend_from_slice(&jump(gone));
    code
}

/// Unloading the world (a save loaded, or the mode changed) destroys a list
/// of objects one by one. Destroying one can take others on the list with
/// it, and the title stops (`int3` at title+810BC2) when it reaches one that
/// is gone: seen 2026-12-08 and 2026-12-12, loading a save from free roam.
/// The guard makes the title's own check and leaves a gone object be.
pub(super) const DESTROY_AT: usize = 0x81_0BB0;
pub(super) const DESTROY_BYTES: [u8; 19] = [
    0x56, 0x57, 0x53, // push rsi; push rdi; push rbx
    0x48, 0x83, 0xEC, 0x30, // sub rsp,30h
    0x89, 0xCE, // mov esi,ecx
    0xE8, 0x22, 0x5A, 0x75, 0x04, // call 4F665E0 (is it registered?)
    0x84, 0xC0, 0x75, 0x01, 0xCC, // test al,al; jne +1; int3
];
pub(super) const REGISTERED: usize = 0x4F6_65E0;

/// `resume` is what follows [`DESTROY_BYTES`]; `registered` the title's check.
pub(super) fn destroy(resume: usize, registered: usize) -> Vec<u8> {
    let mut code = DESTROY_BYTES[..9].to_vec();
    code.extend_from_slice(&[0x48, 0xB8]); // mov rax,registered
    code.extend_from_slice(&(registered as u64).to_le_bytes());
    code.extend_from_slice(&[0xFF, 0xD0, 0x84, 0xC0]); // call rax; test al,al
    let gone = conditional(&mut code, 0x84);
    code.extend_from_slice(&jump(resume));
    let out = code.len();
    near_target(&mut code, gone, out);
    code.extend_from_slice(&[0x48, 0x83, 0xC4, 0x30, 0x5B, 0x5F, 0x5E, 0xC3]);
    code
}

/// A character's ground check gathers the contacts under the feet (a list
/// and its count at +1Eh), then takes the nearest. Teleported at that moment,
/// the list was already gone and the count was not: a read of 30h at
/// title+33ADB05 (2026-12-12). No list is taken for no contacts, which the
/// check has its own way out for.
pub(super) const GROUND_AT: usize = 0x33A_E923;
pub(super) const GROUND_BYTES: [u8; 21] = [
    0x0F, 0xB7, 0x5E, 0x1E, // movzx ebx,word [rsi+1Eh]
    0x66, 0x85, 0xDB, // test bx,bx
    0x0F, 0x84, 0xA3, 0, 0, 0, // je 33AE9D3
    0x80, 0xBC, 0x24, 0xD8, 0, 0, 0, 0, // cmp byte [rsp+D8h],0
];
pub(super) const GROUND_NONE: usize = 0x33A_E9D3;
pub(super) const GROUND_NONE_BYTES: [u8; 6] = [0x66, 0x85, 0xDB, 0x0F, 0x95, 0xC0]; // test bx,bx; setne al

/// `resume` follows [`GROUND_BYTES`] and reads the flags of their `cmp`.
pub(super) fn ground(resume: usize, none: usize) -> Vec<u8> {
    let mut code = GROUND_BYTES[..7].to_vec();
    let no_count = conditional(&mut code, 0x84);
    code.extend_from_slice(&[0x48, 0x83, 0x3E, 0x00]); // cmp qword [rsi],0
    let no_list = conditional(&mut code, 0x84);
    code.extend_from_slice(&GROUND_BYTES[13..]);
    code.extend_from_slice(&jump(resume));
    let out = code.len();
    near_target(&mut code, no_count, out);
    near_target(&mut code, no_list, out);
    code.extend_from_slice(&[0x31, 0xDB]); // xor ebx,ebx
    code.extend_from_slice(&jump(none));
    code
}

/// A character's or car's lists of contacts are emptied and given back here.
/// Moving it does that (SET_ENTITY_COORDS), while the title's own jobs may be
/// at the same list: one took the list away in the middle of the other's loop
/// (a write to 420h at title+4E51156, 2026-12-11), or both gave it back (the
/// allocator's `int3` at title+3BF4, reported by two players). Now they take
/// turns, and the later one finds the list already given back.
pub(super) const CONTACTS_AT: usize = 0x4E5_10E0;
pub(super) const CONTACTS_BYTES: [u8; 16] = [
    0x56, 0x48, 0x83, 0xEC, 0x20, // push rsi; sub rsp,20h
    0x48, 0x89, 0xCE, 0x8B, 0x49, 0x18, // mov rsi,rcx; mov ecx,[rcx+18h]
    0xE8, 0x40, 0, 2, 0, // call 4E71130
];
pub(super) const CONTACTS_FIRST: usize = 0x4E7_1130;
/// Locks by the list's address, so unrelated ones seldom meet.
pub(super) const CONTACTS_LOCKS: usize = 64;

/// `locks`: [`CONTACTS_LOCKS`] zeroed u32. A lock nobody gives back in some
/// hundred ms (its holder faulted) is taken over: the game never stands
/// still here.
pub(super) fn contacts(resume: usize, first: usize, locks: usize, sleep: usize) -> Vec<u8> {
    let mut code = vec![
        0x48, 0x83, 0xEC, 0x38, // sub rsp,38h
        0x48, 0x89, 0x4C, 0x24, 0x28, // mov [rsp+28h],rcx
        0x89, 0xC8, 0xC1, 0xE8, 3, // mov eax,ecx; shr eax,3
        0x83, 0xE0, (CONTACTS_LOCKS - 1) as u8, // and eax,3Fh
        0x49, 0xBA, 0, 0, 0, 0, 0, 0, 0, 0, // mov r10,locks
        0x4D, 0x8D, 0x14, 0x82, // lea r10,[r10+rax*4]
        0x4C, 0x89, 0x54, 0x24, 0x20, // mov [rsp+20h],r10
        0xC7, 0x44, 0x24, 0x30, 0xE8, 3, 0, 0, // mov dword [rsp+30h],1000
    ];
    code[19..27].copy_from_slice(&(locks as u64).to_le_bytes());
    let again = code.len();
    code.extend_from_slice(&[0xB8, 1, 0, 0, 0, 0x41, 0x87, 2, 0x85, 0xC0]); // mov eax,1; xchg [r10],eax; test eax,eax
    let free = conditional(&mut code, 0x84);
    code.extend_from_slice(&[0xFF, 0x4C, 0x24, 0x30]); // dec dword [rsp+30h]
    let abandoned = conditional(&mut code, 0x84);
    code.extend_from_slice(&[0x83, 0x7C, 0x24, 0x30, 100, 0xF3, 0x90]); // cmp dword [rsp+30h],100; pause
    let spin = conditional(&mut code, 0x8F); // jg
    near_target(&mut code, spin, again);
    code.extend_from_slice(&[0xB9, 1, 0, 0, 0]); // mov ecx,1
    code.extend_from_slice(&call(sleep));
    code.extend_from_slice(&[0x4C, 0x8B, 0x54, 0x24, 0x20, 0xE9, 0, 0, 0, 0]); // mov r10,[rsp+20h]; jmp again
    let back = code.len() - 4;
    near_target(&mut code, back, again);
    let ours = code.len();
    near_target(&mut code, free, ours);
    near_target(&mut code, abandoned, ours);
    code.extend_from_slice(&[0x48, 0x8B, 0x4C, 0x24, 0x28, 0xE8, 0, 0, 0, 0]); // mov rcx,[rsp+28h]; call the original
    let original = code.len() - 4;
    code.extend_from_slice(&[
        0x4C, 0x8B, 0x54, 0x24, 0x20, // mov r10,[rsp+20h]
        0x41, 0xC7, 2, 0, 0, 0, 0, // mov dword [r10],0
        0x48, 0x83, 0xC4, 0x38, 0xC3, // add rsp,38h; ret
    ]);
    let start = code.len();
    near_target(&mut code, original, start);
    code.extend_from_slice(&CONTACTS_BYTES[..11]);
    code.extend_from_slice(&call(first));
    code.extend_from_slice(&jump(resume));
    code
}

/// What an object holds at +C0h is destroyed, and only then forgotten: two
/// jobs at it destroyed it twice (`int3` at title+3BF4 from title+2C841D,
/// 2026-12-12, as another player's character was made). Taken first now, so
/// one of them gets it.
pub(super) const HELD_AT: usize = 0x518_D310;
pub(super) const HELD_BYTES: [u8; 14] = [
    0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20, // push rsi; push rdi; push rbx; sub rsp,20h
    0x48, 0x8B, 0x81, 0xC0, 0, 0, 0, // mov rax,[rcx+C0h]
];
pub(super) fn held(resume: usize) -> Vec<u8> {
    let mut code = HELD_BYTES[..7].to_vec();
    code.extend_from_slice(&[0x31, 0xC0, 0x48, 0x87, 0x81, 0xC0, 0, 0, 0]); // xor eax,eax; xchg rax,[rcx+C0h]
    code.extend_from_slice(&jump(resume));
    code
}

/// A vehicle's physics looks a part up by its number and reads it without
/// looking: a read of 10h at title+DE33DF (2026-12-11, a quarter second after
/// another player's car was made). No part is as a part of another kind.
pub(super) const PIECE_AT: usize = 0xDE_33DB;
pub(super) const PIECE_BYTES: [u8; 15] = [
    0x4A, 0x8B, 0x0C, 0xF9, // mov rcx,[rcx+r15*8]
    0x80, 0x79, 0x10, 8, 0x75, 0x41, // cmp byte [rcx+10h],8; jne DE3426
    0x48, 0x89, 0xD9, 0x89, 0xC2, // mov rcx,rbx; mov edx,eax
];
pub(super) const PIECE_OTHER: usize = 0xDE_3426;
pub(super) fn piece(resume: usize, other: usize) -> Vec<u8> {
    let mut code = PIECE_BYTES[..4].to_vec();
    code.extend_from_slice(&[0x48, 0x85, 0xC9]); // test rcx,rcx
    let none = conditional(&mut code, 0x84);
    code.extend_from_slice(&PIECE_BYTES[4..8]);
    let unlike = conditional(&mut code, 0x85);
    code.extend_from_slice(&PIECE_BYTES[10..]);
    code.extend_from_slice(&jump(resume));
    let out = code.len();
    near_target(&mut code, none, out);
    near_target(&mut code, unlike, out);
    code.extend_from_slice(&jump(other));
    code
}

/// The same for a list that is not there: a read of 4 at title+519FF3C
/// (2026-12-11, just after a seat change failed). No list is as an empty one.
pub(super) const LIST_AT: usize = 0x519_FF3C;
pub(super) const LIST_BYTES: [u8; 17] = [
    0x44, 0x8B, 0x78, 4, 0x4D, 0x85, 0xFF, // mov r15d,[rax+4]; test r15,r15
    0x0F, 0x84, 0x1F, 2, 0, 0, // je 51A0168
    0x48, 0x8B, 0x68, 8, // mov rbp,[rax+8]
];
pub(super) const LIST_EMPTY: usize = 0x51A_0168;
pub(super) fn list(resume: usize, empty: usize) -> Vec<u8> {
    let mut code = vec![0x48, 0x85, 0xC0]; // test rax,rax
    let none = conditional(&mut code, 0x84);
    code.extend_from_slice(&LIST_BYTES[..7]);
    let no_entries = conditional(&mut code, 0x84);
    code.extend_from_slice(&LIST_BYTES[13..]);
    code.extend_from_slice(&jump(resume));
    let out = code.len();
    near_target(&mut code, none, out);
    near_target(&mut code, no_entries, out);
    code.extend_from_slice(&jump(empty));
    code
}

/// A car's part is looked up in its model's list of parts before the model has
/// one: a read of 8Ch past part 6 of no list, at title+521968B (2026-12-13,
/// while copies of traffic cars were being made again). The game skips a part
/// marked 1 there; a part of no list is skipped the same way.
pub(super) const MODEL_PART_AT: usize = 0x521_967C;
pub(super) const MODEL_PART_BYTES: [u8; 15] = [
    0x48, 0x8B, 0x4E, 0x30, // mov rcx,[rsi+30h]
    0x49, 0x69, 0xC7, 0xB0, 1, 0, 0, // imul rax,r15,1B0h
    0x48, 3, 0x41, 0x18, // add rax,[rcx+18h]
];
pub(super) const MODEL_PART_SKIP: usize = 0x521_96AA;
pub(super) fn model_part(resume: usize, skip: usize) -> Vec<u8> {
    let mut code = MODEL_PART_BYTES[..4].to_vec();
    code.extend_from_slice(&[0x48, 0x85, 0xC9]); // test rcx,rcx
    let no_model = conditional(&mut code, 0x84);
    code.extend_from_slice(&[0x48, 0x83, 0x79, 0x18, 0]); // cmp qword [rcx+18h],0
    let no_list = conditional(&mut code, 0x84);
    code.extend_from_slice(&MODEL_PART_BYTES[4..]);
    code.extend_from_slice(&jump(resume));
    let out = code.len();
    near_target(&mut code, no_model, out);
    near_target(&mut code, no_list, out);
    code.extend_from_slice(&[0xC5, 0xF8, 0x57, 0xC0]); // vxorps xmm0,xmm0,xmm0
    code.extend_from_slice(&jump(skip));
    code
}

/// SET_PED_INTO_VEHICLE on a car made a moment ago: starting the driver's
/// animation asks for what it works on from a context that is not there yet
/// (a read of 20h at title+4E6EA30, 2026-12-13). larp then refuses the native
/// for the rest of the run, and every other player's driver floated over
/// their car. Both callers on the way take "nothing", as for number -1.
pub(super) const SUBJECT_AT: usize = 0x4E6_EA20;
pub(super) const SUBJECT_BYTES: [u8; 16] = [
    0x83, 0xFA, 0xFF, 0x74, 0x11, // cmp edx,-1; je 4E6EA36
    0x8D, 0x42, 0xFD, 0x83, 0xF8, 1, 0x76, 0x0C, // lea eax,[rdx-3]; cmp eax,1; jbe 4E6EA39
    0x48, 0x63, 0xC2, // movsxd rax,edx
];
pub(super) const SUBJECT_NONE: usize = 0x4E6_EA36;
pub(super) const SUBJECT_OTHER: usize = 0x4E6_EA39;
pub(super) fn subject(resume: usize, none: usize, other: usize) -> Vec<u8> {
    let mut code = SUBJECT_BYTES[..3].to_vec();
    let unnumbered = conditional(&mut code, 0x84);
    code.extend_from_slice(&SUBJECT_BYTES[5..11]);
    let elsewhere = conditional(&mut code, 0x86);
    code.extend_from_slice(&[0x48, 0x85, 0xC9]); // test rcx,rcx
    let no_context = conditional(&mut code, 0x84);
    code.extend_from_slice(&SUBJECT_BYTES[13..]);
    code.extend_from_slice(&jump(resume));
    let out = code.len();
    near_target(&mut code, unnumbered, out);
    near_target(&mut code, no_context, out);
    code.extend_from_slice(&jump(none));
    let out = code.len();
    near_target(&mut code, elsewhere, out);
    code.extend_from_slice(&jump(other));
    code
}

/// SET_VEHICLE_HANDBRAKE on a car that has no controls yet (a read of 28h at
/// title+4EC3179, 7 times from players by 2026-12-12). It matters beyond the
/// call: larp refuses a native that faulted for the rest of the run.
pub(super) const HANDBRAKE_AT: usize = 0x529_9B00;
pub(super) const HANDBRAKE_BYTES: [u8; 17] = [
    0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x40, // push rsi; push rdi; push rbx; sub rsp,40h
    0x89, 0xD3, 0x48, 0x89, 0xCE, // mov ebx,edx; mov rsi,rcx
    0xE8, 0xBF, 0x5E, 0xD3, 0xFF, // call 4FCF9D0
];
pub(super) const HANDBRAKE_FIRST: usize = 0x4FC_F9D0;
pub(super) fn handbrake(resume: usize, first: usize) -> Vec<u8> {
    let mut code = vec![0x48, 0x85, 0xC9, 0x75, 3, 0x31, 0xC0, 0xC3]; // test rcx,rcx; jne +3; xor eax,eax; ret
    code.extend_from_slice(&HANDBRAKE_BYTES[..12]);
    code.extend_from_slice(&call(first));
    code.extend_from_slice(&jump(resume));
    code
}

/// SET_VEHICLE_STEER_BIAS, the same (title+4EC2F65): the value is not found.
pub(super) const CONTROL_AT: usize = 0x4EC_2F60;
pub(super) const CONTROL_BYTES: [u8; 15] = [
    0x41, 0x56, 0x56, 0x57, 0x53, 0x8B, 0x41, 0x28, // push r14,rsi,rdi,rbx; mov eax,[rcx+28h]
    0x49, 0x89, 0xD0, 0x49, 0xC1, 0xE8, 0x20, // mov r8,rdx; shr r8,20h
];
/// DOES_BLIP_EXIST before the map has its list of blips (a read of 94h at
/// title+4B4C, 5 times from players): no such blip.
pub(super) const BLIP_AT: usize = 0x548_F2D0;
pub(super) const BLIP_BYTES: [u8; 15] = [
    0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x28, // push rsi,rdi,rbp,rbx; sub rsp,28h
    0x48, 0x8D, 0x71, 0x78, 0x48, 0x89, 0xCF, // lea rsi,[rcx+78h]; mov rdi,rcx
];
/// For a function that starts with `head`: 0 when its object is null.
pub(super) fn nothing(head: &[u8], resume: usize) -> Vec<u8> {
    let mut code = vec![0x48, 0x85, 0xC9, 0x75, 3, 0x31, 0xC0, 0xC3];
    code.extend_from_slice(head);
    code.extend_from_slice(&jump(resume));
    code
}

/// The collision target can be another, retiring vehicle, even while the
/// current vehicle is complete. Missing target data takes the existing common
/// collision continuation, retaining the original query/event flow.
pub(super) fn collision(resume: usize, common: usize, lookup: usize) -> Vec<u8> {
    let mut code = COLLISION_BYTES[..8].to_vec(); // original EBP handle and ECX
    code.extend_from_slice(&call(lookup));
    code.extend_from_slice(&[0x48, 0x85, 0xC0, 0x74, 0]);
    code.extend_from_slice(&[0xF6, 0x40, 0x28, 6, 0x75, 0]);
    finish(code, &[28, 34], resume, common)
}

fn near_target(code: &mut [u8], displacement: usize, target: usize) {
    let relative = i32::try_from(target as isize - displacement as isize - 4)
        .expect("native guard branch out of range");
    code[displacement..displacement + 4].copy_from_slice(&relative.to_le_bytes());
}

fn conditional(code: &mut Vec<u8>, condition: u8) -> usize {
    code.extend_from_slice(&[0x0F, condition, 0, 0, 0, 0]);
    code.len() - 4
}

/// Both specialized vehicle-part callers enter here with their part state in
/// RDX. Check the requirements of the steering and displacement consumers
/// before changing any part. Parts with no physics-dependent work still run.
/// No helper is called; all arguments and incoming stack slots remain intact.
pub(super) fn parts(resume: usize) -> Vec<u8> {
    let mut code = vec![0x50, 0x41, 0x52, 0x41, 0x53, 0x48, 0x85, 0xD2];
    let mut failures = vec![conditional(&mut code, 0x84)];
    code.extend_from_slice(&[0x8B, 0x82, 0x94, 0, 0, 0, 0x85, 0xC0]);
    let empty = conditional(&mut code, 0x8E);
    code.extend_from_slice(&[0x4C, 0x8B, 0x92, 0x98, 0, 0, 0, 0x4D, 0x85, 0xD2]);
    failures.push(conditional(&mut code, 0x84));
    let again = code.len();
    code.extend_from_slice(&[0x4D, 0x8B, 0x1A, 0x4D, 0x85, 0xDB]);
    failures.push(conditional(&mut code, 0x84));
    // The steering update always reads the part's configuration.
    code.extend_from_slice(&[0x49, 0x83, 0xBB, 0x68, 0x11, 0, 0, 0]);
    failures.push(conditional(&mut code, 0x84));
    // 518DCC0 needs physics when any XYZ displacement at +930h is nonzero.
    // Test float bit patterns without changing XMM arguments; ignore -0 too.
    code.push(0x50);
    code.extend_from_slice(&[0x41, 0x8B, 0x83, 0x30, 9, 0, 0]);
    code.extend_from_slice(&[0x41, 0x0B, 0x83, 0x34, 9, 0, 0]);
    code.extend_from_slice(&[0x41, 0x0B, 0x83, 0x38, 9, 0, 0]);
    code.extend_from_slice(&[0x25, 0xFF, 0xFF, 0xFF, 0x7F, 0x58]);
    let displaced = conditional(&mut code, 0x85);
    // 5136380 needs physics only when bit 4 in the part flags is set.
    code.extend_from_slice(&[0x41, 0xF6, 0x83, 0x98, 0x11, 0, 0, 4]);
    let independent = conditional(&mut code, 0x84);
    let physics = code.len();
    near_target(&mut code, displaced, physics);
    code.extend_from_slice(&[0x49, 0x83, 0xBB, 0x80, 0x11, 0, 0, 0]);
    failures.push(conditional(&mut code, 0x84));
    let next = code.len();
    near_target(&mut code, independent, next);
    code.extend_from_slice(&[0x49, 0x83, 0xC2, 8, 0xFF, 0xC8]);
    let back = conditional(&mut code, 0x85);
    near_target(&mut code, back, again);
    let original = code.len();
    near_target(&mut code, empty, original);
    code.extend_from_slice(&[0x41, 0x5B, 0x41, 0x5A, 0x58]);
    code.extend_from_slice(&PARTS_BYTES);
    code.extend_from_slice(&jump(resume));
    let failure = code.len();
    for branch in failures { near_target(&mut code, branch, failure); }
    code.extend_from_slice(&[0x41, 0x5B, 0x41, 0x5A, 0x58, 0x31, 0xC0, 0xC3]);
    code
}

/// Revalidate the physics object at the read, including callers outside the
/// specialized part pass. A missing object uses the verified original unwind;
/// the existing pose/steering state remains available for a subsequent update.
pub(super) fn steer(resume: usize, unwind: usize) -> Vec<u8> {
    let mut code = STEER_BYTES.to_vec();
    code.extend_from_slice(&[0x4D, 0x85, 0xC0, 0x74, 14]);
    code.extend_from_slice(&jump(resume));
    code.extend_from_slice(&[0x31, 0xC0]);
    code.extend_from_slice(&jump(unwind));
    code
}

/// The second physics phase has a separate entry, not reached through the
/// earlier 3D01280 dispatcher. Check before its first getter or side effect.
/// Preserve every volatile GPR and XMM argument register around our extra call.
pub(super) fn motion_entry(resume: usize, lookup: usize) -> Vec<u8> {
    let mut code = vec![
        0x50, // preserve RAX even on the bypass path
        0x8B, 0x81, 0x9C, 0, 0, 0, // mov eax,[rcx+9Ch]
        0x25, 0, 0, 0x3E, 0, 0x3D, 0, 0, 4, 0,
        0x58, // pop rax; leaves the comparison flags intact
        0x0F, 0x85, 0, 0, 0, 0, // non-vehicle => original
        0x50, 0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x41, 0x53,
        // Seven pushes align RSP for CALL. Shadow space plus six XMM saves.
        0x48, 0x81, 0xEC, 0x80, 0, 0, 0,
    ];
    for reg in 0..6u8 {
        code.extend_from_slice(&[0xF3, 0x0F, 0x7F, 0x44 + 8 * reg, 0x24, 0x20 + 16 * reg]);
    }
    code.extend_from_slice(&[0x8B, 0x89, 0x9C, 0, 0, 0]);
    code.extend_from_slice(&call(lookup));
    code.extend_from_slice(&[0x48, 0x85, 0xC0]);
    for reg in 0..6u8 {
        code.extend_from_slice(&[0xF3, 0x0F, 0x6F, 0x44 + 8 * reg, 0x24, 0x20 + 16 * reg]);
    }
    // LEA and POP preserve the lookup's zero flag until the conditional jump.
    code.extend_from_slice(&[
        0x48, 0x8D, 0xA4, 0x24, 0x80, 0, 0, 0,
        0x41, 0x5B, 0x41, 0x5A, 0x41, 0x59, 0x41, 0x58, 0x5A, 0x59, 0x58,
        0x0F, 0x84, 0, 0, 0, 0,
    ]);
    let fail_branch = code.len() - 4;
    let original = code.len();
    code[20..24].copy_from_slice(&((original - 24) as i32).to_le_bytes());
    code.extend_from_slice(&MOTION_ENTRY_BYTES);
    code.extend_from_slice(&jump(resume));
    let failure = code.len();
    code[fail_branch..fail_branch + 4].copy_from_slice(&((failure - fail_branch - 4) as i32).to_le_bytes());
    code.extend_from_slice(&[0x31, 0xC0, 0xC3]);
    code
}

/// The observed crash: unlike the earlier consumer, bit 4 SET takes the exit.
/// Recheck immediately after the original lookup, without caching its result.
pub(super) fn motion(resume: usize, failure: usize, lookup: usize) -> Vec<u8> {
    let mut code = vec![0x89, 0xD9];
    code.extend_from_slice(&call(lookup));
    code.extend_from_slice(&[0x48, 0x85, 0xC0, 0x74, 0]);
    code.extend_from_slice(&[0xF6, 0x40, 0x28, 4, 0x75, 0]);
    finish(code, &[22, 28], resume, failure)
}

// Exact inverse of the shared caller's completed prologue. Used only before
// any original component getter, lock or job submission has run.
const BOUNDARY_EPILOGUE: [u8; 26] = [
    0xC5, 0xF8, 0x28, 0x74, 0x24, 0x70, 0x48, 0x81, 0xC4, 0x88, 0, 0, 0, 0x5B, 0x5D, 0x5F, 0x5E,
    0x41, 0x5C, 0x41, 0x5D, 0x41, 0x5E, 0x41, 0x5F, 0xC3,
];

/// Reject incomplete pool-2 vehicle updates before dispatching any component
/// updates. Other pool types must retain their original behavior: the vehicle
/// lookup intentionally returns null for those types, including player peds.
pub(super) fn boundary(resume: usize, lookup: usize, first: usize, second: usize) -> Vec<u8> {
    let mut code = vec![
        0x89, 0xF0, // mov eax,esi (the entity handle)
        0x25, 0, 0, 0x3E, 0, // and eax,3E0000h
        0x3D, 0, 0, 4, 0, // cmp eax,40000h (pool 2 only)
        0x75, 0, // jne original
        0x89, 0xF1, // mov ecx,esi
    ];
    code.extend_from_slice(&call(lookup));
    code.extend_from_slice(&[0x48, 0x85, 0xC0, 0x75, 0]); // non-null => original
    code.extend_from_slice(&[0x31, 0xC0]);
    code.extend_from_slice(&BOUNDARY_EPILOGUE);
    let original = code.len();
    code[13] = (original - 14) as u8;
    code[36] = (original - 37) as u8;
    code.extend_from_slice(&[0x89, 0xF1]);
    code.extend_from_slice(&call(first));
    code.extend_from_slice(&[0x89, 0xF1, 0x49, 0x89, 0xC5]); // original ECX and R13
    code.extend_from_slice(&call(second));
    code.extend_from_slice(&jump(resume));
    code
}

/// Revalidate at the later consumer as well. A boundary check alone cannot
/// guarantee that a component remains present after intervening callbacks.
pub(super) fn second_vehicle(resume: usize, failure: usize, lookup: usize) -> Vec<u8> {
    let mut code = vec![0x89, 0xD9]; // original mov ecx,ebx
    code.extend_from_slice(&call(lookup));
    code.extend_from_slice(&[0x48, 0x85, 0xC0, 0x74, 0]);
    code.extend_from_slice(&[0x8B, 0x40, 0x28, 0xA8, 4, 0x74, 0]);
    finish(code, &[22, 29], resume, failure)
}

/// A short conditional branch to the absolute failure jump appended last.
fn finish(mut code: Vec<u8>, branches: &[usize], resume: usize, failure: usize) -> Vec<u8> {
    code.extend_from_slice(&jump(resume));
    for &displacement in branches {
        code[displacement] =
            u8::try_from(code.len() - displacement - 1).expect("short guard branch");
    }
    code.extend_from_slice(&jump(failure));
    code
}

pub(super) fn vehicle(resume: usize, failure: usize) -> Vec<u8> {
    finish(
        vec![
            0x48, 0x85, 0xC0, 0x74, 0, // test rax,rax; jz failure
            0xF6, 0x40, 0x28, 4, 0x74, 0, // original bit test; jz failure
            0x8A, 0x46, 0x31, 0x8A, 0x4E, 0x36, // original AL/CL loads
        ],
        &[4, 10],
        resume,
        failure,
    )
}

pub(super) fn setup(resume: usize, failure: usize) -> Vec<u8> {
    let mut code = vec![
        0x48, 0x83, 0xBF, 0x90, 5, 0, 0, 0, 0x74, 0, // cmp [rdi+590h],0; jz failure
        0x48, 0x83, 0xBF, 0x98, 5, 0, 0, 0, 0x74, 0, // cmp [rdi+598h],0; jz failure
    ];
    code.extend_from_slice(&SETUP_BYTES);
    finish(code, &[9, 19], resume, failure)
}

pub(super) fn record(resume: usize, failure: usize) -> Vec<u8> {
    let mut code = RECORD_BYTES[..7].to_vec(); // mov rax,[rdi+590h]
    code.extend_from_slice(&[0x48, 0x85, 0xC0, 0x74, 0]);
    // Replay load, subtract and compare. The original JAE at resume must
    // see the exact comparison flags, not the pointer test's flags.
    code.extend_from_slice(&RECORD_BYTES[7..]);
    finish(code, &[11], resume, failure)
}

pub(super) fn array(resume: usize, failure: usize) -> Vec<u8> {
    let mut code = vec![0x48, 0x85, 0xC0, 0x74, 0]; // test array base
    code.extend_from_slice(&ARRAY_BYTES[..13]); // indexed load, subtract, compare
    code.extend_from_slice(&[0x73, 0]); // original JAE, relocated to failure
    finish(code, &[4, 19], resume, failure)
}

/// The other branch of the same state machine scans the array for status 3.
/// Check it too so recovery cannot merely move the null read to that loop.
pub(super) fn array_scan(resume: usize, failure: usize) -> Vec<u8> {
    let mut code = ARRAY_SCAN_BYTES[..7].to_vec();
    code.extend_from_slice(&[0x48, 0x85, 0xC0, 0x74, 0]);
    code.extend_from_slice(&ARRAY_SCAN_BYTES[7..]);
    finish(code, &[11], resume, failure)
}

#[cfg(all(test, target_arch = "x86_64", target_os = "windows"))]
mod tests {
    use super::*;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static GATE_LOOKUPS: AtomicUsize = AtomicUsize::new(0);
    static FIRST: AtomicUsize = AtomicUsize::new(0);
    static SECOND: AtomicUsize = AtomicUsize::new(0);
    extern "system" fn gate_lookup(handle: u32) -> usize {
        GATE_LOOKUPS.fetch_add(1, Ordering::SeqCst);
        usize::from(handle & 1 != 0)
    }
    extern "system" fn first_getter(handle: u32) -> usize {
        FIRST.store(handle as usize, Ordering::SeqCst);
        11
    }
    extern "system" fn second_getter(handle: u32) -> usize {
        SECOND.store(handle as usize, Ordering::SeqCst);
        22
    }
    static ENABLED: [u32; 11] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4];
    static DISABLED: [u32; 11] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 8];
    static COLLISION_HANDLE: AtomicUsize = AtomicUsize::new(0);
    static COLLISION_FLAGS: [[u32; 11]; 5] = [
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2],
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4],
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 6],
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 8],
        [0; 11],
    ];
    extern "system" fn collision_lookup(handle: u32) -> usize {
        COLLISION_HANDLE.store(handle as usize, Ordering::SeqCst);
        if handle == 0 { 0 } else { COLLISION_FLAGS[(handle - 1) as usize].as_ptr() as usize }
    }
    static MOTION_LOOKUPS: AtomicUsize = AtomicUsize::new(0);
    extern "system" fn motion_lookup(handle: u32) -> usize {
        MOTION_LOOKUPS.fetch_add(1, Ordering::SeqCst);
        // A real call may overwrite every volatile argument register.
        unsafe { std::arch::asm!(
            "pxor xmm0,xmm0", "pxor xmm1,xmm1", "pxor xmm2,xmm2",
            "pxor xmm3,xmm3", "pxor xmm4,xmm4", "pxor xmm5,xmm5",
            "xor r8d,r8d", "xor r9d,r9d", "xor edx,edx",
            out("xmm0") _, out("xmm1") _, out("xmm2") _,
            out("xmm3") _, out("xmm4") _, out("xmm5") _,
            out("r8") _, out("r9") _, out("rdx") _, options(nostack)
        ); }
        usize::from(handle & 1 != 0)
    }
    extern "system" fn later_lookup(handle: u32) -> usize {
        match handle {
            0 => 0,
            1 => DISABLED.as_ptr() as usize,
            _ => ENABLED.as_ptr() as usize,
        }
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(at: *const c_void, len: usize, kind: u32, protect: u32) -> *mut u8;
        fn VirtualFree(at: *mut u8, size: usize, kind: u32) -> i32;
        fn FlushInstructionCache(process: isize, at: *const u8, len: usize) -> i32;
    }

    struct Harness(*mut u8);
    impl Drop for Harness {
        fn drop(&mut self) {
            unsafe {
                VirtualFree(self.0, 0, 0x8000);
            }
        }
    }
    impl Harness {
        fn new(
            wrapper: &[u8],
            valid: &[u8],
            fail: &[u8],
            make: impl FnOnce(usize, usize) -> Vec<u8>,
        ) -> Self {
            unsafe {
                let p = VirtualAlloc(std::ptr::null(), 512, 0x3000, 0x40);
                assert!(!p.is_null());
                let h = Self(p);
                let stub = make(p.add(64) as usize, p.add(128) as usize);
                for (offset, bytes) in [
                    (0, wrapper),
                    (wrapper.len(), jump(p.add(192) as usize).as_slice()),
                    (64, valid),
                    (128, fail),
                    (192, &stub),
                ] {
                    assert!(offset + bytes.len() <= 512);
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(offset), bytes.len());
                }
                assert_ne!(FlushInstructionCache(-1, p, 512), 0);
                h
            }
        }
        unsafe fn call(&self, a: usize, b: usize) -> u64 {
            let f: extern "system" fn(usize, usize) -> u64 = unsafe { std::mem::transmute(self.0) };
            f(a, b)
        }
    }

    extern "system" fn link_place(me: *const usize, out: *mut [u32; 4]) {
        unsafe { out.write([me.add(1).read() as u32, 2, 3, 4]); }
    }

    static MODEL: [u8; 0xA2] = [0x20; 0xA2];
    extern "system" fn model_info(id: u32) -> usize {
        if id == 0 { 0 } else { MODEL.as_ptr() as usize }
    }
    #[test]
    fn a_person_without_model_info_takes_the_no_flags_way() {
        let wrapper = [0x53, 0x48, 0x83, 0xEC, 0x20]; // push rbx; sub rsp,20h
        let end = [0x48, 0x83, 0xC4, 0x20, 0x5B, 0xC3];
        // The flag tests: what the model info says; the no-flags way: the object + 1.
        let valid = [&[0x48, 0x0F, 0xB6, 0x40, 0x15][..], &end].concat(); // movzx rax,byte [rax+15h]
        let none = [&[0x48, 0x8D, 0x41, 0x01][..], &end].concat(); // lea rax,[rcx+1]
        let h = Harness::new(&wrapper, &valid, &none, |resume, none| {
            model_flags(resume, none, model_info as *const () as usize)
        });
        let mut object = [0u32; 0xA0 / 4];
        object[0x9C / 4] = 0xBAE;
        let with = object.as_ptr() as usize;
        assert_eq!(unsafe { h.call(with, 0) }, 0x20);
        object[0x9C / 4] = 0;
        assert_eq!(unsafe { h.call(with, 0) }, with as u64 + 1);
    }

    #[test]
    fn a_link_gone_midway_takes_the_updates_own_way_out() {
        // The real frame's scratch at +20h, with RSI and RDI kept.
        let wrapper = [0x56, 0x57, 0x48, 0x83, 0xEC, 0x48, 0x48, 0x89, 0xCE];
        let end = [0x48, 0x83, 0xC4, 0x48, 0x5F, 0x5E, 0xC3];
        let valid = [&[0x48, 0x8B, 0x07][..], &end].concat(); // mov rax,[rdi]
        // and byte [rsi+804h],DFh as the title has it; xor eax,eax.
        let gone = [&LINK_GONE_BYTES[..7], &[0x31, 0xC0], &end].concat();
        let h = Harness::new(&wrapper, &valid, &gone, link);
        let mut table = [0usize; 0xB0 / 8 + 1];
        table[0xB0 / 8] = link_place as *const () as usize;
        let object = [table.as_ptr() as usize, 7];
        let mut update = [0usize; 0x810 / 8];
        update[0x780 / 8] = object.as_ptr() as usize;
        update[0x800 / 8] = 0x21 << 32;
        unsafe {
            assert_eq!(h.call(update.as_mut_ptr() as usize, 0), (2 << 32) | 7);
            assert_eq!(update.as_ptr().add(0x800 / 8).read_volatile(), 0x21 << 32);
            update.as_mut_ptr().add(0x780 / 8).write_volatile(0);
            assert_eq!(h.call(update.as_mut_ptr() as usize, 0), 0);
            assert_eq!(update.as_ptr().add(0x800 / 8).read_volatile(), 0x01 << 32);
        }
    }

    extern "system" fn registered(handle: u32) -> u8 {
        u8::from(handle != 7)
    }

    #[test]
    fn an_object_already_gone_is_left_be_and_the_next_is_destroyed() {
        // What the title does on from its check, with its own frame's end:
        // mov eax,esi; add rsp,30h; pop rbx; pop rdi; pop rsi; ret.
        let on = [0x89, 0xF0, 0x48, 0x83, 0xC4, 0x30, 0x5B, 0x5F, 0x5E, 0xC3];
        let stub = |resume, _| destroy(resume, registered as *const () as usize);
        let h = Harness::new(&[], &on, &[0xC3], stub);
        assert_eq!(unsafe { h.call(7, 0) } & 0xFF, 0, "gone: the check's own no");
        assert_eq!(unsafe { h.call(0xFB797, 0) }, 0xFB797);
        assert_eq!(unsafe { h.call(0xFB798, 0) }, 0xFB798);
    }

    #[test]
    fn a_ground_check_without_its_list_finds_no_ground() {
        // rbx, rsi kept; rsi = the contacts; the second argument at +D8h,
        // where the title's frame has its flag.
        let wrapper = [
            0x53, 0x56, 0x48, 0x81, 0xEC, 0xE8, 0, 0, 0, // push rbx; push rsi; sub rsp,E8h
            0x48, 0x89, 0xCE, // mov rsi,rcx
            0x88, 0x94, 0x24, 0xD8, 0, 0, 0, // mov [rsp+D8h],dl
        ];
        let end = [0x48, 0x81, 0xC4, 0xE8, 0, 0, 0, 0x5E, 0x5B, 0xC3];
        // setne al; movzx eax,al; shl eax,16; or eax,ebx: the flag, the count.
        let on = [&[0x0F, 0x95, 0xC0, 0x0F, 0xB6, 0xC0, 0xC1, 0xE0, 0x10, 0x09, 0xD8][..], &end].concat();
        // The title's own way out, then movzx eax,al.
        let none = [&GROUND_NONE_BYTES[..], &[0x0F, 0xB6, 0xC0], &end].concat();
        let h = Harness::new(&wrapper, &on, &none, ground);
        let list = [0u64; 8];
        let contacts = |list: usize, count: u64| [list, 0, 0, (count << 48) as usize];
        let call = |c: &[usize; 4], flag: usize| unsafe { h.call(c.as_ptr() as usize, flag) };
        let at = list.as_ptr() as usize;
        assert_eq!(call(&contacts(at, 3), 0), 3);
        assert_eq!(call(&contacts(at, 3), 1), (1 << 16) | 3);
        assert_eq!(call(&contacts(at, 0), 0), 0);
        assert_eq!(call(&contacts(0, 3), 0), 0, "a count and no list");
    }

    extern "system" fn nap(ms: u32) {
        std::thread::sleep(std::time::Duration::from_millis(u64::from(ms)));
    }
    extern "system" fn first_call(handle: u32) -> u64 {
        u64::from(handle)
    }
    static INSIDE: AtomicUsize = AtomicUsize::new(0);
    static MOST_INSIDE: AtomicUsize = AtomicUsize::new(0);
    static GIVEN_BACK: AtomicUsize = AtomicUsize::new(0);
    /// What the title does from there: its list given back, if there is one.
    extern "system" fn empty_contacts(list: *mut usize) {
        MOST_INSIDE.fetch_max(INSIDE.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
        unsafe {
            if list.read_volatile() != 0 {
                for _ in 0..200 { std::hint::spin_loop(); }
                GIVEN_BACK.fetch_add(1, Ordering::SeqCst);
                list.write_volatile(0);
            }
        }
        INSIDE.fetch_sub(1, Ordering::SeqCst);
    }

    #[test]
    fn contacts_are_given_back_once_by_whoever_is_first() {
        let locks: Vec<std::sync::atomic::AtomicU32> = (0..CONTACTS_LOCKS).map(|_| Default::default()).collect();
        // mov rcx,rsi; call; add rsp,20h; pop rsi; ret
        let on = [&[0x48, 0x89, 0xF1][..], &call(empty_contacts as *const () as usize), &[0x48, 0x83, 0xC4, 0x20, 0x5E, 0xC3]].concat();
        let h = Harness::new(&[], &on, &[0xC3], |resume, _| {
            contacts(resume, first_call as *const () as usize, locks.as_ptr() as usize, nap as *const () as usize)
        });
        let at = h.0 as usize;
        let run = move |list: usize| {
            let f: extern "system" fn(usize) = unsafe { std::mem::transmute(at) };
            f(list)
        };
        let mut list = [1usize; 8];
        let p = list.as_mut_ptr() as usize;
        const ROUNDS: usize = 3000;
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| for _ in 0..ROUNDS {
                    if start.wait().is_leader() { unsafe { (p as *mut usize).write_volatile(1) }; }
                    start.wait();
                    run(p);
                });
            }
        });
        assert_eq!((GIVEN_BACK.load(Ordering::SeqCst), MOST_INSIDE.load(Ordering::SeqCst)), (ROUNDS, 1));
        assert!(locks.iter().all(|l| l.load(Ordering::SeqCst) == 0));
        // Its holder faulted and never gave it back: taken over, then free.
        locks.iter().for_each(|l| l.store(1, Ordering::SeqCst));
        let began = std::time::Instant::now();
        run(p);
        assert!(began.elapsed() < std::time::Duration::from_secs(4), "{:?}", began.elapsed());
        assert_eq!(locks.iter().filter(|l| l.load(Ordering::SeqCst) == 0).count(), 1);
        let again = std::time::Instant::now();
        run(p);
        assert!(again.elapsed() < std::time::Duration::from_millis(50));
    }

    #[test]
    fn what_an_object_holds_is_taken_by_one() {
        // add rsp,20h; pop rbx; pop rdi; pop rsi; ret: what was taken.
        let h = Harness::new(&[], &[0x48, 0x83, 0xC4, 0x20, 0x5B, 0x5F, 0x5E, 0xC3], &[0xC3], |resume, _| held(resume));
        let mut object = [5usize; 0xC0 / 8 + 2];
        let p = object.as_mut_ptr();
        unsafe {
            assert_eq!(h.call(p as usize, 0), 5);
            assert_eq!(h.call(p as usize, 0), 0);
            assert_eq!((p.add(0xC0 / 8 - 1).read_volatile(), p.add(0xC0 / 8 + 1).read_volatile()), (5, 5));
        }
    }

    #[test]
    fn a_missing_part_is_passed_over() {
        // push rbx; push r15; mov eax,edx; movzx r15d,dx; mov rbx,rcx
        let wrapper = [0x53, 0x41, 0x57, 0x89, 0xD0, 0x44, 0x0F, 0xB7, 0xFA, 0x48, 0x89, 0xCB];
        let on = [0x48, 0x8D, 0x04, 0x11, 0x41, 0x5F, 0x5B, 0xC3]; // lea rax,[rcx+rdx]
        let h = Harness::new(&wrapper, &on, &[0x31, 0xC0, 0x41, 0x5F, 0x5B, 0xC3], piece);
        let (wheel, door) = ([0u64, 0, 8], [0u64, 0, 7]);
        let parts = [wheel.as_ptr() as usize, door.as_ptr() as usize, 0];
        let p = parts.as_ptr() as usize;
        unsafe {
            assert_eq!(h.call(p, 0), p as u64);
            assert_eq!((h.call(p, 1), h.call(p, 2)), (0, 0));
        }
    }

    #[test]
    fn no_list_is_an_empty_list() {
        // push rbp; push r15; mov rax,rcx
        let on = [0x4A, 0x8D, 0x44, 0x3D, 0, 0x41, 0x5F, 0x5D, 0xC3]; // lea rax,[rbp+r15]
        let h = Harness::new(&[0x55, 0x41, 0x57, 0x48, 0x89, 0xC8], &on, &[0x31, 0xC0, 0x41, 0x5F, 0x5D, 0xC3], list);
        let (two, none) = ([2u64 << 32, 100], [0u64, 100]);
        unsafe {
            assert_eq!(h.call(two.as_ptr() as usize, 0), 102);
            assert_eq!((h.call(none.as_ptr() as usize, 0), h.call(0, 0)), (0, 0));
        }
    }

    #[test]
    fn natives_on_what_is_not_there_answer_nothing() {
        let hand = [0x48, 0x8D, 0x04, 0x1E, 0x48, 0x83, 0xC4, 0x40, 0x5B, 0x5F, 0x5E, 0xC3]; // lea rax,[rsi+rbx]
        let h = Harness::new(&[], &hand, &[0xC3], |resume, _| handbrake(resume, first_call as *const () as usize));
        assert_eq!(unsafe { (h.call(0, 1), h.call(0x1000, 1)) }, (0, 0x1001));
        let controls = [0x4C, 0x01, 0xC0, 0x5B, 0x5F, 0x5E, 0x41, 0x5E, 0xC3]; // add rax,r8
        let h = Harness::new(&[], &controls, &[0xC3], |resume, _| nothing(&CONTROL_BYTES, resume));
        let car = [0u64, 0, 0, 0, 0, 40];
        assert_eq!(unsafe { (h.call(0, 2 << 32), h.call(car.as_ptr() as usize, 2 << 32)) }, (0, 42));
        let blips = [0x48, 0x89, 0xF0, 0x48, 0x29, 0xF8, 0x48, 0x83, 0xC4, 0x28, 0x5B, 0x5D, 0x5F, 0x5E, 0xC3]; // rsi-rdi
        let h = Harness::new(&[], &blips, &[0xC3], |resume, _| nothing(&BLIP_BYTES, resume));
        assert_eq!(unsafe { (h.call(0, 0), h.call(0x1000, 0)) }, (0, 0x78));
    }

    static CONTACT_CALLS: AtomicUsize = AtomicUsize::new(0);
    extern "system" fn sample_contact(
        out: *mut [u32; 4], surface: *const u32, handle: u64, point: *const [u32; 4], mask: u32,
    ) -> u64 {
        CONTACT_CALLS.fetch_add(1, Ordering::SeqCst);
        // A null surface reaching this function would recreate the crash.
        unsafe { out.write([surface.read(), handle as u32, (*point)[2], mask]); }
        0xABCD
    }

    #[test]
    fn missing_contact_surface_uses_zero_fallback_before_locks_and_preserves_valid_samples() {
        // Model the real caller's aligned stack scratch at +C0h and its fifth
        // stack argument at +20h. Preserve RSI/XMM6 across the harness itself.
        let wrapper = [
            0x56, 0x48, 0x81, 0xEC, 0, 1, 0, 0,
            0xC5, 0xF8, 0x29, 0xB4, 0x24, 0xE0, 0, 0, 0,
            0x48, 0x89, 0xCE, // rsi = destination
            0x48, 0x8D, 0x8C, 0x24, 0xC0, 0, 0, 0, // rcx = scratch
            0x8B, 0x84, 0x24, 0x30, 1, 0, 0, // fifth incoming argument
            0x89, 0x44, 0x24, 0x20,
            0xC5, 0xC8, 0x57, 0xF6, // xmm6 = zero, as in the real loop
        ];
        let unwind = [
            0xC5, 0xF8, 0x28, 0xB4, 0x24, 0xE0, 0, 0, 0,
            0x48, 0x81, 0xC4, 0, 1, 0, 0, 0x5E, 0xC3,
        ];
        let mut valid = vec![0xC5, 0xF8, 0x29, 0x06, 0xB8, 1, 0, 0, 0];
        valid.extend_from_slice(&unwind);
        let mut empty = vec![0xC5, 0xF8, 0x29, 0x36, 0xB8, 2, 0, 0, 0];
        empty.extend_from_slice(&unwind);
        let h = Harness::new(&wrapper, &valid, &empty, |resume, fail| {
            contact(resume, fail, sample_contact as *const () as usize)
        });
        let f: extern "system" fn(*mut [u32; 4], *const u32, u64, *const [u32; 4], u32) -> u64 =
            unsafe { std::mem::transmute(h.0) };
        #[repr(align(16))]
        struct Vector([u32; 4]);
        let mut out = Vector([0xDEAD; 4]);
        let point = Vector([11, 22, 33, 44]);
        let surface = 0x12345678;
        CONTACT_CALLS.store(0, Ordering::SeqCst);
        for present in [false, true, false, true] {
            out.0 = [0xDEAD; 4];
            let before = CONTACT_CALLS.load(Ordering::SeqCst);
            let result = f(&mut out.0, if present { &surface } else { std::ptr::null() },
                0x98765432, &point.0, 0xAABBCCDD);
            assert_eq!(result, if present { 1 } else { 2 });
            assert_eq!(out.0, if present { [surface, 0x98765432, 33, 0xAABBCCDD] } else { [0; 4] });
            assert_eq!(CONTACT_CALLS.load(Ordering::SeqCst), before + usize::from(present));
        }
    }

    #[test]
    fn collision_target_checks_both_flag_bits_and_keeps_cleanup_and_call_arguments() {
        let wrapper = [0x53, 0x55, 0x48, 0x83, 0xEC, 0x28, 0x48, 0x89, 0xCB];
        let end = [0x48, 0x83, 0xC4, 0x28, 0x5D, 0x5B, 0xC3];
        // Original continuation sets EDX=[target+E8h], ECX=EBP for F2A400.
        let mut valid = vec![
            0x8B, 0x93, 0xE8, 0, 0, 0, 0x89, 0xE9,
            0x48, 0xC1, 0xE2, 32, 0x89, 0xC8, 0x48, 0x09, 0xD0,
        ];
        valid.extend_from_slice(&end);
        let mut cleanup = vec![0xFF, 0x83, 0xEC, 0, 0, 0, 0x31, 0xC0];
        cleanup.extend_from_slice(&end);
        let h = Harness::new(&wrapper, &valid, &cleanup, |resume, fail| {
            collision(resume, fail, collision_lookup as *const () as usize)
        });
        let mut target = [0u32; 64];
        target[0xE8 / 4] = 0xAABB;
        for handle in 0..6u32 {
            target[0x9C / 4] = handle;
            target[0xEC / 4] = 0;
            let result = unsafe { h.call(target.as_ptr() as usize, 0) };
            assert_eq!(COLLISION_HANDLE.load(Ordering::SeqCst), handle as usize);
            if handle < 4 {
                assert_eq!(result, 0);
                assert_eq!(target[0xEC / 4], 1); // cleanup, not a raw early RET
            } else {
                assert_eq!(result, (0xAABBu64 << 32) | u64::from(handle));
                assert_eq!(target[0xEC / 4], 0);
            }
        }
    }

    #[test]
    fn part_set_rejects_incomplete_members_before_any_update_and_preserves_arguments() {
        // Resume after the actual 518D3C0 prologue, including a fifth argument
        // on the original stack. A rejected set must never enter this code.
        let valid = [
            0x48, 0x89, 0xC8, 0x4C, 0x01, 0xC0,
            0x44, 0x8B, 0x92, 0x94, 0, 0, 0,
            0x66, 0x0F, 0x7E, 0xDA, 0x48, 0x01, 0xD0, 0x4C, 0x01, 0xD0,
            0x48, 0x03, 0x84, 0x24, 0, 3, 0, 0,
            0x48, 0x81, 0xC4, 0x98, 2, 0, 0,
            0x5B, 0x5D, 0x5F, 0x5E, 0x41, 0x5C, 0x41, 0x5D, 0x41, 0x5E, 0x41, 0x5F, 0xC3,
        ];
        let h = Harness::new(&[], &valid, &[0xC3], |resume, _| parts(resume));
        let f: extern "system" fn(u64, usize, u64, f32, u64) -> u64 = unsafe { std::mem::transmute(h.0) };
        let mut state = [0usize; 20];
        let mut first = [0usize; 0x11A0 / 8];
        let mut second = [0usize; 0x11A0 / 8];
        for part in [&mut first, &mut second] {
            part[0x1168 / 8] = 1;
            part[0x1180 / 8] = 1;
            part[0x1198 / 8] = 4;
        }
        let mut members = [first.as_ptr() as usize, second.as_ptr() as usize];
        let base = 0x123 + 0x456 + u64::from(1.25f32.to_bits()) + 0x789;
        let run = |state| f(0x123, state, 0x456, 1.25, 0x789);
        assert_eq!(run(0), 0);
        assert_eq!(run(state.as_ptr() as usize), base); // zero members, no array
        unsafe { state.as_mut_ptr().cast::<u8>().add(0x94).cast::<u32>().write(2); }
        assert_eq!(run(state.as_ptr() as usize), 0); // missing array
        state[0x98 / 8] = members.as_ptr() as usize;
        assert_eq!(run(state.as_ptr() as usize), base + 2);
        for index in 0..2 {
            let saved = members[index];
            members[index] = 0;
            assert_eq!(run(state.as_ptr() as usize), 0);
            members[index] = saved;
        }
        for part in [&mut first, &mut second] {
            for member in [0x1168 / 8, 0x1180 / 8] {
                part[member] = 0;
                assert_eq!(run(state.as_ptr() as usize), 0);
                part[member] = 1;
            }
        }
        assert_eq!(run(state.as_ptr() as usize), base + 2);
        first[0x1180 / 8] = 0;
        first[0x1198 / 8] = 0;
        assert_eq!(run(state.as_ptr() as usize), base + 2); // no physics-dependent work
        for offset in [0x930, 0x934, 0x938] {
            let value = unsafe { first.as_mut_ptr().cast::<u8>().add(offset).cast::<u32>() };
            for (bits, expected) in [(0x80000000u32, base + 2), (0x3F800000, 0), (0x7FC00000, 0)] {
                unsafe { value.write(bits); }
                assert_eq!(run(state.as_ptr() as usize), expected);
            }
            unsafe { value.write(0); }
        }
    }

    #[test]
    fn steering_rechecks_physics_and_unwinds_the_actual_frame_on_null() {
        let mut wrapper = STEER_ENTRY.to_vec();
        wrapper.extend_from_slice(&[0xC5, 0xF8, 0x28, 0xC1, 0xB8, 4, 0, 0, 0]);
        // Execute the original two scalar operations after the guarded loads.
        let mut valid = vec![
            0xC4, 0xC1, 0x7A, 0x5C, 0x40, 0x64,
            0xC4, 0xC1, 0x7A, 0x58, 0x40, 0x3C,
            0x66, 0x41, 0x0F, 0x7E, 0xC1, 0x4C, 0x01, 0xC8, 0x48, 0x01, 0xD0,
        ];
        valid.extend_from_slice(&STEER_EXIT);
        let h = Harness::new(&wrapper, &valid, &STEER_EXIT, steer);
        let f: extern "system" fn(usize, f32) -> u64 = unsafe { std::mem::transmute(h.0) };
        let mut part = [0usize; 0x1188 / 8];
        part[0x1168 / 8] = 0x12345;
        assert_eq!(f(part.as_ptr() as usize, 1.25), 0);
        let mut physics = [0f32; 0x68 / 4];
        physics[0x64 / 4] = 2.0;
        physics[0x3C / 4] = 4.0;
        part[0x1180 / 8] = physics.as_ptr() as usize;
        assert_eq!(f(part.as_ptr() as usize, 1.25), 0x12345 + 4 + u64::from(3.25f32.to_bits()));
        part[0x1180 / 8] = 0; // disappear after an earlier successful admission
        assert_eq!(f(part.as_ptr() as usize, 1.25), 0);
    }

    #[test]
    fn motion_boundary_preserves_arguments_and_bypasses_non_vehicle_pools() {
        // The guard replays the actual prologue. Resume computes a checksum
        // from RCX, R8, R9 and XMM1 and then unwinds that original stack frame.
        let valid = [
            0x66, 0x0F, 0x7E, 0xC8, // movd eax,xmm1
            0x4C, 0x01, 0xC0, 0x4C, 0x01, 0xC8,
            0x8B, 0x91, 0x9C, 0, 0, 0, 0x48, 0x01, 0xD0,
            0x48, 0x81, 0xC4, 0x28, 8, 0, 0,
            0x5B, 0x5D, 0x5F, 0x5E, 0x41, 0x5C, 0x41, 0x5D, 0x41, 0x5E, 0x41, 0x5F, 0xC3,
        ];
        let h = Harness::new(&[], &valid, &[0xC3], |resume, _| {
            motion_entry(resume, motion_lookup as *const () as usize)
        });
        let mut entity = [0u32; 40];
        let f: extern "system" fn(usize, f32, usize, usize) -> u64 = unsafe { std::mem::transmute(h.0) };
        for handle in [0x40000, 0x40001, 0x60000, 0x20000, 0] {
            entity[0x9C / 4] = handle;
            MOTION_LOOKUPS.store(0, Ordering::SeqCst);
            let result = f(entity.as_ptr() as usize, 1.25, 0x123, 0x456);
            assert_eq!(result, if handle == 0x40000 { 0 } else { u64::from(1.25f32.to_bits()) + 0x579 + u64::from(handle) });
            assert_eq!(MOTION_LOOKUPS.load(Ordering::SeqCst), usize::from(handle & 0x3E0000 == 0x40000));
        }
    }

    #[test]
    fn motion_consumer_exits_on_null_or_set_bit_but_runs_when_bit_clear() {
        let wrapper = [0x53, 0x89, 0xCB, 0x48, 0x83, 0xEC, 0x20];
        let end = [0x48, 0x83, 0xC4, 0x20, 0x5B, 0xC3];
        let mut valid = vec![0xB8, 0x55, 0, 0, 0];
        valid.extend_from_slice(&end);
        let mut failure = vec![0x31, 0xC0];
        failure.extend_from_slice(&end);
        let h = Harness::new(&wrapper, &valid, &failure, |resume, fail| {
            motion(resume, fail, later_lookup as *const () as usize)
        });
        unsafe {
            assert_eq!(h.call(0, 0), 0);
            assert_eq!(h.call(1, 0), 0x55); // bit 4 clear
            assert_eq!(h.call(2, 0), 0); // bit 4 set: opposite earlier consumer
        }
    }

    #[test]
    fn common_boundary_skips_invalid_vehicle_but_preserves_peds_and_valid_dispatch() {
        // The actual shared caller's completed prologue, so the native test
        // exercises the failure stack unwind and preserved XMM6/GPRs too.
        let head = [
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81,
            0xEC, 0x88, 0, 0, 0, 0xC5, 0xF8, 0x29, 0x74, 0x24, 0x70, 0x8B, 0xB1, 0x9C, 0, 0, 0,
            0x48, 0x89, 0xCB, 0xC5, 0xF8, 0x28, 0xF2, 0x49, 0x89, 0xD6,
        ];
        let mut valid = vec![0x4C, 0x01, 0xE8]; // add rax,r13: both getters' outputs
        valid.extend_from_slice(&BOUNDARY_EPILOGUE);
        let h = Harness::new(&head, &valid, &[0xC3], |resume, _| {
            boundary(
                resume,
                gate_lookup as *const () as usize,
                first_getter as *const () as usize,
                second_getter as *const () as usize,
            )
        });
        let mut entity = [0u32; 40];
        unsafe {
            for handle in [0x40000u32, 0x40001, 0x60000, 0x20000, 0] {
                entity[0x9C / 4] = handle;
                GATE_LOOKUPS.store(0, Ordering::SeqCst);
                FIRST.store(0, Ordering::SeqCst);
                SECOND.store(0, Ordering::SeqCst);
                let result = h.call(entity.as_ptr() as usize, 0xABC);
                if handle == 0x40000 {
                    assert_eq!(result, 0);
                    assert_eq!(FIRST.load(Ordering::SeqCst), 0);
                    assert_eq!(SECOND.load(Ordering::SeqCst), 0);
                } else {
                    assert_eq!(result, 33);
                    assert_eq!(FIRST.load(Ordering::SeqCst), handle as usize);
                    assert_eq!(SECOND.load(Ordering::SeqCst), handle as usize);
                }
                assert_eq!(
                    GATE_LOOKUPS.load(Ordering::SeqCst),
                    usize::from(handle & 0x3E0000 == 0x40000)
                );
            }
        }
    }

    #[test]
    fn later_consumer_rechecks_lookup_and_preserves_original_flag_branch() {
        // A disappearing component must not be trusted just because the
        // common boundary previously admitted this entity.
        let wrapper = [0x53, 0x89, 0xCB, 0x48, 0x83, 0xEC, 0x20];
        let end = [0x48, 0x83, 0xC4, 0x20, 0x5B, 0xC3];
        let mut valid = vec![0x0D, 0, 0, 1, 0];
        valid.extend_from_slice(&end);
        let h = Harness::new(&wrapper, &valid, &end, |resume, fail| {
            second_vehicle(resume, fail, later_lookup as *const () as usize)
        });
        unsafe {
            assert_eq!(h.call(0, 0), 0);
            assert_eq!(h.call(1, 0), 8);
            assert_eq!(h.call(2, 0), 0x10004);
        }
    }

    #[test]
    fn vehicle_null_disabled_and_valid_paths() {
        // Save RSI; supply RAX=arg1, RSI=arg2. Return the original AL/CL loads.
        let h = Harness::new(
            &[0x56, 0x48, 0x89, 0xC8, 0x48, 0x89, 0xD6],
            &[
                0x0F, 0xB6, 0xC0, 0x0F, 0xB6, 0xC9, 0xC1, 0xE1, 8, 0x09, 0xC8, 0x5E, 0xC3,
            ],
            &[0xB8, 0, 0, 1, 0, 0x5E, 0xC3],
            vehicle,
        );
        unsafe {
            assert_eq!(h.call(0, 0), 0x10000);
            let mut object = [0u8; 0x29];
            assert_eq!(h.call(object.as_ptr() as usize, 0), 0x10000);
            let mut entity = [0u8; 0x37];
            entity[0x31] = 0xA5;
            entity[0x36] = 0x5A;
            object[0x28] = 4;
            assert_eq!(
                h.call(object.as_ptr() as usize, entity.as_ptr() as usize),
                0x5AA5
            );
            object[0x28] = 0xFB;
            assert_eq!(h.call(object.as_ptr() as usize, 0), 0x10000);
        }
    }

    #[test]
    fn setup_rejects_partial_allocations_and_replays_both_float_loads() {
        // Save RDI; supply the state object. Valid returns both float bit patterns.
        let h = Harness::new(
            &[0x57, 0x48, 0x89, 0xCF],
            &[
                0xC5, 0xF9, 0x7E, 0xC8, 0xC5, 0xF9, 0x7E, 0xD2, 0x48, 0xC1, 0xE2, 32, 0x48, 0x09,
                0xD0, 0x5F, 0xC3,
            ],
            &[0xB8, 0, 0, 1, 0, 0x5F, 0xC3],
            setup,
        );
        let mut state = [0u64; 0x690 / 8];
        // +66Ch straddles a qword; write the values explicitly.
        unsafe {
            let p = state.as_mut_ptr().cast::<u8>();
            p.add(0x66C).cast::<u32>().write_unaligned(0x3F800000);
            p.add(0x670).cast::<u32>().write_unaligned(0x40000000);
            for (a, b) in [(0, 0), (1, 0), (0, 1)] {
                state[0x590 / 8] = a;
                state[0x598 / 8] = b;
                assert_eq!(h.call(state.as_ptr() as usize, 0), 0x10000);
            }
            state[0x590 / 8] = 1;
            state[0x598 / 8] = 1;
            assert_eq!(h.call(state.as_ptr() as usize, 0), 0x400000003F800000);
        }
    }

    #[test]
    fn record_preserves_unsigned_comparison_flags() {
        // SBB returns -1 iff the original comparison sets carry (status 3/4).
        let h = Harness::new(
            &[0x57, 0x48, 0x89, 0xCF],
            &[0x19, 0xC0, 0x5F, 0xC3],
            &[0xB8, 0, 0, 1, 0, 0x5F, 0xC3],
            record,
        );
        let mut state = [0u64; 0x600 / 8];
        let mut item = [0u32; 10];
        unsafe {
            assert_eq!(h.call(state.as_ptr() as usize, 0), 0x10000);
            state[0x590 / 8] = item.as_ptr() as u64;
            for status in [0, 1, 2, 3, 4, 5, u32::MAX] {
                item[8] = status;
                assert_eq!(
                    h.call(state.as_ptr() as usize, 0),
                    if status == 3 || status == 4 {
                        u32::MAX as u64
                    } else {
                        0
                    }
                );
            }
        }
    }

    #[test]
    fn array_checks_base_and_preserves_indexed_record_semantics() {
        // Supply RAX=base,RDX=record offset; return status-3 on the valid branch.
        let h = Harness::new(
            &[0x48, 0x89, 0xC8],
            &[0x44, 0x89, 0xC0, 0xC3],
            &[0xB8, 0, 0, 1, 0, 0xC3],
            array,
        );
        let mut items = [0u32; 20];
        unsafe {
            assert_eq!(h.call(0, 0), 0x10000);
            items[8] = 3;
            items[18] = 4;
            assert_eq!(h.call(items.as_ptr() as usize, 0), 0);
            assert_eq!(h.call(items.as_ptr() as usize, 40), 1);
            for status in [0, 1, 2, 5, u32::MAX] {
                items[8] = status;
                assert_eq!(h.call(items.as_ptr() as usize, 0), 0x10000);
            }
        }
    }

    #[test]
    fn second_array_loop_checks_base_and_preserves_record_extent() {
        let h = Harness::new(
            &[0x56, 0x48, 0x89, 0xCE, 0xB9, 1, 0, 0, 0],
            &[0x48, 0x89, 0xC8, 0x5E, 0xC3],
            &[0xB8, 0, 0, 1, 0, 0x5E, 0xC3],
            array_scan,
        );
        let mut state = [0u64; 0x600 / 8];
        unsafe {
            assert_eq!(h.call(state.as_ptr() as usize, 0), 0x10000);
            state[0x598 / 8] = 1;
            assert_eq!(h.call(state.as_ptr() as usize, 0), 40);
            assert_eq!(h.call(state.as_ptr() as usize, 2), 120);
        }
    }
}
