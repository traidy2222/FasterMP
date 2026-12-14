use super::{Client, Event, Identity, Impact, ImpactKind, PlayerState, flags};
use larp_net::EntityRef;
use std::{
    collections::VecDeque,
    net::SocketAddr,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(clap::Args)]
pub(super) struct Options {
    /// Never use a shared host: loopback does not isolate peers. Spar deals real game damage.
    /// Dedicated consenting local pair only; pin local game public key in SIXM_FIGHT_PEER.
    #[arg(long)]
    isolated_fight: bool,
    #[arg(long, conflicts_with = "echo_fight")]
    spar: bool,
    #[arg(long)]
    echo_fight: bool,
    #[arg(long, value_parser=clap::value_parser!(u16).range(0..=1000))]
    lag: Option<u16>,
    #[arg(long, value_parser=clap::value_parser!(u8).range(0..=100))]
    loss: Option<u8>,
}

fn local(server: &str) -> bool {
    server
        .parse::<SocketAddr>()
        .is_ok_and(|a| a.ip().is_loopback() && a.port() != 0)
}

fn log(event: &str, target: &str, damage: i32, bone: i32) {
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    println!("FIGHT {t} {event} - {target} {damage} {bone}");
}

#[derive(Default)]
struct Loss(u16);
impl Loss {
    fn drop_next(&mut self, percent: u8) -> bool {
        self.0 += u16::from(percent);
        if self.0 >= 100 {
            self.0 -= 100;
            true
        } else {
            false
        }
    }
}

fn place(mut p: PlayerState, echo: bool, hp: i16) -> PlayerState {
    let (s, c) = p.heading.to_radians().sin_cos();
    if echo {
        p.pos[0] += 2.0 * c;
        p.pos[1] += 2.0 * s;
        return p;
    }
    PlayerState {
        pos: [p.pos[0] - 1.2 * s, p.pos[1] + 1.2 * c, p.pos[2]],
        heading: (p.heading + 180.0).rem_euclid(360.0),
        health: hp,
        flags: if hp == 0 { flags::DEAD } else { 0 },
        model: 0x6a80_c4af_9838_0786,
        ..Default::default()
    }
}

enum Cue {
    State(PlayerState),
    Pose(u32, Vec<u8>),
    Swing(bool),
    Contact,
}

// Upper bound preserves insertion order for equal deadlines.
fn schedule(queue: &mut VecDeque<(u128, Cue)>, due: u128, cue: Cue) {
    let index = queue.partition_point(|(t, _)| *t <= due);
    queue.insert(index, (due, cue));
}

fn take_due(queue: &mut VecDeque<(u128, Cue)>, now: u128) -> Option<Cue> {
    if queue.front()?.0 > now {
        return None;
    }
    queue.pop_front().map(|(_, cue)| cue)
}

