//! Virtual-time traces through the same View transitions as the receive loop.
//! This layer models delivery, not QUIC scheduling or the game's physics.
use super::*;
use crate::proto::{VehicleLights, VehicleRadio};
use std::collections::BTreeMap;

#[derive(Clone)]
enum Input {
    Joined(PlayerInfo),
    Left(u32),
    World(World),
    Object(NetObject),
    Removed(u32),
    Motion(u32, PlayerState),
    PlayerMotion(u32, PlayerState),
    Pose(u32, u32, u8),
    PlayerPose(u32, u32, u8),
    Radio(EntityRef, u32, VehicleRadio, Option<(u32, u32)>),
    Frame,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Summary {
    players: Vec<u32>,
    objects: Vec<(u32, u32, u32, u32)>,
    object_states: Vec<(u32, u32, Option<(u8, u8)>)>,
    player_states: Vec<(u32, u32)>,
    object_poses: Vec<(u32, u32, Vec<u8>)>,
    player_poses: Vec<(u32, u32, Vec<u8>)>,
    object_radios: Vec<(u32, u32, u32)>,
    player_radios: Vec<(u32, u32, u32)>,
    world_minutes: Option<u8>,
}

struct TraceEvent {
    ms: u64,
    ordinal: usize,
    observer: u32,
    input: Input,
}

struct Replay {
    view: View,
    observer: u32,
    start: Instant,
    elapsed_ms: u64,
    step: usize,
    frames: Vec<(usize, u64, Summary)>,
}

impl Replay {
    fn new() -> Self {
        Self::for_observer(1)
    }

    fn for_observer(observer: u32) -> Self {
        let mut view = View::default();
        view.id = Some(observer);
        Self {
            view,
            observer,
            start: Instant::now(),
            elapsed_ms: 0,
            step: 0,
            frames: Vec::new(),
        }
    }

    fn summary(&self, now: Instant) -> Summary {
        let mut players: Vec<u32> = self.view.players.keys().copied().collect();
        players.sort_unstable();
        let objects: Vec<_> = self
            .view
            .objects
            .iter()
            .map(|(&id, o)| (id, o.owner, o.owner_epoch, o.tag))
            .collect();
        let object_states: BTreeMap<u32, (u32, Option<(u8, u8)>)> = self
            .view
            .object_states
            .iter()
            .map(|(&id, (s, _))| (id, (s.seq, s.lights.map(|l| (l.flags, l.siren)))))
            .collect();
        let player_states: BTreeMap<u32, u32> = self
            .view
            .states
            .iter()
            .map(|(&id, (s, _))| (id, s.seq))
            .collect();
        let object_poses: BTreeMap<u32, (u32, Vec<u8>)> = self
            .view
            .object_poses
            .iter()
            .map(|(&id, (seq, b, _))| (id, (*seq, b.to_vec())))
            .collect();
        let player_poses: BTreeMap<u32, (u32, Vec<u8>)> = self
            .view
            .poses
            .iter()
            .map(|(&id, (seq, b, _))| (id, (*seq, b.to_vec())))
            .collect();
        let object_radios: BTreeMap<u32, (u32, u32)> = self
            .view
            .object_radios
            .iter()
            .map(|(&id, (seq, r, _))| (id, (*seq, r.station_hash)))
            .collect();
        let player_radios: BTreeMap<u32, (u32, u32)> = self
            .view
            .player_radios
            .iter()
            .map(|(&id, (seq, r, _))| (id, (*seq, r.station_hash)))
            .collect();
        Summary {
            players,
            objects,
            object_states: object_states
                .into_iter()
                .map(|(k, v)| (k, v.0, v.1))
                .collect(),
            player_states: player_states.into_iter().collect(),
            object_poses: object_poses
                .into_iter()
                .map(|(k, v)| (k, v.0, v.1))
                .collect(),
            player_poses: player_poses
                .into_iter()
                .map(|(k, v)| (k, v.0, v.1))
                .collect(),
            object_radios: object_radios
                .into_iter()
                .map(|(k, v)| (k, v.0, v.1))
                .collect(),
            player_radios: player_radios
                .into_iter()
                .map(|(k, v)| (k, v.0, v.1))
                .collect(),
            world_minutes: self.view.world_at(now).map(|w| w.minute),
        }
    }

