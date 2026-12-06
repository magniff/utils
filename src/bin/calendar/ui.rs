//! The month view: a panel in the middle of the screen, with the date and a
//! live clock on top, a 6 × 7 grid of days (ISO week numbers on the left),
//! the selected day's todos under it, and the selected day's details at the
//! bottom.
//!
//! Arrow keys move the selection by a day or a week, PgUp/PgDn (or the
//! scroll wheel over the month, or the ‹ › arrows) by a month, Shift with
//! them by a year; Home (or a click on the title) comes back to today; Esc,
//! or a click outside, closes.
//!
//! `a` (or Tab, Enter, or a click) goes to the todo entry: type and Enter
//! adds a todo to the selected day; ↑↓ pick one, and then (with the entry
//! empty) Space ticks it off, Enter or F2 edits it in the entry, Del removes
//! it, once confirmed. Alt+arrows still move the day, Esc comes back to the
//! grid. With the mouse: a click on a todo ticks it, its ✎ edits it, its ×
//! removes it (once confirmed).
//! The todos live in [`crate::todo::Store`]. The window, the theme and the
//! widget helpers come from [`utils::gui`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gtk::prelude::*;
use gtk::{gdk, glib};
use utils::gui::{self, label, set_class};

use crate::date::{self, Date, Weekday};
use crate::todo::{Store, Tally, Todo};

/// How often the clock is checked; it only redraws when the second changes.
const TICK: Duration = Duration::from_millis(250);

/// The footer's key hints: browsing the month, in the todo entry, with a
/// todo picked, editing one.
const KEYS: [(&str, &str); 4] = [
    ("grid", "←→↑↓ day · PgUp/PgDn month · a todo"),
    ("todo", "⏎ add · ↑↓ pick · esc back"),
    ("picked", "space done · ⏎ edit · del remove"),
    ("edit", "⏎ save · esc cancel"),
];

pub struct Options {
    /// User stylesheet loaded on top of the default one.
    pub style: PathBuf,
    /// The day weeks start on.
    pub first_weekday: Weekday,
    /// Show ISO week numbers.
    pub week_numbers: bool,
    /// The todo database.
    pub db: PathBuf,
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
    /// The selected day's todos, as the list shows them.
    todos: Vec<Todo>,
    /// The todos of the days on the grid.
    tallies: HashMap<Date, Tally>,
    /// The latest day before today with a todo still open.
    left_open: Option<Date>,
    /// The last thing that went wrong with the database, shown in the status
    /// line until something works again.
    error: Option<String>,
    /// The todo whose text is in the entry, being edited.
    editing: Option<i64>,
    /// The todo the confirmation is asking about.
    confirming: Option<Todo>,
}

/// "Remove this todo?", over the panel.
struct Confirm {
    backdrop: gtk::Box,
    card: gtk::Box,
    text: gtk::Label,
    cancel: gtk::Box,
    remove: gtk::Box,
}

/// The widgets of the todo section.
struct Todos {
    section: gtk::Box,
    title: gtk::Label,
    left_open: gtk::Label,
    list: gtk::ListBox,
    scroller: gtk::ScrolledWindow,
    empty: gtk::Label,
    entry: gtk::Entry,
}

