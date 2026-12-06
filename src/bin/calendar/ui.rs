//! The month view: a panel that drops down from the bar's clock, with the
//! date and a live clock on top, a 6 × 7 grid of days (ISO week numbers on
//! the left), and the selected day's details at the bottom.
//!
//! Arrow keys move the selection by a day or a week, PgUp/PgDn (or the
//! scroll wheel, or the ‹ › arrows) by a month, Shift with them by a year;
//! Home (or a click on the title) comes back to today; Esc, or a click
//! outside, closes. The window, the theme and the widget helpers come from
//! [`utils::gui`].

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gtk::prelude::*;
use gtk::{gdk, glib};
use gtk4_layer_shell::LayerShell;
use utils::gui::{self, label, set_class};
use utils::hypr;

use crate::date::{self, Date, Weekday};

/// How often the clock is checked; it only redraws when the second changes.
const TICK: Duration = Duration::from_millis(250);

pub struct Options {
    /// User stylesheet loaded on top of the default one.
    pub style: PathBuf,
    /// The day weeks start on.
    pub first_weekday: Weekday,
    /// Show ISO week numbers.
    pub week_numbers: bool,
}

/// Launch the panel. Blocks until it closes.
pub fn run(opts: Options) -> glib::ExitCode {
    let style = opts.style.clone();
    gui::run(crate::PROGRAM, &style, move |gapp| {
        let app = App::build(gapp, &opts);
        (app.window.clone(), app)
    })
}

/// What it is now, as far as the panel's concerned.
#[derive(Clone, PartialEq)]
struct Now {
    today: Date,
    /// `12:53:07`.
    time: String,
}

impl Now {
    fn get() -> Now {
        let Ok(now) = glib::DateTime::now_local() else {
            return Now {
                today: Date::from_days(0),
                time: String::new(),
            };
        };
        let today = Date::new(now.year(), now.month() as u32, now.day_of_month() as u32).unwrap_or(Date::from_days(0));
        let time = format!("{:02}:{:02}:{:02}", now.hour(), now.minute(), now.second());
        Now { today, time }
    }
}

struct State {
    now: Now,
    selected: Date,
    /// What the day cells show, so a click knows which day it was.
    grid: [Date; 42],
}

struct App {
    window: gtk::ApplicationWindow,
    first_weekday: Weekday,
    title: gtk::Label,
    subtitle: gtk::Label,
    weeks: Vec<gtk::Label>,
    days: Vec<gtk::Label>,
    status: gtk::Label,
    state: RefCell<State>,
}

impl App {
    fn build(gapp: &gtk::Application, opts: &Options) -> Rc<Self> {
        let window = gui::window(gapp, crate::PROGRAM, "Calendar");

        // ── header: ‹ month year › ───────────────────────────
        let prev = label("‹", &["nav", "prev"]);
        let title = label("", &["title"]);
        title.set_hexpand(true);
        title.set_xalign(0.5);
        title.set_tooltip_text(Some("Back to today (Home)"));
        let next = label("›", &["nav", "next"]);
        let header = gui::hbox(&["header"]);
        header.append(&prev);
        header.append(&title);
        header.append(&next);
        let subtitle = label("", &["subtitle"]);
        subtitle.set_xalign(0.5);

        // ── the month ────────────────────────────────────────
        let grid = gtk::Grid::new();
        grid.add_css_class("month");
        grid.set_halign(gtk::Align::Center);
        let col0 = opts.week_numbers as i32;
        if opts.week_numbers {
            grid.attach(&label("", &["corner"]), 0, 0, 1, 1);
        }
        for (i, (name, wd)) in date::weekday_initials(opts.first_weekday).into_iter().enumerate() {
            let l = label(name, &["weekday"]);
            l.set_xalign(0.5);
            set_class(&l, "weekend", wd >= 5);
            grid.attach(&l, col0 + i as i32, 0, 1, 1);
        }
        let mut weeks = Vec::new();
        let mut days = Vec::new();
        for row in 0..6 {
            if opts.week_numbers {
                let w = label("", &["week"]);
                w.set_xalign(0.5);
                grid.attach(&w, 0, row + 1, 1, 1);
                weeks.push(w);
            }
            for col in 0..7 {
                let d = label("", &["day"]);
                d.set_xalign(0.5);
                grid.attach(&d, col0 + col, row + 1, 1, 1);
                days.push(d);
            }
        }

        // ── status line ──────────────────────────────────────
        let status = label("", &["status"]);
        status.set_hexpand(true);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let keys = label("←→↑↓ day · PgUp/PgDn month · Home today", &["keys"]);
        let footer = gui::hbox(&["footer"]);
        footer.append(&status);
        footer.append(&keys);

        let root = gui::vbox(&["root"]);
        root.append(&header);
        root.append(&subtitle);
        root.append(&grid);
        root.append(&footer);
        // Under the clock, which is in the middle of the bar.
        gui::set_content_at(&window, &root, gtk::Align::Center, gtk::Align::Start);
        cover_bar(&window, &root);

        let now = Now::get();
        let selected = now.today;
        let app = Rc::new(App {
            window,
            first_weekday: opts.first_weekday,
            title,
            subtitle,
            weeks,
            days,
            status,
            state: RefCell::new(State {
                now,
                selected,
                grid: date::month_grid(selected, opts.first_weekday),
            }),
        });
        app.connect(&root, &prev, &next);
        app.render();
        app
    }