    fn deliver(&mut self, ms: u64, input: Input) {
        assert!(
            ms >= self.elapsed_ms,
            "delivery time went backwards at step {} (observer {})",
            self.step,
            self.observer
        );
        self.elapsed_ms = ms;
        self.step += 1;
        let now = self.start + Duration::from_millis(ms);
        match input {
            Input::Joined(player) => self.view.apply_joined(player),
            Input::Left(id) => self.view.apply_left_at(id, now),
            Input::World(world) => self.view.record_world(world, now),
            Input::Object(object) => {
                self.view.apply_object_at(object, now);
            }
            Input::Removed(id) => self.view.remove_object(id),
            Input::Pose(id, seq, marker) => {
                let bytes = crate::proto::encode_object_pose(id, seq, &[marker]);
                let (id, seq, pose) = crate::proto::decode_object_pose(&bytes).unwrap();
                self.view.heard_object_pose_at(id, seq, pose, now);
            }
            Input::PlayerPose(id, seq, marker) => {
                let bytes = crate::proto::encode_pose(id, seq, &[marker]);
                let (id, seq, pose) = crate::proto::decode_pose(&bytes).unwrap();
                self.view.heard_pose_at(id, seq, pose, now);
            }
            Input::Radio(target, seq, radio, stamp) => {
                let bytes = match stamp {
                    Some((owner, epoch)) => {
                        crate::proto::encode_radio_owned(target, seq, radio, owner, epoch)
                    }
                    None => crate::proto::encode_radio(target, seq, radio),
                };
                let (target, seq, radio) = crate::proto::decode_radio(&bytes).unwrap();
                let stamp = crate::proto::radio_owner(&bytes);
                self.view.heard_radio_at(target, seq, radio, stamp, now);
            }
            Input::Motion(id, state) => {
                // Include the production wire codec; the receiver is not handed an ideal state.
                let bytes = Datagram::Object { id, state }.encode();
                let Some(Datagram::Object { id, state }) = Datagram::decode(&bytes) else {
                    panic!("motion decode failed at step {}", self.step);
                };
                self.view.heard_motion_at(id, state, true, now);
            }
            Input::PlayerMotion(id, state) => {
                let bytes = Datagram::State { from: id, state }.encode();
                let Some(Datagram::State { from, state }) = Datagram::decode(&bytes) else {
                    panic!("player motion decode failed at step {}", self.step);
                };
                self.view.heard_motion_at(from, state, false, now);
            }
            Input::Frame => {
                let s = self.summary(now);
                self.frames.push((self.step, ms, s));
            }
        }
    }

    fn run_trace(&mut self, events: &[TraceEvent]) {
        for ev in events {
            assert_eq!(ev.observer, self.observer);
            self.deliver(ev.ms, ev.input.clone());
            let _ = ev.ordinal;
        }
    }

