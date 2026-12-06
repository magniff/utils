//! Rofi-style GTK4 front-end: four tabs (Output / Input / Apps / Cards), type
//! to filter, ↑/↓ to move, ←/→ for volume, Enter to make a device the default
//! (or move an app / pick a card profile), Esc to back out.
//!
//! The window, the theme and the widget helpers come from [`utils::gui`]:
//! code only builds the widget tree and toggles CSS classes that describe
//! state.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk::{gdk, glib};
use tokio::sync::mpsc;
use utils::gui::{self, label, list_row, scrolled, select_in};

use crate::meter;
use crate::pulse::{self, Action, Card, Device, Direction, Job, MAX_VOLUME, Outcome, Snapshot, Stream};

/// Coalesce bursts of `pactl subscribe` events into one reload.
const DEBOUNCE: Duration = Duration::from_millis(50);
/// Fallback refresh, in case the subscription dies.
const REFRESH: Duration = Duration::from_secs(5);
/// How long an action's result stays in the status line.
const MESSAGE: Duration = Duration::from_secs(3);
/// How long a value we just set wins over what the server reports, while
/// the change is still on its way (afterwards the server's word is final).
const SETTLE: Duration = Duration::from_millis(1500);
/// Level meter redraw interval (~30 fps).
const FRAME: Duration = Duration::from_millis(33);
/// How fast a level meter falls back, in meter-widths per second.
const FALLOFF: f64 = 1.2;
/// Meter level (on its −60…0 dB scale) above which a device counts as
/// sounding: −42 dBFS, above a typical mic's idle noise floor.
const SOUNDING: f64 = 0.3;
/// Volume step for ←/→ (Shift: 1%) and the mouse wheel.
const STEP: i32 = 5;
const WHEEL_STEP: i32 = 2;

pub struct Options {
    /// User stylesheet loaded on top of the default one.
    pub style: PathBuf,
    /// Tab to open on.
    pub tab: Tab,
    /// Show live signal levels.
    pub meters: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Output,
    Input,
    Apps,
    Cards,
}

impl Tab {
    const ALL: [Tab; 4] = [Tab::Output, Tab::Input, Tab::Apps, Tab::Cards];

    fn title(self) -> &'static str {
        match self {
            Tab::Output => "Output",
            Tab::Input => "Input",
            Tab::Apps => "Apps",
            Tab::Cards => "Cards",
        }
    }

    fn position(self) -> usize {
        Self::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }

    fn cycle(self, delta: i32) -> Tab {
        let n = Self::ALL.len() as i32;
        Self::ALL[(self.position() as i32 + delta).rem_euclid(n) as usize]
    }

    fn keys(self) -> &'static str {
        match self {
            Tab::Output | Tab::Input => "Enter set default · ←→ volume · ^M mute · ^P profile",
            Tab::Apps => "Enter move · ←→ volume · ^M mute",
            Tab::Cards => "Enter profile",
        }
    }
}

/// Launch the GUI. Blocks until the window closes.
pub fn run(opts: Options) -> glib::ExitCode {
    let rt = tokio::runtime::Handle::current();
    let style = opts.style.clone();
    gui::run(crate::PROGRAM, &style, move |gapp| {
        let ui = App::build(gapp, rt, opts.tab, opts.meters);
        ui.start();
        (ui.w.window.clone(), ui)
    })
}

/// Identifies a row across reloads, to keep it selected.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Key {
    Device(Direction, String),
    Stream(Direction, u32),
    Card(String),
}

/// A row of the main list.
#[derive(Clone, Debug)]
enum Item {
    Device(Device),
    Stream(Stream),
    Card(Card),
}

impl Item {
    fn key(&self) -> Key {
        match self {
            Item::Device(d) => Key::Device(d.dir, d.name.clone()),
            Item::Stream(s) => Key::Stream(s.dir, s.index),
            Item::Card(c) => Key::Card(c.name.clone()),
        }
    }
}

/// The choice page: a second list to pick something from.
#[derive(Clone, Debug)]
enum Picker {
    /// Where to move an app's stream.
    Move { dir: Direction, index: u32 },
    /// Which profile a card should use.
    Profile { card: String },
}

#[derive(Clone, Debug)]
struct Choice {
    /// Device or profile name to apply.
    value: String,
    label: String,
    tag: Option<&'static str>,
    current: bool,
    available: bool,
}

/// Widgets we need to reach after construction.
struct Widgets {
    window: gtk::ApplicationWindow,
    root: gtk::Box,
    stack: gtk::Stack,
    title: gtk::Label,
    tabs: Vec<gtk::Label>,
    search: gtk::Entry,
    scroller: gtk::ScrolledWindow,
    list: gtk::ListBox,
    empty: gtk::Label,
    picker_title: gtk::Label,
    picker_subtitle: gtk::Label,
    picker_scroller: gtk::ScrolledWindow,
    picker_list: gtk::ListBox,
    status: gtk::Label,
    keys: gtk::Label,
}

#[derive(Default)]
struct State {
    snap: Snapshot,
    loaded: bool,
    tab: Option<Tab>,
    /// Items currently shown in the list, in row order.
    shown: Vec<Item>,
    picker: Option<Picker>,
    /// Choices currently shown on the picker page, in row order.
    choices: Vec<Choice>,
    /// An action's result is shown in the status line until then.
    message_until: Option<Instant>,
    loading: bool,
    /// Another reload was asked for while one was running.
    reload_again: bool,
    /// Volume / mute changes sent but not yet seen back from the server.
    pending: Vec<Pending>,
}

/// A change we've shown already but the server may not have applied yet. A
/// reload that raced it would otherwise snap the value back, and the next ←/→
/// would step from the stale value.
struct Pending {
    key: Key,
    volume: Option<u32>,
    muted: Option<bool>,
    since: Instant,
}

