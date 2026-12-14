//! Local, opt-in-with-driving diagnostics. Never serialize a Profile, Id, Frame,
//! driver label or skipped reason. Only the writer owns a file.
use super::{
    title_policy::{Channels, Zone},
    *,
};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering::SeqCst},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
};

static DIR: OnceLock<PathBuf> = OnceLock::new();
#[cfg(all(windows, feature = "wheelcar-probe"))]
pub(super) fn probe_dir() -> Option<PathBuf> {
    Some(DIR.get()?.join("wheel-test"))
}
pub(super) fn directory(dir: &Path) {
    DIR.get_or_init(|| dir.to_owned());
}
pub(super) fn path(dir: &Path) -> PathBuf {
    dir.join("wheel-test").join("wheel-test.txt")
}

/// About 20 minutes of driving; the file before it is kept too.
const CAP: u64 = 8 * 1024 * 1024;
const DEVICES: usize = 64;

struct Part {
    path: PathBuf,
    file: Option<BufWriter<File>>,
    size: u64,
    rolls: u64,
    headers: BTreeMap<(&'static str, usize), String>,
    seen: BTreeMap<usize, [u64; 8]>,
}
impl Part {
    fn open(path: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(path.parent().unwrap())?;
        let f = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = f.metadata()?.len();
        Ok(Self {
            path,
            file: Some(BufWriter::new(f)),
            size,
            rolls: 0,
            headers: BTreeMap::new(),
            seen: BTreeMap::new(),
        })
    }
    fn append(&mut self, s: &str) -> io::Result<()> {
        self.file.as_mut().unwrap().write_all(s.as_bytes())?;
        self.size += s.len() as u64;
        Ok(())
    }
    fn write(&mut self, e: Event, lost: u64) -> io::Result<()> {
        let Event {
            at,
            kind,
            id,
            body,
            button,
        } = e;
        let line = format!("{at} {kind} {body}\n");
        if self.size + line.len() as u64 > CAP {
            self.file.take().unwrap().flush()?;
            fs::rename(&self.path, self.path.with_file_name("wheel-test-old.txt"))?;
            self.file = Some(BufWriter::new(File::create(&self.path)?));
            self.size = 0;
            self.rolls += 1;
            if let Some(start) = self.headers.get(&("start", 0)).cloned() {
                self.append(&start)?;
            }
            self.append(&format!(
                "{at} start continuation={} dropped={lost}\n",
                self.rolls
            ))?;
            let mut replay = String::new();
            for ((k, _), s) in &self.headers {
                if *k != "start" {
                    replay.push_str(s);
                }
            }
            for (n, mask) in &self.seen {
                let numbers: Vec<_> = (0usize..512)
                    .filter(|&i| mask[i / 64] & (1u64 << (i % 64)) != 0)
                    .map(|i| (i + 1).to_string())
                    .collect();
                replay.push_str(&format!(
                    "{at} button device={n} seen={}\n",
                    numbers.join(",")
                ));
            }
            self.append(&replay)?;
        }
        self.append(&line)?;
        if let Some(i) = button {
            self.seen.entry(id).or_default()[i / 64] |= 1 << (i % 64);
        }
        if !matches!(kind, "row" | "button" | "end") {
            self.headers.insert((kind, id), line);
        }
        Ok(())
    }
}
struct Event {
    at: u64,
    kind: &'static str,
    id: usize,
    body: String,
    button: Option<usize>,
}
#[derive(Clone)]
struct SendLog {
    tx: SyncSender<Event>,
    lost: Arc<AtomicU64>,
    start: Instant,
}
impl SendLog {
    fn push(
        &self,
        at: Instant,
        kind: &'static str,
        id: usize,
        body: String,
        button: Option<usize>,
    ) -> bool {
        let at = at.saturating_duration_since(self.start).as_millis() as u64;
        if self
            .tx
            .try_send(Event {
                at,
                kind,
                id,
                body,
                button,
            })
            .is_err()
        {
            self.lost.fetch_add(1, SeqCst);
            false
        } else {
            true
        }
    }
    fn line(&self, k: &'static str, n: usize, s: String) {
        self.push(Instant::now(), k, n, s, None);
    }
}
struct Stream {
    rx: Receiver<Event>,
    lost: Arc<AtomicU64>,
    start: Instant,
}
impl Stream {
    fn run(self, path: &Path) -> io::Result<()> {
        let mut part = Part::open(path.to_owned())?;
        let mut last = Instant::now();
        loop {
            match self.rx.recv_timeout(Duration::from_millis(250)) {
                Ok(e) => part.write(e, self.lost.load(SeqCst))?,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let lost = self.lost.load(SeqCst);
                    part.write(
                        Event {
                            at: self.start.elapsed().as_millis() as u64,
                            kind: "end",
                            id: 0,
                            body: format!("dropped={lost}"),
                            button: None,
                        },
                        lost,
                    )?;
                    return part.file.as_mut().unwrap().flush();
                }
            }
            if last.elapsed() >= Duration::from_secs(1) {
                part.file.as_mut().unwrap().flush()?;
                last = Instant::now();
            }
        }
    }
}
pub(super) struct Writer(SyncSender<Stream>, JoinHandle<()>);
impl Writer {
    fn spawn(path: PathBuf) -> Option<Self> {
        let (tx, rx) = mpsc::sync_channel::<Stream>(8);
        let h = thread::Builder::new()
            .name("wheel-log".into())
            .spawn(move || {
                for s in rx {
                    let _ = s.run(&path);
                }
            })
            .ok()?;
        Some(Self(tx, h))
    }
    pub(super) fn join(self) {
        drop(self.0);
        let _ = self.1.join();
    }
    fn begin(&self) -> Option<SendLog> {
        let (tx, rx) = mpsc::sync_channel(512);
        let lost = Arc::new(AtomicU64::new(0));
        let start = Instant::now();
        self.0
            .try_send(Stream {
                rx,
                lost: lost.clone(),
                start,
            })
            .ok()?;
        Some(SendLog { tx, lost, start })
    }
}

