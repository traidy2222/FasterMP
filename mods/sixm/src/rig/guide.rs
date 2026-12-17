//! Single-axis walkthrough. Draft changes stay separate until the last step.
//! Record native integers for diagnostics, never local identifiers or key choices.
use super::*;
use sixm_egui::egui::{self, Ui};

#[derive(Clone, Debug)]
struct Travel {
    low: i32,
    high: i32,
    rest: i32,
}
pub(super) struct Guide {
    base: Frame,
    draft: Profile,
    step: usize,
    measured: Vec<Vec<Travel>>,
    saved: bool,
    /// The farthest the control of this step went: taken when it comes back,
    /// so nothing has to be held while clicking.
    /// The farthest a control went this step, and the epoch of its device's
    /// connection the rest sample is of: a reconnect starts it again.
    peak: Option<(Binding, f32, u64)>,
    /// Since when the wheel has rested in the centre.
    still: Option<Instant>,
}

const PROMPTS: [&str; 6] = [
    "Turn the wheel all the way left, then all the way right.",
    "Now all the way right.",
    "Centre the wheel and let go. Feet off the pedals.",
    "Press the gas all the way down, then let go.",
    "Press the brake as hard as you brake when driving, then let go.",
    "Press the clutch all the way down and let go, or skip it.",
];
const TOGETHER: &str = "Two controls moved together. Choose one below.";
/// How far a control must go before its peak counts, and how far it must come
/// back from it: a part of its travel.
const REACH_WHEEL: f32 = 0.25;
const REACH_PEDAL: f32 = 0.3;
const BACK: f32 = 0.1;
/// How long the wheel rests in the centre before the next step.
const CENTRED: Duration = Duration::from_millis(600);

impl Guide {
    pub(super) fn start(base: &Frame, profile: &Profile) -> Self {
        let measured = base
            .devices
            .iter()
            .map(|d| {
                d.counts
                    .iter()
                    .map(|&v| Travel {
                        low: v,
                        high: v,
                        rest: v,
                    })
                    .collect()
            })
            .collect();
        Self {
            base: base.clone(),
            draft: profile.clone(),
            measured,
            step: 0,
            saved: false,
            peak: None,
            still: None,
        }
    }

    pub(super) fn matches(&self, f: &Frame) -> bool {
        if f.generation != self.base.generation {
            return false;
        }
        // Only an accepted step owns a device. Other controllers can sleep,
        // disappear or reconnect without losing the wheel or pedal measurements.
        (0..4).all(|a| {
            let used = if a == 0 {
                self.step > 0
            } else {
                self.step > a + 2
            };
            if !used {
                return true;
            }
            let Some(binding) = &self.draft.bindings[a] else {
                return true;
            };
            self.base
                .device(&binding.id)
                .zip(f.device(&binding.id))
                .is_some_and(|(old, new)| old.epoch == new.epoch)
        })
    }
    fn observe(&mut self, f: &Frame) {
        // Newly available devices get their own rest sample. Keep this bounded
        // by this frame's device count, even after many unrelated hotplugs.
        let mut devices = Vec::new();
        let mut travel = Vec::new();
        for d in &f.devices {
            if let Some(n) = self
                .base
                .devices
                .iter()
                .position(|old| old.id == d.id && old.epoch == d.epoch)
            {
                devices.push(self.base.devices[n].clone());
                travel.push(self.measured[n].clone());
            } else {
                devices.push(d.clone());
                travel.push(
                    d.counts
                        .iter()
                        .map(|&v| Travel {
                            low: v,
                            high: v,
                            rest: v,
                        })
                        .collect(),
                );
            }
        }
        self.base.devices = devices;
        self.measured = travel;
        for (n, d) in self.base.devices.iter().enumerate() {
            if let Some(current) = f.device(&d.id) {
                for (summary, &raw) in self.measured[n].iter_mut().zip(&current.counts) {
                    summary.low = summary.low.min(raw);
                    summary.high = summary.high.max(raw);
                }
            }
        }
    }

