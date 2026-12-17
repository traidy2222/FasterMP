//! Preview and saved driving preference. No device or file waits while editing.
use super::*;
use sixm_egui::egui::{self, Ui};
use std::{fs, path::Path, thread::JoinHandle};

const CONFIG: &str = "wheel-local-v1.json";
const REPORT: &str = "wheel-report.json";
type Reply = Result<(&'static str, Option<Profile>), &'static str>;

#[derive(Default)]
pub(crate) struct Setup {
    #[cfg(windows)]
    worker: Option<reader::Reader>,
    #[cfg(windows)]
    retired: Vec<reader::Reader>,
    files: Vec<JoinHandle<()>>,
    io: Option<std::sync::mpsc::Receiver<Reply>>,
    opened: bool,
    guide: Option<guide::Guide>,
    active: bool,
    demo: Option<(Frame, Profile)>,
    profile: Profile,
    #[cfg(windows)]
    pending_drive: bool,
    action: usize,
    preview: Preview,
    capture: Option<Frame>,
    note: String,
}

impl Setup {
    pub(crate) fn load_settings(dir: &Path) -> Self {
        #[cfg(windows)]
        test_log::directory(dir);
        let mut state = Self::default();
        if let Ok((_, Some(p))) = load(dir) {
            state.profile = p;
            #[cfg(windows)]
            if state.profile.drive {
                drive::configure(&state.profile);
            }
        }
        state
    }
    pub(crate) fn unload(&mut self) {
        // State lives in ui until uninstall. Never detach a DLL thread.
        #[cfg(windows)]
        if let Some(w) = self.worker.take() {
            w.join();
        }
        #[cfg(windows)]
        for w in self.retired.drain(..) {
            w.join();
        }
        for io in self.files.drain(..) {
            let _ = io.join();
        }
    }
}

/// The newest settings not yet written, and whether a writer is on its way.
struct Newest {
    bytes: Option<(std::path::PathBuf, Vec<u8>)>,
    queued: bool,
}
static NEWEST: std::sync::Mutex<Newest> = std::sync::Mutex::new(Newest { bytes: None, queued: false });
/// One settings write at a time.
static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn save(dir: &Path, file: &str, bytes: Vec<u8>) -> Reply {
    fs::create_dir_all(dir).map_err(|_| "Cannot create settings folder.")?;
    let tmp = dir.join(format!("{file}.tmp"));
    // Only this fixed sibling is disposable. Recreate it rather than follow
    // a symlink left behind by a previous run.
    match fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("Cannot replace the unfinished save."),
    }
    let mut out = fs::File::create_new(&tmp).map_err(|_| "Cannot start save.")?;
    use std::io::Write;
    let result = out.write_all(&bytes).and_then(|_| out.sync_all());
    drop(out);
    if result
        .and_then(|_| fs::rename(&tmp, dir.join(file)))
        .is_err()
    {
        let _ = fs::remove_file(tmp);
        return Err("Save failed.");
    }
    Ok((
        if file == CONFIG {
            "Wheel settings saved. Keep the settings file private."
        } else {
            "Saved wheel-report.json locally. Nothing sent."
        },
        None,
    ))
}

fn load(dir: &Path) -> Reply {
    use std::io::Read;
    let mut bytes = vec![];
    fs::File::open(dir.join(CONFIG))
        .and_then(|file| file.take(131073).read_to_end(&mut bytes))
        .map_err(|_| "Couldn't read the saved settings.")?;
    if bytes.len() > 131072 {
        return Err("Settings file too large.");
    }
    let p = serde_json::from_slice(&bytes).map_err(|_| "Couldn't read the saved settings.")?;
    Ok(("Loaded saved settings.", Some(p)))
}

