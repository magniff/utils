//! The GTK shell every program shares: running a one-window app, the
//! layer-shell overlay window, the theme with live reload, and small widget
//! helpers.
//!
//! All styling lives in CSS: the shared `style/base.css` is loaded first,
//! then the program's own stylesheet, then the user's on top (reloaded live
//! when the file changes). Code only builds the widget trees and toggles CSS
//! classes that describe state.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

use crate::Program;
use crate::lock::{self, Acquired, Lock};

/// Which of GTK's renderers draws the window. Most of the time to the first
/// frame goes into the renderer: measured here (`UTILS_TRACE=1`), a panel is
/// up after ~105 ms with cairo, against ~150–200 ms with GL and more with
/// GTK's default, Vulkan, which have a GPU context to set up first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Renderer {
    /// GTK's software renderer: the quickest to start, and plenty for a
    /// panel of text and boxes (only what changes is redrawn). The blur
    /// behind the panel is the compositor's, so it's unaffected.
    Software,
    /// GL, for windows that draw a lot every frame (video).
    Gpu,
}

/// Pick the renderer (see [`Renderer`]); an explicit `GSK_RENDERER` in the
/// environment still wins.
///
/// Call it early in `main`, before any other thread exists (setting
/// the environment isn't thread-safe).
pub fn use_renderer(renderer: Renderer) {
    trace("main");
    if std::env::var_os("GSK_RENDERER").is_none() {
        let name = match renderer {
            Renderer::Software => "cairo",
            Renderer::Gpu => "gl",
        };
        // SAFETY: called while the process is still single-threaded.
        unsafe { std::env::set_var("GSK_RENDERER", name) };
    }
}

fn tracing() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("UTILS_TRACE").is_some_and(|v| !v.is_empty()))
}

/// With `UTILS_TRACE=1`, print how long after the process started we got to
/// `stage` (to see where start-up time goes).
pub fn trace(stage: &str) {
    if !tracing() {
        return;
    }
    // The process's start, in clock ticks since boot, against the uptime.
    let since_start = || -> Option<f64> {
        let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
        let start: f64 = stat.rsplit(')').next()?.split_whitespace().nth(19)?.parse().ok()?;
        // SAFETY: sysconf has no preconditions.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: clock_gettime writes into the timespec we pass.
        unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
        let now = ts.tv_sec as f64 + ts.tv_nsec as f64 / 1e9;
        Some((now - start / hz) * 1000.0)
    };
    match since_start() {
        Some(ms) => eprintln!("[{ms:7.1} ms] {stage}"),
        None => eprintln!("[   ?    ] {stage}"),
    }
}

/// Run a GTK app with one window, until it closes. `build` makes the window
/// (see [`window`]) and whatever owns its state, which is kept alive for as
/// long as the app runs; the window is shown once `build` returns, unless it
/// already is.
///
/// SIGTERM / SIGINT / SIGHUP close the window as Esc would: that's how a bar
/// icon's `pkill -x <name>` closes it, with the same clean-up.
///
/// Only one of the utilities' panels is open at a time: opening one closes
/// the others (see [`take_the_screen`]).
pub fn run<T: 'static>(
    program: Program,
    style: &Path,
    build: impl FnOnce(&gtk::Application) -> (gtk::ApplicationWindow, T) + 'static,
) -> glib::ExitCode {
    // No application id: we don't want D-Bus uniqueness, and leaving it unset
    // keeps the Wayland app_id as the program name.
    let app = gtk::Application::new(None::<&str>, gio::ApplicationFlags::NON_UNIQUE);
    let _panel = take_the_screen(program);
    let style: PathBuf = style.to_owned();
    let build = RefCell::new(Some(build));
    let keep: RefCell<Option<(T, Option<gio::FileMonitor>)>> = RefCell::default();
    app.connect_activate(move |gapp| {
        let Some(build) = build.borrow_mut().take() else {
            return;
        };
        trace("gtk up");
        prefer_dark();
        let css_monitor = install_css(program, &style);
        trace("theme loaded");
        let (window, state) = build(gapp);
        trace("window built");
        if tracing() {
            window.connect_map(|_| trace("mapped"));
            let painted = Rc::new(Cell::new(false));
            window.connect_realize(move |w| {
                if let Some(clock) = w.frame_clock() {
                    let painted = painted.clone();
                    clock.connect_after_paint(move |_| {
                        if !painted.replace(true) {
                            trace("first frame");
                        }
                    });
                }
            });
        }
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            let window = window.downgrade();
            glib::unix_signal_add_local(signal, move || {
                if let Some(window) = window.upgrade() {
                    window.close();
                }
                glib::ControlFlow::Break
            });
        }
        if !window.is_visible() {
            window.present();
        }
        keep.replace(Some((state, css_monitor)));
    });
    // Our own CLI is parsed in main; don't let GTK see it.
    app.run_with_args::<&str>(&[])
}