    pub(super) fn axes(&self, d: &Device) -> Vec<serde_json::Value> {
        let Some(n) = self
            .base
            .devices
            .iter()
            .position(|previous| previous.id == d.id && previous.epoch == d.epoch)
        else {
            return vec![];
        };
        self.measured[n].iter().enumerate().map(|(i,v)|{
            let mut steps=vec![];
            for a in 0..4{
                if (a==0 && self.step>0 || a>0 && self.step>a+2) &&
                    self.draft.bindings[a].as_ref().is_some_and(|b|b.id==d.id && b.index==i && !b.button){
                    if a==0{steps.extend_from_slice(&["Left","Right","Centre"][..self.step.min(3)]);}
                    else{steps.push(ACTIONS[a]);}
                }
            }
            serde_json::json!({"axis":d.slots[i]+1,"lowest":v.low,"highest":v.high,"rest":v.rest,"steps":steps})
        }).collect()
    }

    fn choices(&self, f: &Frame) -> Vec<(Binding, f32)> {
        let mut choices = Vec::new();
        for d in &f.devices {
            if !f.unique(d) {
                continue;
            }
            let Some(before) = self.base.device(&d.id) else {
                continue;
            };
            if before.epoch != d.epoch {
                continue;
            }
            for (i, (x, r)) in d.axes.iter().zip(&before.axes).enumerate() {
                // Compare fractions of driver travel before dead zone or curve.
                let moved = (*x - *r).abs();
                if moved < 0.12 {
                    continue;
                }
                let b = Binding {
                    id: d.id.clone(),
                    index: i,
                    button: false,
                    curve: Curve::default(),
                };
                if let Ok(b) = self.calibrated(f, b) {
                    choices.push((b, moved));
                }
            }
        }
        choices.sort_by(|a, b| b.1.total_cmp(&a.1));
        choices
    }
    fn candidate(&self, f: &Frame) -> Result<Binding, &'static str> {
        if matches!(self.step, 1 | 2) {
            let b = self.draft.bindings[0]
                .clone()
                .ok_or("Start with the wheel.")?;
            return self.calibrated(f, b);
        }
        let choices = self.choices(f);
        let Some((b, best)) = choices.first() else {
            return Err("Move one control and hold it.");
        };
        if choices
            .get(1)
            .is_some_and(|(_, second)| *best - *second < 0.1 || *best < 1.2 * (*second))
        {
            return Err(TOGETHER);
        }
        Ok(b.clone())
    }
    fn calibrated(&self, f: &Frame, b: Binding) -> Result<Binding, &'static str> {
        let x = b
            .raw(f)
            .ok_or("Reconnect the controller and start again.")?;
        self.at(b, x)
    }
    /// The binding for this step with the control at `x`.
    fn at(&self, mut b: Binding, x: f32) -> Result<Binding, &'static str> {
        let rest = b
            .raw(&self.base)
            .ok_or("Start again with the controls at rest.")?;
        match self.step {
            0 => {
                b.curve.left = Some(x);
                b.curve.rest = Some(rest);
            }
            1 => {
                if (x - rest) * (b.curve.left.unwrap_or(rest) - rest) >= 0.
                    || (x - rest).abs() < 0.12
                {
                    return Err("Turn to the other end.");
                }
                b.curve.full = Some(x);
            }
            2 => {
                if (x - rest).abs() > 0.045 {
                    return Err("Return the wheel to the centre.");
                }
                b.curve.rest = Some(x);
            }
            3..=5 => {
                let action = self.step - 2;
                for n in 0..action {
                    if let Some(prev) = &self.draft.bindings[n]
                        && prev.id == b.id
                        && prev.index == b.index
                    {
                        let split = n == 1
                            && action == 2
                            && (prev.curve.full.unwrap_or(rest) - rest) * (x - rest) < 0.;
                        if !split {
                            return Err("That control is already in use. Release it first.");
                        }
                    }
                }
                b.curve.rest = Some(rest);
                b.curve.full = Some(x);
            }
            _ => return Err("Setup finished."),
        }
        Ok(b)
    }

    fn next(&mut self, b: Binding) {
        self.draft.bindings[self.step.saturating_sub(2)] = Some(b);
        self.step += 1;
        self.peak = None;
        self.still = None;
    }

    /// The step done by itself: a control that went far enough and is coming
    /// back is taken at the farthest point it reached; the centre once the
    /// wheel has rested there a moment.
    fn auto(&mut self, f: &Frame, now: Instant, result: &Result<Binding, &'static str>) -> Option<Binding> {
        if self.step == 2 {
            let Ok(b) = result else {
                self.still = None;
                return None;
            };
            let since = *self.still.get_or_insert(now);
            return (now.saturating_duration_since(since) >= CENTRED).then(|| b.clone());
        }
        if self.step > 5 {
            return None;
        }
        // Two controls moving together: nothing is taken by itself, not even
        // a peak from a clear frame before. The player chooses below.
        if matches!(result, Err(e) if *e == TOGETHER) {
            self.peak = None;
            return None;
        }
        let epoch = |b: &Binding| self.base.device(&b.id).map(|d| d.epoch);
        // A peak measured against a connection since replaced: gone.
        if self.peak.as_ref().is_some_and(|(p, _, e)| epoch(p) != Some(*e)) {
            self.peak = None;
        }
        if let Ok(b) = result
            && let Some(x) = b.raw(f)
            && let Some(rest) = b.raw(&self.base)
            && let Some(e) = epoch(b)
        {
            let further = match &self.peak {
                Some((p, px, _)) if p.id == b.id && p.index == b.index => (x - rest).abs() > (*px - rest).abs(),
                _ => true,
            };
            if further {
                self.peak = Some((b.clone(), x, e));
            }
        }
        let (b, px, _) = self.peak.clone()?;
        let x = b.raw(f)?;
        let rest = b.raw(&self.base)?;
        let reach = (px - rest).abs();
        let need = if self.step <= 1 { REACH_WHEEL } else { REACH_PEDAL };
        if reach < need || (px - x).abs() < BACK || (x - rest).abs() >= reach {
            return None;
        }
        self.at(b, px).ok()
    }

    pub(super) fn show(&mut self, ui: &mut Ui, f: &Frame, demo: bool) -> Option<Profile> {
        if self.saved {
            ui.label("Setup complete. Check the bars under More.");
            return None;
        }
        self.observe(f);
        if self.step == 6 {
            let c = &mut self.draft.bindings[0].as_mut()?.curve;
            if c.rotation == 0 {
                // The most common; the player changes it if theirs differs.
                c.rotation = 900;
            }
            ui.label("Release the pedals. Check the total rotation shown in your wheel software.");
            ui.horizontal(|ui| {
                ui.label("Wheel degrees");
                ui.add(egui::DragValue::new(&mut c.rotation).range(0..=2520));
            });
            let released = self.draft.bindings[..4].iter().flatten().all(|b| {
                b.raw(f)
                    .zip(b.curve.rest)
                    .is_some_and(|(x, r)| (x - r).abs() <= 0.045)
            });
            if ui
                .add_enabled(
                    released && c_rotation(&self.draft) >= 90,
                    egui::Button::new(if demo {
                        "Finish practice"
                    } else {
                        "Finish and save"
                    }),
                )
                .clicked()
            {
                let c = &mut self.draft.bindings[0].as_mut()?.curve;
                c.used = c.rotation;
                self.saved = true;
                return Some(self.draft.clone());
            }
            return None;
        }
        ui.heading(format!("{} / 6   {}", self.step + 1, PROMPTS[self.step]));
        let result = self.candidate(f);
        if let Some(b) = self.auto(f, Instant::now(), &result) {
            self.next(b);
            return None;
        }
        let x = result
            .as_ref()
            .ok()
            .and_then(|b| b.raw(f))
            .or_else(|| {
                if self.step == 1 || self.step == 2 {
                    self.draft.bindings[0].as_ref()?.raw(f)
                } else {
                    None
                }
            })
            .unwrap_or(0.);
        ui.add_sized(
            [ui.available_width(), 30.],
            egui::ProgressBar::new(x).text(format!("{:.1}%", x * 100.)),
        );
        match result {
            Ok(b) => {
                if ui.button("Next (or just let go)").clicked() {
                    self.next(b);
                }
            }
            Err(e) => {
                ui.label(e);
                if !matches!(self.step, 1 | 2) {
                    let choices = self.choices(f);
                    if choices.len() > 1 {
                        for (b, moved) in choices {
                            let Some(d) = f.device(&b.id) else {
                                continue;
                            };
                            ui.add(egui::ProgressBar::new(moved).text(format!(
                                "{} / Axis {}   {:.0}% moved",
                                d.name,
                                d.slots[b.index] + 1,
                                100. * moved
                            )));
                            if ui
                                .push_id((&d.id.local, b.index), |ui| {
                                    ui.button(format!(
                                        "Use axis {} on {}",
                                        d.slots[b.index] + 1,
                                        d.name
                                    ))
                                    .clicked()
                                })
                                .inner
                            {
                                self.next(b);
                                break;
                            }
                        }
                    }
                }
            }
        }
        if self.step == 5 && ui.button("No clutch").clicked() {
            self.draft.bindings[3] = None;
            self.step = 6;
        }
        None
    }
}
fn c_rotation(p: &Profile) -> u16 {
    p.bindings[0].as_ref().map_or(0, |b| b.curve.rotation)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn guided_inverted_and_shared_pedals_do_not_take_the_wheel() {
        let mut f = setup::simulated();
        let mut g = Guide::start(&f, &Profile::default());
        for x in [0., 1., 0.5] {
            f.devices[0].axes[0] = x;
            f.devices[0].counts[0] = (x * 100.) as i32;
            g.observe(&f);
            let b = g.candidate(&f).unwrap();
            g.next(b);
        }
        f.devices[1].axes[2] = 0.;
        let gas = g.candidate(&f).unwrap();
        g.next(gas);
        assert!(g.candidate(&f).is_err());
        f.devices[1].axes[2] = 1.;
        let brake = g.candidate(&f).unwrap();
        g.next(brake);
        assert_eq!(
            g.draft.bindings[1].as_ref().unwrap().curve.map(0., false),
            Some(1.)
        );
        assert_eq!(
            g.draft.bindings[2].as_ref().unwrap().curve.map(0., false),
            Some(0.)
        );
        let rows = g.axes(&f.devices[0]);
        assert_eq!(rows[0]["lowest"], 0);
        assert_eq!(rows[0]["highest"], 100);
        assert_eq!(rows[0]["rest"], 50);
        assert_eq!(rows[0]["steps"].as_array().unwrap().len(), 3);
        f.devices[1].epoch += 1;
        assert!(!g.matches(&f));
    }
}

