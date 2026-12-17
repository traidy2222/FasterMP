#![cfg_attr(not(windows), allow(dead_code))]
//! Wheel and joystick inputs for FasterMP's own actions (the Keybinds in F8
//! settings): a button, a hat direction, or a stick or axis pushed one way,
//! on a device known by its vendor and product. Read here at the setup pace
//! only while some action has one, or while the settings wait for a press.

/// One input of one device, as an action is bound to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Wheel {
    pub vendor: u16,
    pub product: u16,
    pub input: Input,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Input {
    /// From 0, as DirectInput counts them.
    Button(u16),
    /// A hat and one of its four directions: 1 up, 3 right, 5 down, 7 left.
    Hat(u8, u8),
    /// An axis and the way it is pushed: true towards its high end.
    Axis(u8, bool),
}

const BUTTONS: u16 = 128;
const HATS: u8 = 4;
const AXES: u8 = 32;
/// An axis counts as pushed past this far towards the end it was pushed to.
const PUSHED: f32 = 0.75;
/// How far an axis has to move from where it was to be heard as a press.
const MOVED: f32 = 0.35;

impl Wheel {
    /// As saved: `3670:0500:b12`, `3670:0500:h0u`, `3670:0500:a3+`.
    pub(crate) fn text(&self) -> String {
        let input = match self.input {
            Input::Button(n) => format!("b{n}"),
            Input::Hat(h, d) => format!("h{h}{}", ['u', 'r', 'd', 'l'][usize::from(d / 2)]),
            Input::Axis(n, high) => format!("a{n}{}", if high { '+' } else { '-' }),
        };
        format!("{:04x}:{:04x}:{input}", self.vendor, self.product)
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split(':');
        let vendor = u16::from_str_radix(parts.next()?, 16).ok()?;
        let product = u16::from_str_radix(parts.next()?, 16).ok()?;
        let input = parts.next()?;
        if parts.next().is_some() || !input.is_ascii() || input.len() < 2 {
            return None;
        }
        let (kind, rest) = input.split_at(1);
        let input = match kind {
            "b" => Input::Button(rest.parse().ok().filter(|&n| n < BUTTONS)?),
            "h" => {
                let (hat, way) = rest.split_at(rest.len() - 1);
                let way = match way {
                    "u" => 1,
                    "r" => 3,
                    "d" => 5,
                    "l" => 7,
                    _ => return None,
                };
                Input::Hat(hat.parse().ok().filter(|&h| h < HATS)?, way)
            }
            "a" => {
                let (axis, way) = rest.split_at(rest.len() - 1);
                let high = match way {
                    "+" => true,
                    "-" => false,
                    _ => return None,
                };
                Input::Axis(axis.parse().ok().filter(|&a| a < AXES)?, high)
            }
            _ => return None,
        };
        Some(Self { vendor, product, input })
    }

    /// As the settings show it.
    pub(crate) fn label(&self) -> String {
        match self.input {
            Input::Button(n) => format!("Button {}", n + 1),
            Input::Hat(h, d) => {
                let way = ["up", "right", "down", "left"][usize::from(d / 2)];
                if h == 0 { format!("Hat {way}") } else { format!("Hat {} {way}", h + 1) }
            }
            Input::Axis(n, high) => format!("Axis {} {}", n + 1, if high { '+' } else { '-' }),
        }
    }
}

/// One device as last read: `pressed` is its buttons, then eight per hat,
/// clockwise from up (`polling::hat`); axes from 0 to 1.
#[derive(Clone, Debug, Default, PartialEq)]
struct Snap {
    vendor: u16,
    product: u16,
    buttons: usize,
    pressed: Vec<bool>,
    axes: Vec<f32>,
}

impl Snap {
    fn is(&self, w: &Wheel) -> bool {
        self.vendor == w.vendor && self.product == w.product
    }

    fn holds(&self, input: Input) -> bool {
        match input {
            Input::Button(n) => usize::from(n) < self.buttons && self.pressed.get(usize::from(n)) == Some(&true),
            // A diagonal counts for both of its directions.
            Input::Hat(h, d) => [d + 7, d, d + 1].iter().any(|&way| {
                let way = usize::from((way - 1) % 8);
                self.pressed.get(self.buttons + usize::from(h) * 8 + way) == Some(&true)
            }),
            Input::Axis(n, high) => self.axes.get(usize::from(n)).is_some_and(|&v| {
                if high { v >= PUSHED } else { v <= 1. - PUSHED }
            }),
        }
    }

    /// The first input pressed in `self` that was not in `before`, the same
    /// device read earlier. A hat only in one of its four main directions.
    fn heard(&self, before: &Snap) -> Option<Input> {
        let was = |i: usize| before.pressed.get(i) == Some(&true);
        for (i, &down) in self.pressed.iter().enumerate() {
            if !down || was(i) {
                continue;
            }
            if i < self.buttons {
                return u16::try_from(i).ok().filter(|&n| n < BUTTONS).map(Input::Button);
            }
            let (hat, way) = ((i - self.buttons) / 8, (i - self.buttons) % 8 + 1);
            if way % 2 == 1 && hat < usize::from(HATS) {
                return Some(Input::Hat(hat as u8, way as u8));
            }
        }
        for (n, (&v, &v0)) in self.axes.iter().zip(&before.axes).enumerate().take(usize::from(AXES)) {
            let input = Input::Axis(n as u8, v > v0);
            if (v - v0).abs() >= MOVED && self.holds(input) {
                return Some(input);
            }
        }
        None
    }
}