/// `$XDG_RUNTIME_DIR/utils`: a `<program>.panel` lock for every open panel,
/// held (with its pid inside) for as long as the panel is up.
fn panels_dir() -> PathBuf {
    crate::paths::runtime_dir().join("utils")
}

/// Claim the screen for `program`'s panel: take its panel lock, and close
/// every other utility's open panel, with the SIGTERM that closes it as Esc
/// would. Returns the lock, to hold while the panel is up. Best effort: if
/// the locks can't be had, panels just don't close each other.
fn take_the_screen(program: Program) -> Option<Lock> {
    let dir = panels_dir();
    let mine = match lock::acquire(&dir.join(format!("{}.panel", program.name))) {
        Ok(Acquired::Mine(lock)) => Some(lock),
        // Another panel of the same program (screencast's window and its
        // trimmer, say) is the program's own business.
        Ok(Acquired::Busy(_)) | Err(_) => None,
    };
    let own_file = format!("{}.panel", program.name);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return mine;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.ends_with(".panel") || name == own_file {
            continue;
        }
        // Free means that panel's gone (the lock goes with its process);
        // taking it for a moment to find out does no harm.
        if let Ok(Acquired::Busy(pid)) = lock::acquire(&entry.path()) {
            lock::signal(pid, libc::SIGTERM);
        }
    }
    mine
}

/// An overlay surface, like rofi: the panel, centred on the screen (but not
/// over the bar, so its icon still toggles), grabbing the keyboard while
/// open; a click outside the panel closes it. Its CSS classes are `app` and
/// the program's name, and so is its layer-shell namespace (for Hyprland's
/// layer rules). Without wlr-layer-shell, a plain undecorated window.
///
/// The surface is only the panel's size: a transparent one covering the
/// screen would have to be painted whole before anything shows, which on a
/// 4K screen is a good part of the wait after the click. The clicks outside
/// are caught by a second, transparent surface over the rest of the screen
/// (`<program>-catcher`), put up once the panel is on screen (see
/// [`catch_clicks_outside`]).
pub fn window(gapp: &gtk::Application, program: Program, title: &str) -> gtk::ApplicationWindow {
    let window = gtk::ApplicationWindow::builder()
        .application(gapp)
        .title(title)
        .resizable(false)
        .decorated(false)
        .build();
    window.add_css_class("app");
    window.add_css_class(program.name);
    if gtk4_layer_shell::is_supported() {
        window.init_layer_shell();
        window.set_namespace(Some(program.name));
        window.set_layer(Layer::Overlay);
        window.set_keyboard_mode(KeyboardMode::Exclusive);
        // Anchored to no edge, the compositor centres it, at the size the
        // panel asks for (it isn't resizable).
        catch_clicks_outside(&window, program);
    }
    window
}

/// Once `panel`'s window has drawn its first frame, cover the rest of the
/// screen with a transparent layer surface that closes it on a click (pressed
/// and released there). It sits above the panel, being mapped after it, so
/// its input region leaves a hole where the panel is, kept in step with
/// both sizes. It goes when the panel's window does.
fn catch_clicks_outside(panel: &gtk::ApplicationWindow, program: Program) {
    let catcher: Rc<RefCell<Option<gtk::Window>>> = Rc::default();
    let gone = Rc::new(Cell::new(false));
    {
        let (catcher, gone) = (catcher.clone(), gone.clone());
        panel.connect_unmap(move |_| {
            gone.set(true);
            if let Some(c) = catcher.take() {
                c.destroy();
            }
        });
    }
    panel.connect_realize(move |panel| {
        let Some(clock) = panel.frame_clock() else {
            return;
        };
        let handler: Rc<Cell<Option<glib::SignalHandlerId>>> = Rc::default();
        let id = {
            let (panel, catcher, gone, handler) = (panel.downgrade(), catcher.clone(), gone.clone(), handler.clone());
            clock.connect_after_paint(move |clock| {
                if let Some(id) = handler.take() {
                    clock.disconnect(id);
                }
                // After the frame has gone out, not while it's being made.
                let (panel, catcher, gone) = (panel.clone(), catcher.clone(), gone.clone());
                glib::idle_add_local_once(move || {
                    if let Some(panel) = panel.upgrade()
                        && !gone.get()
                    {
                        catcher.replace(Some(catcher_window(&panel, program)));
                        trace("catcher up");
                    }
                });
            })
        };
        handler.set(Some(id));
    });
}