struct App {
    rt: tokio::runtime::Handle,
    jobs: mpsc::UnboundedSender<Job>,
    w: Widgets,
    state: RefCell<State>,
    /// A debounced reload is scheduled.
    reload_scheduled: Cell<bool>,
    /// Unspent fractional mouse-wheel movement (touchpads).
    wheel: Cell<f64>,
    meters: Option<Meters>,
}

/// Live level metering for every device.
struct Meters {
    tx: mpsc::UnboundedSender<meter::Reading>,
    /// Running captures by device name, with the source each one records.
    tasks: RefCell<HashMap<String, (String, tokio::task::JoinHandle<()>)>>,
    /// Highest peak per device since the last frame.
    peaks: RefCell<HashMap<String, f32>>,
    /// What each device's meter shows now (0 – 1), falling off smoothly.
    shown: RefCell<HashMap<String, f64>>,
    /// The meter widgets of the rows currently in the list.
    widgets: RefCell<Vec<(String, gtk::ListBoxRow, LevelBar)>>,
    last_frame: Cell<Instant>,
}

impl Drop for Meters {
    fn drop(&mut self) {
        for (_, (_, task)) in self.tasks.borrow_mut().drain() {
            task.abort();
        }
    }
}

impl App {
    fn build(gapp: &gtk::Application, rt: tokio::runtime::Handle, tab: Tab, meters: bool) -> Rc<Self> {
        use gtk::Orientation::{Horizontal, Vertical};

        let window = gui::window(gapp, crate::PROGRAM, "Sound");

        // ── list page ────────────────────────────────────────
        let title = label("Sound", &["title"]);
        title.set_hexpand(true);
        let tab_box = gtk::Box::new(Horizontal, 0);
        tab_box.add_css_class("tabs");
        tab_box.set_valign(gtk::Align::Center);
        let tabs: Vec<gtk::Label> = Tab::ALL
            .iter()
            .map(|t| {
                let l = label(t.title(), &["tab"]);
                l.set_tooltip_text(Some("Tab / Shift+Tab to switch"));
                tab_box.append(&l);
                l
            })
            .collect();
        let header = gtk::Box::new(Horizontal, 0);
        header.add_css_class("header");
        header.append(&title);
        header.append(&tab_box);

        let search = gtk::Entry::builder()
            .placeholder_text("Type to filter…")
            .hexpand(true)
            .build();
        search.add_css_class("search");

        // A click selects; a double click (or Enter) acts. The keyboard focus
        // stays in the search entry; rows are driven by ↑/↓.
        let (list, empty) = gui::list(&["items"], false);

        let scroller = scrolled(&list, &["items"]);

        let list_page = gtk::Box::new(Vertical, 0);
        list_page.add_css_class("list-page");
        list_page.append(&header);
        list_page.append(&search);
        list_page.append(&scroller);

        // ── picker page ──────────────────────────────────────
        let picker_title = label("", &["title"]);
        picker_title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let picker_subtitle = label("", &["subtitle"]);
        picker_subtitle.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let (picker_list, _) = gui::list(&["choices"], true);
        let picker_scroller = scrolled(&picker_list, &["choices"]);

        let picker = gtk::Box::new(Vertical, 0);
        picker.add_css_class("picker");
        picker.append(&picker_title);
        picker.append(&picker_subtitle);
        picker.append(&picker_scroller);

        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .transition_duration(120)
            .vexpand(true)
            .build();
        stack.add_named(&list_page, Some("list"));
        stack.add_named(&picker, Some("picker"));

        // ── status line ──────────────────────────────────────
        let status = label("loading…", &["status"]);
        status.set_hexpand(true);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let keys = label("", &["keys"]);
        let footer = gtk::Box::new(Horizontal, 0);
        footer.add_css_class("footer");
        footer.append(&status);
        footer.append(&keys);

        let root = gtk::Box::new(Vertical, 0);
        root.add_css_class("root");
        root.append(&stack);
        root.append(&footer);
        gui::set_content(&window, &root);

        // Results of actions come back from the worker on this channel.
        let (outcome_tx, outcome_rx) = mpsc::unbounded_channel();
        let jobs = pulse::spawn_worker(&rt, outcome_tx);
        let (reading_tx, reading_rx) = mpsc::unbounded_channel();
        let meters = meters.then(|| Meters {
            tx: reading_tx,
            tasks: RefCell::default(),
            peaks: RefCell::default(),
            shown: RefCell::default(),
            widgets: RefCell::default(),
            last_frame: Cell::new(Instant::now()),
        });

        let app = Rc::new(Self {
            rt,
            jobs,
            w: Widgets {
                window,
                root,
                stack,
                title,
                tabs,
                search,
                scroller,
                list,
                empty,
                picker_title,
                picker_subtitle,
                picker_scroller,
                picker_list,
                status,
                keys,
            },
            state: RefCell::default(),
            reload_scheduled: Cell::new(false),
            wheel: Cell::new(0.0),
            meters,
        });
        app.connect_signals();
        app.listen_outcomes(outcome_rx);
        app.listen_events();
        app.listen_meters(reading_rx);
        app.set_tab(tab);
        app
    }