// No driver identities cross the channel. Assign numbers to configured sources
// first; keep a bounded in-reader map across reorder and reconnection.
pub(super) struct Edges {
    out: SendLog,
    ids: Vec<Id>,
    live: BTreeMap<usize, (u64, Vec<bool>)>,
    skipped: usize,
    last: u64,
}
impl Edges {
    pub(super) fn timing(&mut self, t: polling::Timing) {
        let at = self.out.start.elapsed().as_millis() as u64;
        if self.last == 0 || at >= self.last + 1000 {
            self.out.line(
                "reader",
                0,
                format!(
                    "polls={} missed={} max_cost_us={} dropped={}",
                    t.polls,
                    t.missed,
                    t.max_cost.as_micros(),
                    self.out.lost.load(SeqCst)
                ),
            );
            self.last = at.max(1);
        }
    }
    fn number(&mut self, id: &Id) -> Option<usize> {
        if let Some(i) = self.ids.iter().position(|v| v == id) {
            return Some(i + 1);
        }
        if self.ids.len() >= DEVICES {
            self.out.lost.fetch_add(1, SeqCst);
            return None;
        }
        self.ids.push(id.clone());
        Some(self.ids.len())
    }
    pub(super) fn observe(
        &mut self,
        frame: Option<&Frame>,
        mut facts: impl FnMut(&Id) -> Option<direct::Facts>,
    ) {
        let mut present = [false; DEVICES + 1];
        if let Some(f) = frame {
            if self.skipped != f.skipped.len() {
                self.skipped = f.skipped.len();
                self.out
                    .line("device", 0, format!("skipped={}", self.skipped));
            }
            for d in &f.devices {
                let Some(n) = self.number(&d.id) else {
                    continue;
                };
                present[n] = true;
                if !self.live.get(&n).is_some_and(|x| x.0 == d.epoch) {
                    let mut body = format!(
                        "device={n} event=open epoch={} vid={} pid={} axes={} buttons={} hats={}",
                        d.epoch,
                        d.id.vendor,
                        d.id.product,
                        d.slots.len() + d.omitted.len(),
                        d.id.buttons,
                        d.id.hats
                    );
                    let slots = d
                        .slots
                        .iter()
                        .map(|i| (i + 1).to_string())
                        .collect::<Vec<_>>()
                        .join(",");
                    body += &format!(" usable_slots={slots}");
                    if let Some(c) = facts(&d.id) {
                        body += &format!(
                            " caps_hr={:#x} flags={:#x} ff={} type={:#x} period_us={} min_us={} driver={} firmware={} center_hr={:#x} center={}",
                            c.caps_hr,
                            c.flags,
                            c.flags & 0x100 != 0,
                            c.kind,
                            c.period,
                            c.resolution,
                            c.driver,
                            c.firmware,
                            c.center_hr,
                            c.center
                        );
                        let count = d.slots.len() + d.omitted.len();
                        for j in 0..count.min(64) {
                            let offset = count + d.id.buttons + d.id.hats + j * 2;
                            if let Some(r) = d.id.layout.get(offset..offset + 2) {
                                body += &format!(
                                    " axis{}={}:{}:act{}:hr{:#x}",
                                    j + 1,
                                    r[0] as i32,
                                    r[1] as i32,
                                    c.actuator[j],
                                    c.object_hr[j]
                                );
                            }
                        }
                    }
                    self.out.push(f.at, "device", n, body, None);
                    self.out
                        .push(f.at, "reader", n, format!("device={n} event=present"), None);
                    self.live.insert(n, (d.epoch, vec![]));
                }
                let prev = &mut self.live.get_mut(&n).unwrap().1;
                for (i, &down) in d.buttons.iter().enumerate() {
                    let state = match prev.get(i) {
                        None if down => "held",
                        Some(false) if down => "press",
                        Some(true) if !down => "release",
                        _ => continue,
                    };
                    let hat = if i >= d.id.buttons {
                        let h = i - d.id.buttons;
                        format!(" hat={} dir={}", h / 8 + 1, h % 8 + 1)
                    } else {
                        String::new()
                    };
                    self.out.push(
                        f.at,
                        "button",
                        n,
                        format!("device={n} number={} state={state}{hat}", i + 1),
                        Some(i),
                    );
                }
                prev.clone_from(&d.buttons);
            }
        }
        let out = &self.out;
        self.live.retain(|&n, _| {
            if !present[n] {
                out.line("reader", n, format!("device={n} event=absent"));
            }
            present[n]
        });
    }
}

