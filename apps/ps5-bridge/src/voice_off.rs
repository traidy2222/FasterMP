// SPDX-License-Identifier: GPL-3.0-or-later
//! Stand-in for voice.rs in builds without the `voice` feature (the PS5 payload): no microphone or speakers.
use std::sync::atomic::AtomicBool;

use larp_net::Client;

pub static WIDEBAND: AtomicBool = AtomicBool::new(false);

pub struct Voice {
    pub sent: u64,
    pub heard: u64,
}

impl Voice {
    pub fn new() -> Voice { Voice { sent: 0, heard: 0 } }
    pub fn tick(&mut self, _c: &Client, _running: bool, _talk: bool) {}
    pub fn devices(&self) -> (u8, u8) { (0, 0) }
}