    fn connect_signals(self: &Rc<Self>) {
        let w = &self.w;

        let this = self.clone();
        w.search.connect_changed(move |_| this.render(false));

        let this = self.clone();
        w.search.connect_activate(move |_| this.activate());

        // Double click acts. Counted on the list rather than on its rows: rows
        // are rebuilt whenever the server reports a change (which, with the
        // meters attached, happens often), and a row that's replaced between
        // the two clicks would never see the second one.
        let click = gtk::GestureClick::new();
        click.set_button(gdk::BUTTON_PRIMARY);
        let this = self.clone();
        click.connect_pressed(move |gesture, n_press, _, y| {
            if n_press != 2 {
                return;
            }
            let Some(row) = this.w.list.row_at_y(y as i32) else {
                return;
            };
            gesture.set_state(gtk::EventSequenceState::Claimed);
            this.w.list.select_row(Some(&row));
            this.activate();
        });
        w.list.add_controller(click);

        let this = self.clone();
        w.picker_list.connect_row_activated(move |list, row| {
            list.select_row(Some(row));
            this.choose();
        });

        for (tab, l) in Tab::ALL.iter().zip(&w.tabs) {
            let click = gtk::GestureClick::new();
            let (this, tab) = (self.clone(), *tab);
            click.connect_released(move |_, _, _, _| {
                this.close_picker();
                this.set_tab(tab);
            });
            l.add_controller(click);
        }

        // Capture phase, so shortcuts work no matter which widget has focus.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = self.clone();
        keys.connect_key_pressed(move |_, key, _, mods| {
            let picking = this.state.borrow().picker.is_some();
            let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
            let step = if mods.contains(gdk::ModifierType::SHIFT_MASK) {
                1
            } else {
                STEP
            };
            use gdk::Key as K;
            match key {
                K::Escape => this.escape(),
                K::Return | K::KP_Enter if picking => this.choose(),
                K::Down if picking => this.move_choice(1),
                K::Up if picking => this.move_choice(-1),
                K::Down => this.move_selection(1),
                K::Up => this.move_selection(-1),
                K::Page_Down if !picking => this.move_selection(5),
                K::Page_Up if !picking => this.move_selection(-5),
                K::Right if !picking => this.step_volume(step),
                K::Left if !picking => this.step_volume(-step),
                K::Tab if !picking => this.set_tab(this.tab().cycle(1)),
                K::ISO_Left_Tab if !picking => this.set_tab(this.tab().cycle(-1)),
                K::m | K::M if ctrl && !picking => this.toggle_mute(),
                K::p | K::P if ctrl && !picking => this.open_profile_of_selected(),
                K::F5 => this.load(),
                // Swallow Tab on the picker page so focus doesn't wander off.
                K::Tab | K::ISO_Left_Tab => {}
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        w.window.add_controller(keys);

        let this = Rc::downgrade(self);
        glib::timeout_add_local(REFRESH, move || {
            let Some(this) = this.upgrade() else {
                return glib::ControlFlow::Break;
            };
            this.load();
            glib::ControlFlow::Continue
        });
    }

    /// Reload whenever the sound server reports a change.
    fn listen_events(self: &Rc<Self>) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        pulse::spawn_subscriber(&self.rt, tx);
        let this = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while rx.recv().await.is_some() {
                let Some(this) = this.upgrade() else { break };
                this.schedule_load();
            }
        });
    }

