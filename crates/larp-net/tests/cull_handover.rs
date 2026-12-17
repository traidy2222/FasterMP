//! An NPC its owner's game culled goes on in another game that sees it, and
//! never straight back to one that culled it.
use larp_net::{Client, Identity, ObjectKind, PlayerState, server};
use std::{thread, time::{Duration, Instant}};

fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !ok() {
        assert!(Instant::now() < end, "never: {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_culled_npc_goes_to_the_game_that_fills_its_spot_and_not_back() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let host = rt
        .block_on(server::start(server::ServerOptions { bind: ([127, 0, 0, 1], 0).into(), max_players: 8, ..Default::default() }, |_| {}))
        .unwrap();
    let join = |name: &str| {
        let c = Client::connect(&host.addr.to_string(), name, Identity::generate().unwrap()).unwrap();
        until("in", || c.view().id.is_some());
        c
    };
    // Joined in this order, so their ids go up: a, b, c.
    let (a, b, c) = (join("a"), join("b"), join("c"));
    let ids = [a.view().id.unwrap(), b.view().id.unwrap(), c.view().id.unwrap()];
    assert!(ids[0] < ids[1] && ids[1] < ids[2]);
    // The NPC is at x 40: b 10 m off, c 80 m off (both fill it; b's id is lower).
    let at = |c: &Client, x: f32, seq: u32| c.send_state(PlayerState { seq, pos: [x, 0.0, 0.0], health: 100, ..Default::default() });
    for seq in 1..=3 {
        at(&a, 0.0, seq);
        at(&b, 50.0, seq);
        at(&c, 120.0, seq);
        thread::sleep(Duration::from_millis(100));
    }
    until("everyone sees everyone", || [&a, &b, &c].iter().all(|v| v.view().states.len() >= 2));
    a.share(ObjectKind::Ped, 0x1234, [40.0, 0.0, 0.0], 0.0, 1);
    let mut object = 0;
    until("the NPC is shared", || {
        let v = c.view();
        v.objects.values().find(|o| o.kind == ObjectKind::Ped && o.owner == ids[0]).map(|o| object = o.id).is_some()
    });
    let owner = |c: &Client| c.view().objects.get(&object).map(|o| o.owner);

    // a's game culled it: b keeps it.
    a.culled_object(object);
    until("b has it", || owner(&c) == Some(ids[1]));
    // b's culled it too: not back to a (culled it within 30 s), so c.
    b.culled_object(object);
    until("c has it", || owner(&a) == Some(ids[2]));
    // c's as well: nobody is left who hasn't culled it, so it goes.
    c.culled_object(object);
    until("it is gone", || owner(&a).is_none() && owner(&b).is_none());
}

#[test]
fn an_heir_leaving_does_not_give_it_back_to_the_game_that_culled_it() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let host = rt
        .block_on(server::start(server::ServerOptions { bind: ([127, 0, 0, 1], 0).into(), max_players: 8, ..Default::default() }, |_| {}))
        .unwrap();
    let join = |name: &str| {
        let c = Client::connect(&host.addr.to_string(), name, Identity::generate().unwrap()).unwrap();
        until("in", || c.view().id.is_some());
        c
    };
    let (a, b, c) = (join("a"), join("b"), join("c"));
    let ids = [a.view().id.unwrap(), b.view().id.unwrap(), c.view().id.unwrap()];
    let at = |c: &Client, x: f32, seq: u32| c.send_state(PlayerState { seq, pos: [x, 0.0, 0.0], health: 100, ..Default::default() });
    for seq in 1..=3 {
        at(&a, 0.0, seq);
        at(&b, 50.0, seq);
        at(&c, 120.0, seq);
        thread::sleep(Duration::from_millis(100));
    }
    until("everyone sees everyone", || [&a, &b, &c].iter().all(|v| v.view().states.len() >= 2));
    a.share(ObjectKind::Ped, 0x1234, [40.0, 0.0, 0.0], 0.0, 1);
    let mut object = 0;
    until("the NPC is shared", || {
        let v = c.view();
        v.objects.values().find(|o| o.kind == ObjectKind::Ped && o.owner == ids[0]).map(|o| object = o.id).is_some()
    });
    let owner = |c: &Client| c.view().objects.get(&object).map(|o| o.owner);
    a.culled_object(object);
    until("b has it", || owner(&c) == Some(ids[1]));
    // b leaves: a is nearest (40 m against 80 m), but culled it: c keeps it.
    b.close();
    until("c has it", || owner(&a) == Some(ids[2]));
}