fn report(frame: &Frame, profile: &Profile, guide: Option<&guide::Guide>) -> serde_json::Value {
    // Allowlist only. Device name can contain user labels or serial numbers.
    let list: Vec<_> = frame
        .devices
        .iter()
        .map(|d| {
            let mut roles = Vec::new();
            for (i, b) in profile.bindings.iter().enumerate() {
                if b.as_ref().is_some_and(|b| b.id == d.id) && frame.unique(d) {
                    let role = match i {
                        0 => "wheel",
                        1..=3 => "pedals",
                        4 => "handbrake",
                        _ => "buttons",
                    };
                    if !roles.contains(&role) {
                        roles.push(role);
                    }
                }
            }

            let start=d.id.axes+d.omitted.len()+d.id.buttons+d.id.hats;
            let limits:Vec<_>=d.slots.iter().filter_map(|&n|{
                let r=d.id.layout.get(start+n*2..start+n*2+2)?;
                Some(serde_json::json!({"axis":n+1,"range":[r[0]as i32,r[1]as i32]}))
            }).collect();
            let omitted:Vec<_>=d.omitted.iter().map(|n|n+1).collect();
            serde_json::json!({
                "roles":roles,"vid":d.id.vendor,"pid":d.id.product,
                "axis_count":d.axes.len()+d.omitted.len(),"skipped_unreadable_range":omitted,"driver_limits":limits,"guide":guide.map(|g|g.axes(d)),
                "button_count":d.id.buttons,"hat_count":d.id.hats,"usable":frame.unique(d)
            })
        })
        .collect();
    serde_json::json!({"source":"DirectInput","range_units":"native counts; guide shows observed travel; zero product codes mean unknown","controllers":list})
}

pub(super) fn simulated() -> Frame {
    let make = |name: &str, axes: Vec<f32>| Device {
        id: Id {
            local: format!("demo:{name}"),
            layout: vec![],
            vendor: 0,
            product: 0,
            hats: 0,
            axes: axes.len(),
            buttons: 2,
        },
        epoch: 0,
        counts: axes.iter().map(|x| (x * 100.) as i32).collect(),
        slots: (0..axes.len()).collect(),
        omitted: Vec::new(),
        name: name.into(),
        axes,
        buttons: vec![false; 2],
    };
    Frame {
        at: Instant::now(),
        generation: 1,
        skipped: vec![],
        devices: vec![
            make("Demo wheel", vec![0.5]),
            make("Demo pedals", vec![1., 0., 0.5]),
        ],
    }
}

impl Setup {
    pub(crate) fn close(&mut self) {
        #[cfg(windows)]
        if std::mem::take(&mut self.pending_drive) {
            // Closed before registration was acknowledged. Cancel the request;
            // the in-memory and saved profile still have driving off.
            drive::configure(&self.profile);
        }
        #[cfg(windows)]
        if let Some(w) = &self.worker {
            w.stop();
        }
        self.opened = false;
        self.guide = None;
        self.active = false;
        self.demo = None;
        self.capture = None;
        self.preview = Preview::default();
    }

    fn task(&mut self, f: impl FnOnce() -> Reply + Send + 'static) {
        // Only those still at work count.
        for job in self.files.extract_if(.., |job| job.is_finished()) {
            let _ = job.join();
        }
        if self.files.len() >= 256 {
            self.note = "File task limit reached for this session.".into();
            return;
        }
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        if let Ok(job) = std::thread::Builder::new()
            .name("wheel-files".into())
            .spawn(move || {
                let _ = tx.send(f());
            })
        {
            self.files.push(job);
            self.io = Some(rx);
        }
        self.note = if self.io.is_some() {
            "Working..."
        } else {
            "Cannot start file task."
        }
        .into();
    }