    /// Show what came of each action, then refresh.
    fn listen_outcomes(self: &Rc<Self>, mut rx: mpsc::UnboundedReceiver<Outcome>) {
        let this = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Some(res) = rx.recv().await {
                let Some(this) = this.upgrade() else { break };
                match res {
                    Ok(Some(text)) => this.message(&text),
                    Ok(None) => {}
                    Err(e) => this.message(&format!("error: {e}")),
                }
                this.schedule_load();
            }
        });
    }

    /// Collect level readings and redraw the meters every frame.
    fn listen_meters(self: &Rc<Self>, mut rx: mpsc::UnboundedReceiver<meter::Reading>) {
        if self.meters.is_none() {
            return;
        }
        let this = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Some((device, peak)) = rx.recv().await {
                let Some(this) = this.upgrade() else { break };
                let Some(m) = &this.meters else { break };
                let mut peaks = m.peaks.borrow_mut();
                let p = peaks.entry(device).or_insert(0.0);
                *p = p.max(peak);
            }
        });
        let this = Rc::downgrade(self);
        glib::timeout_add_local(FRAME, move || {
            let Some(this) = this.upgrade() else {
                return glib::ControlFlow::Break;
            };
            this.draw_meters();
            glib::ControlFlow::Continue
        });
    }

    fn draw_meters(&self) {
        let Some(m) = &self.meters else {
            return;
        };
        let now = Instant::now();
        let dt = now.duration_since(m.last_frame.replace(now)).as_secs_f64();
        let peaks = std::mem::take(&mut *m.peaks.borrow_mut());
        let mut shown = m.shown.borrow_mut();
        // Jump up to a new peak at once, fall back gently.
        for (device, level) in shown.iter_mut() {
            let fresh = peaks.get(device).map_or(0.0, |p| meter::scale(*p));
            *level = fresh.max(*level - FALLOFF * dt).max(0.0);
        }
        for (device, peak) in &peaks {
            shown.entry(device.clone()).or_insert_with(|| meter::scale(*peak));
        }
        for (device, row, bar) in m.widgets.borrow().iter() {
            let level = shown.get(device).copied().unwrap_or(0.0);
            bar.set(level);
            let sounding = level >= SOUNDING;
            if row.has_css_class("sounding") != sounding {
                if sounding {
                    row.add_css_class("sounding");
                } else {
                    row.remove_css_class("sounding");
                }
            }
        }
    }

    /// Keep one capture running per device; stop those of devices that left.
    fn sync_meters(&self) {
        let Some(m) = &self.meters else {
            return;
        };
        let wanted: HashMap<String, String> = {
            let s = self.state.borrow();
            s.snap
                .outputs
                .iter()
                .chain(&s.snap.inputs)
                .map(|d| (d.name.clone(), d.meter_source.clone()))
                .collect()
        };
        let mut tasks = m.tasks.borrow_mut();
        tasks.retain(|device, (source, task)| {
            let keep = wanted.get(device) == Some(source) && !task.is_finished();
            if !keep {
                task.abort();
            }
            keep
        });
        for (device, source) in wanted {
            if let std::collections::hash_map::Entry::Vacant(slot) = tasks.entry(device) {
                let task = meter::spawn(&self.rt, slot.key().clone(), source.clone(), m.tx.clone());
                slot.insert((source, task));
            }
        }
        m.shown.borrow_mut().retain(|d, _| tasks.contains_key(d));
    }

    fn start(self: &Rc<Self>) {
        self.w.search.grab_focus();
        self.load();
    }

    /// Run `fut` on the tokio runtime and hand its result to `done` on the GTK
    /// main thread.
    fn spawn<T: Send + 'static>(&self, fut: impl Future<Output = T> + Send + 'static, done: impl FnOnce(T) + 'static) {
        let task = self.rt.spawn(fut);
        glib::spawn_future_local(async move {
            if let Ok(v) = task.await {
                done(v);
            }
        });
    }

    // ── loading ──────────────────────────────────────────────

    fn schedule_load(self: &Rc<Self>) {
        if self.reload_scheduled.replace(true) {
            return;
        }
        let this = self.clone();
        glib::timeout_add_local_once(DEBOUNCE, move || {
            this.reload_scheduled.set(false);
            this.load();
        });
    }

    fn load(self: &Rc<Self>) {
        {
            let mut s = self.state.borrow_mut();
            if s.loading {
                s.reload_again = true;
                return;
            }
            s.loading = true;
        }
        let this = self.clone();
        self.spawn(
            async { pulse::snapshot().await.map_err(|e| e.to_string()) },
            move |res| {
                let again = {
                    let mut s = this.state.borrow_mut();
                    s.loading = false;
                    std::mem::take(&mut s.reload_again)
                };
                match res {
                    Ok(snap) => this.apply(snap),
                    Err(e) => this.message(&format!("error: {e}")),
                }
                if again {
                    this.load();
                }
            },
        );
    }

    fn apply(self: &Rc<Self>, mut snap: Snapshot) {
        self.overlay_pending(&mut snap);
        let devices_changed = {
            let s = self.state.borrow();
            let names = |snap: &Snapshot| -> Vec<(String, String)> {
                snap.outputs
                    .iter()
                    .chain(&snap.inputs)
                    .map(|d| (d.name.clone(), d.meter_source.clone()))
                    .collect()
            };
            !s.loaded || names(&s.snap) != names(&snap)
        };
        let changed = {
            let mut s = self.state.borrow_mut();
            let changed = !s.loaded || s.snap != snap;
            s.snap = snap;
            s.loaded = true;
            changed
        };
        if changed {
            self.w.title.set_tooltip_text(Some(&self.state.borrow().snap.server));
            self.render(true);
            if self.state.borrow().picker.is_some() {
                self.render_picker(true);
            }
        }
        if devices_changed {
            self.sync_meters();
        }
        self.refresh_status();
    }

    /// Put our in-flight changes on top of a fresh snapshot; forget the ones
    /// the server has caught up with (or that are too old to still be coming).
    fn overlay_pending(&self, snap: &mut Snapshot) {
        let now = Instant::now();
        self.state.borrow_mut().pending.retain(|p| {
            if now.duration_since(p.since) > SETTLE {
                return false;
            }
            let Some((volume, muted)) = levels_mut(snap, &p.key) else {
                return false;
            };
            let mut waiting = false;
            if let Some(v) = p.volume.filter(|v| v != volume) {
                *volume = v;
                waiting = true;
            }
            if let Some(m) = p.muted.filter(|m| m != muted) {
                *muted = m;
                waiting = true;
            }
            waiting
        });
    }

    fn note_pending(&self, key: Key, volume: Option<u32>, muted: Option<bool>) {
        let mut s = self.state.borrow_mut();
        let since = Instant::now();
        if let Some(p) = s.pending.iter_mut().find(|p| p.key == key) {
            p.volume = volume.or(p.volume);
            p.muted = muted.or(p.muted);
            p.since = since;
        } else {
            s.pending.push(Pending {
                key,
                volume,
                muted,
                since,
            });
        }
    }

    // ── actions ──────────────────────────────────────────────

    fn submit(&self, action: Action, done: Option<String>) {
        let _ = self.jobs.send(Job { action, done });
    }

    /// Enter on the main list.
    fn activate(self: &Rc<Self>) {
        let Some(item) = self.selected_item() else {
            return;
        };
        match item {
            Item::Device(dev) => {
                if dev.default {
                    self.message(&format!("{} is already the default", dev.description));
                    return;
                }
                let arrow = match dev.dir {
                    Direction::Output => "output →",
                    Direction::Input => "input →",
                };
                // Show the switch right away; the reload confirms it.
                self.update_snap(|snap| {
                    let list = match dev.dir {
                        Direction::Output => &mut snap.outputs,
                        Direction::Input => &mut snap.inputs,
                    };
                    for d in list {
                        d.default = d.name == dev.name;
                    }
                });
                self.submit(
                    Action::SetDefault {
                        dir: dev.dir,
                        name: dev.name.clone(),
                    },
                    Some(format!("{arrow} {}", dev.description)),
                );
            }
            Item::Stream(s) => self.open_picker(Picker::Move {
                dir: s.dir,
                index: s.index,
            }),
            Item::Card(c) => self.open_picker(Picker::Profile { card: c.name }),
        }
    }

    /// ←/→ (and the mouse wheel): change the selected row's volume.
    fn step_volume(self: &Rc<Self>, delta: i32) {
        let Some(item) = self.selected_item() else {
            return;
        };
        let (current, key) = match &item {
            Item::Device(d) => (d.volume, item.key()),
            Item::Stream(s) => (s.volume, item.key()),
            Item::Card(_) => return,
        };
        let target = stepped(current, delta);
        if target == current {
            return;
        }
        self.note_pending(key.clone(), Some(target), None);
        self.update_snap(|snap| {
            if let Some((volume, _)) = levels_mut(snap, &key) {
                *volume = target;
            }
        });
        let action = match item {
            Item::Device(d) => Action::DeviceVolume {
                dir: d.dir,
                name: d.name,
                percent: target,
            },
            Item::Stream(s) => Action::StreamVolume {
                dir: s.dir,
                index: s.index,
                percent: target,
            },
            Item::Card(_) => return,
        };
        self.submit(action, None);
    }

    fn toggle_mute(self: &Rc<Self>) {
        let Some(item) = self.selected_item() else {
            return;
        };
        let (action, what) = match &item {
            Item::Device(d) => (
                Action::DeviceMute {
                    dir: d.dir,
                    name: d.name.clone(),
                    muted: !d.muted,
                },
                (!d.muted, d.description.clone()),
            ),
            Item::Stream(s) => (
                Action::StreamMute {
                    dir: s.dir,
                    index: s.index,
                    muted: !s.muted,
                },
                (!s.muted, s.app.clone()),
            ),
            Item::Card(_) => return,
        };
        let key = item.key();
        let muted = what.0;
        self.note_pending(key.clone(), None, Some(muted));
        self.update_snap(|snap| {
            if let Some((_, m)) = levels_mut(snap, &key) {
                *m = muted;
            }
        });
        let verb = if muted { "muted" } else { "unmuted" };
        self.submit(action, Some(format!("{verb} {}", what.1)));
    }

    /// Ctrl+P: the profile picker for the selected device's (or card row's) card.
    fn open_profile_of_selected(self: &Rc<Self>) {
        let card = match self.selected_item() {
            Some(Item::Device(d)) => d.card,
            Some(Item::Card(c)) => Some(c.name),
            _ => None,
        };
        let known = card
            .as_ref()
            .is_some_and(|name| self.state.borrow().snap.cards.iter().any(|c| &c.name == name));
        match card {
            Some(card) if known => self.open_picker(Picker::Profile { card }),
            _ => self.message("this device has no card profiles"),
        }
    }

    /// Apply a local change right away (so the UI keeps up with held keys);
    /// the next reload brings the server's view back.
    fn update_snap(self: &Rc<Self>, f: impl FnOnce(&mut Snapshot)) {
        f(&mut self.state.borrow_mut().snap);
        self.render(true);
        self.refresh_status();
    }

    // ── picker page ──────────────────────────────────────────

    fn open_picker(self: &Rc<Self>, picker: Picker) {
        self.state.borrow_mut().picker = Some(picker);
        self.render_picker(false);
        self.w.root.add_css_class("picking");
        self.w.stack.set_visible_child_name("picker");
        self.w.keys.set_text("Enter choose · Esc back");
        gtk::prelude::GtkWindowExt::set_focus(&self.w.window, None::<&gtk::Widget>);
    }

    fn close_picker(&self) {
        if self.state.borrow_mut().picker.take().is_none() {
            return;
        }
        self.w.root.remove_css_class("picking");
        self.w.stack.set_visible_child_name("list");
        self.w.keys.set_text(self.tab().keys());
        self.w.search.grab_focus();
        // GTK selects the whole entry on focus; keep typing where it was.
        self.w.search.set_position(-1);
    }

    /// Rebuild the picker's choices from the snapshot. Closes the picker if
    /// its subject went away (the app stopped, the card was unplugged).
    fn render_picker(self: &Rc<Self>, keep_selection: bool) {
        let prev = keep_selection
            .then(|| self.selected_choice().map(|c| c.value))
            .flatten();
        let Some(picker) = self.state.borrow().picker.clone() else {
            return;
        };
        let built = {
            let s = self.state.borrow();
            match &picker {
                Picker::Move { dir, index } => s
                    .snap
                    .streams
                    .iter()
                    .find(|st| st.dir == *dir && st.index == *index)
                    .map(|st| move_choices(&s.snap, st)),
                Picker::Profile { card } => s.snap.cards.iter().find(|c| &c.name == card).map(profile_choices),
            }
        };
        let Some((title, subtitle, choices)) = built else {
            self.close_picker();
            self.message("it went away");
            return;
        };

        self.w.picker_title.set_text(&title);
        self.w.picker_subtitle.set_text(&subtitle);
        self.w.picker_list.remove_all();
        for c in &choices {
            self.w.picker_list.append(&choice_row(c));
        }
        let idx = prev
            .and_then(|v| choices.iter().position(|c| c.value == v))
            .or_else(|| choices.iter().position(|c| c.current))
            .unwrap_or(0);
        self.state.borrow_mut().choices = choices;
        select_in(&self.w.picker_list, &self.w.picker_scroller, idx as i32);
    }

    /// Enter on the picker page.
    fn choose(self: &Rc<Self>) {
        let (Some(picker), Some(choice)) = (self.state.borrow().picker.clone(), self.selected_choice()) else {
            return;
        };
        self.close_picker();
        if choice.current {
            return;
        }
        match picker {
            Picker::Move { dir, index } => {
                let app = self.stream(dir, index).map(|s| s.app).unwrap_or_default();
                self.submit(
                    Action::MoveStream {
                        dir,
                        index,
                        device: choice.value,
                    },
                    Some(format!("{app} → {}", choice.label)),
                );
            }
            Picker::Profile { card } => {
                let name = self.card(&card).map(|c| c.description).unwrap_or_default();
                self.submit(
                    Action::SetProfile {
                        card,
                        profile: choice.value,
                    },
                    Some(format!("{name}: {}", choice.label)),
                );
            }
        }
    }

    fn move_choice(&self, delta: i32) {
        let len = self.state.borrow().choices.len() as i32;
        if len == 0 {
            return;
        }
        let cur = self.w.picker_list.selected_row().map_or(0, |r| r.index());
        select_in(
            &self.w.picker_list,
            &self.w.picker_scroller,
            (cur + delta).rem_euclid(len),
        );
    }

    fn selected_choice(&self) -> Option<Choice> {
        let row = self.w.picker_list.selected_row()?;
        self.state.borrow().choices.get(row.index() as usize).cloned()
    }

    // ── navigation ───────────────────────────────────────────

    /// Esc backs out one level: picker → the window.
    fn escape(self: &Rc<Self>) {
        if self.state.borrow().picker.is_some() {
            self.close_picker();
        } else {
            self.w.window.close();
        }
    }

    fn tab(&self) -> Tab {
        self.state.borrow().tab.unwrap_or(Tab::Output)
    }

    fn set_tab(self: &Rc<Self>, tab: Tab) {
        let same = self.state.borrow().tab == Some(tab);
        self.state.borrow_mut().tab = Some(tab);
        for (t, l) in Tab::ALL.iter().zip(&self.w.tabs) {
            if *t == tab {
                l.add_css_class("active");
            } else {
                l.remove_css_class("active");
            }
        }
        for t in Tab::ALL {
            self.w.root.remove_css_class(&t.title().to_lowercase());
        }
        self.w.root.add_css_class(&tab.title().to_lowercase());
        self.w.keys.set_text(tab.keys());
        if !same {
            self.render(false);
            self.refresh_status();
        }
    }

    fn move_selection(&self, delta: i32) {
        let len = self.state.borrow().shown.len() as i32;
        if len == 0 {
            return;
        }
        let cur = self.w.list.selected_row().map_or(0, |r| r.index());
        // Wrap around for single steps; page keys stop at the ends.
        let next = if delta.abs() == 1 {
            (cur + delta).rem_euclid(len)
        } else {
            (cur + delta).clamp(0, len - 1)
        };
        select_in(&self.w.list, &self.w.scroller, next);
    }

    fn selected_item(&self) -> Option<Item> {
        let row = self.w.list.selected_row()?;
        self.state.borrow().shown.get(row.index() as usize).cloned()
    }

    fn select_key(&self, key: &Key) {
        let idx = self.state.borrow().shown.iter().position(|i| &i.key() == key);
        if let Some(idx) = idx {
            select_in(&self.w.list, &self.w.scroller, idx as i32);
        }
    }

    fn stream(&self, dir: Direction, index: u32) -> Option<Stream> {
        let s = self.state.borrow();
        s.snap
            .streams
            .iter()
            .find(|st| st.dir == dir && st.index == index)
            .cloned()
    }

    fn card(&self, name: &str) -> Option<Card> {
        self.state.borrow().snap.cards.iter().find(|c| c.name == name).cloned()
    }

    /// Mouse wheel over a row's volume meter.
    fn wheel_volume(self: &Rc<Self>, key: &Key, dy: f64) {
        self.select_key(key);
        // Touchpads send many small deltas: act on whole notches only.
        let acc = self.wheel.get() - dy;
        let notches = acc.trunc();
        self.wheel.set(acc - notches);
        if notches != 0.0 {
            self.step_volume(notches as i32 * WHEEL_STEP);
        }
    }

    // ── rendering ────────────────────────────────────────────

    /// Rebuild the list for the current tab and filter. With
    /// `keep_selection`, the previously selected row stays selected if it's
    /// still shown; otherwise the first row (or the default device) is.
    fn render(self: &Rc<Self>, keep_selection: bool) {
        let prev = keep_selection.then(|| self.selected_item().map(|i| i.key())).flatten();
        let needle = self.w.search.text().to_lowercase();
        let tab = self.tab();

        let (items, total, loaded) = {
            let s = self.state.borrow();
            let all: Vec<Item> = match tab {
                Tab::Output => s.snap.outputs.iter().cloned().map(Item::Device).collect(),
                Tab::Input => s.snap.inputs.iter().cloned().map(Item::Device).collect(),
                Tab::Apps => s.snap.streams.iter().cloned().map(Item::Stream).collect(),
                Tab::Cards => s.snap.cards.iter().cloned().map(Item::Card).collect(),
            };
            let total = all.len();
            let items: Vec<Item> = all
                .into_iter()
                .filter(|i| needle.is_empty() || haystack(&s.snap, i).contains(&needle))
                .collect();
            (items, total, s.loaded)
        };

        self.w.empty.set_text(if !loaded {
            "Loading…"
        } else if total > 0 {
            "Nothing matches"
        } else {
            match tab {
                Tab::Output => "No output devices",
                Tab::Input => "No input devices",
                Tab::Apps => "No app is playing or recording right now",
                Tab::Cards => "No sound cards",
            }
        });

        self.w.list.remove_all();
        if let Some(m) = &self.meters {
            m.widgets.borrow_mut().clear();
        }
        {
            let s = self.state.borrow();
            for item in &items {
                let row = match item {
                    Item::Device(d) => self.device_row(d),
                    Item::Stream(st) => self.stream_row(&s.snap, st),
                    Item::Card(c) => card_row(c),
                };
                self.w.list.append(&row);
            }
        }

        let idx = prev
            .and_then(|p| items.iter().position(|i| i.key() == p))
            .or_else(|| {
                // On a fresh list, start on the current default device.
                items
                    .iter()
                    .position(|i| matches!(i, Item::Device(d) if d.default))
                    .filter(|_| needle.is_empty())
            })
            .unwrap_or(0);
        self.state.borrow_mut().shown = items;
        select_in(&self.w.list, &self.w.scroller, idx as i32);
    }

    fn device_row(self: &Rc<Self>, dev: &Device) -> gtk::ListBoxRow {
        let (row, content) = list_row(&["device"]);
        for (on, class) in [(dev.default, "default"), (dev.muted, "muted"), (dev.running, "running")] {
            if on {
                row.add_css_class(class);
            }
        }
        row.set_tooltip_text(Some(&dev.name));

        let name = label(&dev.description, &["name"]);
        name.set_hexpand(true);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        content.append(&name);

        for (text, class) in [
            (dev.default.then_some("default"), "default"),
            (dev.codec.as_deref(), "codec"),
            (dev.kind.as_deref(), "kind"),
            (dev.bus.as_deref(), "bus"),
        ] {
            if let Some(text) = text {
                content.append(&label(text, &["tag", class]));
            }
        }
        let level = self.meters.as_ref().map(|m| {
            let bar = LevelBar::new();
            bar.set(m.shown.borrow().get(&dev.name).copied().unwrap_or(0.0));
            m.widgets
                .borrow_mut()
                .push((dev.name.clone(), row.clone(), bar.clone()));
            bar
        });
        let key = Key::Device(dev.dir, dev.name.clone());
        content.append(&self.volume_control(key, dev.volume, dev.muted, level.as_ref()));
        row
    }

    fn stream_row(self: &Rc<Self>, snap: &Snapshot, st: &Stream) -> gtk::ListBoxRow {
        let (row, content) = list_row(&["stream"]);
        row.add_css_class(match st.dir {
            Direction::Output => "playback",
            Direction::Input => "recording",
        });
        for (on, class) in [(!st.corked, "running"), (st.corked, "paused"), (st.muted, "muted")] {
            if on {
                row.add_css_class(class);
            }
        }
        if let Some(media) = &st.media {
            row.set_tooltip_text(Some(media));
        }

        let name = label(&st.app, &["name"]);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        content.append(&name);

        let media = label(st.media.as_deref().unwrap_or(""), &["media"]);
        media.set_hexpand(true);
        media.set_ellipsize(gtk::pango::EllipsizeMode::End);
        content.append(&media);

        if st.corked {
            content.append(&label("paused", &["tag", "paused"]));
        }
        let arrow = match st.dir {
            Direction::Output => "→",
            Direction::Input => "←",
        };
        let target = snap
            .device(st.dir, st.device)
            .map_or_else(|| format!("#{}", st.device), |d| d.description.clone());
        let tag = label(&format!("{arrow} {target}"), &["tag", "target"]);
        tag.set_ellipsize(gtk::pango::EllipsizeMode::End);
        tag.set_max_width_chars(18);
        content.append(&tag);

        content.append(&self.volume_control(Key::Stream(st.dir, st.index), st.volume, st.muted, None));
        row
    }

    /// A volume meter and its percentage; the wheel over it changes the
    /// volume. A live signal `level` bar, if given, goes under the volume bar.
    fn volume_control(self: &Rc<Self>, key: Key, volume: u32, muted: bool, level: Option<&LevelBar>) -> gtk::Box {
        let control = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        control.add_css_class("volume");
        control.set_valign(gtk::Align::Center);

        let bar = gtk::ProgressBar::new();
        bar.set_fraction((volume.min(100) as f64) / 100.0);
        bar.set_valign(gtk::Align::Center);
        let text = label(if muted { "mute" } else { "" }, &["percent"]);
        if !muted {
            text.set_text(&format!("{volume}%"));
        }
        // Width for "150%", so meters line up across rows.
        text.set_width_chars(4);
        text.set_xalign(1.0);
        for w in [bar.upcast_ref::<gtk::Widget>(), text.upcast_ref()] {
            if muted {
                w.add_css_class("muted");
            }
            if volume > 100 {
                w.add_css_class("over");
            }
        }
        let bars = gtk::Box::new(gtk::Orientation::Vertical, 0);
        bars.add_css_class("bars");
        bars.set_valign(gtk::Align::Center);
        bars.append(&bar);
        if let Some(level) = level {
            bars.append(&level.track);
        }
        control.append(&bars);
        control.append(&text);
        control.set_tooltip_text(Some("←/→ or scroll to change · Ctrl+M to mute"));

        let wheel = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::VERTICAL | gtk::EventControllerScrollFlags::DISCRETE,
        );
        let this = Rc::downgrade(self);
        wheel.connect_scroll(move |_, _, dy| {
            if let Some(this) = this.upgrade() {
                this.wheel_volume(&key, dy);
            }
            glib::Propagation::Stop
        });
        control.add_controller(wheel);
        control
    }

    // ── status line ──────────────────────────────────────────

    /// Show an action's result for a few seconds, then go back to the summary.
    fn message(self: &Rc<Self>, text: &str) {
        self.state.borrow_mut().message_until = Some(Instant::now() + MESSAGE);
        self.w.status.set_text(text);
        self.w.root.add_css_class("message");
        let this = Rc::downgrade(self);
        glib::timeout_add_local_once(MESSAGE + Duration::from_millis(10), move || {
            if let Some(this) = this.upgrade() {
                this.refresh_status();
            }
        });
    }

    fn refresh_status(&self) {
        let until = self.state.borrow().message_until;
        if until.is_some_and(|t| Instant::now() < t) {
            return;
        }
        self.state.borrow_mut().message_until = None;
        self.w.root.remove_css_class("message");
        self.w.status.set_text(&self.summary());
    }

    /// Current default output and input, with their volumes.
    fn summary(&self) -> String {
        let s = self.state.borrow();
        if !s.loaded {
            return "loading…".into();
        }
        let part = |dir: Direction, what: &str| match s.snap.default_device(dir) {
            Some(d) if d.muted => format!("{what}: {} (muted)", d.description),
            Some(d) => format!("{what}: {} {}%", d.description, d.volume),
            None => format!("{what}: none"),
        };
        match self.tab() {
            Tab::Output => part(Direction::Output, "out"),
            Tab::Input => part(Direction::Input, "in"),
            Tab::Apps => {
                let playing = s
                    .snap
                    .streams
                    .iter()
                    .filter(|st| st.dir == Direction::Output && !st.corked)
                    .count();
                let recording = s.snap.streams.iter().filter(|st| st.dir == Direction::Input).count();
                format!("{playing} playing · {recording} recording")
            }
            Tab::Cards => {
                let active = s.snap.cards.iter().filter(|c| c.active != "off").count();
                format!("{active} of {} cards active", s.snap.cards.len())
            }
        }
    }
}