fn catcher_window(panel: &gtk::ApplicationWindow, program: Program) -> gtk::Window {
    // Not one of the app's windows: the app ends when the panel goes.
    let catcher = gtk::Window::builder().decorated(false).build();
    catcher.add_css_class("catcher");
    catcher.init_layer_shell();
    catcher.set_namespace(Some(&format!("{}-catcher", program.name)));
    catcher.set_layer(Layer::Overlay);
    catcher.set_keyboard_mode(KeyboardMode::None);
    for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
        catcher.set_anchor(edge, true);
    }
    let area = gtk::Box::new(gtk::Orientation::Vertical, 0);
    area.set_hexpand(true);
    area.set_vexpand(true);
    catcher.set_child(Some(&area));

    // Where the panel is, in the catcher's coordinates: both are laid out in
    // the same area of the screen, the panel centred in it.
    let hole = {
        let (panel, catcher) = (panel.downgrade(), catcher.downgrade());
        move || -> Option<gtk::cairo::RectangleInt> {
            let (panel, catcher) = (panel.upgrade()?, catcher.upgrade()?);
            let (pw, ph) = (panel.width(), panel.height());
            let (cw, ch) = (catcher.width(), catcher.height());
            Some(gtk::cairo::RectangleInt::new((cw - pw) / 2, (ch - ph) / 2, pw, ph))
        }
    };
    // Setting the input region commits the surface, so only when it changes
    // (a commit brings another layout, which would set it again).
    let last: Rc<Cell<Option<(i32, i32, gtk::cairo::RectangleInt)>>> = Rc::default();
    let update = {
        let (hole, catcher) = (hole.clone(), catcher.downgrade());
        move || {
            let (Some(catcher), Some(hole)) = (catcher.upgrade(), hole()) else {
                return;
            };
            let Some(surface) = catcher.surface() else {
                return;
            };
            let (w, h) = (catcher.width(), catcher.height());
            let key = (w, h, hole);
            if w <= 0 || h <= 0 || last.replace(Some(key)) == Some(key) {
                return;
            }
            let region = gtk::cairo::Region::create_rectangle(&gtk::cairo::RectangleInt::new(0, 0, w, h));
            if region.subtract_rectangle(&hole).is_ok() {
                surface.set_input_region(&region);
            }
        }
    };
    let update = Rc::new(update);
    let follow = |w: &gtk::Window, update: Rc<dyn Fn()>| {
        let watch = move |w: &gtk::Window| {
            if let Some(surface) = w.surface() {
                let update = update.clone();
                // Once the layout is done, when the widths are up to date.
                surface.connect_layout(move |_, _, _| {
                    let update = update.clone();
                    glib::idle_add_local_once(move || update());
                });
            }
        };
        if w.is_realized() {
            watch(w);
        } else {
            w.connect_realize(watch);
        }
    };
    follow(&catcher, update.clone());
    follow(panel.upcast_ref(), update.clone());

    let click = gtk::GestureClick::new();
    click.set_button(0);
    let pressed = Rc::new(Cell::new(false));
    let outside = move |x: f64, y: f64| {
        hole().is_some_and(|h| {
            let (x, y) = (x as i32, y as i32);
            !(x >= h.x() && x < h.x() + h.width() && y >= h.y() && y < h.y() + h.height())
        })
    };
    {
        let (outside, pressed) = (outside.clone(), pressed.clone());
        click.connect_pressed(move |_, _, x, y| pressed.set(outside(x, y)));
    }
    let panel_ref = panel.downgrade();
    click.connect_released(move |_, _, x, y| {
        if pressed.replace(false)
            && outside(x, y)
            && let Some(panel) = panel_ref.upgrade()
        {
            panel.close();
        }
    });
    area.add_controller(click);
    catcher.present();
    update();
    catcher
}

