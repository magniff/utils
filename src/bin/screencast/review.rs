//! What a click on the bar icon opens while recording: a panel with the time
//! so far and a Stop button. Once stopped and the file is finished, the same
//! window turns into the trimmer: the recording, and a timeline whose start
//! and end handles can be dragged, the preview following the handle, and
//! the name to save it as. Save keeps what's selected (all of it, if
//! nothing's cut off) under that name; Esc leaves the recording as it was.

use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use gtk::prelude::*;
use gtk::{gdk, glib};

use crate::record::{self, Current};
use crate::runtime;
use crate::trim::Request;
use utils::gui::{self, hbox, label, set_class, vbox};
use utils::lock::Acquired;
use utils::paths;

/// Elapsed time refresh, and how often we look whether the recorder's gone.
const TICK: Duration = Duration::from_millis(250);
const POLL: Duration = Duration::from_millis(100);
/// How close (px) a press must be to a handle to grab it.
const GRAB: f64 = 14.0;
const HANDLE_WIDTH: f64 = 10.0;
/// The shortest selection, in µs.
const MIN_LENGTH: i64 = 100_000;
/// Seeking right to the end shows no frame; stop a frame short of it.
const END_GUARD: i64 = 20_000;
/// Start and end this close to the edges (µs) count as "keep it whole".
const EDGE: i64 = 20_000;
const PREVIEW: (i32, i32) = (960, 540);
/// How long Discard stays armed for the second press.
const ARMED: Duration = Duration::from_secs(3);

pub struct Options {
    pub style: PathBuf,
    /// The recorder's pid.
    pub recorder: Option<i32>,
    pub current: Option<Current>,
}

/// Runs until the window closes; returns the cut to make, if Save was
/// chosen with something cut off. (The caller makes it, after the window
/// has gone.)
pub fn run(opts: Options) -> Option<Request> {
    let style = opts.style.clone();
    let request: Rc<RefCell<Option<Request>>> = Rc::default();
    let result = request.clone();
    gui::run(crate::PROGRAM, &style, move |gapp| {
        let review = Review::build(gapp, opts, result);
        (review.window.clone(), review)
    });
    request.take()
}

enum Stage {
    Recording,
    Finishing,
    Trim(Rc<Trimmer>),
}

struct Review {
    window: gtk::ApplicationWindow,
    recorder: Option<i32>,
    current: Option<Current>,
    request: Rc<RefCell<Option<Request>>>,
    elapsed: gtk::Label,
    stage: RefCell<Stage>,
}

/// What a key press on the window should do, decided before acting so the
/// stage isn't borrowed while it changes.
enum KeyAction {
    Close,
    Stop,
    Trim(Rc<Trimmer>),
    Swallow,
    Pass,
}

impl Review {
    fn build(gapp: &gtk::Application, opts: Options, request: Rc<RefCell<Option<Request>>>) -> Rc<Self> {
        let window = gui::window(gapp, crate::PROGRAM, "Screencast");
        let review = Rc::new(Review {
            window,
            recorder: opts.recorder,
            current: opts.current,
            request,
            elapsed: label("", &["elapsed"]),
            stage: RefCell::new(Stage::Recording),
        });
        review.show_recording();
        review.connect_signals();
        review
    }