/// A live signal level: a `.level` track with a `.fill` inside, sized in code
/// (everything else about it is CSS).
#[derive(Clone)]
struct LevelBar {
    track: gtk::Box,
    fill: gtk::Box,
}

impl LevelBar {
    fn new() -> Self {
        let track = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        track.add_css_class("level");
        let fill = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        fill.add_css_class("fill");
        fill.set_halign(gtk::Align::Start);
        track.append(&fill);
        Self { track, fill }
    }

    /// Show `level` (0 – 1) of the track's width.
    fn set(&self, level: f64) {
        let width = match self.track.width() {
            0 => 90, // not laid out yet: the default theme's width
            w => w,
        };
        let px = (level * width as f64).round() as i32;
        if self.fill.width_request() != px {
            self.fill.set_size_request(px, -1);
        }
    }
}

/// The volume and mute flag of the device or stream `key` names.
fn levels_mut<'a>(snap: &'a mut Snapshot, key: &Key) -> Option<(&'a mut u32, &'a mut bool)> {
    match key {
        Key::Device(dir, name) => {
            let list = match dir {
                Direction::Output => &mut snap.outputs,
                Direction::Input => &mut snap.inputs,
            };
            list.iter_mut()
                .find(|d| &d.name == name)
                .map(|d| (&mut d.volume, &mut d.muted))
        }
        Key::Stream(dir, index) => snap
            .streams
            .iter_mut()
            .find(|s| s.dir == *dir && s.index == *index)
            .map(|s| (&mut s.volume, &mut s.muted)),
        Key::Card(_) => None,
    }
}

