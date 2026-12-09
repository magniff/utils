//! The settings panel: six settings (output, resolution, frame rate,
//! quality, system sound, microphone) as rows of choices, ↑/↓ to pick a
//! row, ←/→ (or a click) to change it, Enter to start recording, Esc to
//! quit. The two sound rows have a live meter of what they'd record.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gdk, glib};

use crate::audio::{self, Device, Pick};
use crate::encode::Quality;
use crate::monitors::Monitor;
use crate::settings::{self, Resolution, Settings};
use tokio::sync::mpsc;
use utils::gui::{self, label, set_class};
use utils::meter::{self, LevelBar, Levels};
use utils::paths;

pub struct Options {
    /// User stylesheet loaded on top of the default one.
    pub style: PathBuf,
    pub monitors: Vec<Monitor>,
    /// What to preselect (the last choices).
    pub settings: Settings,
    /// Where recordings go, for the status line.
    pub dir: PathBuf,
}

/// Launch the panel. Blocks until it closes; returns the settings to record
/// with, or `None` when it was dismissed.
pub fn run(opts: Options) -> Option<Settings> {
    let chosen: Rc<RefCell<Option<Settings>>> = Rc::default();
    let result = chosen.clone();
    let style = opts.style.clone();
    // For the meters' captures.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .ok();
    let handle = rt.as_ref().map(|rt| rt.handle().clone());
    gui::run(crate::PROGRAM, &style, move |gapp| {
        let ui = App::build(gapp, opts, result, handle);
        (ui.window.clone(), ui)
    });
    drop(rt);
    chosen.take()
}

/// The rows of the panel, top to bottom; the record button comes after them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Output,
    Resolution,
    FrameRate,
    Quality,
    System,
    Mic,
}

impl Row {
    const ALL: [Row; 6] = [
        Row::Output,
        Row::Resolution,
        Row::FrameRate,
        Row::Quality,
        Row::System,
        Row::Mic,
    ];

    fn title(self) -> &'static str {
        match self {
            Row::Output => "Output",
            Row::Resolution => "Resolution",
            Row::FrameRate => "Frame rate",
            Row::Quality => "Quality",
            Row::System => "System sound",
            Row::Mic => "Microphone",
        }
    }

    fn class(self) -> &'static str {
        match self {
            Row::Output => "output",
            Row::Resolution => "resolution",
            Row::FrameRate => "fps",
            Row::Quality => "quality",
            Row::System => "system",
            Row::Mic => "mic",
        }
    }

    /// A sound row's meter key.
    fn sound(self) -> Option<&'static str> {
        match self {
            Row::System => Some("system"),
            Row::Mic => Some("mic"),
            _ => None,
        }
    }
}

/// Keyboard focus: one of the rows, or the record button below them.
const RECORD: usize = Row::ALL.len();

struct RowWidgets {
    row: gtk::Box,
    /// Wrapping onto more lines when they don't fit (device names are long).
    choices: gtk::FlowBox,
    /// The sound rows' meter.
    level: Option<LevelBar>,
}

/// The sound rows' meters: a capture for each that's on.
struct Meters {
    rt: tokio::runtime::Handle,
    tx: mpsc::UnboundedSender<meter::Reading>,
    /// Running captures by row key, with the source each one records.
    tasks: RefCell<HashMap<&'static str, (String, tokio::task::JoinHandle<()>)>>,
    levels: RefCell<Levels>,
}

impl Drop for Meters {
    fn drop(&mut self) {
        for (_, (_, task)) in self.tasks.borrow_mut().drain() {
            task.abort();
        }
    }
}

#[derive(Default)]
struct State {
    /// Index into `monitors`.
    output: usize,
    /// What's chosen, by value, so it survives switching outputs where it can.
    height: Option<u32>,
    fps: u32,
    quality: Quality,
    system: Pick,
    mic: Pick,
    /// Index into `Row::ALL`, or `RECORD`.
    focus: usize,
}