#[cfg(test)]
mod motion_tests {
    use super::*;
    /// Turn left, right, centre, press each pedal and let go: no Next, nothing held.
    #[test]
    fn every_step_finishes_from_the_motion_alone() {
        let mut f = setup::simulated();
        let mut g = Guide::start(&f, &Profile::default());
        let t0 = Instant::now();
        let mut clock = 0u64;
        let mut feed = |g: &mut Guide, f: &mut Frame, device: usize, axis: usize, xs: &[f32]| {
            for &x in xs {
                f.devices[device].axes[axis] = x;
                f.devices[device].counts[axis] = (x * 100.) as i32;
                g.observe(f);
                clock += 100;
                let r = g.candidate(f);
                if let Some(b) = g.auto(f, t0 + Duration::from_millis(clock), &r) {
                    g.next(b);
                }
            }
        };
        feed(&mut g, &mut f, 0, 0, &[0.4, 0.3, 0.1, 0.0]);
        assert_eq!(g.step, 0, "held at the end: not yet");
        feed(&mut g, &mut f, 0, 0, &[0.2]);
        assert_eq!(g.step, 1);
        feed(&mut g, &mut f, 0, 0, &[0.5, 0.7, 0.9, 1.0, 0.8]);
        assert_eq!(g.step, 2);
        feed(&mut g, &mut f, 0, 0, &[0.5, 0.5, 0.5]);
        assert_eq!(g.step, 2, "not centred long enough");
        feed(&mut g, &mut f, 0, 0, &[0.5, 0.5, 0.5, 0.5]);
        assert_eq!(g.step, 3);
        // Gas (rests at 1, goes to 0), then the brake (rests at 0).
        feed(&mut g, &mut f, 1, 0, &[0.8, 0.4, 0.0, 0.5, 1.0]);
        assert_eq!(g.step, 4);
        // A light touch of the brake isn't taken.
        feed(&mut g, &mut f, 1, 1, &[0.1, 0.2, 0.0]);
        assert_eq!(g.step, 4);
        feed(&mut g, &mut f, 1, 1, &[0.4, 0.9, 1.0, 0.3, 0.0]);
        assert_eq!(g.step, 5);
        let curve = |a: usize| g.draft.bindings[a].as_ref().unwrap().curve.clone();
        assert_eq!((curve(0).left, curve(0).full, curve(0).rest), (Some(0.0), Some(1.0), Some(0.5)));
        assert_eq!((curve(1).rest, curve(1).full), (Some(1.0), Some(0.0)));
        assert_eq!((curve(2).rest, curve(2).full), (Some(0.0), Some(1.0)));
    }