#[cfg(windows)]
mod live {
    use super::super::{Frame, polling, reader};
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// Waits this long before trying the devices again after none could be read.
    const RETRY: Duration = Duration::from_secs(5);
    /// A press is waited for this long.
    const WAIT: Duration = Duration::from_secs(10);
    /// With nothing to read by then, there is no wheel or joystick.
    const NONE: Duration = Duration::from_secs(5);

    #[derive(Default)]
    struct State {
        reader: Option<reader::Reader>,
        retry: Option<Instant>,
        now: Vec<Snap>,
        before: Vec<Snap>,
        listen: Option<Listen>,
    }
    struct Listen {
        since: Instant,
        base: Option<Vec<Snap>>,
        heard: Option<Result<Wheel, String>>,
    }
    static STATE: Mutex<Option<State>> = Mutex::new(None);

    fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
        let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
        f(s.get_or_insert_with(State::default))
    }

    fn snaps(f: &Frame) -> Vec<Snap> {
        let mut out: Vec<Snap> = Vec::new();
        for d in &f.devices {
            // Two of one model: the first one found.
            if out.iter().any(|s| s.vendor == d.id.vendor && s.product == d.id.product) {
                continue;
            }
            out.push(Snap {
                vendor: d.id.vendor,
                product: d.id.product,
                buttons: d.id.buttons,
                pressed: d.buttons.clone(),
                axes: d.axes.clone(),
            });
        }
        out
    }

    /// Once a frame. `wanted`: some action has a wheel input.
    pub(crate) fn tick(wanted: bool) {
        let mut held = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let s = held.get_or_insert_with(State::default);
        let at = Instant::now();
        if !wanted && s.listen.is_none() {
            s.reader = None;
            s.retry = None;
            s.now.clear();
            s.before.clear();
            return;
        }
        if s.reader.as_ref().is_some_and(|r| r.finished()) {
            s.reader = None;
            s.retry = Some(at + RETRY);
        }
        if s.reader.is_none() && s.retry.is_none_or(|t| at >= t) {
            s.reader = reader::Reader::start(polling::Pace::Setup);
            s.retry = s.reader.is_none().then(|| at + RETRY);
        }
        let read = match s.reader.as_mut().map(|r| r.latest()) {
            Some(reader::Reading::Fresh(f, _)) => Some(snaps(&f)),
            Some(reader::Reading::Busy) => Some(s.now.clone()),
            _ => None,
        };
        match read {
            // After a gap (out of focus, no reader) nothing held counts as
            // just pressed.
            Some(now) if s.now.is_empty() => {
                s.before = now.clone();
                s.now = now;
            }
            Some(now) => s.before = std::mem::replace(&mut s.now, now),
            None => {
                s.now.clear();
                s.before.clear();
            }
        }
        let Some(l) = s.listen.as_mut() else { return };
        let waited = at.duration_since(l.since);
        if l.heard.is_some() {
            // Nobody asked what was heard (the settings closed): the wheel
            // works for its actions again.
            if waited >= WAIT + RETRY {
                s.listen = None;
            }
            return;
        }
        if l.base.is_none() && !s.now.is_empty() {
            l.base = Some(s.now.clone());
        }
        if let Some(base) = &l.base {
            for snap in &s.now {
                let Some(before) = base.iter().find(|b| b.vendor == snap.vendor && b.product == snap.product)
                else {
                    continue;
                };
                if let Some(input) = snap.heard(before) {
                    l.heard = Some(Ok(Wheel { vendor: snap.vendor, product: snap.product, input }));
                    return;
                }
            }
        }
        if l.base.is_none() && waited >= NONE {
            l.heard = Some(Err("No wheel or joystick found. Plug it in, then try again.".into()));
        } else if waited >= WAIT {
            l.heard = Some(Err("Nothing was pressed on the wheel or joystick.".into()));
        }
    }

    pub(crate) fn held(w: &Wheel) -> bool {
        with(|s| s.listen.is_none() && s.now.iter().any(|d| d.is(w) && d.holds(w.input)))
    }

    /// Pressed since the frame before.
    pub(crate) fn pressed(w: &Wheel) -> bool {
        with(|s| {
            s.listen.is_none()
                && s.now.iter().any(|d| d.is(w) && d.holds(w.input))
                && !s.before.iter().any(|d| d.is(w) && d.holds(w.input))
        })
    }

    /// Waits for the next press on any wheel or joystick ([`heard`]).
    pub(crate) fn listen() {
        with(|s| s.listen = Some(Listen { since: Instant::now(), base: None, heard: None }));
    }

    pub(crate) fn listening() -> bool {
        with(|s| s.listen.is_some())
    }

    pub(crate) fn stop_listening() {
        with(|s| s.listen = None);
    }

    /// What was pressed, or why nothing was, once the wait is over; it ends then.
    pub(crate) fn heard() -> Option<Result<Wheel, String>> {
        with(|s| {
            let heard = s.listen.as_mut()?.heard.take()?;
            s.listen = None;
            Some(heard)
        })
    }

    pub(crate) fn unload() {
        let reader = with(|s| {
            s.listen = None;
            s.reader.take()
        });
        if let Some(r) = reader {
            r.join();
        }
    }
}
#[cfg(windows)]
pub(crate) use live::*;

