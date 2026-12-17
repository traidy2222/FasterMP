//! The stock phone and its camera on empty-world servers. WAiNK runs through
//! `cellphone_camera`, including when launched without opening the home grid.
use larp_mod_api::Mod;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

// On title 1.0.2.1 both permission checks use this entry, through
// `_CAN_PED_USE_MOBILE_PHONE` and `_CAN_PED_USE_PHONE_CAMERA` respectively.
// Keep the native dispatchers intact so they still write the script's result.
const ENTRY: [u8; 16] = [
    0x48, 0x83, 0xec, 0x38, 0x48, 0x8b, 0x01, 0x48, 0x8b, 0x49, 0x08, 0x48, 0x89, 0x44, 0x24, 0x28,
];
const NEXT: [u8; 9] = [0x48, 0x89, 0x4c, 0x24, 0x30, 0x48, 0x85, 0xc0, 0x74];
const PHONE: (usize, u8) = (0x4C2_2CC0, 0x20);
const CAMERA: (usize, u8) = (0x4C2_2C80, 0x1d);

static GATES: OnceLock<[Option<&'static AtomicUsize>; 2]> = OnceLock::new();

fn stub(at: usize, state: usize) -> Vec<u8> {
    let mut code = vec![0x49, 0xbb]; // mov r11, state
    code.extend(state.to_le_bytes());
    code.extend([
        0x49, 0x83, 0x3b, 0, // cmp qword ptr [r11], 0
        0x74, 3, // je original
        0x31, 0xc0, 0xc3, // return false
    ]);
    code.extend(ENTRY);
    code.extend(crate::crashfix::jump(at + ENTRY.len()));
    code
}

fn install(
    m: &Mod,
    base: usize,
    label: &str,
    (offset, branch): (usize, u8),
) -> Option<&'static AtomicUsize> {
    let at = base + offset;
    if let Some(state) = crate::crashfix::previous_state(at, 2, |state| stub(at, state)) {
        return Some(state);
    }

    let mut signature = [0; ENTRY.len() + NEXT.len() + 1];
    if !crate::pool::copy(at, &mut signature)
        || signature[..ENTRY.len()] != ENTRY
        || signature[ENTRY.len()..ENTRY.len() + NEXT.len()] != NEXT
        || signature[ENTRY.len() + NEXT.len()] != branch
    {
        m.log(&format!(
            "empty world: stock {label} permission check does not match this title"
        ));
        return None;
    }

    // The guard lives in the title for the process, including through DLL reloads.
    let state = Box::leak(Box::new(AtomicUsize::new(0)));
    let code = stub(at, std::ptr::from_ref(state) as usize);
    let status = crate::crashfix::install(label, at, &ENTRY, ENTRY.len(), &code);
    m.log(&format!(
        "empty world: stock {label} permission check: {status}"
    ));
    (status == "the guard is in").then_some(state)
}

pub(crate) fn update(m: &Mod, enabled: bool) {
    if !enabled {
        clear();
        return;
    }
    let gates = GATES.get_or_init(|| match crate::pool::title() {
        Some(base) => [
            install(m, base, "phone", PHONE),
            install(m, base, "phone camera", CAMERA),
        ],
        None => {
            m.log("empty world: stock phone permission checks unavailable on this title");
            [None, None]
        }
    });
    for state in gates.iter().flatten() {
        state.store(1, Ordering::Release);
    }
}

pub(crate) fn clear() {
    if let Some(gates) = GATES.get() {
        for state in gates.iter().flatten() {
            state.store(0, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_can_return_false_or_continue_with_the_complete_original_entry() {
        let at = 0x14000_0000 + CAMERA.0;
        let code = stub(at, 0x10000);
        assert_eq!(&code[14..19], &[0x74, 3, 0x31, 0xc0, 0xc3]);
        assert_eq!(&code[19..35], &ENTRY);
        assert_eq!(&code[35..], &crate::crashfix::jump(at + ENTRY.len()));
    }
}