fn error(s: &str) -> &str {
    match s {
        "the code is not as expected"
        | "no memory"
        | "Windows does not take the hook's frame"
        | "another build of the game" => s,
        _ => match s
            .strip_prefix("cannot verify the hook (")
            .and_then(|r| r.strip_suffix(')'))
        {
            Some(
                "the guard is already in"
                | "the code is not as expected; no guard"
                | "no memory for the guard"
                | "could not flush the stub; no guard"
                | "could not protect the stub; no guard"
                | "the guard is in"
                | "thread snapshot failed"
                | "thread enumeration failed"
                | "peer thread could not be opened"
                | "peer thread could not be stopped"
                | "peer context could not be read"
                | "peer is inside the patch site; restart to retry"
                | "code changed during installation"
                | "code protection could not be changed"
                | "guard installed but code protection/cache restoration failed",
            ) => s,
            _ => "unknown error redacted",
        },
    }
}

// Single attempt on both sides. The stamp guards the entire tuple, including
// the session. Never expose a stale tuple as a fresh read.
static ACTIVE: AtomicU64 = AtomicU64::new(0);
static NEXT: AtomicU64 = AtomicU64::new(1);
static SEQ: AtomicU64 = AtomicU64::new(0);
static DATA: [AtomicU64; 26] = [const { AtomicU64::new(0) }; 26];
static LOST: AtomicU64 = AtomicU64::new(0);
pub(super) fn token() -> u64 {
    ACTIVE.load(SeqCst)
}
pub(super) fn observe(
    token: u64,
    now: u64,
    before: Channels,
    after: Channels,
    z: [Zone; 3],
    age: Option<u64>,
    multiple: bool,
    again: bool,
) {
    if token == 0 || token != ACTIVE.load(SeqCst) {
        return;
    }
    let seq = SEQ.load(SeqCst);
    if seq & 1 != 0 || SEQ.compare_exchange(seq, seq + 1, SeqCst, SeqCst).is_err() {
        LOST.fetch_add(1, SeqCst);
        return;
    }
    if token == ACTIVE.load(SeqCst) {
        let count = if DATA[0].load(SeqCst) == token {
            DATA[1].load(SeqCst)
        } else {
            0
        };
        let mut v = [0; 26];
        v[..6].copy_from_slice(&[
            token,
            count + 1,
            now,
            age.unwrap_or(u64::MAX),
            multiple as u64,
            again as u64,
        ]);
        for (dst, c) in v[6..14].chunks_exact_mut(4).zip([before, after]) {
            dst.copy_from_slice(&[
                c.buttons as u64,
                c.lx.to_bits() as u64,
                c.lt.to_bits() as u64,
                c.rt.to_bits() as u64,
            ]);
        }
        for (dst, zone) in v[14..].chunks_exact_mut(4).zip(z) {
            for (d, t) in dst.chunks_exact_mut(2).zip([zone.0, zone.1]) {
                d[0] = t.configured.map_or(u64::MAX, |x| x.to_bits() as u64);
                d[1] = t.fallback.map_or(u64::MAX, |x| x.to_bits() as u64);
            }
        }
        for (a, x) in DATA.iter().zip(v) {
            a.store(x, SeqCst);
        }
    }
    SEQ.store(seq + 2, SeqCst);
}