struct App {
    window: gtk::ApplicationWindow,
    first_weekday: Weekday,
    title: gtk::Label,
    subtitle: gtk::Label,
    grid: gtk::Grid,
    weeks: Vec<gtk::Label>,
    /// Each day: its cell and the number in it.
    days: Vec<(gtk::Box, gtk::Label)>,
    todos: Todos,
    confirm: Confirm,
    status: gtk::Label,
    /// The key hints: one for the grid, one for the todo entry.
    keys: gtk::Stack,
    store: Option<Store>,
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
        // The keyboard comes back here from the todo entry.
        grid.set_focusable(true);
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
                // The number, with a dot under it for a day with todos.
                let cell = gui::vbox(&["day"]);
                let num = label("", &["num"]);
                num.set_xalign(0.5);
                num.set_vexpand(true);
                num.set_valign(gtk::Align::End);
                let dot = gui::hbox(&["dot"]);
                dot.set_halign(gtk::Align::Center);
                dot.set_valign(gtk::Align::Start);
                dot.set_vexpand(true);
                cell.append(&num);
                cell.append(&dot);
                grid.attach(&cell, col0 + col, row + 1, 1, 1);
                days.push((cell, num));
            }
        }

        // ── the selected day's todos ─────────────────────────
        let todos = {
            let title = label("", &["todo-title"]);
            title.set_hexpand(true);
            title.set_ellipsize(gtk::pango::EllipsizeMode::End);
            title.set_max_width_chars(1);
            let left_open = label("", &["left-open"]);
            left_open.set_tooltip_text(Some("The last day with a todo still open"));
            let head = gui::hbox(&["todo-header"]);
            head.append(&title);
            head.append(&left_open);

            let (list, empty) = gui::list(&["items", "todos"], false);
            empty.set_max_width_chars(1);
            let scroller = gui::scrolled(&list, &["todos"]);
            // A fixed height, so the panel doesn't jump from day to day.
            scroller.set_vexpand(false);
            scroller.set_min_content_height(150);
            scroller.set_max_content_height(150);

            let entry = gtk::Entry::new();
            entry.add_css_class("todo-entry");

            let section = gui::vbox(&["todos"]);
            section.append(&head);
            section.append(&scroller);
            section.append(&entry);
            Todos {
                section,
                title,
                left_open,
                list,
                scroller,
                empty,
                entry,
            }
        };

        // ── status line ──────────────────────────────────────
        let status = label("", &["status"]);
        status.set_hexpand(true);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        // The panel keeps one width whatever day is picked: the text that
        // changes with it asks for no room of its own (it gets what the grid
        // leaves), and both sets of key hints get the room of the longer.
        status.set_max_width_chars(1);
        let keys = gtk::Stack::new();
        keys.set_hhomogeneous(true);
        for (name, text) in KEYS {
            keys.add_named(&label(text, &["keys"]), Some(name));
        }
        let footer = gui::hbox(&["footer"]);
        footer.append(&status);
        footer.append(&keys);

        let body = gui::vbox(&["body"]);
        body.append(&header);
        body.append(&subtitle);
        body.append(&grid);
        body.append(&todos.section);
        body.append(&footer);

        // ── the confirmation, over it all ────────────────────
        let confirm = {
            let title = label("Remove this todo?", &["title"]);
            let text = label("", &["todo-text"]);
            text.set_wrap(true);
            text.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            text.set_max_width_chars(36);
            // The buttons get their clicks in `connect`.
            let (cancel, _) = gui::action(&["cancel"], "Cancel", Some("Esc"), || ());
            let (remove, _) = gui::action(&["remove", "primary"], "Remove", Some("⏎"), || ());
            cancel.set_hexpand(true);
            remove.set_hexpand(true);
            let buttons = gui::hbox(&["buttons"]);
            buttons.set_homogeneous(true);
            buttons.append(&cancel);
            buttons.append(&remove);
            let card = gui::vbox(&["confirm-card"]);
            card.set_halign(gtk::Align::Center);
            card.set_valign(gtk::Align::Center);
            card.set_vexpand(true);
            card.append(&title);
            card.append(&text);
            card.append(&buttons);
            let backdrop = gui::vbox(&["confirm-backdrop"]);
            backdrop.append(&card);
            backdrop.set_visible(false);
            Confirm {
                backdrop,
                card,
                text,
                cancel,
                remove,
            }
        };

        let root = gtk::Overlay::new();
        root.add_css_class("root");
        root.set_child(Some(&body));
        root.add_overlay(&confirm.backdrop);
        gui::set_content(&window, &root);

        let (store, error) = match Store::open(&opts.db) {
            Ok(store) => (Some(store), None),
            Err(e) => {
                eprintln!("calendar: {e:#}");
                todos.section.set_visible(false);
                (None, Some(format!("no todos: {e:#}")))
            }
        };

        let now = Now::get();
        let selected = now.today;
        let app = Rc::new(App {
            window,
            first_weekday: opts.first_weekday,
            title,
            subtitle,
            grid: grid.clone(),
            weeks,
            days,
            todos,
            confirm,
            status,
            keys,
            store,
            state: RefCell::new(State {
                now,
                selected,
                grid: date::month_grid(selected, opts.first_weekday),
                todos: Vec::new(),
                tallies: HashMap::new(),
                left_open: None,
                error,
                editing: None,
                confirming: None,
            }),
        });
        app.connect(&header, &grid, &prev, &next);
        app.render();
        app
    }

    fn connect(self: &Rc<Self>, header: &gtk::Box, grid: &gtk::Grid, prev: &gtk::Label, next: &gtk::Label) {
        let weak = Rc::downgrade(self);
        let with = move |f: fn(&Rc<App>)| {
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
        gui::on_release(&self.todos.left_open, with(App::go_left_open));

        for (i, (day, _)) in self.days.iter().enumerate() {
            let weak = Rc::downgrade(self);
            gui::on_release(day, move || {
                if let Some(this) = weak.upgrade() {
                    let date = this.state.borrow().grid[i];
                    this.select(date);
                }
            });
        }

        let weak = Rc::downgrade(self);
        self.todos.entry.connect_activate(move |entry| {
            if let Some(this) = weak.upgrade() {
                let text = entry.text().trim().to_owned();
                let editing = this.state.borrow().editing;
                match editing {
                    Some(id) => this.save_edit(id, &text),
                    None => this.add_todo(&text),
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.todos.list.connect_selected_rows_changed(move |_| {
            if let Some(this) = weak.upgrade() {
                this.render_mode();
            }
        });

        gui::on_release(&self.confirm.cancel, with(App::cancel_remove));
        gui::on_release(&self.confirm.remove, with(App::confirm_remove));
        // A click beside the card is a no.
        let weak = Rc::downgrade(self);
        let click = gtk::GestureClick::new();
        click.connect_released(move |g, _, x, y| {
            let Some(this) = weak.upgrade() else {
                return;
            };
            let backdrop = &this.confirm.backdrop;
            let inside = this
                .confirm
                .card
                .compute_bounds(backdrop)
                .is_some_and(|b| b.contains_point(&gtk::graphene::Point::new(x as f32, y as f32)));
            if !inside {
                g.set_state(gtk::EventSequenceState::Claimed);
                this.cancel_remove();
            }
        });
        self.confirm.backdrop.add_controller(click);
        // The footer follows the keyboard in and out of the entry.
        let weak = Rc::downgrade(self);
        self.window.connect_focus_widget_notify(move |_| {
            if let Some(this) = weak.upgrade() {
                this.render_mode();
            }
        });

        // The wheel over the header and the month flips months (a touchpad's
        // smooth scrolling, once enough of it has added up); the todo list
        // scrolls itself.
        for area in [header.upcast_ref::<gtk::Widget>(), grid.upcast_ref()] {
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
            area.add_controller(scroll);
        }

        // Capture phase, so shortcuts work whatever has the focus.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, mods| {
            let Some(this) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let handled = if this.state.borrow().confirming.is_some() {
                this.confirm_key(key)
            } else if this.typing() {
                this.todo_key(key, mods)
            } else {
                this.grid_key(key, mods)
            };
            if handled {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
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

    /// Whether the todo entry has the keyboard.
    fn typing(&self) -> bool {
        gtk::prelude::GtkWindowExt::focus(&self.window).is_some_and(|w| w.is_ancestor(&self.todos.entry))
    }

    fn grid_key(self: &Rc<Self>, key: gdk::Key, mods: gdk::ModifierType) -> bool {
        use gdk::Key as K;
        let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
        match key {
            K::Escape | K::q => self.window.close(),
            K::Left | K::h => self.move_days(-1),
            K::Right | K::l => self.move_days(1),
            K::Up | K::k => self.move_days(-7),
            K::Down | K::j => self.move_days(7),
            K::Page_Up if shift => self.move_months(-12),
            K::Page_Down if shift => self.move_months(12),
            K::Page_Up | K::bracketleft => self.move_months(-1),
            K::Page_Down | K::bracketright => self.move_months(1),
            K::braceleft => self.move_months(-12),
            K::braceright => self.move_months(12),
            K::Home | K::t | K::period => self.go_today(),
            K::a | K::i | K::Tab | K::Return | K::KP_Enter if self.store.is_some() => {
                self.todos.entry.grab_focus();
            }
            _ => return false,
        }
        true
    }

    fn todo_key(self: &Rc<Self>, key: gdk::Key, mods: gdk::ModifierType) -> bool {
        use gdk::Key as K;
        let alt = mods.contains(gdk::ModifierType::ALT_MASK);
        let empty = self.todos.entry.text().is_empty();
        let editing = self.state.borrow().editing.is_some();
        let picked = self.picked();
        match key {
            K::Escape if editing => self.cancel_edit(),
            K::Escape if !empty => self.todos.entry.set_text(""),
            K::Escape | K::Tab => self.leave_todos(),
            K::Return | K::KP_Enter if empty && !editing && picked.is_some() => self.start_edit(picked.unwrap().id),
            K::F2 if picked.is_some() => self.start_edit(picked.unwrap().id),
            K::Left if alt => self.move_days(-1),
            K::Right if alt => self.move_days(1),
            K::Up if alt => self.move_days(-7),
            K::Down if alt => self.move_days(7),
            K::Page_Up => self.move_months(-1),
            K::Page_Down => self.move_months(1),
            K::Up => self.pick(-1),
            K::Down => self.pick(1),
            K::space if empty && picked.is_some() => self.toggle_picked(),
            K::Delete | K::KP_Delete if empty && picked.is_some() => self.ask_remove(picked.unwrap()),
            _ => return false,
        }
        true
    }

    /// While the confirmation is up, it has every key.
    fn confirm_key(self: &Rc<Self>, key: gdk::Key) -> bool {
        use gdk::Key as K;
        match key {
            K::Return | K::KP_Enter | K::y => self.confirm_remove(),
            K::Escape | K::n | K::q => self.cancel_remove(),
            _ => {}
        }
        true
    }

    fn leave_todos(self: &Rc<Self>) {
        self.cancel_edit();
        self.grid.grab_focus();
        self.render_mode();
    }

    // ── the day ──────────────────────────────────────────────────────────

    fn select(self: &Rc<Self>, date: Date) {
        // An edit belongs to the day it started on.
        if self.state.borrow_mut().editing.take().is_some() {
            self.todos.entry.set_text("");
        }
        self.state.borrow_mut().selected = date;
        self.render();
    }

    fn move_days(self: &Rc<Self>, n: i64) {
        let date = self.state.borrow().selected.add_days(n);
        self.select(date);
    }

    fn move_months(self: &Rc<Self>, n: i32) {
        let date = self.state.borrow().selected.add_months(n);
        self.select(date);
    }

    fn go_today(self: &Rc<Self>) {
        let today = self.state.borrow().now.today;
        self.select(today);
    }

    fn go_left_open(self: &Rc<Self>) {
        let day = self.state.borrow().left_open;
        if let Some(day) = day {
            self.select(day);
        }
    }

    fn tick(self: &Rc<Self>) {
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

    // ── the todos ────────────────────────────────────────────────────────

    /// Run `f` on the store (a failure goes to the status line), then show
    /// what's in the database now.
    fn change(self: &Rc<Self>, f: impl FnOnce(&Store) -> anyhow::Result<()>) {
        let Some(store) = &self.store else {
            return;
        };
        self.state.borrow_mut().error = f(store).err().map(|e| format!("{e:#}"));
        self.render();
    }

    fn add_todo(self: &Rc<Self>, text: &str) {
        if text.is_empty() {
            return;
        }
        let day = self.state.borrow().selected;
        self.change(|s| s.add(day, text).map(drop));
        self.todos.entry.set_text("");
    }

    /// The todo the list's selection is on.
    fn picked(&self) -> Option<Todo> {
        let row = self.todos.list.selected_row()?;
        self.state.borrow().todos.get(row.index() as usize).cloned()
    }

    fn pick(&self, step: i32) {
        let n = self.state.borrow().todos.len() as i32;
        if n == 0 {
            return;
        }
        let idx = match self.todos.list.selected_row() {
            Some(row) => (row.index() + step).clamp(0, n - 1),
            None if step > 0 => 0,
            None => n - 1,
        };
        gui::select_in(&self.todos.list, &self.todos.scroller, idx);
    }

    fn toggle(self: &Rc<Self>, id: i64, done: bool) {
        let picked = self.picked().is_some();
        self.change(|s| s.set_done(id, done));
        // Ticking one off moves it down the list: keep the selection on it.
        let idx = self.state.borrow().todos.iter().position(|t| t.id == id);
        if let (true, Some(idx)) = (picked, idx) {
            gui::select_in(&self.todos.list, &self.todos.scroller, idx as i32);
        }
    }

    fn toggle_picked(self: &Rc<Self>) {
        if let Some(todo) = self.picked() {
            self.toggle(todo.id, !todo.done);
        }
    }

    /// Select todo `id` in the list, if it's there.
    fn pick_id(&self, id: i64) {
        let idx = self.state.borrow().todos.iter().position(|t| t.id == id);
        if let Some(idx) = idx {
            gui::select_in(&self.todos.list, &self.todos.scroller, idx as i32);
        }
    }

    // Editing: the todo's text goes into the entry, Enter puts it back.

    fn start_edit(self: &Rc<Self>, id: i64) {
        let Some(todo) = self.state.borrow().todos.iter().find(|t| t.id == id).cloned() else {
            return;
        };
        self.state.borrow_mut().editing = Some(id);
        self.render_todos();
        self.pick_id(id);
        let entry = &self.todos.entry;
        entry.set_text(&todo.text);
        entry.grab_focus();
        entry.set_position(-1);
        self.render_mode();
    }

    fn save_edit(self: &Rc<Self>, id: i64, text: &str) {
        if text.is_empty() {
            return;
        }
        self.state.borrow_mut().editing = None;
        self.change(|s| s.set_text(id, text));
        self.todos.entry.set_text("");
        self.pick_id(id);
        self.render_mode();
    }

    fn cancel_edit(self: &Rc<Self>) {
        let Some(id) = self.state.borrow_mut().editing.take() else {
            return;
        };
        self.todos.entry.set_text("");
        self.render_todos();
        self.pick_id(id);
        self.render_mode();
    }

    // Removing: asked first.

    fn ask_remove(self: &Rc<Self>, todo: Todo) {
        self.confirm.text.set_text(&todo.text);
        self.state.borrow_mut().confirming = Some(todo);
        self.confirm.backdrop.set_visible(true);
    }

    fn cancel_remove(self: &Rc<Self>) {
        self.state.borrow_mut().confirming = None;
        self.confirm.backdrop.set_visible(false);
    }

    fn confirm_remove(self: &Rc<Self>) {
        let Some(todo) = self.state.borrow_mut().confirming.take() else {
            return;
        };
        self.confirm.backdrop.set_visible(false);
        let had_pick = self.todos.list.selected_row().is_some();
        let idx = self.state.borrow().todos.iter().position(|t| t.id == todo.id);
        if self.state.borrow().editing == Some(todo.id) {
            self.state.borrow_mut().editing = None;
            self.todos.entry.set_text("");
        }
        self.change(|s| s.remove(todo.id));
        // Stay where we were: on the next one, or the new last one.
        let n = self.state.borrow().todos.len();
        if let (true, Some(idx), true) = (had_pick, idx, n > 0) {
            gui::select_in(&self.todos.list, &self.todos.scroller, idx.min(n - 1) as i32);
        }
        self.render_mode();
    }

    fn todo_row(self: &Rc<Self>, todo: &Todo) -> gtk::ListBoxRow {
        let (row, content) = gui::list_row(&["todo"]);
        set_class(&row, "done", todo.done);
        let text = label(&todo.text, &["text"]);
        text.set_hexpand(true);
        text.set_wrap(true);
        text.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        text.set_max_width_chars(1);
        content.append(&text);
        set_class(&row, "editing", self.state.borrow().editing == Some(todo.id));

        // A click on the row ticks it off; on one of its buttons (which keep
        // the click to themselves) edits or removes it.
        let id = todo.id;
        let button = |glyph: &str, class: &str, tip: &str, f: fn(&Rc<App>, &Todo)| {
            let b = label(glyph, &["row-button", class]);
            b.set_tooltip_text(Some(tip));
            b.set_valign(gtk::Align::Center);
            let click = gtk::GestureClick::new();
            click.set_button(gdk::BUTTON_PRIMARY);
            click.connect_pressed(|g, _, _, _| {
                g.set_state(gtk::EventSequenceState::Claimed);
            });
            let weak = Rc::downgrade(self);
            let todo = todo.clone();
            click.connect_released(move |_, _, _, _| {
                if let Some(this) = weak.upgrade() {
                    f(&this, &todo);
                }
            });
            b.add_controller(click);
            content.append(&b);
        };
        button("✎", "edit", "Edit (Enter, F2)", |a, t| a.start_edit(t.id));
        button("×", "remove", "Remove (Del)", |a, t| a.ask_remove(t.clone()));

        let weak = Rc::downgrade(self);
        let done = todo.done;
        gui::on_release(&row, move || {
            if let Some(this) = weak.upgrade() {
                this.toggle(id, !done);
            }
        });
        row
    }

    // ── drawing ──────────────────────────────────────────────────────────

    fn render(self: &Rc<Self>) {
        self.load();
        {
            let st = self.state.borrow();
            let (sel, today) = (st.selected, st.now.today);
            self.title.set_text(&format!("{} {}", sel.month_name(), sel.year));

            for ((cell, num), d) in self.days.iter().zip(&st.grid) {
                num.set_text(&d.day.to_string());
                set_class(cell, "outside", d.month != sel.month);
                set_class(cell, "weekend", d.is_weekend());
                set_class(cell, "today", *d == today);
                set_class(cell, "selected", *d == sel);
                let tally = st.tallies.get(d).copied().unwrap_or_default();
                set_class(cell, "has-todos", tally.open() > 0);
                set_class(cell, "all-done", tally.total > 0 && tally.open() == 0);
                set_class(cell, "overdue", tally.open() > 0 && *d < today);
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
            set_class(&self.status, "error", st.error.is_some());
            match &st.error {
                Some(e) => self.status.set_text(e),
                // The day itself is over the todos.
                None => self.status.set_text(&format!(
                    "week {week} · day {} of {days_in_year} · {}",
                    sel.ordinal(),
                    date::relative(today, sel),
                )),
            }
        }
        self.render_todos();
        self.render_clock();
    }

    /// Read the grid's days and the selected day's todos from the database.
    fn load(&self) {
        let mut st = self.state.borrow_mut();
        st.grid = date::month_grid(st.selected, self.first_weekday);
        let Some(store) = &self.store else {
            return;
        };
        let (sel, today, first, last) = (st.selected, st.now.today, st.grid[0], st.grid[41]);
        let read = (|| -> anyhow::Result<_> {
            Ok((store.day(sel)?, store.tallies(first, last)?, store.open_before(today)?))
        })();
        match read {
            Ok((todos, tallies, left_open)) => {
                st.todos = todos;
                st.tallies = tallies;
                st.left_open = left_open;
            }
            Err(e) => st.error = Some(format!("{e:#}")),
        }
    }

    fn render_todos(self: &Rc<Self>) {
        let st = self.state.borrow();
        let sel = st.selected;
        let t = &self.todos;
        let open = st.todos.iter().filter(|t| !t.done).count();
        t.title.set_text(&match (st.todos.len(), open) {
            (0, _) => format!("Todo · {}", short(sel)),
            (_, 0) => format!("Todo · {} · all done", short(sel)),
            (_, n) => format!("Todo · {} · {n} open", short(sel)),
        });
        match st.left_open.filter(|&d| d != sel) {
            Some(d) => {
                t.left_open.set_text(&format!("↶ open on {}", short(d)));
                t.left_open.set_visible(true);
            }
            None => t.left_open.set_visible(false),
        }
        t.empty
            .set_text(&format!("Nothing for {}.", date::relative(st.now.today, sel)));
        t.entry
            .set_placeholder_text(Some(&format!("Add a todo for {}…", short(sel))));
        set_class(&t.entry, "editing", st.editing.is_some());

        let todos = st.todos.clone();
        drop(st);
        while let Some(row) = t.list.row_at_index(0) {
            t.list.remove(&row);
        }
        for todo in &todos {
            t.list.append(&self.todo_row(todo));
        }
    }

    /// The footer's key hints follow where the keyboard is.
    fn render_mode(&self) {
        let typing = self.typing();
        if !typing {
            self.todos.list.unselect_all();
        }
        let mode = if !typing {
            "grid"
        } else if self.state.borrow().editing.is_some() {
            "edit"
        } else if self.picked().is_some() {
            "picked"
        } else {
            "todo"
        };
        self.keys.set_visible_child_name(mode);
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
}

/// `Sun 6 Dec`.
fn short(d: Date) -> String {
    format!("{} {} {}", &d.weekday_name()[..3], d.day, &d.month_name()[..3])
}