struct App {
    window: gtk::ApplicationWindow,
    subtitle: gtk::Label,
    rows: Vec<RowWidgets>,
    record: gtk::Box,
    status: gtk::Label,
    monitors: Vec<Monitor>,
    /// Sound devices: outputs (for system sound) and inputs.
    outputs: Vec<Device>,
    inputs: Vec<Device>,
    meters: Option<Meters>,
    dir: PathBuf,
    state: RefCell<State>,
    chosen: Rc<RefCell<Option<Settings>>>,
}

impl App {
    fn build(
        gapp: &gtk::Application,
        opts: Options,
        chosen: Rc<RefCell<Option<Settings>>>,
        rt: Option<tokio::runtime::Handle>,
    ) -> Rc<Self> {
        use gtk::Orientation::{Horizontal, Vertical};

        let window = gui::window(gapp, crate::PROGRAM, "Screencast");

        // ── header ───────────────────────────────────────────
        let title = label("Screencast", &["title"]);
        title.set_hexpand(true);
        let format = label("H.264 · MP4", &["format"]);
        format.set_valign(gtk::Align::Center);
        let header = gtk::Box::new(Horizontal, 0);
        header.add_css_class("header");
        header.append(&title);
        header.append(&format);
        let subtitle = label("", &["subtitle"]);
        subtitle.set_ellipsize(gtk::pango::EllipsizeMode::End);

        // ── settings ─────────────────────────────────────────
        let settings_box = gtk::Box::new(Vertical, 0);
        settings_box.add_css_class("settings");
        let rows: Vec<RowWidgets> = Row::ALL
            .iter()
            .map(|r| {
                let row = gtk::Box::new(Horizontal, 0);
                row.add_css_class("setting");
                row.add_css_class(r.class());
                let name = label(r.title(), &["name"]);
                name.set_valign(gtk::Align::Start);
                let choices = gtk::FlowBox::new();
                choices.add_css_class("choices");
                choices.set_hexpand(true);
                choices.set_selection_mode(gtk::SelectionMode::None);
                choices.set_can_focus(false);
                choices.set_max_children_per_line(32);
                choices.set_row_spacing(4);
                row.append(&name);
                row.append(&choices);
                let level = r.sound().map(|_| {
                    let bar = LevelBar::default();
                    bar.track.set_valign(gtk::Align::Center);
                    row.append(&bar.track);
                    bar
                });
                settings_box.append(&row);
                RowWidgets { row, choices, level }
            })
            .collect();

        // ── record button ────────────────────────────────────
        let record = gtk::Box::new(Horizontal, 0);
        record.add_css_class("record");
        let dot = gtk::Box::new(Horizontal, 0);
        dot.add_css_class("dot");
        dot.set_valign(gtk::Align::Center);
        let record_label = label("Start recording", &["label"]);
        record_label.set_hexpand(true);
        let hint = label("Enter", &["hint"]);
        record.append(&dot);
        record.append(&record_label);
        record.append(&hint);

        // ── status line ──────────────────────────────────────
        let status = label("", &["status"]);
        status.set_hexpand(true);
        status.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        let keys = label("↑↓ select · ←→ change · Esc quit", &["keys"]);
        keys.set_valign(gtk::Align::End);
        let footer = gtk::Box::new(Horizontal, 0);
        footer.add_css_class("footer");
        footer.append(&status);
        footer.append(&keys);

        let root = gtk::Box::new(Vertical, 0);
        root.add_css_class("root");
        root.add_css_class("setup");
        root.append(&header);
        root.append(&subtitle);
        root.append(&settings_box);
        root.append(&record);
        root.append(&footer);
        gui::set_content(&window, &root);

        // Preselect the last choices; a saved output that's gone falls back
        // to the focused monitor.
        let monitors = opts.monitors;
        let s = opts.settings;
        let output = s
            .output
            .as_ref()
            .and_then(|name| monitors.iter().position(|m| &m.name == name))
            .or_else(|| monitors.iter().position(|m| m.focused))
            .unwrap_or(0);
        let state = State {
            output,
            height: s.height,
            fps: s.fps,
            quality: s.quality,
            system: s.system,
            mic: s.mic,
            focus: RECORD,
        };
        let (outputs, inputs) = audio::devices();
        let (reading_tx, reading_rx) = mpsc::unbounded_channel();
        let meters = rt.map(|rt| Meters {
            rt,
            tx: reading_tx,
            tasks: RefCell::default(),
            levels: RefCell::default(),
        });

        let app = Rc::new(Self {
            window,
            subtitle,
            rows,
            record,
            status,
            monitors,
            outputs,
            inputs,
            meters,
            dir: opts.dir,
            state: RefCell::new(state),
            chosen,
        });
        app.connect_signals();
        app.listen_meters(reading_rx);
        app.render();
        app
    }