#[derive(Default)]
struct Cadence {
    last: Option<(Instant, bool)>,
    tick: Option<Instant>,
    longest: u128,
    frames: u32,
}
impl Cadence {
    fn due(&mut self, now: Instant, car: bool, active: bool) -> bool {
        if !car {
            *self = Self::default();
            return false;
        }
        if let Some(t) = self.tick.replace(now) {
            self.longest = self.longest.max(now.duration_since(t).as_micros());
            self.frames += 1;
        }
        self.last.is_none_or(|(t, a)| {
            a != active
                || now.duration_since(t) >= Duration::from_millis(if active { 50 } else { 1000 })
        })
    }
}
pub(super) struct Log {
    out: SendLog,
    token: u64,
    lost: u64,
    reads: u64,
    status: &'static str,
    cadence: Cadence,
    heading: Option<(Instant, larp_mod_api::Guid, f32)>,
    zones: String,
    origin: u64,
    motor: [u32; 4],
    push: i32,
}
impl Drop for Log {
    fn drop(&mut self) {
        let _ = ACTIVE.compare_exchange(self.token, 0, SeqCst, SeqCst);
    }
}
pub(super) fn begin(w: &mut Option<Writer>, p: &Profile, origin: u64) -> Option<(Log, Edges)> {
    if !p.drive || !p.record {
        return None;
    }
    if w.is_none() {
        *w = Writer::spawn(path(DIR.get()?));
    }
    let out = w.as_ref()?.begin()?;
    Some(session(out, p, origin))
}
fn session(out: SendLog, p: &Profile, origin: u64) -> (Log, Edges) {
    out.line(
        "start",
        0,
        format!(
            "build={} larp=unknown min_mod_abi={} pad=buttons,lx,lt,rt",
            crate::update::BUILD,
            larp_mod_api::VERSION
        ),
    );
    let mut edges = Edges {
        out: out.clone(),
        ids: vec![],
        live: BTreeMap::new(),
        skipped: 0,
        last: 0,
    };
    for (i, b) in p.bindings[..3].iter().enumerate() {
        let role = ACTIONS[i];
        let Some(b) = b else {
            out.line("setup", i, format!("role={role} missing=true"));
            continue;
        };
        let n = edges.number(&b.id).unwrap();
        let c = &b.curve;
        let val = |x: Option<f32>| x.map_or_else(|| "na".into(), |v| v.to_string());
        out.line("setup",i,format!("role={role} device={n} usable_axis={} rest={} left={} full={} dead={} exponent={} rotation={} used={}",b.index.saturating_add(1),val(c.rest),val(c.left),val(c.full),c.dead,c.exponent,c.rotation,c.used));
    }
    let token = NEXT.fetch_add(1, SeqCst);
    let log = Log {
        out,
        token,
        lost: LOST.load(SeqCst),
        reads: 0,
        status: "",
        cadence: Default::default(),
        heading: None,
        zones: String::new(),
        origin,
        motor: [0; 4],
        push: 0,
    };
    (log, edges)
}
impl Log {
    pub(super) fn activate(&self) {
        ACTIVE.store(self.token, SeqCst);
    }
    pub(super) fn hook(&self, why: Result<&'static str, &str>) {
        let result = match why {
            Ok(v) => v,
            Err(e) => error(e),
        };
        self.out.line("hook", 0, format!("result={result:?}"));
    }
    pub(super) fn status(&mut self, s: &'static str) {
        if self.status != s {
            self.out.line("status", 0, format!("text={s:?}"));
            self.status = s;
        }
    }
    /// Force feedback: each change of its mode or of how far the motor came.
    pub(super) fn force(&mut self, (now, sent): ([u32; 4], i32)) {
        self.push = sent;
        if self.motor == now {
            return;
        }
        let mode = match now[0] {
            0 => "off",
            1 => "waiting",
            2 => "running",
            3 => "failed",
            4 => "spring",
            _ => "restore",
        };
        let body = format!(
            "mode={mode} step={} flags={:#x} error={:#x}",
            now[1], now[2], now[3]
        );
        if self.out.push(Instant::now(), "force", 0, body, None) {
            self.motor = now;
        }
    }
    fn sample(&mut self) -> (u64, String) {
        let s = SEQ.load(SeqCst);
        let v = DATA.each_ref().map(|a| a.load(SeqCst));
        if s & 1 != 0 || SEQ.load(SeqCst) != s {
            return (self.reads, "reads=busy".into());
        }
        if v[0] != self.token || v[1] == self.reads {
            return (self.reads, "reads=0".into());
        }
        let value = |x: u64| {
            if x == u64::MAX {
                "na".into()
            } else {
                f32::from_bits(x as u32).to_string()
            }
        };
        let zones = v[14..]
            .iter()
            .map(|&x| value(x))
            .collect::<Vec<_>>()
            .join(",");
        if self.zones != zones
            && self.out.push(
                Instant::now(),
                "zones",
                0,
                format!("lx_lt_rt_low_high_config_fallback={zones}"),
                None,
            )
        {
            self.zones = zones;
        }
        let pad = |i: usize| {
            format!(
                "{:#x},{},{},{}",
                v[i],
                value(v[i + 1]),
                value(v[i + 2]),
                value(v[i + 3])
            )
        };
        let age = if v[3] == u64::MAX {
            "na".into()
        } else {
            v[3].to_string()
        };
        (
            v[1],
            format!(
                "reads={} hook_ms={} copy_age_bound_ms={age} multiple={} repeat={} before={} after={}",
                v[1] - self.reads,
                v[2].saturating_sub(self.origin),
                v[4],
                v[5],
                pad(6),
                pad(10)
            ),
        )
    }
    pub(super) fn tick(
        &mut self,
        m: &larp_mod_api::Mod,
        car: Option<(larp_mod_api::Guid, u64)>,
        active: bool,
        now: Instant,
    ) {
        use larp_mod_api::{Args, natives as n};
        if self
            .heading
            .is_some_and(|(_, id, _)| car.is_none_or(|(c, _)| id != c))
        {
            self.heading = None;
            self.cadence = Cadence::default();
        }
        if !self.cadence.due(now, car.is_some(), active) {
            return;
        }
        let Some((id, model)) = car else { return };
        let get = |native| {
            m.call(native, &Args::new().guid(id))
                .map(|r| r.float())
                .filter(|v| v.is_finite())
        };
        let speed = get(n::GET_ENTITY_SPEED);
        let heading = get(n::GET_ENTITY_HEADING).map(|v| v.to_degrees().rem_euclid(360.));
        let yaw = heading.and_then(|h| {
            let (t, _, old) = self.heading?;
            let dt = now.duration_since(t).as_secs_f32();
            (dt > 0.).then(|| ((h - old + 180.).rem_euclid(360.) - 180.) / dt)
        });
        let (reads, hook) = self.sample();
        let c = &mut self.cadence;
        let fps = c.last.map_or(0., |(t, _)| {
            c.frames as f32 / now.duration_since(t).as_secs_f32().max(0.000001)
        });
        let f = |v: Option<f32>| v.map_or_else(|| "na".into(), |v| format!("{v:.4}"));
        if self.out.push(now,"row",0,format!("active={active} model={model:#x} speed={} deg={} deg_s={} fps={fps:.1} max_frame_us={} force={} {hook} hook_lost={} dropped={}",f(speed),f(heading),f(yaw),c.longest,self.push,LOST.load(SeqCst)-self.lost,self.out.lost.load(SeqCst)),None){
 self.heading=heading.map(|h|(now,id,h));self.reads=reads;
 c.last=Some((now,active));c.longest=0;c.frames=0;
 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cadence() {
        let mut c = Cadence::default();
        let t = Instant::now();
        for i in 0..2000 {
            let now = t + Duration::from_millis(i);
            assert!(!c.due(now, false, true));
        }
        for (active, period) in [(true, 50), (false, 1000)] {
            c = Cadence::default();
            for i in 0..2000 {
                let now = t + Duration::from_millis(i);
                let due = c.due(now, true, active);
                assert_eq!(due, i % period == 0);
                if due {
                    c.last = Some((now, active));
                }
            }
        }
    }
    #[test]
    fn overflow() {
        let (tx, _rx) = mpsc::sync_channel(1);
        let o = SendLog {
            tx,
            start: Instant::now(),
            lost: Arc::new(AtomicU64::new(0)),
        };
        for _ in 0..3 {
            o.line("row", 0, String::new());
        }
        assert_eq!(o.lost.load(SeqCst), 2);
    }
    #[test]
    fn rotation() {
        let tmp = tempfile::tempdir().unwrap();
        let path = path(tmp.path());
        let mut p = Part::open(path.clone()).unwrap();
        let event = |kind, body: &str| Event {
            kind,
            at: 0,
            id: 0,
            body: body.into(),
            button: None,
        };
        p.write(event("setup", "role=Gas"), 0).unwrap();
        p.write(
            Event {
                button: Some(2),
                ..event("button", "number=3")
            },
            0,
        )
        .unwrap();
        p.file.as_mut().unwrap().flush().unwrap();
        // The log itself may only add to the file, so grow it from outside.
        let grow = OpenOptions::new().write(true).open(&path).unwrap();
        grow.set_len(CAP).unwrap();
        drop(grow);
        p.size = CAP;
        p.write(event("row", "reads=0"), 1).unwrap();
        drop(p);
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("role=Gas") && text.contains("seen=3") && text.contains("continuation=1")
        );
        assert_eq!(
            fs::metadata(path.with_file_name("wheel-test-old.txt"))
                .unwrap()
                .len(),
            CAP
        );
    }
    #[test]
    fn privacy_and_join() {
        let tmp = tempfile::tempdir().unwrap();
        let path = path(tmp.path());
        let writer = Writer::spawn(path.clone()).unwrap();
        let mut f = setup::simulated();
        let mut p = Profile::default();
        assert!(p.record);
        let mut old = serde_json::to_value(&p).unwrap();
        old.as_object_mut().unwrap().remove("record");
        assert!(serde_json::from_value::<Profile>(old).unwrap().record);
        let id = "7ea25da7-abc0-4502-bd8c-0f9aa33b32e8";
        let private = r"C:\invented\secret";
        f.devices[0].name = "MysteryName".into();
        f.devices[0].id.local = format!("di:{id}");
        f.skipped.push(private.into());
        p.keys[0] = Some(987654321);
        p.bindings[0] = Some(Binding {
            id: f.devices[0].id.clone(),
            index: 0,
            button: false,
            curve: Curve::default(),
        });
        f.devices[1].id.hats = 1;
        f.devices[1].buttons.resize(10, false);
        let (mut log, mut edges) = session(writer.begin().unwrap(), &p, 0);
        log.hook(Err(private));
        log.status("Waiting.");
        for down in [false, true, false, true] {
            f.devices[1].buttons[2] = down;
            edges.observe(Some(&f), |_| None);
        }
        f.devices[1].epoch += 1;
        f.devices[1].buttons[2] = false;
        edges.observe(Some(&f), |_| None);
        edges.timing(Default::default());
        let threshold = title_policy::Threshold {
            configured: Some(0.1),
            fallback: None,
        };
        let pad = Channels {
            buttons: 0,
            lx: 0.,
            lt: 0.,
            rt: 0.,
        };
        log.activate();
        observe(
            log.token,
            17,
            pad,
            Channels { lx: 0.75, ..pad },
            [Zone(threshold, threshold); 3],
            Some(5),
            false,
            false,
        );
        let (reads, body) = log.sample();
        assert_eq!(reads, 1);
        assert!(body.contains("after=0x0,0.75,0,0"));
        log.out.line("row", 0, body);
        drop(edges);
        drop(log);
        writer.join();
        let s = fs::read_to_string(path).unwrap();
        for hidden in [
            id,
            "MysteryName",
            "invented",
            "secret",
            "local",
            "987654321",
            "Demo",
            "di:",
        ] {
            assert!(!s.contains(hidden));
        }
        assert_eq!(s.matches("state=press hat=1 dir=1").count(), 2);
        assert_eq!(s.matches("state=release").count(), 1);
        assert!(s.lines().last().unwrap().ends_with("end dropped=0"));
    }
}