    fn connect_signals(self: &Rc<Self>) {
        // Capture phase, so shortcuts work no matter which widget has focus.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, mods| {
            let Some(this) = this.upgrade() else {
                return glib::Propagation::Proceed;
            };
            use gdk::Key as K;
            let action = match &*this.stage.borrow() {
                Stage::Recording => match key {
                    K::Escape | K::q => KeyAction::Close,
                    K::Return | K::KP_Enter | K::space => KeyAction::Stop,
                    _ => KeyAction::Pass,
                },
                // The file is being finished: nothing to do but wait.
                Stage::Finishing => KeyAction::Swallow,
                Stage::Trim(t) => KeyAction::Trim(t.clone()),
            };
            match action {
                KeyAction::Close => this.window.close(),
                KeyAction::Stop => this.stop(),
                KeyAction::Trim(t) if t.key(key, mods) => {}
                KeyAction::Swallow => {}
                KeyAction::Trim(_) | KeyAction::Pass => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.window.add_controller(keys);

        // However the window goes (Esc, the bar toggle's SIGTERM), a
        // recording under review is kept as it is and reported.
        let this = Rc::downgrade(self);
        self.window.connect_close_request(move |_| {
            if let Some(this) = this.upgrade() {
                let trimmer = match &*this.stage.borrow() {
                    Stage::Trim(t) => Some(t.clone()),
                    _ => None,
                };
                if let Some(t) = trimmer {
                    t.on_close();
                }
            }
            glib::Propagation::Proceed
        });
    }

    fn file_line(&self) -> String {
        match &self.current {
            Some(c) if c.summary.is_empty() => paths::tilde(&c.path),
            Some(c) => format!("{} → {}", c.summary, paths::tilde(&c.path)),
            None => String::new(),
        }
    }

    // ── recording ───────────────────────────────────────────

    fn show_recording(self: &Rc<Self>) {
        let root = vbox(&["root", "recording"]);
        let header = hbox(&["header"]);
        let dot = hbox(&["dot"]);
        dot.set_valign(gtk::Align::Center);
        let title = label("Recording", &["title"]);
        title.set_hexpand(true);
        header.append(&dot);
        header.append(&title);
        header.append(&self.elapsed);
        let subtitle = label(&self.file_line(), &["subtitle"]);
        subtitle.set_ellipsize(gtk::pango::EllipsizeMode::Middle);

        let this = Rc::downgrade(self);
        let (stop, _) = gui::action(&["stop"], "Stop recording", Some("Enter"), move || {
            if let Some(this) = this.upgrade() {
                this.stop();
            }
        });
        stop.prepend(&hbox(&["square"]));

        let footer = hbox(&["footer"]);
        let status = label("then trim it", &["status"]);
        status.set_hexpand(true);
        footer.append(&status);
        footer.append(&label("Enter stop · Esc keep recording", &["keys"]));

        root.append(&header);
        root.append(&subtitle);
        root.append(&stop);
        root.append(&footer);
        gui::set_content(&self.window, &root);
        self.tick();

        let this = Rc::downgrade(self);
        glib::timeout_add_local(TICK, move || {
            let Some(this) = this.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if !matches!(*this.stage.borrow(), Stage::Recording) {
                return glib::ControlFlow::Break;
            }
            this.tick();
            // Stopped some other way (`--stop`, wf-recorder died): nothing
            // left here to do.
            if matches!(runtime::acquire("record"), Ok(Acquired::Mine(_))) {
                this.window.close();
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }

    fn tick(&self) {
        let started = self.current.as_ref().map(|c| c.started);
        let elapsed = started
            .and_then(|s| SystemTime::now().duration_since(s).ok())
            .unwrap_or_default();
        self.elapsed.set_text(&record::duration(elapsed));
    }

    fn stop(self: &Rc<Self>) {
        if !matches!(*self.stage.borrow(), Stage::Recording) {
            return;
        }
        if self.recorder.is_none() {
            self.window.close();
            return;
        }
        // SIGUSR1: stop without the "saved" notification; we report it.
        runtime::signal(self.recorder, libc::SIGUSR1);
        *self.stage.borrow_mut() = Stage::Finishing;

        let root = vbox(&["root", "finishing"]);
        root.append(&label("Finishing the recording…", &["title"]));
        let subtitle = label(&self.file_line(), &["subtitle"]);
        subtitle.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        root.append(&subtitle);
        gui::set_content(&self.window, &root);

        let this = Rc::downgrade(self);
        glib::timeout_add_local(POLL, move || {
            let Some(this) = this.upgrade() else {
                return glib::ControlFlow::Break;
            };
            // The recorder lets go of its lock once the file is complete.
            if matches!(runtime::acquire("record"), Ok(Acquired::Mine(_))) {
                this.finished();
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }

    fn finished(self: &Rc<Self>) {
        let path = self.current.as_ref().map(|c| c.path.clone());
        // No file means it failed, and the recorder has said so already.
        let Some(path) = path.filter(|p| fs::metadata(p).is_ok_and(|m| m.len() > 0)) else {
            self.window.close();
            return;
        };
        let trimmer = Trimmer::build(self.window.clone(), path, self.request.clone());
        gui::set_content(&self.window, &trimmer.root);
        *self.stage.borrow_mut() = Stage::Trim(trimmer);
    }
}

// ── trimmer ─────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Grab {
    Start,
    End,
    Playhead,
}

#[derive(Default)]
struct TrimState {
    /// All in µs; the duration is 0 until the file has been read.
    duration: i64,
    start: i64,
    end: i64,
    playhead: i64,
    /// What's being dragged, and how far from it (px) it was grabbed.
    drag: Option<(Grab, f64)>,
    discard_armed: bool,
    /// Why the name can't be saved under, until it's changed.
    name_error: Option<String>,
    /// Kept, trimmed or discarded: reported already.
    resolved: bool,
}

struct Trimmer {
    path: PathBuf,
    /// Where Save leaves its request for a cut.
    request: Rc<RefCell<Option<Request>>>,
    window: gtk::ApplicationWindow,
    root: gtk::Box,
    media: gtk::MediaFile,
    track: gtk::DrawingArea,
    left: gtk::Box,
    right: gtk::Box,
    selection: gtk::Box,
    start_handle: gtk::Box,
    end_handle: gtk::Box,
    playhead: gtk::Box,
    start_label: gtk::Label,
    end_label: gtk::Label,
    length_label: gtk::Label,
    status: gtk::Label,
    /// The name to save as, without the extension.
    name: gtk::Entry,
    timeline: gtk::Overlay,
    discard: gtk::Box,
    discard_label: gtk::Label,
    st: RefCell<TrimState>,
    /// The latest position asked for while a seek was still under way.
    pending_seek: Cell<Option<i64>>,
}

impl Trimmer {
    fn build(window: gtk::ApplicationWindow, path: PathBuf, request: Rc<RefCell<Option<Request>>>) -> Rc<Self> {
        // Sound and all, if it was recorded with some.
        let media = gtk::MediaFile::for_filename(&path);

        let root = vbox(&["root", "trim"]);
        let header = hbox(&["header"]);
        let title = label("Trim", &["title"]);
        title.set_hexpand(true);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let file = label(&name, &["file"]);
        file.set_valign(gtk::Align::Center);
        header.append(&title);
        header.append(&file);

        let picture = gtk::Picture::for_paintable(&media);
        picture.set_content_fit(gtk::ContentFit::Contain);
        picture.set_can_shrink(true);
        picture.set_size_request(PREVIEW.0, PREVIEW.1);
        // A picture asks for the video's own size (all of a 4K screen) as its
        // natural size; a scrolled window that never scrolls and doesn't pass
        // that on keeps the panel to the preview's size.
        let frame = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_width(false)
            .propagate_natural_height(false)
            .child(&picture)
            .build();
        let preview = vbox(&["preview"]);
        preview.set_overflow(gtk::Overflow::Hidden);
        preview.append(&frame);

        let times = hbox(&["times"]);
        let start_label = label("", &["time", "start"]);
        let length_label = label("loading…", &["length"]);
        length_label.set_hexpand(true);
        length_label.set_xalign(0.5);
        let end_label = label("", &["time", "end"]);
        end_label.set_xalign(1.0);
        times.append(&start_label);
        times.append(&length_label);
        times.append(&end_label);

        let track = gtk::DrawingArea::new();
        track.add_css_class("track");
        track.set_hexpand(true);
        let timeline = gtk::Overlay::new();
        timeline.add_css_class("timeline");
        // It has the keyboard, unless the name is being typed.
        timeline.set_focusable(true);
        timeline.set_child(Some(&track));
        let part = |classes: &[&str]| {
            let b = hbox(classes);
            b.set_halign(gtk::Align::Start);
            b.set_valign(gtk::Align::Fill);
            b.set_can_target(false);
            b.set_visible(false);
            timeline.add_overlay(&b);
            b
        };
        let left = part(&["outside", "left"]);
        let right = part(&["outside", "right"]);
        let selection = part(&["selection"]);
        let playhead = part(&["playhead"]);
        let start_handle = part(&["handle", "start"]);
        let end_handle = part(&["handle", "end"]);

        let actions = hbox(&["actions"]);
        let footer = hbox(&["footer"]);
        let status = label("", &["status"]);
        status.set_hexpand(true);
        footer.append(&status);
        footer.append(&label(
            "Space play · ←→ seek · [ ] set start / end · Esc keep as is",
            &["keys"],
        ));

        // The name to save as: the recording's own, until it's changed.
        let name = gtk::Entry::new();
        name.add_css_class("name");
        name.set_text(path.file_stem().map(|s| s.to_string_lossy()).as_deref().unwrap_or(""));
        name.set_width_chars(30);
        name.set_tooltip_text(Some("The name to save the recording as"));
        let save_as = hbox(&["save-as"]);
        save_as.append(&name);
        let ext = label(".mp4", &["ext"]);
        ext.set_valign(gtk::Align::Center);
        save_as.append(&ext);

        root.append(&header);
        root.append(&preview);
        root.append(&times);
        root.append(&timeline);
        root.append(&actions);
        root.append(&footer);

        // The buttons need the trimmer, which needs the discard button.
        let t = Rc::new_cyclic(|weak: &std::rc::Weak<Trimmer>| {
            let w = weak.clone();
            let (discard, discard_label) = gui::action(&["discard"], "Discard", Some("Del"), move || {
                if let Some(t) = w.upgrade() {
                    t.discard();
                }
            });
            let w = weak.clone();
            let (save, _) = gui::action(&["save", "primary"], "Save", Some("Enter"), move || {
                if let Some(t) = w.upgrade() {
                    t.save();
                }
            });
            discard.set_hexpand(false);
            let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            spacer.set_hexpand(true);
            actions.append(&discard);
            actions.append(&spacer);
            actions.append(&save_as);
            actions.append(&save);
            Trimmer {
                path,
                request,
                window,
                root,
                media,
                track,
                left,
                right,
                selection,
                start_handle,
                end_handle,
                playhead,
                start_label,
                end_label,
                length_label,
                status,
                name,
                timeline: timeline.clone(),
                discard,
                discard_label,
                st: RefCell::default(),
                pending_seek: Cell::new(None),
            }
        });
        t.connect(&timeline);
        t.timeline.grab_focus();
        t.media_ready();
        t.render();
        t
    }

    fn connect(self: &Rc<Self>, timeline: &gtk::Overlay) {
        let this = Rc::downgrade(self);
        self.name.connect_changed(move |_| {
            if let Some(t) = this.upgrade()
                && t.st.borrow_mut().name_error.take().is_some()
            {
                t.render();
            }
        });

        let drag = gtk::GestureDrag::new();
        drag.set_button(gdk::BUTTON_PRIMARY);
        let this = Rc::downgrade(self);
        drag.connect_drag_begin(move |_, x, _| {
            if let Some(t) = this.upgrade() {
                t.drag_begin(x);
            }
        });
        let this = Rc::downgrade(self);
        drag.connect_drag_update(move |g, dx, _| {
            if let (Some(t), Some((x, _))) = (this.upgrade(), g.start_point()) {
                t.drag_to(x + dx);
            }
        });
        let this = Rc::downgrade(self);
        drag.connect_drag_end(move |_, _, _| {
            if let Some(t) = this.upgrade() {
                t.st.borrow_mut().drag = None;
            }
        });
        timeline.add_controller(drag);

        let this = Rc::downgrade(self);
        self.track.connect_resize(move |_, _, _| {
            if let Some(t) = this.upgrade() {
                t.render();
            }
        });

        let media = &self.media;
        let this = Rc::downgrade(self);
        media.connect_prepared_notify(move |_| {
            if let Some(t) = this.upgrade() {
                t.media_ready();
            }
        });
        let this = Rc::downgrade(self);
        media.connect_duration_notify(move |_| {
            if let Some(t) = this.upgrade() {
                t.media_ready();
            }
        });
        let this = Rc::downgrade(self);
        media.connect_timestamp_notify(move |_| {
            if let Some(t) = this.upgrade() {
                t.on_timestamp();
            }
        });
        let this = Rc::downgrade(self);
        media.connect_seeking_notify(move |m| {
            if let Some(t) = this.upgrade().filter(|_| !m.is_seeking()) {
                t.flush_seek();
            }
        });
        let this = Rc::downgrade(self);
        media.connect_ended_notify(move |m| {
            // Played through to the very end: go round again.
            if let Some(t) = this.upgrade().filter(|_| m.is_ended()) {
                let start = t.st.borrow().start;
                t.seek(start);
                t.media.play();
            }
        });
        let this = Rc::downgrade(self);
        media.connect_error_notify(move |m| {
            if let (Some(t), Some(e)) = (this.upgrade(), m.error()) {
                t.status.set_text(&format!("can't play it: {e}"));
            }
        });
        let this = Rc::downgrade(self);
        media.connect_playing_notify(move |_| {
            if let Some(t) = this.upgrade() {
                t.render();
            }
        });
    }

    // ── media ───────────────────────────────────────────────

    fn media_ready(&self) {
        let duration = self.media.duration();
        let mut st = self.st.borrow_mut();
        if duration <= 0 || st.duration > 0 {
            return;
        }
        st.duration = duration;
        st.end = duration;
        drop(st);
        self.render();
    }

    fn on_timestamp(&self) {
        let ts = self.media.timestamp();
        let mut st = self.st.borrow_mut();
        // While dragging, the drag decides where the playhead is.
        if st.drag.is_some() {
            return;
        }
        st.playhead = ts;
        let wrap = self.media.is_playing() && ts >= st.end;
        let start = st.start;
        drop(st);
        // Playback loops over the selection.
        if wrap {
            self.seek(start);
        }
        self.render();
    }

    /// Seek, at most one at a time: while one is under way, only the latest
    /// target is remembered, so dragging never queues up stale frames.
    fn seek(&self, t: i64) {
        let duration = self.st.borrow().duration;
        let t = t.clamp(0, (duration - END_GUARD).max(0));
        self.pending_seek.set(Some(t));
        self.flush_seek();
    }

    fn flush_seek(&self) {
        if self.media.is_seeking() || !self.media.is_seekable() {
            return;
        }
        if let Some(t) = self.pending_seek.take() {
            self.media.seek(t);
        }
    }

    // ── timeline ────────────────────────────────────────────

    fn x_of(&self, t: i64, duration: i64) -> f64 {
        if duration <= 0 {
            return 0.0;
        }
        t as f64 / duration as f64 * self.track.width() as f64
    }

    fn t_of(&self, x: f64, duration: i64) -> i64 {
        let w = self.track.width() as f64;
        if w <= 0.0 {
            return 0;
        }
        ((x / w).clamp(0.0, 1.0) * duration as f64).round() as i64
    }

    fn drag_begin(&self, x: f64) {
        // Back from the name, if that's where the keyboard was.
        self.timeline.grab_focus();
        let st = self.st.borrow();
        if st.duration == 0 {
            return;
        }
        let (xs, xe) = (self.x_of(st.start, st.duration), self.x_of(st.end, st.duration));
        let (ds, de) = ((x - xs).abs(), (x - xe).abs());
        let grab = if ds.min(de) > GRAB {
            (Grab::Playhead, 0.0)
        } else if ds < de || (ds == de && x < xe) {
            (Grab::Start, x - xs)
        } else {
            (Grab::End, x - xe)
        };
        drop(st);
        self.media.pause();
        self.st.borrow_mut().drag = Some(grab);
        self.drag_to(x);
    }

    fn drag_to(&self, x: f64) {
        let mut st = self.st.borrow_mut();
        let Some((grab, offset)) = st.drag else {
            return;
        };
        let t = self.t_of(x - offset, st.duration);
        match grab {
            Grab::Start => {
                st.start = t.min(st.end - MIN_LENGTH).max(0);
                st.playhead = st.start;
            }
            Grab::End => {
                st.end = t.max(st.start + MIN_LENGTH).min(st.duration);
                st.playhead = st.end;
            }
            Grab::Playhead => st.playhead = t,
        }
        let target = st.playhead;
        drop(st);
        self.seek(target);
        self.render();
    }

    fn render(&self) {
        let st = self.st.borrow();
        let w = self.track.width() as f64;
        let ready = st.duration > 0 && w > 0.0;
        for part in [
            &self.left,
            &self.right,
            &self.selection,
            &self.start_handle,
            &self.end_handle,
            &self.playhead,
        ] {
            part.set_visible(ready);
        }
        if ready {
            let d = st.duration;
            let (xs, xe, xp) = (self.x_of(st.start, d), self.x_of(st.end, d), self.x_of(st.playhead, d));
            let place = |b: &gtk::Box, x: f64, width: f64| {
                let x = x.clamp(0.0, w);
                let width = width.clamp(0.0, w - x);
                b.set_margin_start(x.round() as i32);
                b.set_width_request((width.round() as i32).min((w - x.round()) as i32).max(0));
            };
            place(&self.left, 0.0, xs);
            place(&self.selection, xs, xe - xs);
            place(&self.right, xe, w - xe);
            let handle_x = |x: f64| (x - HANDLE_WIDTH / 2.0).clamp(0.0, (w - HANDLE_WIDTH).max(0.0));
            place(&self.start_handle, handle_x(xs), HANDLE_WIDTH);
            place(&self.end_handle, handle_x(xe), HANDLE_WIDTH);
            place(&self.playhead, (xp - 1.0).clamp(0.0, (w - 2.0).max(0.0)), 2.0);

            self.start_label.set_text(&clock(st.start));
            self.end_label.set_text(&clock(st.end));
            self.length_label
                .set_text(&format!("{} of {}", clock(st.end - st.start), clock(st.duration)));
        }
        let trimmed = ready && (st.start > EDGE || st.end < st.duration - EDGE);
        set_class(&self.root, "trimmed", trimmed);
        set_class(&self.status, "error", st.name_error.is_some());
        if let Some(e) = &st.name_error {
            self.status.set_text(e);
        } else if st.discard_armed {
            self.status.set_text("press Del again to delete the recording");
        } else if ready {
            let state = if self.media.is_playing() { "▶" } else { "❚❚" };
            self.status.set_text(&format!("{state} {}", clock(st.playhead)));
        }
    }

    // ── actions ─────────────────────────────────────────────

    /// A key for the trimmer; `false` if it isn't one.
    fn key(self: &Rc<Self>, key: gdk::Key, mods: gdk::ModifierType) -> bool {
        use gdk::Key as K;
        let small = mods.contains(gdk::ModifierType::SHIFT_MASK);
        let step = if small { 100_000 } else { 1_000_000 };
        // Typing the name, the keys are the entry's, but for these two.
        if gtk::prelude::GtkWindowExt::focus(&self.window).is_some_and(|w| w.is_ancestor(&self.name)) {
            match key {
                K::Return | K::KP_Enter => self.save(),
                K::Escape => {
                    self.timeline.grab_focus();
                }
                _ => return false,
            }
            return true;
        }
        match key {
            K::Escape | K::q => self.window.close(),
            K::Return | K::KP_Enter => self.save(),
            K::space | K::k => self.toggle_play(),
            K::Left | K::j => self.step(-step),
            K::Right | K::l => self.step(step),
            K::bracketleft | K::i => self.set_edge(Grab::Start),
            K::bracketright | K::o => self.set_edge(Grab::End),
            K::Home => self.go_to(Grab::Start),
            K::End => self.go_to(Grab::End),
            K::Delete | K::KP_Delete => self.discard(),
            _ => return false,
        }
        true
    }

    fn toggle_play(&self) {
        if self.media.is_playing() {
            self.media.pause();
            return;
        }
        let st = self.st.borrow();
        let (start, end, playhead) = (st.start, st.end, st.playhead);
        drop(st);
        // Outside the selection (or at its end): play it from the start.
        if playhead < start || playhead >= end - 50_000 {
            self.seek(start);
        }
        self.media.play();
    }

    fn step(&self, delta: i64) {
        let mut st = self.st.borrow_mut();
        if st.duration == 0 {
            return;
        }
        st.playhead = (st.playhead + delta).clamp(0, st.duration);
        let target = st.playhead;
        drop(st);
        self.seek(target);
        self.render();
    }

    /// Put the start (or end) where the playhead is.
    fn set_edge(&self, edge: Grab) {
        let mut st = self.st.borrow_mut();
        if st.duration == 0 {
            return;
        }
        match edge {
            Grab::Start => st.start = st.playhead.min(st.end - MIN_LENGTH).max(0),
            _ => st.end = st.playhead.max(st.start + MIN_LENGTH).min(st.duration),
        }
        drop(st);
        self.render();
    }

    fn go_to(&self, edge: Grab) {
        let mut st = self.st.borrow_mut();
        st.playhead = if edge == Grab::Start { st.start } else { st.end };
        let target = st.playhead;
        drop(st);
        self.media.pause();
        self.seek(target);
        self.render();
    }

    fn discard(self: &Rc<Self>) {
        let mut st = self.st.borrow_mut();
        if !st.discard_armed {
            st.discard_armed = true;
            drop(st);
            self.discard_label.set_text("Really discard?");
            self.discard.add_css_class("armed");
            self.render();
            let this = Rc::downgrade(self);
            glib::timeout_add_local_once(ARMED, move || {
                if let Some(t) = this.upgrade() {
                    t.st.borrow_mut().discard_armed = false;
                    t.discard_label.set_text("Discard");
                    t.discard.remove_css_class("armed");
                    t.render();
                }
            });
            return;
        }
        st.resolved = true;
        drop(st);
        self.media.pause();
        match fs::remove_file(&self.path) {
            Ok(()) => eprintln!("screencast: discarded {}", self.path.display()),
            Err(e) => record::notify(true, "Cannot discard the recording", &e.to_string()),
        }
        self.window.close();
    }

    /// Save what's selected under the name given, and close. Nothing cut
    /// off: the file only needs the name. Otherwise the cut is handed over:
    /// it's made in the background, after the window has gone, so nothing
    /// here waits for it.
    fn save(&self) {
        let output = match save_path(&self.path, &self.name.text()) {
            Ok(output) => output,
            Err(e) => {
                self.st.borrow_mut().name_error = Some(e);
                self.name.grab_focus();
                self.render();
                return;
            }
        };
        let mut st = self.st.borrow_mut();
        let whole = st.duration == 0 || (st.start <= EDGE && st.end >= st.duration - EDGE);
        if whole {
            if output != self.path
                && let Err(e) = fs::rename(&self.path, &output)
            {
                st.name_error = Some(format!("cannot rename it: {e}"));
                drop(st);
                self.render();
                return;
            }
            st.resolved = true;
            let duration = if st.duration > 0 {
                st.duration
            } else {
                self.media.duration().max(0)
            };
            drop(st);
            self.media.pause();
            record::notify_saved(&output, Duration::from_micros(duration as u64));
            self.window.close();
            return;
        }
        st.resolved = true;
        *self.request.borrow_mut() = Some(Request {
            path: self.path.clone(),
            output,
            start: st.start,
            end: st.end,
        });
        drop(st);
        self.media.pause();
        self.window.close();
    }

    /// The window is closing: a recording nobody decided about is kept whole.
    fn on_close(&self) {
        self.media.pause();
        let mut st = self.st.borrow_mut();
        if st.resolved {
            return;
        }
        st.resolved = true;
        let duration = if st.duration > 0 {
            st.duration
        } else {
            self.media.duration().max(0)
        };
        drop(st);
        record::notify_saved(&self.path, Duration::from_micros(duration as u64));
    }
}

/// Where to save `original` as `name` (typed without the extension, or with
/// it): next to it, or an error to show.
fn save_path(original: &Path, name: &str) -> Result<PathBuf, String> {
    let name = name.trim();
    let name = name
        .strip_suffix(".mp4")
        .or_else(|| name.strip_suffix(".MP4"))
        .unwrap_or(name)
        .trim();
    if name.is_empty() {
        return Err("give the recording a name".into());
    }
    if name.contains('/') || name.contains('\0') || name == "." || name == ".." {
        return Err(format!("“{name}” can't be a file name"));
    }
    let dir = original.parent().unwrap_or(Path::new("."));
    let output = dir.join(format!("{name}.mp4"));
    if output != original && output.exists() {
        return Err(format!("{name}.mp4 is there already: pick another name"));
    }
    Ok(output)
}

/// `1:02.35`.
fn clock(us: i64) -> String {
    let cs = us.max(0) / 10_000;
    format!("{}:{:02}.{:02}", cs / 6000, cs / 100 % 60, cs % 100)
}

#[cfg(test)]
mod tests {
    #[test]
    fn save_path() {
        use std::path::Path;
        let dir = std::env::temp_dir().join(format!("screencast-name-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let original = dir.join("screencast_1.mp4");
        std::fs::write(&original, b"").unwrap();
        std::fs::write(dir.join("taken.mp4"), b"").unwrap();
        let ok = |name: &str| super::save_path(&original, name).unwrap();

        assert_eq!(ok("screencast_1"), original);
        assert_eq!(ok("screencast_1.mp4"), original);
        assert_eq!(ok("  demo  "), dir.join("demo.mp4"));
        assert_eq!(ok("demo.mp4"), dir.join("demo.mp4"));
        assert_eq!(ok("bug report v2"), dir.join("bug report v2.mp4"));
        for bad in ["", "  ", ".mp4", "a/b", "..", "taken", "taken.mp4"] {
            assert!(super::save_path(&original, bad).is_err(), "{bad:?}");
        }
        assert!(super::save_path(Path::new("/nowhere/x.mp4"), "y").is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn clock() {
        assert_eq!(super::clock(62_350_000), "1:02.35");
        assert_eq!(super::clock(0), "0:00.00");
        assert_eq!(super::clock(-5), "0:00.00");
    }
}
