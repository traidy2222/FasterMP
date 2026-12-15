use super::*;
use crate::server::{Server, ServerOptions, start};
use crate::{Client, Identity};

fn serve(rt: &tokio::runtime::Runtime, introduce: bool, router: bool) -> Server {
    let options = ServerOptions {
        bind: "127.0.0.1:0".parse().unwrap(),
        max_players: 8,
        introduce: introduce.then(Introducer::for_tests),
        behind_router: router,
        ..Default::default()
    };
    rt.block_on(start(options, |l| eprintln!("server: {l}"))).unwrap()
}

fn until(what: impl Fn() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < end {
        if what() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn join(ways: &Ways, addr: &str, pin: Option<&str>) -> Client {
    Client::connect_ways(addr, "me", Identity::generate().unwrap(), pin, ways.clone()).unwrap()
}

#[test]
fn codes_are_read_as_people_type_them() {
    let fp = "0123456789abcdef".repeat(4);
    let c = code(&fp);
    assert_eq!(c, "sixm-04hm-asw9-nf6y");
    assert_eq!(read_code(" SIXM 04HM asw9-NF6Y ").as_deref(), Some(c.as_str()));
    assert_eq!(read_code("sixm-o4hm-asw9-nf6y").as_deref(), Some(c.as_str()));
    assert!(means(&c, &fp) && means(&fp.to_uppercase(), &fp) && !means(&c, &"ab".repeat(32)));
    for not in ["sixm.example.com", "sixm-04hm", "127.0.0.1", "sixm-04hm-asw9-nf6y1", "sixm-04hm-asw9-nf6u", ""] {
        assert!(read_code(not).is_none(), "{not}");
    }
}

/// The host and the player each behind a router that lets in only whom its own
/// side wrote to: no way in, until they are introduced.
#[test]
fn two_behind_routers_meet() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let introducer = serve(&rt, true, false);
    let host = serve(&rt, false, true);
    let stun = || vec![crate::socket::stun_server(0), crate::socket::stun_server(0)];
    let ways = Ways::test(stun(), &introducer.addr.to_string(), &introducer.fingerprint);
    let addr = host.addr.to_string();

    // Not signed in: no one gets in, and it is said why.
    let lost = join(&ways, &addr, Some(&host.fingerprint));
    assert!(until(|| lost.view().status.starts_with("not connected")));
    assert!(lost.view().status.contains("didn't answer"), "{}", lost.view().status);

    let _rt = rt.enter();
    let signed = host.host().sign_in(ways.clone(), None);
    assert!(until(|| signed.standing() == Standing::Open));
    for (to, pin) in [(addr.as_str(), Some(host.fingerprint.as_str())), (&code(&host.fingerprint), None)] {
        let began = Instant::now();
        let c = join(&ways, to, pin);
        assert!(until(|| c.joined()), "{to}: {}", c.view().status);
        assert!(began.elapsed() < Duration::from_secs(4), "{:?}", began.elapsed());
        assert!(c.events().iter().any(|e| matches!(e, crate::Event::Led)));
    }
    // The introducer had none of them as players.
    assert!(introducer.players().is_empty());

    // Gone: its code leads nowhere.
    drop(signed);
    assert!(until(|| introducer.introducing() == Some(0)));
    let c = join(&ways, &code(&host.fingerprint), None);
    assert!(until(|| c.view().status.contains("isn't running")), "{}", c.view().status);
}

#[test]
fn a_strict_router_is_known_as_such() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let introducer = serve(&rt, true, false);
    let host = serve(&rt, false, true);
    let ways = Ways::test(vec![crate::socket::stun_server(0), crate::socket::stun_server(1)], &introducer.addr.to_string(), &introducer.fingerprint);
    let _rt = rt.enter();
    let signed = host.host().sign_in(ways.clone(), None);
    assert!(until(|| signed.standing() == Standing::Strict));
    drop(signed);
    // Its router opened a port: the rest doesn't matter.
    let signed = host.host().sign_in(ways, Some(4000));
    assert!(until(|| signed.standing() == Standing::Open));
    drop(signed);
    let none = Ways::test(vec!["127.0.0.1:9".into()], "127.0.0.1:9", &"00".repeat(32));
    let signed = host.host().sign_in(none, None);
    assert!(until(|| signed.standing() == Standing::Down));
}