/// Show `panel` in `window`, on a transparent `.backdrop` (the room around
/// it for its shadow), where a click (pressed and released outside the
/// panel, so a drag that strays out doesn't count) closes the window, as Esc
/// does, like one on the rest of the screen. Can be called again to swap the
/// panel.
pub fn set_content(window: &gtk::ApplicationWindow, panel: &impl IsA<gtk::Widget>) {
    set_content_at(window, panel, gtk::Align::Center, gtk::Align::Center);
}

/// [`set_content`], with the panel placed elsewhere on the screen: e.g.
/// `(Center, Start)` drops it down from the bar, under a module in its
/// centre.
pub fn set_content_at(
    window: &gtk::ApplicationWindow,
    panel: &impl IsA<gtk::Widget>,
    halign: gtk::Align,
    valign: gtk::Align,
) {
    if !gtk4_layer_shell::is_supported() {
        window.set_child(Some(panel));
        return;
    }
    let backdrop = gtk::Box::new(gtk::Orientation::Vertical, 0);
    backdrop.add_css_class("backdrop");
    panel.set_halign(halign);
    panel.set_valign(valign);
    panel.set_vexpand(true);
    backdrop.append(panel);

    let outside = {
        let (backdrop, panel) = (backdrop.downgrade(), panel.upcast_ref::<gtk::Widget>().downgrade());
        move |x: f64, y: f64| -> bool {
            let (Some(backdrop), Some(panel)) = (backdrop.upgrade(), panel.upgrade()) else {
                return false;
            };
            panel
                .compute_bounds(&backdrop)
                .is_some_and(|b| !b.contains_point(&gtk::graphene::Point::new(x as f32, y as f32)))
        }
    };
    let click = gtk::GestureClick::new();
    click.set_button(0);
    let pressed_outside = Rc::new(Cell::new(false));
    {
        let (outside, pressed_outside) = (outside.clone(), pressed_outside.clone());
        click.connect_pressed(move |_, _, x, y| pressed_outside.set(outside(x, y)));
    }
    let window_ref = window.downgrade();
    click.connect_released(move |_, _, x, y| {
        if pressed_outside.replace(false)
            && outside(x, y)
            && let Some(window) = window_ref.upgrade()
        {
            window.close();
        }
    });
    backdrop.add_controller(click);
    window.set_child(Some(&backdrop));
}

/// Anything the stylesheet doesn't cover (popovers, the peek icon, …) should
/// come from the theme's dark variant, whatever the system default is.
fn prefer_dark() {
    let Some(settings) = gtk::Settings::default() else {
        return;
    };
    // GTK ≥ 4.20 replaces prefer-dark with an interface color scheme (and
    // warns about the old property), which our bindings predate.
    let dark = settings
        .find_property("gtk-interface-color-scheme")
        .and_then(|p| glib::EnumClass::with_type(p.value_type()))
        .and_then(|class| class.to_value_by_nick("dark"));
    if let Some(dark) = dark {
        settings.set_property_from_value("gtk-interface-color-scheme", &dark);
    } else {
        settings.set_gtk_application_prefer_dark_theme(true);
    }
}

/// Load the built-in theme, then the user's stylesheet with live reload.
/// Returns the file monitor, which must be kept alive for reloads to work.
fn install_css(program: Program, user_path: &Path) -> Option<gio::FileMonitor> {
    let display = gdk::Display::default().expect("no display available");

    let base = gtk::CssProvider::new();
    report_css_errors(&base, &format!("built-in {} theme", program.name));
    base.load_from_string(&program.default_css());
    gtk::style_context_add_provider_for_display(&display, &base, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);

    let user = gtk::CssProvider::new();
    report_css_errors(&user, &user_path.display().to_string());
    gtk::style_context_add_provider_for_display(&display, &user, gtk::STYLE_PROVIDER_PRIORITY_USER);

    let file = gio::File::for_path(user_path);
    let reload = move |file: &gio::File| {
        if file.query_exists(None::<&gio::Cancellable>) {
            user.load_from_file(file);
        } else {
            user.load_from_string("");
        }
    };
    reload(&file);

    // Monitoring a path that doesn't exist yet is fine: we'll pick it up once
    // it's created. Editors that save via rename show up as delete+create.
    let monitor = file
        .monitor_file(gio::FileMonitorFlags::NONE, None::<&gio::Cancellable>)
        .ok()?;
    monitor.connect_changed(move |_, changed, _, event| {
        use gio::FileMonitorEvent as E;
        if matches!(event, E::ChangesDoneHint | E::Created | E::Deleted) {
            reload(changed);
        }
    });
    Some(monitor)
}