    fn step(g: &mut Guide, f: &Frame, ms: u64) {
        g.observe(f);
        let r = g.candidate(f);
        if let Some(b) = g.auto(f, Instant::now() + Duration::from_millis(ms), &r) {
            g.next(b);
        }
    }
    /// At the gas step, past the wheel's three.
    fn at_pedals() -> (Frame, Guide) {
        let f = setup::simulated();
        let mut g = Guide::start(&f, &Profile::default());
        let wheel = |x: f32| {
            let mut f = f.clone();
            f.devices[0].axes[0] = x;
            f.devices[0].counts[0] = (x * 100.) as i32;
            f
        };
        let left = g.candidate(&wheel(0.)).unwrap();
        g.next(left);
        let right = g.candidate(&wheel(1.)).unwrap();
        g.next(right);
        let centre = g.candidate(&f).unwrap();
        g.next(centre);
        assert_eq!(g.step, 3);
        (f, g)
    }
    #[test]
    fn a_peak_is_not_taken_while_two_controls_move_together() {
        let (mut f, mut g) = at_pedals();
        // The gas alone, far: a clear peak.
        f.devices[1].axes[0] = 0.2;
        f.devices[1].counts[0] = 20;
        step(&mut g, &f, 0);
        assert!(g.peak.is_some());
        // Then the brake too, as far, while the gas comes back.
        f.devices[1].axes[0] = 0.4;
        f.devices[1].counts[0] = 40;
        f.devices[1].axes[1] = 0.6;
        f.devices[1].counts[1] = 60;
        step(&mut g, &f, 100);
        assert_eq!(g.step, 3, "nothing taken from a frame with two moving");
        assert!(g.peak.is_none());
    }
    #[test]
    fn a_reconnected_pedal_starts_its_peak_again() {
        let (mut f, mut g) = at_pedals();
        f.devices[1].axes[0] = 0.2;
        f.devices[1].counts[0] = 20;
        step(&mut g, &f, 0);
        assert!(g.peak.is_some());
        // The pedals reconnect, with the gas still down: that's their rest now.
        f.devices[1].epoch += 1;
        step(&mut g, &f, 100);
        assert!(g.peak.is_none(), "the old peak is of the old connection");
        // Let go a little: not a press from the new rest.
        f.devices[1].axes[0] = 0.35;
        f.devices[1].counts[0] = 35;
        step(&mut g, &f, 200);
        assert_eq!(g.step, 3);
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;
    #[test]
    fn unrelated_controller_and_tied_pedals_do_not_restart_setup() {
        let mut f = setup::simulated();
        let mut g = Guide::start(&f, &Profile::default());
        f.devices[0].axes[0] = 0.;
        let b = g.candidate(&f).unwrap();
        g.next(b);
        let pedal = f.devices.pop().unwrap();
        assert!(g.matches(&f));
        g.observe(&f);
        f.devices.push(pedal);
        assert!(g.matches(&f));
        g.observe(&f);
        for x in [1., 0.5] {
            f.devices[0].axes[0] = x;
            let b = g.candidate(&f).unwrap();
            g.next(b);
        }
        f.devices[1].axes[0] = 0.;
        f.devices[1].axes[1] = 0.45;
        assert_eq!(g.candidate(&f).unwrap().index, 0);
        f.devices[1].axes[1] = 0.98;
        assert!(g.candidate(&f).is_err());
        let options = g.choices(&f);
        assert_eq!(options.len(), 2);
        g.next(options[1].0.clone());
        assert_eq!(g.draft.bindings[1].as_ref().unwrap().index, 1);
        f.devices[1].epoch += 1;
        assert!(!g.matches(&f));
    }
}