#[cfg(not(windows))]
mod live {
    use super::Wheel;
    pub(crate) fn tick(_: bool) {}
    pub(crate) fn held(_: &Wheel) -> bool {
        false
    }
    pub(crate) fn pressed(_: &Wheel) -> bool {
        false
    }
    pub(crate) fn listen() {}
    pub(crate) fn listening() -> bool {
        false
    }
    pub(crate) fn stop_listening() {}
    pub(crate) fn heard() -> Option<Result<Wheel, String>> {
        Some(Err("Wheels and joysticks need Windows.".into()))
    }
}
#[cfg(not(windows))]
pub(crate) use live::*;

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(pressed: &[bool], axes: &[f32]) -> Snap {
        Snap { vendor: 0x3670, product: 0x0500, buttons: 4, pressed: pressed.to_vec(), axes: axes.to_vec() }
    }
    fn hat(way: usize) -> Vec<bool> {
        let mut p = vec![false; 4 + 8];
        if way > 0 {
            p[4 + way - 1] = true;
        }
        p
    }

    #[test]
    fn saved_text_reads_back() {
        for input in [Input::Button(0), Input::Button(127), Input::Hat(0, 1), Input::Hat(3, 7), Input::Axis(0, true), Input::Axis(31, false)] {
            let w = Wheel { vendor: 0x3670, product: 0x0500, input };
            assert_eq!(Wheel::parse(&w.text()), Some(w), "{}", w.text());
        }
        assert_eq!(Wheel { vendor: 0x3670, product: 0x500, input: Input::Hat(0, 5) }.text(), "3670:0500:h0d");
        for bad in ["", "3670:0500", "3670:0500:b128", "3670:0500:h4u", "3670:0500:h0x", "3670:0500:a32+", "3670:0500:a1", "zz:0500:b1", "3670:0500:b1:x", "3670:0500:é1"] {
            assert_eq!(Wheel::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn labels_count_from_one() {
        let w = |input| Wheel { vendor: 1, product: 2, input }.label();
        assert_eq!(w(Input::Button(11)), "Button 12");
        assert_eq!(w(Input::Hat(0, 3)), "Hat right");
        assert_eq!(w(Input::Hat(1, 7)), "Hat 2 left");
        assert_eq!(w(Input::Axis(2, false)), "Axis 3 -");
    }

    #[test]
    fn a_new_button_is_heard_but_one_already_held_is_not() {
        let before = snap(&[true, false, false, false], &[0.5]);
        assert_eq!(snap(&[true, false, false, false], &[0.5]).heard(&before), None);
        assert_eq!(snap(&[true, false, true, false], &[0.5]).heard(&before), Some(Input::Button(2)));
    }

    #[test]
    fn a_hat_is_heard_in_its_main_directions_and_held_on_diagonals() {
        let rest = snap(&hat(0), &[]);
        assert_eq!(snap(&hat(3), &[]).heard(&rest), Some(Input::Hat(0, 3)));
        // A diagonal first: wait for a main direction.
        assert_eq!(snap(&hat(2), &[]).heard(&rest), None);
        let up = Input::Hat(0, 1);
        for (way, held) in [(8, true), (1, true), (2, true), (3, false), (7, false), (0, false)] {
            assert_eq!(snap(&hat(way), &[]).holds(up), held, "{way}");
        }
        assert!(snap(&hat(8), &[]).holds(Input::Hat(0, 7)));
    }

    #[test]
    fn an_axis_is_heard_when_pushed_far_from_where_it_was() {
        let centred = snap(&[false; 4], &[0.5, 0.0]);
        // A stick pushed up, a pedal pressed.
        assert_eq!(snap(&[false; 4], &[0.5, 0.9]).heard(&centred), Some(Input::Axis(1, true)));
        assert_eq!(snap(&[false; 4], &[0.02, 0.0]).heard(&centred), Some(Input::Axis(0, false)));
        // Small moves of the wheel or a pedal resting: nothing.
        assert_eq!(snap(&[false; 4], &[0.7, 0.3]).heard(&centred), None);
        let pushed = snap(&[false; 4], &[0.8, 0.2]);
        assert!(pushed.holds(Input::Axis(0, true)));
        assert!(pushed.holds(Input::Axis(1, false)));
        assert!(!pushed.holds(Input::Axis(1, true)));
        assert!(!pushed.holds(Input::Axis(5, true)));
    }

    #[test]
    fn nothing_out_of_range_is_held() {
        let s = snap(&[true; 4], &[]);
        assert!(!s.holds(Input::Button(4)));
        assert!(!s.holds(Input::Hat(1, 1)));
    }
}