    fn sequence(&self, id: u32, expected: u32) {
        assert_eq!(
            self.view.object_states.get(&id).map(|s| s.0.seq),
            Some(expected),
            "sequence at step {} ({} ms)",
            self.step,
            self.elapsed_ms
        );
    }
}

fn first_divergence(
    left: &[(usize, u64, Summary)],
    right: &[(usize, u64, Summary)],
) -> Option<(usize, u64)> {
    for (a, b) in left.iter().zip(right.iter()) {
        if a.2 != b.2 {
            return Some((a.0, a.1));
        }
    }
    if left.len() != right.len() {
        let idx = left.len().min(right.len());
        let extra = left.get(idx).or_else(|| right.get(idx)).unwrap();
        return Some((extra.0, extra.1));
    }
    None
}

fn object(id: u32, owner: u32, epoch: u32) -> NetObject {
    NetObject {
        auto_place: false,
        id,
        owner,
        owner_epoch: epoch,
        kind: ObjectKind::Vehicle,
        model: 3,
        pos: [0.; 3],
        heading: 0.,
        tag: 0,
        parked_source: None,
        street: None,
        paint_epoch: None,
        paint: None,
        looks: None,
    }
}

fn motion(seq: u32) -> PlayerState {
    PlayerState {
        seq,
        vehicle: 3,
        health: 100,
        ..Default::default()
    }
}

#[test]
fn pose_window_resets_on_transfer_and_removal() {
    let mut r = Replay::new();
    let ped = |owner, epoch| NetObject {
        kind: ObjectKind::Ped,
        ..object(7, owner, epoch)
    };
    r.deliver(0, Input::Pose(7, 900, 2));
    assert!(r.view.object_poses.is_empty());
    r.deliver(1, Input::Object(ped(2, 0)));
    r.deliver(2, Input::Pose(7, 900, 2));
    r.deliver(3, Input::Object(ped(3, 1)));
    assert!(!r.view.pose_windows.contains_key(&(true, 7)));
    r.deliver(4, Input::Pose(7, 1, 3));
    assert_eq!(r.view.object_poses[&7].0, 1);
    r.deliver(5, Input::Removed(7));
    r.deliver(6, Input::Pose(7, 2, 3));
    assert!(r.view.object_poses.is_empty() && r.view.pose_windows.is_empty());
}

// Legacy observers still use the sender sequence.
#[test]
fn untagged_late_pose_can_block_a_restarted_sender_until_timeout() {
    let mut r = Replay::new();
    let ped = |owner, epoch| NetObject {
        kind: ObjectKind::Ped,
        ..object(7, owner, epoch)
    };
    r.deliver(0, Input::Object(ped(2, 0)));
    r.deliver(1, Input::Pose(7, 900, 2));
    r.deliver(2, Input::Object(ped(3, 1)));
    r.deliver(3, Input::Pose(7, 901, 2));
    r.deliver(4, Input::Pose(7, 1, 3));
    r.deliver(1002, Input::Pose(7, 20, 3));
    assert_eq!(r.view.object_poses[&7].1.as_ref(), &[2]);
    r.deliver(1003, Input::Pose(7, 21, 3));
    assert_eq!(r.view.object_poses[&7].1.as_ref(), &[3]);
}

#[test]
fn another_transfer_preserves_the_full_body_rebuild_guard() {
    let mut r = Replay::new();
    for id in [7, 8] {
        r.deliver(0, Input::Object(object(id, 2, 0)));
    }
    r.deliver(0, Input::Object(object(7, 3, 1)));
    for (ms, owner, epoch) in [(600, 4, 1), (1000, 5, 2)] {
        r.deliver(ms, Input::Object(object(8, owner, epoch)));
        assert_eq!(r.view.object_handoff.get(&7), Some(&r.start), "at {ms} ms");
    }
}

#[test]
fn another_transfer_cannot_revalidate_pre_grant_car_samples() {
    let mut r = Replay::new();
    for id in [7, 8] {
        r.deliver(0, Input::Object(object(id, 2, 0)));
    }
    r.deliver(0, Input::Motion(7, motion(90)));
    r.deliver(1, Input::Object(object(7, 3, 1)));
    let grant = r.start + Duration::from_millis(1);
    for (ms, owner, epoch) in [(1002, 4, 1), (1499, 5, 2), (1999, 4, 3)] {
        r.deliver(ms, Input::Object(object(8, owner, epoch)));
        assert_eq!(r.view.object_handoff.get(&7), Some(&grant), "at {ms} ms");
        assert!(r.view.object_states[&7].1 < grant);
    }
    r.deliver(2001, Input::Object(object(8, 5, 4)));
    assert!(!r.view.object_handoff.contains_key(&7));
}

#[test]
fn creation_removal_and_id_reuse_do_not_inherit_samples() {
    let mut r = Replay::new();
    r.deliver(0, Input::Motion(7, motion(900)));
    assert!(r.view.object_states.is_empty() && r.view.object_history.is_empty());
    r.deliver(1, Input::Object(object(7, 2, 0)));
    r.deliver(2, Input::Motion(7, motion(900)));
    r.sequence(7, 900);

    // Populate secondary caches to check the actual Removed handler's full contract.
    let now = r.start + Duration::from_millis(2);
    let pose = (8, Arc::<[u8]>::from([1_u8, 2]), now);
    r.view.object_poses.insert(7, pose.clone());
    let window = Arc::new(std::collections::VecDeque::from([pose]));
    r.view.pose_windows.insert((true, 7), window.clone());
    r.view.pose_windows.insert((false, 7), window);
    r.view
        .object_radios
        .insert(7, (8, VehicleRadio::default(), now));
    r.view.object_handoff.insert(7, now);
    r.view.object_lights_unconfirmed.insert(7, None);
    r.view.patrol_returns.insert(8, 7);
    r.view.parked_patrols.insert(7, 8);
    r.deliver(3, Input::Removed(7));
    assert!(!r.view.objects.contains_key(&7));
    assert!(r.view.object_states.is_empty() && r.view.object_history.is_empty());
    assert!(r.view.object_poses.is_empty() && r.view.object_radios.is_empty());
    assert!(!r.view.pose_windows.contains_key(&(true, 7)));
    assert!(
        r.view.pose_windows.contains_key(&(false, 7)),
        "player window has a separate identity"
    );
    assert!(r.view.object_handoff.is_empty() && r.view.object_lights_unconfirmed.is_empty());
    assert!(r.view.patrol_returns.is_empty() && r.view.parked_patrols.is_empty());
    r.deliver(4, Input::Motion(7, motion(901)));
    assert!(r.view.object_states.is_empty());
    r.deliver(5, Input::Removed(7));
    r.deliver(6, Input::Object(object(7, 3, 0)));
    r.deliver(7, Input::Motion(7, motion(1)));
    r.sequence(7, 1);
    assert_eq!(r.view.object_history[&7].len(), 1);
}

#[test]
fn restart_boundary_uses_delivery_time_instead_of_wall_time() {
    let mut r = Replay::new();
    r.deliver(0, Input::Object(object(7, 2, 0)));
    r.deliver(0, Input::Motion(7, motion(90)));
    r.deliver(999, Input::Motion(7, motion(1)));
    r.sequence(7, 90);
    r.deliver(1000, Input::Motion(7, motion(1)));
    r.sequence(7, 1);
    r.deliver(1001, Input::Motion(7, motion(1)));
    assert_eq!(
        r.view.object_history[&7].len(),
        2,
        "duplicate must not enter history"
    );
    r.deliver(1002, Input::Motion(7, motion(2)));
    r.sequence(7, 2);
}

#[test]
fn wrapped_sequences_and_reordered_duplicates_preserve_newest_sample() {
    let mut r = Replay::new();
    r.deliver(0, Input::Object(object(7, 2, 0)));
    for (ms, seq, expected) in [
        (0, u32::MAX - 1, u32::MAX - 1),
        (1, u32::MAX, u32::MAX),
        (2, 0, 0),
        (3, u32::MAX, 0),
        (4, 0, 0),
        (5, 1, 1),
    ] {
        r.deliver(ms, Input::Motion(7, motion(seq)));
        r.sequence(7, expected);
    }
    assert_eq!(r.view.object_history[&7].len(), 4);
}

#[test]
fn handoffs_keep_relay_order_and_repeated_records_do_not_extend_quiet_time() {
    let mut r = Replay::new();
    let lit = Some(VehicleLights { flags: 1, siren: 2 });
    r.deliver(0, Input::Object(object(7, 2, 0)));
    r.deliver(
        0,
        Input::Motion(
            7,
            PlayerState {
                lights: lit,
                ..motion(90)
            },
        ),
    );
    r.deliver(10, Input::Object(object(7, 3, 1)));
    let handoff = r.view.object_handoff[&7];
    assert_eq!(handoff, r.start + Duration::from_millis(10));
    assert!(
        r.view.object_history[&7]
            .iter()
            .all(|(s, _)| s.lights.is_none())
    );
    r.deliver(11, Input::Motion(7, motion(1)));
    r.sequence(7, 90);
    r.deliver(12, Input::Motion(7, motion(91)));
    r.sequence(7, 91);
    r.deliver(20, Input::Object(object(7, 3, 1)));
    assert_eq!(r.view.object_handoff[&7], handoff);
    r.deliver(30, Input::Object(object(7, 2, 2)));
    assert_eq!(r.view.objects[&7].owner_epoch, 2);
    assert_eq!(
        r.view.object_handoff[&7],
        r.start + Duration::from_millis(30)
    );
    r.deliver(31, Input::Motion(7, motion(92)));
    r.sequence(7, 92);
}

#[test]
fn light_quiet_window_and_confirmation_use_exact_virtual_boundaries() {
    let mut r = Replay::new();
    let lit = Some(VehicleLights { flags: 1, siren: 2 });
    r.deliver(0, Input::Object(object(7, 2, 0)));
    r.deliver(0, Input::Object(object(7, 3, 1)));
    for (ms, seq, expected) in [(499, 1, None), (500, 2, lit), (999, 3, lit), (1000, 4, lit)] {
        r.deliver(
            ms,
            Input::Motion(
                7,
                PlayerState {
                    lights: lit,
                    ..motion(seq)
                },
            ),
        );
        assert_eq!(
            r.view.object_states[&7].0.lights, expected,
            "lights at {ms} ms"
        );
        assert_eq!(r.view.object_lights_unconfirmed.contains_key(&7), ms < 1000);
    }
}

#[test]
fn a_legacy_owner_without_lights_clears_the_previous_signal() {
    let mut r = Replay::new();
    let lit = Some(VehicleLights { flags: 1, siren: 2 });
    r.deliver(0, Input::Object(object(7, 2, 0)));
    r.deliver(0, Input::Object(object(7, 3, 1)));
    r.deliver(499, Input::Motion(7, motion(1)));
    assert_eq!(r.view.object_states[&7].0.lights, None);
    r.deliver(
        500,
        Input::Motion(
            7,
            PlayerState {
                lights: lit,
                ..motion(2)
            },
        ),
    );
    assert_eq!(r.view.object_states[&7].0.lights, lit);
    r.deliver(501, Input::Motion(7, motion(3)));
    assert_eq!(
        r.view.object_states[&7].0.lights,
        Some(VehicleLights::default())
    );
}

#[test]
fn full_object_application_preserves_ped_tag_rules() {
    let mut r = Replay::new();
    let ped = |owner, epoch| NetObject {
        kind: ObjectKind::Ped,
        tag: 42,
        ..object(7, owner, epoch)
    };
    r.deliver(0, Input::Object(ped(2, 0)));
    assert_eq!(r.view.objects[&7].tag, 42);
    r.deliver(1, Input::Object(ped(3, 1)));
    assert_eq!(r.view.objects[&7].tag, 0);
    r.deliver(2, Input::Object(ped(3, 1)));
    assert_eq!(r.view.objects[&7].tag, 0);
}

#[test]
fn relay_sequence_survives_late_pose_on_either_side_of_first_new_pose() {
    let mut relay = crate::server::PoseRelay::default();
    let t = Instant::now();
    let a = (2, 0, 7);
    let first = relay.accept(a, 900, t).unwrap();
    let late = relay.accept(a, 901, t).unwrap();
    assert_eq!(relay.accept(a, 900, t), None);
    assert_eq!(relay.accept(a, 901, t), None);
    let fresh = relay.accept((3, 1, 8), 1, t).unwrap();
    for late_first in [true, false] {
        let mut r = Replay::new();
        let ped = |owner, epoch| NetObject {
            kind: ObjectKind::Ped,
            ..object(7, owner, epoch)
        };
        r.deliver(0, Input::Object(ped(2, 0)));
        r.deliver(1, Input::Pose(7, first, 2));
        r.deliver(2, Input::Object(ped(3, 1)));
        if late_first {
            r.deliver(3, Input::Pose(7, late, 2));
        }
        r.deliver(4, Input::Pose(7, fresh, 3));
        if !late_first {
            r.deliver(5, Input::Pose(7, late, 2));
        }
        assert_eq!(r.view.object_poses[&7].1.as_ref(), &[3]);
    }
    assert!(relay.accept((2, 2, 7), 1, t).unwrap() > fresh);
}

#[test]
fn pose_input_restarts_after_silence_reconnect_or_skipped_epoch() {
    let mut relay = crate::server::PoseRelay::default();
    let t = Instant::now();
    let source = (2, 0, 7);
    assert_eq!(relay.accept(source, u32::MAX, t), Some(1));
    assert_eq!(relay.accept(source, 0, t), Some(2));
    assert_eq!(
        relay.accept(source, u32::MAX, t + Duration::from_millis(999)),
        None
    );
    let later = t + Duration::from_secs(1);
    assert_eq!(relay.accept(source, 0, later), Some(3));
    assert_eq!(relay.accept((2, 2, 7), 0, later), Some(4));
    assert_eq!(relay.accept((2, 2, 8), 0, later), Some(5));
}

fn player(id: u32) -> PlayerInfo {
    PlayerInfo {
        id,
        name: format!("p{id}"),
        key: format!("guest:{id}"),
        fluxer: None,
    }
}

#[test]
fn player_pose_and_membership_respect_virtual_clock_and_clear_on_leave_or_rejoin() {
    let mut r = Replay::new();
    r.deliver(0, Input::PlayerPose(2, 10, 1));
    assert!(r.view.poses.is_empty(), "pose before join is ignored");

    r.deliver(1, Input::Joined(player(2)));
    r.deliver(2, Input::PlayerPose(2, 50, 7));
    assert_eq!(r.view.poses[&2].0, 50);

    // 999 ms later a restarted sequence 1 is still rejected; at 1000 ms it resets.
    r.deliver(1001, Input::PlayerPose(2, 1, 8));
    assert_eq!(r.view.poses[&2].0, 50);
    r.deliver(1002, Input::PlayerPose(2, 1, 9));
    assert_eq!(
        (r.view.poses[&2].0, r.view.poses[&2].1.as_ref()),
        (1, &[9][..])
    );

    // Rejoin without Left clears old samples; Left records departure at virtual time.
    r.deliver(1010, Input::Joined(player(2)));
    assert!(r.view.poses.is_empty() && !r.view.pose_windows.contains_key(&(false, 2)));
    r.deliver(1020, Input::PlayerPose(2, 1, 4));
    r.deliver(1030, Input::Left(2));
    assert!(!r.view.players.contains_key(&2));
    assert!(r.view.poses.is_empty());
    assert_eq!(
        r.view.departed.back().map(|(p, at)| (p.id, *at)),
        Some((2, r.start + Duration::from_millis(1030)))
    );
    r.deliver(1040, Input::PlayerPose(2, 2, 5));
    assert!(r.view.poses.is_empty());
}

#[test]
fn radio_replay_uses_virtual_clock_driver_state_and_owner_epoch_stamp() {
    let mut r = Replay::new();
    let tune = |station_hash| VehicleRadio {
        station_hash,
        ..Default::default()
    };
    r.deliver(0, Input::Joined(player(2)));
    r.deliver(0, Input::Object(object(7, 2, 1)));
    let driver = PlayerState {
        seq: 10,
        vehicle: 3,
        seat: -1,
        flags: crate::proto::flags::IN_VEHICLE | crate::proto::flags::DRIVER,
        ..Default::default()
    };
    r.deliver(1, Input::PlayerMotion(2, driver));
    r.deliver(2, Input::Radio(EntityRef::Player(2), 30, tune(5), None));
    assert_eq!(r.view.player_radios[&2].0, 30);

    // Lower sequence within 1 s is dropped; at 1000 ms it restarts.
    r.deliver(1001, Input::Radio(EntityRef::Player(2), 1, tune(6), None));
    assert_eq!(r.view.player_radios[&2].1.station_hash, 5);
    r.deliver(1002, Input::Radio(EntityRef::Player(2), 1, tune(6), None));
    assert_eq!(r.view.player_radios[&2].1.station_hash, 6);

    // Stopping driving clears player radio.
    r.deliver(
        1010,
        Input::PlayerMotion(
            2,
            PlayerState {
                seq: 11,
                ..Default::default()
            },
        ),
    );
    assert!(!r.view.player_radios.contains_key(&2));

    // Object radio requires matching (owner, owner_epoch).
    r.deliver(1020, Input::Radio(EntityRef::Object(7), 5, tune(9), None));
    r.deliver(
        1021,
        Input::Radio(EntityRef::Object(7), 5, tune(9), Some((2, 0))),
    );
    assert!(r.view.object_radios.is_empty());
    r.deliver(
        1022,
        Input::Radio(EntityRef::Object(7), 5, tune(9), Some((2, 1))),
    );
    assert_eq!(r.view.object_radios[&7].1.station_hash, 9);
    r.deliver(1023, Input::Object(object(7, 2, 2)));
    assert!(r.view.object_radios.is_empty());
}

#[test]
fn world_transitions_advance_with_virtual_clock_and_clamp_within_weather_epoch() {
    let mut r = Replay::new();
    let mut w = World {
        hour: 12,
        minute: 0,
        ..Default::default()
    };
    w.weather_segment = Some(crate::proto::WeatherSegment {
        revision: 1,
        start_ms: 0,
        from: 0,
        to: 1,
        duration_ms: 60_000,
        epoch: 1,
        sample_ms: 1_000,
    });
    r.deliver(0, Input::World(w));
    assert_eq!(
        r.view
            .world_at(r.start + Duration::from_secs(60))
            .unwrap()
            .minute,
        30
    );

    // Same epoch clamps large jump to predicted +/- 25 ms; new epoch accepts directly.
    let mut w2 = w;
    w2.weather_segment.as_mut().unwrap().sample_ms = 5_000;
    r.deliver(1000, Input::World(w2));
    assert_eq!(
        r.view.world.unwrap().0.weather_segment.unwrap().sample_ms,
        2_025
    );
    w2.weather_segment.as_mut().unwrap().epoch = 2;
    r.deliver(1010, Input::World(w2));
    assert_eq!(
        r.view.world.unwrap().0.weather_segment.unwrap().sample_ms,
        5_000
    );
}

#[test]
fn frame_snapshots_and_seeded_datagram_reordering_converge_to_baseline() {
    let mut base = Replay::for_observer(1);
    let mut reordered = Replay::for_observer(1);
    let lit = Some(VehicleLights { flags: 1, siren: 2 });

    let reliable = [
        (0, Input::Joined(player(2))),
        (0, Input::Object(object(7, 2, 0))),
        (500, Input::Object(object(7, 3, 1))),
        (1600, Input::Removed(7)),
    ];
    let datagrams = vec![
        (
            10,
            Input::Motion(
                7,
                PlayerState {
                    lights: lit,
                    ..motion(10)
                },
            ),
        ),
        (
            20,
            Input::Motion(
                7,
                PlayerState {
                    lights: lit,
                    ..motion(11)
                },
            ),
        ),
        (520, Input::Motion(7, motion(12))),
        (
            1020,
            Input::Motion(
                7,
                PlayerState {
                    lights: lit,
                    ..motion(13)
                },
            ),
        ),
        (
            1030,
            Input::Motion(
                7,
                PlayerState {
                    lights: lit,
                    ..motion(14)
                },
            ),
        ),
    ];

    // Deterministic LCG permutation of datagram delivery within the same epochs,
    // plus a duplicate, while reliable stream events stay ordered.
    let mut seed: u64 = 0x5EED_CAFE_1234_5678;
    let mut next_u32 = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 32) as u32
    };
    let mut permuted = datagrams.clone();
    // Keep datagrams within their epoch windows: reorder [0..2] and [3..5], duplicate one.
    if next_u32() % 2 == 0 {
        permuted.swap(0, 1);
    }
    permuted.swap(3, 4);
    permuted.push((1035, permuted[4].1.clone()));

    let build_trace = |dgrams: &[(u64, Input)]| -> Vec<TraceEvent> {
        let mut all: Vec<(u64, usize, Input)> = Vec::new();
        for (i, (ms, inp)) in reliable.iter().enumerate() {
            all.push((*ms, i, inp.clone()));
        }
        for (i, (ms, inp)) in dgrams.iter().enumerate() {
            all.push((*ms, 100 + i, inp.clone()));
        }
        all.push((1550, 900, Input::Frame));
        all.push((1650, 901, Input::Frame));
        all.sort_by_key(|(ms, ord, _)| (*ms, *ord));
        all.into_iter()
            .enumerate()
            .map(|(ordinal, (ms, _, input))| TraceEvent {
                ms,
                ordinal,
                observer: 1,
                input,
            })
            .collect()
    };

    base.run_trace(&build_trace(&datagrams));
    reordered.run_trace(&build_trace(&permuted));
    assert_eq!(first_divergence(&base.frames, &reordered.frames), None);
}