/// Only the certificate's holder signs in as that server.
#[test]
fn no_one_signs_in_as_another_server() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let introducer = serve(&rt, true, false);
    let (host, thief) = (serve(&rt, false, false), serve(&rt, false, false));
    let ways = Ways::test(vec![crate::socket::stun_server(0)], &introducer.addr.to_string(), &introducer.fingerprint);
    let _rt = rt.enter();
    let mut fake = thief.host();
    fake.cert = host.host().cert;
    let signed = fake.sign_in(ways, None);
    assert!(until(|| signed.standing() == Standing::Down));
    assert_eq!(introducer.introducing(), Some(0));
}

/// Servers that don't introduce refuse to, and introducing costs a host no
/// more than its share.
#[test]
fn only_introducers_introduce_and_not_without_end() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let plain = serve(&rt, false, false);
    let ways = Ways::test(vec![crate::socket::stun_server(0)], &plain.addr.to_string(), &plain.fingerprint);
    assert!(rt.block_on(ways.introducer()).is_err());

    let i = Introducer::for_tests();
    let (tell, mut told) = mpsc::channel(64);
    let fp = "ab".repeat(32);
    i.known().0.insert(fp.clone(), Known { at: "1.2.3.4:5".parse().unwrap(), tell, sign_in: 1, visits: (MOST_VISITS, Instant::now()), address: "1.2.3.4".parse().unwrap() });
    let taken = (0..100).filter(|_| matches!(i.visit(&fp, "5.6.7.8:9".parse().unwrap()), Say::Found { .. })).count();
    assert!((40..45).contains(&taken), "{taken}");
    assert!(matches!(told.try_recv(), Ok(Say::Visit { .. })));

    let public = |a: &str| is_public(a.parse().unwrap());
    assert!(public("8.8.8.8:1") && !public("192.168.1.1:53") && !public("127.0.0.1:1") && !public("100.80.0.1:1") && !public("239.1.1.1:1") && !public("8.8.8.8:0") && !public("[::1]:1"));
}

/// One address brings so many hosts, not all of them. One IPv6 network is one address.
#[test]
fn one_address_signs_in_so_many_hosts() {
    let i = Introducer::for_tests();
    let there: IpAddr = "192.0.2.1".parse().unwrap();
    let mut last = String::new();
    for n in 0..HOSTS_PER_ADDRESS {
        last = format!("{n:064x}");
        let (tell, _held) = mpsc::channel(1);
        i.known().0.insert(last.clone(), Known { at: "192.0.2.1:5".parse().unwrap(), tell, sign_in: 1, visits: (MOST_VISITS, Instant::now()), address: there });
    }
    let fresh = "ff".repeat(32);
    assert!(room(&i.known().0, &last, there).is_ok(), "one already in is not one more");
    assert!(matches!(room(&i.known().0, &fresh, there), Err(Error::Refused(_))), "one more from there");
    assert!(room(&i.known().0, &fresh, "192.0.2.2".parse().unwrap()).is_ok(), "from another address");
    // One IPv6 network is one address; an IPv4 address written as IPv6 is that address.
    assert_eq!(one_address("2001:db8:1:2::1".parse().unwrap()), one_address("2001:db8:1:2:ffff:ffff:ffff:ffff".parse().unwrap()));
    assert_ne!(one_address("2001:db8:1:2::1".parse().unwrap()), one_address("2001:db8:1:3::1".parse().unwrap()));
    assert_eq!(one_address("::ffff:192.0.2.1".parse().unwrap()), there);
}

/// What this home's router does, and whether the real introducer can be had:
/// `cargo test -p larp-net this_homes_way_out -- --ignored --nocapture`. Shows
/// no address.
#[test]
#[ignore = "asks real servers"]
fn this_homes_way_out() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let s = Shared::new(std::net::UdpSocket::bind("0.0.0.0:0").unwrap(), false).unwrap();
        let _endpoint = s.endpoint(None).unwrap();
        let ways = Ways::usual();
        let seen = s.outside(&ways.stun).await;
        println!("way out: {} answered, all real {}, one port for everyone {}", seen.len(), seen.iter().all(|a| is_public(*a)), seen.windows(2).all(|w| w[0] == w[1]));
        println!("way out: the introducer: {}", match ways.introducer().await { Ok(_) => "there".to_owned(), Err(e) => e.to_string() });
    });
}