fn verified_key(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

fn health_loss(hp: i16, requested: i32) -> i16 {
    requested.clamp(0, i32::from(hp)) as i16
}

impl Options {
    pub(super) fn requested(&self) -> bool {
        self.isolated_fight
            || self.spar
            || self.echo_fight
            || self.lag.is_some()
            || self.loss.is_some()
    }

    pub(super) fn run(self, server: &str) {
        if !self.isolated_fight || self.spar == self.echo_fight || !local(server) {
            return eprintln!(
                "Need --isolated-fight, a literal loopback socket and exactly one fight mode"
            );
        }
        let expected = std::env::var("SIXM_FIGHT_PEER").unwrap_or_default();
        if !verified_key(&expected) {
            return eprintln!(
                "Pin the consenting local game's verified public key in SIXM_FIGHT_PEER"
            );
        }
        let Ok(identity) = Identity::generate() else {
            return eprintln!("identity unavailable");
        };
        let Ok(client) = Client::connect_bot(server, "sparring", identity) else {
            return eprintln!("join failed");
        };
        let start = Instant::now();
        let mut queue = VecDeque::new();
        let mut pair = None;
        let mut loss = Loss::default();
        let mut pose = None;
        let mut motion = None;
        let mut hp = 200i16;
        let mut revive = None;
        let mut seq = 0;
        let mut round = None;
        let mut next = 0;
        let mut armed = false;
        let mut last_pos = None;
        let delay =
            u128::from(self.lag.unwrap_or_default()) + if self.echo_fight { 150 } else { 0 };
        while start.elapsed().as_secs() < 90 {
            std::thread::sleep(Duration::from_millis(10));
            let now = start.elapsed().as_millis();
            let v = client.view();
            let Some(me) = v.id else {
                if pair.is_some() {
                    return;
                }
                continue;
            };
            let mut others = v.players.keys().copied().filter(|id| *id != me);
            let Some(peer) = others.next() else {
                if pair.is_some() {
                    return;
                }
                continue;
            };
            if others.next().is_some()
                || pair
                    .replace((me, peer))
                    .is_some_and(|old| old != (me, peer))
            {
                return;
            }
            if !v
                .players
                .get(&peer)
                .is_some_and(|info| info.key.eq_ignore_ascii_case(&expected))
            {
                return eprintln!("Unexpected peer; refusing fight");
            }
            let Some(&(p, at)) = v.states.get(&peer) else {
                if round.is_some() {
                    return;
                }
                continue;
            };
            if at.elapsed().as_millis() > 500 || p.flags & flags::IN_VEHICLE != 0 {
                return;
            }
            let elapsed = now - *round.get_or_insert(now);
            if revive.is_some_and(|due| now >= due) {
                revive = None;
                hp = 200;
                client.respawned();
                log("respawn", "bot", 0, -1);
            }
            for event in client.events() {
                match event {
                    Event::Melee { from, target } if from == peer => {
                        if target.is_some() && target != Some(me) {
                            return;
                        }
                        log(
                            "received",
                            if target.is_some() { "bot" } else { "none" },
                            0,
                            -1,
                        );
                        if self.echo_fight {
                            schedule(&mut queue, now + delay, Cue::Swing(target.is_some()))
                        }
                    }
                    Event::Impact { from, impact: i }
                        if from == peer
                            && i.target == EntityRef::Player(me)
                            && i.kind == ImpactKind::Melee =>
                    {
                        log("received", "bot", i.damage, i.bone);
                        if !self.spar || hp == 0 || i.damage <= 0 {
                            continue;
                        }
                        let lost = health_loss(hp, i.damage);
                        hp -= lost;
                        println!("HP requested={} lost={} remaining={}", i.damage, lost, hp);
                        log("applied", "bot", i.damage, i.bone);
                        if hp == 0 {
                            queue.clear();
                            armed = false;
                            revive = Some(now + 5000);
                            client.died(Some(peer), 0);
                            log("death", "bot", 0, -1);
                        } else {
                            log("stagger", "bot", 0, -1)
                        }
                    }
                    _ => {}
                }
            }
            if self.spar && elapsed >= 60000 {
                log("end", "-", i32::from(hp), i32::from(p.health));
                return;
            }
            if self.echo_fight && elapsed >= 60000 {
                return;
            }
            if elapsed < 58000 && motion != Some(at) {
                motion = Some(at);
                schedule(
                    &mut queue,
                    now + delay,
                    Cue::State(place(p, self.echo_fight, hp)),
                );
            }
            if self.echo_fight
                && let Some((n, data, stamp)) = v.poses.get(&peer)
                && pose != Some(*stamp)
            {
                pose = Some(*stamp);
                schedule(&mut queue, now + delay, Cue::Pose(*n, data.to_vec()));
            }
            // First 24 seconds: one miss, two contacts. Then defend only.
            if self.spar && next < 9 && elapsed >= 2000 + next * 2500 {
                if hp > 0 && p.health > 0 {
                    schedule(&mut queue, now + delay, Cue::Swing(next % 3 != 0))
                }
                next += 1;
            }
            if queue.len() > 512 {
                return;
            }
            while let Some(cue) = take_due(&mut queue, now) {
                if loss.drop_next(self.loss.unwrap_or_default()) {
                    log("drop", "none", 0, -1);
                    if matches!(cue, Cue::Contact) {
                        armed = false
                    }
                    continue;
                }
                match cue {
                    Cue::State(mut body) => {
                        seq += 1;
                        body.seq = seq;
                        body.time = now as u32;
                        last_pos = Some(body.pos);
                        client.send_state(body);
                    }
                    Cue::Pose(n, data) => client.send_pose(n, data),
                    Cue::Swing(hit) => {
                        log("throw", if hit { "game" } else { "none" }, 0, -1);
                        client.melee(hit.then_some(peer));
                        if self.spar && hit {
                            armed = true;
                            let due = now + super::SWING_LANDS.as_millis();
                            schedule(&mut queue, due, Cue::Contact);
                        }
                    }
                    Cue::Contact => {
                        if std::mem::take(&mut armed)
                            && p.health > 0
                            && hp > 0
                            && last_pos.is_some_and(|a| {
                                (a[0] - p.pos[0])
                                    .hypot(a[1] - p.pos[1])
                                    .hypot(a[2] - p.pos[2])
                                    <= 1.6
                            })
                        {
                            log("sent", "game", 20, -1);
                            client.impact(Impact::hit(peer, ImpactKind::Melee, 20, 0, p.pos));
                        }
                    }
                }
            }
        }
        eprintln!("fight timed out");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gate() {
        assert!(local("127.0.0.1:1234"));
        assert!(!local("localhost:1234"));
        assert!(!local("0.0.0.0:1234"));
    }
    #[test]
    fn positions() {
        let p = PlayerState::default();
        assert_eq!(place(p, true, 0).pos, [2., 0., 0.]);
        assert_eq!(place(p, false, 0).pos, [0., 1.2, 0.]);
        assert_eq!(place(p, false, 0).flags, flags::DEAD);
    }
    #[test]
    fn deterministic() {
        let mut loss = Loss::default();
        assert_eq!((0..100).filter(|_| loss.drop_next(23)).count(), 23);
    }

    #[test]
    fn movement_before_contact() {
        for lag in [0u128, 200, 1000] {
            let mut q = VecDeque::new();
            let mut loss = Loss::default();
            schedule(&mut q, lag, Cue::Swing(true));
            assert!(matches!(take_due(&mut q, lag), Some(Cue::Swing(true))));
            assert!(!loss.drop_next(25));
            schedule(&mut q, lag + 400, Cue::Contact);
            for step in [10, 20] {
                schedule(&mut q, lag + step, Cue::State(PlayerState::default()));
                assert!(take_due(&mut q, lag + step - 1).is_none());
                assert!(matches!(take_due(&mut q, lag + step), Some(Cue::State(_))));
                assert!(!loss.drop_next(25));
            }
            schedule(&mut q, lag + 400, Cue::Pose(1, vec![]));
            assert!(take_due(&mut q, lag + 399).is_none());
            assert!(matches!(take_due(&mut q, lag + 400), Some(Cue::Contact)));
            assert!(loss.drop_next(25));
            assert!(matches!(take_due(&mut q, lag + 400), Some(Cue::Pose(1, _))));
            assert!(q.is_empty());
        }
    }
    #[test]
    fn overkill_and_pin() {
        assert_eq!(health_loss(7, 20), 7);
        assert_eq!(health_loss(200, 20), 20);
        assert!(!verified_key(""));
        assert!(!verified_key("guest:1"));
        assert!(verified_key(&"ab".repeat(32)));
    }
}