    fn connect_signals(self: &Rc<Self>) {
        for (i, w) in self.rows.iter().enumerate() {
            let click = gtk::GestureClick::new();
            let this = Rc::downgrade(self);
            click.connect_pressed(move |_, _, _, _| {
                if let Some(this) = this.upgrade() {
                    // Only the focus: rebuilding the choices now would take
                    // away the one being clicked before it sees the release.
                    this.state.borrow_mut().focus = i;
                    this.render_focus();
                }
            });
            w.row.add_controller(click);
        }

        let click = gtk::GestureClick::new();
        let this = Rc::downgrade(self);
        click.connect_released(move |_, _, _, _| {
            if let Some(this) = this.upgrade() {
                this.start();
            }
        });
        self.record.add_controller(click);

        // Capture phase, so shortcuts work no matter which widget has focus.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, _| {
            let Some(this) = this.upgrade() else {
                return glib::Propagation::Proceed;
            };
            use gdk::Key as K;
            match key {
                K::Escape | K::q => this.window.close(),
                K::Return | K::KP_Enter | K::space => this.start(),
                K::Down | K::Tab | K::j => this.move_focus(1),
                K::Up | K::ISO_Left_Tab | K::k => this.move_focus(-1),
                K::Right | K::l => this.step(1),
                K::Left | K::h => this.step(-1),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.window.add_controller(keys);
    }

    fn monitor(&self) -> Option<&Monitor> {
        self.monitors.get(self.state.borrow().output)
    }

    fn resolutions(&self) -> Vec<Resolution> {
        settings::resolutions(self.monitor())
    }

    fn frame_rates(&self) -> Vec<u32> {
        settings::frame_rates(self.monitor())
    }

    /// The current choices, as they'd be recorded: values the current output
    /// doesn't offer fall back to native / the closest frame rate below.
    fn settings(&self) -> Settings {
        let st = self.state.borrow();
        let height = st
            .height
            .filter(|h| self.resolutions().iter().any(|r| r.height == Some(*h)));
        let rates = self.frame_rates();
        let fps = rates
            .iter()
            .rev()
            .find(|&&f| f <= st.fps)
            .or(rates.first())
            .copied()
            .unwrap_or(st.fps);
        Settings {
            output: self.monitor().map(|m| m.name.clone()),
            height,
            fps,
            quality: st.quality,
            system: st.system.clone(),
            mic: st.mic.clone(),
        }
    }

    /// A sound row's devices.
    fn sound_devices(&self, row: Row) -> &[Device] {
        if row == Row::System {
            &self.outputs
        } else {
            &self.inputs
        }
    }

    /// A sound row's choices: off, default, then each device.
    fn sound_pick(&self, row: Row, index: usize) -> Pick {
        match index {
            0 => Pick::Off,
            1 => Pick::Default,
            i => self
                .sound_devices(row)
                .get(i - 2)
                .map_or(Pick::Default, |d| Pick::Named(d.name.clone())),
        }
    }

    fn sound_position(&self, row: Row, pick: &Pick) -> usize {
        match pick {
            Pick::Off => 0,
            Pick::Default => 1,
            Pick::Named(n) => self
                .sound_devices(row)
                .iter()
                .position(|d| &d.name == n)
                .map_or(1, |i| i + 2),
        }
    }

    // ── meters ──────────────────────────────────────────────

    /// Collect the readings, and redraw the meters every frame.
    fn listen_meters(self: &Rc<Self>, mut rx: mpsc::UnboundedReceiver<meter::Reading>) {
        if self.meters.is_none() {
            return;
        }
        let this = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Some(reading) = rx.recv().await {
                let Some(this) = this.upgrade() else { break };
                if let Some(m) = &this.meters {
                    m.levels.borrow_mut().add(reading);
                }
            }
        });
        let this = Rc::downgrade(self);
        glib::timeout_add_local(meter::FRAME, move || {
            let Some(this) = this.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if let Some(m) = &this.meters {
                let mut levels = m.levels.borrow_mut();
                levels.frame();
                for (row, w) in Row::ALL.iter().zip(&this.rows) {
                    if let (Some(key), Some(bar)) = (row.sound(), &w.level) {
                        bar.set(levels.get(key));
                    }
                }
            }
            glib::ControlFlow::Continue
        });
    }

    /// Meter what each sound row would record now, and nothing else.
    fn sync_meters(&self) {
        let Some(m) = &self.meters else {
            return;
        };
        let st = self.state.borrow();
        let wanted = [
            ("system", audio::source(&st.system, &self.outputs)),
            ("mic", audio::source(&st.mic, &self.inputs)),
        ];
        drop(st);
        let mut tasks = m.tasks.borrow_mut();
        for (key, source) in wanted {
            let running = tasks.get(key).map(|(s, _)| s.clone());
            if running == source {
                continue;
            }
            if let Some((_, task)) = tasks.remove(key) {
                task.abort();
            }
            if let Some(source) = source {
                let task = meter::spawn(&m.rt, crate::PROGRAM.name, key.into(), source.clone(), m.tx.clone());
                tasks.insert(key, (source, task));
            }
        }
        m.levels.borrow_mut().retain(|k| tasks.keys().any(|t| *t == k));
    }

    fn move_focus(&self, delta: i32) {
        let n = RECORD as i32 + 1;
        let mut st = self.state.borrow_mut();
        st.focus = (st.focus as i32 + delta).rem_euclid(n) as usize;
        drop(st);
        self.render_focus();
    }

    /// ←/→ on the focused row (on the record button: nothing).
    fn step(self: &Rc<Self>, delta: i32) {
        let focus = self.state.borrow().focus;
        let Some(&row) = Row::ALL.get(focus) else {
            return;
        };
        let (current, count) = self.position(row);
        if count == 0 {
            return;
        }
        let next = (current as i32 + delta).clamp(0, count as i32 - 1) as usize;
        self.choose(row, next);
    }

    /// Which choice of `row` is selected, and how many there are.
    fn position(&self, row: Row) -> (usize, usize) {
        let s = self.settings();
        match row {
            Row::Output => (self.state.borrow().output, self.monitors.len()),
            Row::Resolution => {
                let r = self.resolutions();
                (r.iter().position(|r| r.height == s.height).unwrap_or(0), r.len())
            }
            Row::FrameRate => {
                let f = self.frame_rates();
                (f.iter().position(|&f| f == s.fps).unwrap_or(0), f.len())
            }
            Row::Quality => (
                Quality::ALL.iter().position(|&q| q == s.quality).unwrap_or(0),
                Quality::ALL.len(),
            ),
            Row::System => (self.sound_position(row, &s.system), self.sound_devices(row).len() + 2),
            Row::Mic => (self.sound_position(row, &s.mic), self.sound_devices(row).len() + 2),
        }
    }

    fn choose(self: &Rc<Self>, row: Row, index: usize) {
        // Pin down what's in effect before the output changes under it, and
        // look up the choices before borrowing the state to change it (the
        // lookups read it too).
        let effective = self.settings();
        let (resolutions, rates) = (self.resolutions(), self.frame_rates());
        let mut st = self.state.borrow_mut();
        match row {
            Row::Output => st.output = index.min(self.monitors.len().saturating_sub(1)),
            Row::Resolution => st.height = resolutions.get(index).and_then(|r| r.height),
            Row::FrameRate => st.fps = rates.get(index).copied().unwrap_or(effective.fps),
            Row::Quality => st.quality = Quality::ALL.get(index).copied().unwrap_or(effective.quality),
            Row::System => st.system = self.sound_pick(row, index),
            Row::Mic => st.mic = self.sound_pick(row, index),
        }
        drop(st);
        self.render();
    }

    fn start(&self) {
        *self.chosen.borrow_mut() = Some(self.settings());
        self.window.close();
    }

    fn render_focus(&self) {
        let focus = self.state.borrow().focus;
        for (i, w) in self.rows.iter().enumerate() {
            set_class(&w.row, "focused", focus == i);
        }
        set_class(&self.record, "focused", focus == RECORD);
    }

    /// Rebuild the choices and set the classes that describe the state.
    fn render(self: &Rc<Self>) {
        let s = self.settings();
        self.render_focus();
        for (i, (row, w)) in Row::ALL.iter().zip(&self.rows).enumerate() {
            w.choices.remove_all();
            let (current, _) = self.position(*row);
            let items: Vec<(String, Option<String>)> = match row {
                Row::Output if self.monitors.is_empty() => vec![("screen".into(), None)],
                Row::Output => self
                    .monitors
                    .iter()
                    .map(|m| (m.name.clone(), Some(m.description.clone()).filter(|d| !d.is_empty())))
                    .collect(),
                Row::Resolution => self.resolutions().into_iter().map(|r| (r.label, None)).collect(),
                Row::FrameRate => self
                    .frame_rates()
                    .into_iter()
                    .map(|f| (format!("{f} fps"), None))
                    .collect(),
                Row::Quality => Quality::ALL
                    .iter()
                    .map(|q| (q.name().into(), Some(q.hint().into())))
                    .collect(),
                Row::System | Row::Mic => {
                    let devices = self.sound_devices(*row);
                    let what = if *row == Row::System { "output" } else { "input" };
                    let default = devices
                        .iter()
                        .find(|d| d.default)
                        .map_or(String::new(), |d| format!(": {}", d.description));
                    [
                        ("off".to_owned(), None),
                        (
                            "default".to_owned(),
                            Some(format!("Whatever the default {what} is{default}")),
                        ),
                    ]
                    .into_iter()
                    .chain(
                        audio::short_names(devices)
                            .into_iter()
                            .zip(devices)
                            .map(|(short, d)| (short, Some(d.description.clone()))),
                    )
                    .collect()
                }
            };
            if let Some(bar) = &w.level {
                set_class(&bar.track, "off", current == 0);
            }
            for (j, (text, tooltip)) in items.into_iter().enumerate() {
                let choice = label(&text, &["choice"]);
                set_class(&choice, "active", j == current);
                choice.set_tooltip_text(tooltip.as_deref());
                let click = gtk::GestureClick::new();
                let (this, row) = (Rc::downgrade(self), *row);
                click.connect_released(move |_, _, _, _| {
                    // After the event: choosing rebuilds this very widget.
                    let this = this.clone();
                    glib::idle_add_local_once(move || {
                        if let Some(this) = this.upgrade() {
                            this.state.borrow_mut().focus = i;
                            this.choose(row, j);
                        }
                    });
                });
                choice.add_controller(click);
                w.choices.append(&choice);
            }
        }
        let subtitle = match self.monitor() {
            Some(m) => {
                let desc = if m.description.is_empty() {
                    &m.name
                } else {
                    &m.description
                };
                format!("{desc} · {}×{} @ {:.0} Hz", m.width, m.height, m.refresh)
            }
            None => "the focused output".into(),
        };
        self.subtitle.set_text(&subtitle);
        let size = settings::size_label(self.monitor(), s.height);
        let sound: Vec<&str> = [("system", s.system.is_on()), ("mic", s.mic.is_on())]
            .into_iter()
            .filter_map(|(n, on)| on.then_some(n))
            .collect();
        let sound = match sound.as_slice() {
            [] => "no sound".to_owned(),
            names => names.join(" + "),
        };
        self.status.set_text(&format!(
            "{size} · {} fps · {} · {sound} → {}",
            s.fps,
            s.quality.name(),
            paths::tilde(&self.dir)
        ));
        self.sync_meters();
    }
}