fn report_css_errors(provider: &gtk::CssProvider, source: &str) {
    let source = source.to_owned();
    provider.connect_parsing_error(move |_, section, err| {
        let loc = section.start_location();
        eprintln!("{source}:{}:{}: {err}", loc.lines() + 1, loc.line_chars() + 1);
    });
}

// ── widget helpers ───────────────────────────────────────────────────────

pub fn set_class(w: &impl IsA<gtk::Widget>, class: &str, on: bool) {
    if on {
        w.add_css_class(class);
    } else {
        w.remove_css_class(class);
    }
}

fn add_classes(w: &impl IsA<gtk::Widget>, classes: &[&str]) {
    for c in classes {
        w.add_css_class(c);
    }
}

/// A left-aligned label.
pub fn label(text: &str, classes: &[&str]) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.set_xalign(0.0);
    add_classes(&l, classes);
    l
}

pub fn hbox(classes: &[&str]) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    add_classes(&b, classes);
    b
}

pub fn vbox(classes: &[&str]) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
    add_classes(&b, classes);
    b
}

/// A button made of a box (so CSS styles it like the rest): `.action` with a
/// label, `.hint` for its key when given. `on_click` runs on release.
pub fn action(
    classes: &[&str],
    text: &str,
    hint: Option<&str>,
    on_click: impl Fn() + 'static,
) -> (gtk::Box, gtk::Label) {
    let b = hbox(&["action"]);
    add_classes(&b, classes);
    let l = label(text, &["label"]);
    l.set_hexpand(true);
    b.append(&l);
    if let Some(hint) = hint {
        b.append(&label(hint, &["hint"]));
    }
    on_release(&b, on_click);
    (b, l)
}

/// Run `f` when the primary button is released over `w`.
pub fn on_release(w: &impl IsA<gtk::Widget>, f: impl Fn() + 'static) {
    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_PRIMARY);
    click.connect_released(move |_, _, _, _| f());
    w.add_controller(click);
}

/// A vertically scrolling window around `child`.
pub fn scrolled(child: &impl IsA<gtk::Widget>, classes: &[&str]) -> gtk::ScrolledWindow {
    let s = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(child)
        .build();
    add_classes(&s, classes);
    s
}

/// A list driven from the keyboard while the focus stays in a search entry:
/// one row selected at a time, rows never take the focus, and `placeholder`
/// (a wrapping `.empty` label, returned too) shows while it's empty.
/// `single_click` makes a click activate a row rather than select it.
pub fn list(classes: &[&str], single_click: bool) -> (gtk::ListBox, gtk::Label) {
    let list = gtk::ListBox::new();
    add_classes(&list, classes);
    list.set_selection_mode(gtk::SelectionMode::Single);
    list.set_activate_on_single_click(single_click);
    list.set_can_focus(false);
    let empty = label("", &["empty"]);
    empty.set_wrap(true);
    list.set_placeholder(Some(&empty));
    (list, empty)
}

/// A list row with the shared layout: a `.content` box that starts with an
/// `.indicator` dot. Returns the row and the content box to fill.
pub fn list_row(classes: &[&str]) -> (gtk::ListBoxRow, gtk::Box) {
    let row = gtk::ListBoxRow::new();
    add_classes(&row, classes);
    row.set_can_focus(false);
    let content = hbox(&["content"]);
    let indicator = hbox(&["indicator"]);
    indicator.set_valign(gtk::Align::Center);
    content.append(&indicator);
    row.set_child(Some(&content));
    (row, content)
}

/// Select row `idx` of `list` and scroll just enough to keep it visible.
pub fn select_in(list: &gtk::ListBox, scroller: &gtk::ScrolledWindow, idx: i32) {
    let Some(row) = list.row_at_index(idx) else {
        return;
    };
    list.select_row(Some(&row));
    let adj = scroller.vadjustment();
    if let Some(b) = row.compute_bounds(list) {
        let (top, bottom) = (b.y() as f64, (b.y() + b.height()) as f64);
        if top < adj.value() {
            adj.set_value(top);
        } else if bottom > adj.value() + adj.page_size() {
            adj.set_value(bottom - adj.page_size());
        }
    }
}