/// `current` moved by `delta`, snapped to multiples of the step and kept in range.
fn stepped(current: u32, delta: i32) -> u32 {
    let step = delta.unsigned_abs();
    let cur = current;
    let next = if delta > 0 {
        (cur / step + 1) * step
    } else if cur == 0 {
        0
    } else {
        (cur.div_ceil(step) - 1) * step
    };
    next.min(MAX_VOLUME)
}

/// Lowercased text a row can be found by.
fn haystack(snap: &Snapshot, item: &Item) -> String {
    match item {
        Item::Device(d) => [
            Some(d.description.as_str()),
            Some(d.name.as_str()),
            d.kind.as_deref(),
            d.bus.as_deref(),
            d.codec.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" "),
        Item::Stream(s) => {
            let target = snap.device(s.dir, s.device).map(|d| d.description.as_str());
            [Some(s.app.as_str()), s.media.as_deref(), target]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ")
        }
        Item::Card(c) => format!("{} {} {}", c.description, c.name, c.active_description()),
    }
    .to_lowercase()
}

fn move_choices(snap: &Snapshot, st: &Stream) -> (String, String, Vec<Choice>) {
    let title = match st.dir {
        Direction::Output => format!("Play {} on…", st.app),
        Direction::Input => format!("Record {} from…", st.app),
    };
    let subtitle = st.media.clone().unwrap_or_default();
    let choices = snap
        .devices(st.dir)
        .iter()
        .map(|d| Choice {
            value: d.name.clone(),
            label: d.description.clone(),
            tag: if d.index == st.device {
                Some("current")
            } else if d.default {
                Some("default")
            } else {
                None
            },
            current: d.index == st.device,
            available: true,
        })
        .collect();
    (title, subtitle, choices)
}