    fn connect(self: &Rc<Self>, root: &gtk::Box, prev: &gtk::Label, next: &gtk::Label) {
        let weak = Rc::downgrade(self);
        let with = move |f: fn(&App)| {
            let weak = weak.clone();
            move || {
                if let Some(this) = weak.upgrade() {
                    f(&this);
                }
            }
        };
        gui::on_release(prev, with(|a| a.move_months(-1)));
        gui::on_release(next, with(|a| a.move_months(1)));
        gui::on_release(&self.title, with(App::go_today));

        for (i, day) in self.days.iter().enumerate() {
            let weak = Rc::downgrade(self);
            gui::on_release(day, move || {
                if let Some(this) = weak.upgrade() {
                    let date = this.state.borrow().grid[i];
                    this.select(date);
                }
            });
        }

        // The wheel flips months (a touchpad's smooth scrolling, once enough
        // of it has added up).
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        let weak = Rc::downgrade(self);
        let pending = std::cell::Cell::new(0.0);
        scroll.connect_scroll(move |_, _, dy| {
            if let Some(this) = weak.upgrade() {
                let total = pending.get() + dy;
                let steps = total.trunc();
                pending.set(total - steps);
                if steps != 0.0 {
                    this.move_months(steps as i32);
                }
            }
            glib::Propagation::Stop
        });
        root.add_controller(scroll);

        // Capture phase, so shortcuts work whatever has the focus.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, mods| {
            let Some(this) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
            use gdk::Key as K;
            match key {
                K::Escape | K::q => this.window.close(),
                K::Left | K::h => this.move_days(-1),
                K::Right | K::l => this.move_days(1),
                K::Up | K::k => this.move_days(-7),
                K::Down | K::j => this.move_days(7),
                K::Page_Up if shift => this.move_months(-12),
                K::Page_Down if shift => this.move_months(12),
                K::Page_Up | K::bracketleft => this.move_months(-1),
                K::Page_Down | K::bracketright => this.move_months(1),
                K::braceleft => this.move_months(-12),
                K::braceright => this.move_months(12),
                K::Home | K::t | K::period => this.go_today(),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.window.add_controller(keys);

        // The clock, and today moving on at midnight.
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(TICK, move || {
            let Some(this) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            this.tick();
            glib::ControlFlow::Continue
        });
    }

    fn select(&self, date: Date) {
        self.state.borrow_mut().selected = date;
        self.render();
    }

    fn move_days(&self, n: i64) {
        let date = self.state.borrow().selected.add_days(n);
        self.select(date);
    }

    fn move_months(&self, n: i32) {
        let date = self.state.borrow().selected.add_months(n);
        self.select(date);
    }

    fn go_today(&self) {
        let today = self.state.borrow().now.today;
        self.select(today);
    }

    fn tick(&self) {
        let now = Now::get();
        let mut st = self.state.borrow_mut();
        if now == st.now {
            return;
        }
        let new_day = now.today != st.now.today;
        // Keep following today across midnight, unless you've gone elsewhere.
        if new_day && st.selected == st.now.today {
            st.selected = now.today;
        }
        st.now = now;
        drop(st);
        if new_day {
            self.render();
        } else {
            self.render_clock();
        }
    }

    fn render_clock(&self) {
        let st = self.state.borrow();
        let t = st.now.today;
        self.subtitle.set_text(&format!(
            "{}, {} {} {} · {}",
            t.weekday_name(),
            t.day,
            t.month_name(),
            t.year,
            st.now.time
        ));
    }

    fn render(&self) {
        {
            let mut st = self.state.borrow_mut();
            st.grid = date::month_grid(st.selected, self.first_weekday);
        }
        let st = self.state.borrow();
        let (sel, today) = (st.selected, st.now.today);
        self.title.set_text(&format!("{} {}", sel.month_name(), sel.year));

        for (cell, &d) in self.days.iter().zip(&st.grid) {
            cell.set_text(&d.day.to_string());
            set_class(cell, "outside", d.month != sel.month);
            set_class(cell, "weekend", d.is_weekend());
            set_class(cell, "today", d == today);
            set_class(cell, "selected", d == sel);
        }
        for (row, w) in self.weeks.iter().enumerate() {
            let week_start = st.grid[row * 7];
            w.set_text(
                &week_start
                    .add_days(((3 + 7 - self.first_weekday) % 7) as i64)
                    .iso_week()
                    .1
                    .to_string(),
            );
            let in_row = (row * 7..row * 7 + 7).any(|i| st.grid[i] == sel);
            set_class(w, "current", in_row);
        }

        let (_, week) = sel.iso_week();
        let days_in_year = if date::is_leap(sel.year) { 366 } else { 365 };
        self.status.set_text(&format!(
            "{} {} {} · week {week} · day {} of {days_in_year} · {}",
            &sel.weekday_name()[..3],
            sel.day,
            &sel.month_name()[..3],
            sel.ordinal(),
            date::relative(today, sel),
        ));
        drop(st);
        self.render_clock();
    }
}

/// Let the (transparent) window cover the bar too, with the panel kept just
/// below it. The pointer is then over us, not waybar, while the calendar is
/// open: the clock's own tooltip goes away instead of showing on top of the
/// panel, and a second click on the clock lands on the backdrop, which
/// closes the window as before. Only when we know how tall the bar is;
/// otherwise the window stays below it.
fn cover_bar(window: &gtk::ApplicationWindow, panel: &gtk::Box) {
    if !gtk4_layer_shell::is_supported() {
        return;
    }
    let Some(bar) = hypr::reserved_top().filter(|&h| h > 0) else {
        return;
    };
    // -1: ignore the other surfaces' exclusive zones (the bar's).
    window.set_exclusive_zone(-1);
    panel.set_margin_top(bar);
}