    pub(crate) fn show(&mut self, ui: &mut Ui, dir: &Path) {
        if !self.opened {
            self.opened = true;
            if self.io.is_none() {
                let path = dir.to_owned();
                self.task(move || {
                    if !path.join(CONFIG).exists() {
                        return Ok(("", None));
                    }
                    load(&path)
                });
            }
        }
        ui.label("Keep the game window in front while setting up.");
        ui.label("The game shifts gears by itself for now.");

        let reply = self.io.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(v) => Some(v),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(_) => Some(Err("File task failed.")),
        });
        if let Some(result) = reply {
            self.io = None;
            match result {
                Ok((note, profile)) => {
                    if let Some(p) = profile {
                        self.profile = p;
                        #[cfg(windows)]
                        drive::configure(&self.profile);
                        self.preview = Preview::default();
                        self.capture = None;
                    }
                    self.note = note.into();
                }
                Err(note) => self.note = note.into(),
            }
        }
        #[cfg(windows)]
        if self.worker.as_ref().is_some_and(|w| w.finished()) {
            self.retired.push(self.worker.take().unwrap());
            if self.active {
                self.close();
                self.note =
                    "Couldn't read the controllers. Check connections and try again.".into();
            }
        }
        #[cfg(windows)]
        if !self.active && self.demo.is_none() {
            if self.pending_drive {
                let Some(ok) = drive::request_result() else {
                    ui.label("Checking wheel driving support…");
                    return;
                };
                self.pending_drive = false;
                if ok {
                    self.profile.drive = true;
                    self.save_settings(dir);
                } else {
                    self.note = drive::status().into();
                    drive::configure(&self.profile);
                }
            }
            let mut requested = self.profile.drive;
            if ui
                .add_enabled(
                    self.io.is_none(),
                    egui::Checkbox::new(&mut requested, "Drive with the wheel (early version)"),
                )
                .changed()
            {
                if requested {
                    // No persisted opt-in until the tick accepts this specific request.
                    let mut proposal = self.profile.clone();
                    proposal.drive = true;
                    self.pending_drive = true;
                    drive::configure(&proposal);
                    return;
                }
                self.profile.drive = false;
                drive::configure(&self.profile);
                self.save_settings(dir);
            }
            ui.horizontal(|ui| {
                if ui.add_enabled(!self.profile.drive && self.io.is_none(),
                    egui::Checkbox::new(&mut self.profile.record, "Record a test log (stays on this PC)"))
                    .on_disabled_hover_text("Switch driving off to change recording.").changed() {
                    self.save_settings(dir);
                }
                if ui.add_enabled(self.io.is_none(), egui::Button::new("Show test log")).clicked() {
                    let path = test_log::path(dir);
                    self.task(move || {
                        if !path.is_file() { return Err("Drive first, then the log is here."); }
                        // Explorer wants the quotes round the path only.
                        use std::os::windows::process::CommandExt;
                        let mut select = std::ffi::OsString::from("/select,\"");
                        select.push(path);
                        select.push("\"");
                        std::process::Command::new("explorer.exe").raw_arg(select).spawn()
                            .map_err(|_| "Cannot show the test log.")?;
                        Ok(("Test log selected.", None))
                    });
                }
            });
            if self.profile.drive {
                ui.label(drive::status());
                if drive::force::show(ui, &mut self.profile.force) {
                    drive::configure(&self.profile);
                    self.save_settings(dir);
                }
                ui.small("Switch driving off to edit calibration. Close setup to drive.");
                if !self.note.is_empty() {
                    ui.label(&self.note);
                }
                return;
            }
        }
        if !self.active && self.demo.is_none() {
            #[cfg(windows)]
            if ui
                .add_enabled(
                    self.worker.is_none() && self.retired.len() < 64,
                    egui::Button::new("Set up my wheel"),
                )
                .clicked()
            {
                self.worker = reader::Reader::start(polling::Pace::Setup);
                self.active = self.worker.is_some();
                self.note = if self.active {
                    ""
                } else {
                    "Could not start the preview."
                }
                .into();
            }
            #[cfg(windows)]
            if self.retired.len() >= 64 {
                ui.label("Please restart the game before trying again.");
            }
            if !self.active && ui.button("Try simulated devices").clicked() {
                self.demo = Some((simulated(), Profile::default()));
                self.note = "Simulation only. Changes are discarded on close.".into();
            }
        } else if ui.button("Stop preview").clicked() {
            self.close();
        }
        let mut frame = None;
        #[cfg(windows)]
        if self.active {
            match self.worker.as_mut().map(|w| w.latest()) {
                // Skip this pass, including calibration and binding. No old
                // reading is displayed and guide measurements stay intact.
                Some(reader::Reading::Busy) => return,
                Some(reader::Reading::Fresh(sample, t)) => {
                    frame = Some(sample);
                    if t.elapsed.as_secs_f64() > 0. {
                        ui.collapsing("Details",|ui|{ui.small(format!("Setup target 50 Hz | {:.1} Hz observed | max read {:.2} ms | {} missed periods",t.polls.saturating_sub(1) as f64/t.elapsed.as_secs_f64(),t.max_cost.as_secs_f64()*1000.,t.missed));});
                    }
                }
                _ => {}
            }
        }
        if let Some((fake, _)) = &mut self.demo {
            for d in &mut fake.devices {
                ui.push_id(&d.name, |ui| {
                    for (i, x) in d.axes.iter_mut().enumerate() {
                        ui.add(egui::Slider::new(x, 0.0..=1.).text(format!(
                            "{} axis {}",
                            d.name,
                            i + 1
                        )));
                    }
                    ui.horizontal(|ui| {
                        for (i, v) in d.buttons.iter_mut().enumerate() {
                            ui.checkbox(v, format!("Button {}", i + 1));
                        }
                    });
                });
            }
            for d in &mut fake.devices {
                d.counts = d.axes.iter().map(|x| (x * 100.) as i32).collect();
            }
            fake.at = Instant::now();
            frame = Some(fake.clone());
        }
        if self
            .guide
            .as_ref()
            .is_some_and(|g| frame.as_ref().is_none_or(|f| !g.matches(f)))
        {
            self.guide = None;
            self.note = "Controllers changed or preview paused. Start the guide again.".into();
        }
        ui.label(self.note.as_str());
        if self.io.is_some() {
            return;
        }
        if frame.is_none() {
            self.capture = None;
            self.preview = Preview::default();
            if self.active {
                ui.label("Waiting for fresh readings. Check devices, focus and Windows support.");
            }
        }

        let demo = self.demo.is_some();
        if let Some(f) = frame.as_ref() {
            for why in &f.skipped {
                ui.label(format!("Skipped: {why}"));
            }
            if !f.devices.is_empty() {
                if let Some(g) = &mut self.guide {
                    if let Some(p) = g.show(ui, f, demo) {
                        if let Some((_, old)) = &mut self.demo {
                            *old = p;
                        } else {
                            self.profile = p;
                            self.save_settings(dir);
                        }
                    }
                    if ui.button("Restart guide").clicked() {
                        self.guide = None;
                    }
                } else {
                    ui.heading("Centre your wheel and take your feet off the pedals.");
                    if ui.button("Start guide").clicked() {
                        let profile = self.demo.as_ref().map_or(&self.profile, |(_, p)| p);
                        self.guide = Some(guide::Guide::start(f, profile));
                        self.capture = None;
                        self.preview = Preview::default();
                    }
                }
                if !demo {
                    ui.horizontal_wrapped(|ui| {
                        if self.io.is_none() && ui.button("Save report").clicked() {
                            let path = dir.to_owned();
                            let summary = report(f, &self.profile, self.guide.as_ref());
                            self.task(move || {
                                save(&path, REPORT, summary.to_string().into_bytes())
                            });
                        }
                        if ui.button("Copy report").clicked() {
                            ui.ctx().copy_text(
                                report(f, &self.profile, self.guide.as_ref()).to_string(),
                            );
                        }
                    });
                    ui.small("Report: product codes, controls and how far each moved. No names, unique IDs or keys.");
                }
            } else {
                ui.label("No controllers found. Check the USB connections.");
            }
        }
        ui.collapsing("More", |ui| {
            if !demo && self.io.is_none() && ui.button("Save changes").clicked() {
                self.save_settings(dir);
            }
            self.more(ui, frame);
        });
    }

    /// Saves are one at a time and only the newest is written: dragging the
    /// strength slider asks many times, and an older save must never land
    /// after a newer one (both share the one temporary file).
    fn save_settings(&mut self, dir: &Path) {
        let Ok(encoded) = serde_json::to_vec(&self.profile) else {
            self.note = "Cannot save these settings.".into();
            return;
        };
        let start = {
            let mut newest = NEWEST.lock().unwrap_or_else(|e| e.into_inner());
            newest.bytes = Some((dir.to_owned(), encoded));
            !std::mem::replace(&mut newest.queued, true)
        };
        if !start {
            return;
        }
        self.task(move || {
            let _turn = WRITING.lock().unwrap_or_else(|e| e.into_inner());
            let bytes = {
                let mut newest = NEWEST.lock().unwrap_or_else(|e| e.into_inner());
                newest.queued = false;
                newest.bytes.take()
            };
            match bytes {
                Some((path, bytes)) => save(&path, CONFIG, bytes),
                None => Ok(("Wheel settings saved. Keep the settings file private.", None)),
            }
        });
    }
    fn more(&mut self, ui: &mut Ui, frame: Option<Frame>) {
        let profile = match &mut self.demo {
            Some((_, p)) => p,
            None => &mut self.profile,
        };
        let old = self.action;
        egui::ComboBox::from_id_salt("rig action")
            .selected_text(ACTIONS[old])
            .show_ui(ui, |ui| {
                for (i, name) in ACTIONS.iter().enumerate() {
                    ui.selectable_value(&mut self.action, i, *name);
                }
            });
        if old != self.action {
            self.capture = None;
            self.preview = Preview::default();
        }
        let a = self.action;
        if a >= DIGITAL {
            ui.small("Slot names are labels only. Choose a controller button to send while driving. This cannot select gears or open setup.");
            let target = &mut profile.pad[a - DIGITAL];
            let label = PAD_BUTTONS
                .iter()
                .find(|(bit, _)| Some(*bit) == *target)
                .map_or("Off", |(_, name)| *name);
            egui::ComboBox::from_id_salt("rig pad")
                .selected_text(format!("Controller: {label}"))
                .show_ui(ui, |ui| {
                    ui.selectable_value(target, None, "Off");
                    for (bit, name) in PAD_BUTTONS {
                        ui.selectable_value(target, Some(bit), name);
                    }
                });
        } else if a >= 3 {
            ui.small("This axis is for preview only.");
        }
        let key = &mut profile.keys[a];
        egui::ComboBox::from_id_salt("rig key")
            .selected_text(format!("Key: {}", key_label(*key)))
            .show_ui(ui, |ui| {
                ui.selectable_value(key, None, "None");
                for k in (48..=57).chain(65..=90).chain(112..=135) {
                    ui.selectable_value(key, Some(k), key_label(Some(k)));
                }
            });
        ui.small("Stream Deck: choose the same single key. For setup only. This won't activate a shortcut.");
        let Some(f) = frame else {
            return;
        };
        for reason in &f.skipped {
            ui.label(format!("Skipped: {reason}"));
        }
        if f.devices.is_empty() {
            self.capture = None;
            self.preview = Preview::default();
            ui.label("No controllers visible to DirectInput.");
            return;
        }
        let binding = &mut profile.bindings[a];
        if let Some(base) = &self.capture {
            if base.at.elapsed() > Duration::from_secs(12)
                || ui.button("Listening... cancel").clicked()
            {
                self.capture = None;
            } else {
                match f.capture(base, a >= 5) {
                    Ok(Some(b)) => {
                        *binding = Some(b);
                        self.capture = None;
                        self.preview = Preview::default();
                        self.note = "Bound. Calibrate axes below.".into();
                    }
                    Ok(None) => {}
                    Err(e) => {
                        self.capture = None;
                        self.note = e.into();
                    }
                }
            }
        } else {
            ui.horizontal(|ui| {
                if ui
                    .button(if a >= 5 {
                        "Bind: press one button"
                    } else {
                        "Bind: move one axis"
                    })
                    .clicked()
                {
                    self.capture = Some(f.clone());
                }
                if ui.button("Clear control").clicked() {
                    *binding = None;
                    if a >= DIGITAL {
                        profile.pad[a - DIGITAL] = None;
                    }
                    self.preview = Preview::default();
                }
            });
        }
        if let Some(b) = binding {
            if let Some(x) = b.raw(&f) {
                if let Some(d) = f.device(&b.id) {
                    ui.label(format!(
                        "{} / {} {}",
                        d.name,
                        if b.button { "Button" } else { "Axis" },
                        if b.button {
                            b.index + 1
                        } else {
                            d.slots[b.index] + 1
                        }
                    ));
                }
                if !b.button {
                    calibrate(ui, &mut b.curve, x, a == 0);
                }
            }
            if let Some(y) = self.preview.read(Instant::now(), &f, b, a) {
                ui.add(
                    egui::ProgressBar::new(if a == 0 { (y + 1.) / 2. } else { y })
                        .text(format!("Preview {y:.3}")),
                );
                if (1..5).contains(&a) && self.preview.stage != Stage::Ready {
                    ui.label("Release, press, then release once before previewing.");
                }
            } else {
                ui.label("Not ready. Check device, stops and rotation.");
            }
        }
        ui.separator();
        for (n, d) in f.devices.iter().enumerate() {
            ui.label(format!(
                "{}: {} ({} buttons, {} hats)",
                n + 1,
                d.name,
                d.id.buttons,
                d.id.hats
            ));
            if !f.unique(d) {
                ui.label("Invalid or ambiguous device. Cannot bind.");
                continue;
            }
            for n in &d.omitted {
                ui.label(format!("Axis {} skipped: no reliable range.", n + 1));
            }
            for (i, x) in d.axes.iter().enumerate() {
                ui.add(
                    egui::ProgressBar::new(*x).text(format!("Axis {}   {x:.3}", d.slots[i] + 1)),
                );
            }
        }
    }
}
fn key_label(value: Option<u32>) -> String {
    match value {
        Some(k @ 112..=135) => format!("F{}", k - 111),
        Some(k @ (48..=57 | 65..=90)) => char::from_u32(k).unwrap().to_string(),
        _ => "None".into(),
    }
}
fn calibrate(ui: &mut Ui, c: &mut Curve, x: f32, wheel: bool) {
    ui.horizontal_wrapped(|ui| {
        if ui
            .button(if wheel { "Set centre" } else { "Set rest" })
            .clicked()
        {
            c.rest = Some(x);
        }
        if wheel && ui.button("Set left").clicked() {
            c.left = Some(x);
        }
        if ui
            .button(if wheel { "Set right" } else { "Set full" })
            .clicked()
        {
            c.full = Some(x);
        }
    });
    if wheel {
        ui.label("Enter total rotation from your driver and the range to use (90-2520 degrees).");
        ui.horizontal(|ui| {
            ui.label("Physical");
            ui.add(egui::DragValue::new(&mut c.rotation).range(0..=2520));
            ui.label("Use");
            ui.add(egui::DragValue::new(&mut c.used).range(0..=2520));
        });
    } else {
        ui.small(
            "Inversion follows rest and full. Combined pedals: same rest, opposite full stops.",
        );
    }
    ui.add(egui::Slider::new(&mut c.dead, 0.0..=0.4).text("Dead zone"));
    ui.add(egui::Slider::new(&mut c.exponent, 0.25..=4.).text("Curve"));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn report_omits_names_keys_local_ids_and_readings() {
        let f = simulated();
        let mut p = Profile::default();
        p.keys[0] = Some(123);
        let s = report(&f, &p, None).to_string();
        for hidden in ["demo:", "Demo", "123", "0.5", "local", "keys"] {
            assert!(!s.contains(hidden));
        }
        assert!(s.contains("axis_count"));
    }
    #[cfg(windows)]
    #[test]
    fn a_stale_temp_file_does_not_block_save_or_auto_load() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(format!("{CONFIG}.tmp")), b"interrupted").unwrap();
        let mut p = Profile::default();
        p.keys[2] = Some(66);
        p.pad[0] = Some(0x0400);
        save(dir.path(), CONFIG, serde_json::to_vec(&p).unwrap()).unwrap();
        let loaded = Setup::load_settings(dir.path());
        assert_eq!(loaded.profile, p);
        assert!(loaded.worker.is_none());
    }
    #[test]
    fn quick_saves_write_only_the_newest_and_start_few_writers() {
        let dir = tempfile::tempdir().unwrap();
        let mut setup = Setup::default();
        for n in 10..=100u8 {
            setup.profile.force.strength = n;
            setup.save_settings(dir.path());
        }
        assert!(setup.files.len() < 91, "one writer per change");
        for job in setup.files.drain(..) {
            job.join().unwrap();
        }
        let saved: Profile = serde_json::from_slice(&fs::read(dir.path().join(CONFIG)).unwrap()).unwrap();
        assert_eq!(saved.force.strength, 100);
        // A later change after the writers finished is written too.
        setup.profile.force.on = true;
        setup.save_settings(dir.path());
        for job in setup.files.drain(..) {
            job.join().unwrap();
        }
        let saved: Profile = serde_json::from_slice(&fs::read(dir.path().join(CONFIG)).unwrap()).unwrap();
        assert!(saved.force.on);
    }
    #[test]
    fn no_reader_by_default_and_demo_is_disposable() {
        let mut setup = Setup::default();
        assert!(!setup.active);
        #[cfg(windows)]
        assert!(setup.worker.is_none());
        setup.demo = Some((simulated(), Profile::default()));
        setup.demo.as_mut().unwrap().1.keys[0] = Some(65);
        setup.close();
        assert!(setup.demo.is_none());
        assert_eq!(setup.profile.keys[0], None);
    }
}

#[test]
fn omitted_axis_does_not_renumber_report() {
    let mut f = simulated();
    let d = &mut f.devices[0];
    d.slots = vec![1];
    d.omitted = vec![0];
    d.id.layout = vec![0, 0, 0, 0, 0, 0, 10, 20];
    let v = report(&f, &Profile::default(), None);
    assert_eq!(v["controllers"][0]["skipped_unreadable_range"][0], 1);
    assert_eq!(v["controllers"][0]["driver_limits"][0]["axis"], 2);
}