fn profile_choices(card: &Card) -> (String, String, Vec<Choice>) {
    let title = format!("Profile for {}", card.description);
    let subtitle = card.name.clone();
    let choices = card
        .profiles
        .iter()
        .map(|p| Choice {
            value: p.name.clone(),
            label: p.description.clone(),
            tag: if p.name == card.active {
                Some("current")
            } else if !p.available {
                Some("unplugged")
            } else {
                None
            },
            current: p.name == card.active,
            available: p.available,
        })
        .collect();
    (title, subtitle, choices)
}

fn card_row(card: &Card) -> gtk::ListBoxRow {
    let (row, content) = list_row(&["card"]);
    if card.active == "off" {
        row.add_css_class("off");
    } else {
        row.add_css_class("active");
    }
    row.set_tooltip_text(Some(&card.name));

    let name = label(&card.description, &["name"]);
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    content.append(&name);

    let profile = label(card.active_description(), &["profile"]);
    profile.set_hexpand(true);
    profile.set_xalign(1.0);
    profile.set_ellipsize(gtk::pango::EllipsizeMode::End);
    content.append(&profile);

    if let Some(bus) = &card.bus {
        content.append(&label(bus, &["tag", "bus"]));
    }
    row
}

fn choice_row(choice: &Choice) -> gtk::ListBoxRow {
    let (row, content) = list_row(&["choice"]);
    if choice.current {
        row.add_css_class("current");
    }
    if !choice.available {
        row.add_css_class("unavailable");
    }
    let name = label(&choice.label, &["name"]);
    name.set_hexpand(true);
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    content.append(&name);
    if let Some(tag) = choice.tag {
        content.append(&label(tag, &["tag", tag]));
    }
    row
}

#[cfg(test)]
mod tests {
    use super::stepped;

    #[test]
    fn volume_steps_snap_to_the_grid() {
        assert_eq!(stepped(98, 5), 100);
        assert_eq!(stepped(100, 5), 105);
        assert_eq!(stepped(98, -5), 95);
        assert_eq!(stepped(95, -5), 90);
        assert_eq!(stepped(3, -5), 0);
        assert_eq!(stepped(0, -5), 0);
        assert_eq!(stepped(44, 1), 45);
        assert_eq!(stepped(44, -1), 43);
        assert_eq!(stepped(148, 5), 150);
        assert_eq!(stepped(150, 5), 150);
    }
}
