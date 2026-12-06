//! Rofi-style GTK4 front-end with two tabs, Wi-Fi and Bluetooth, sharing one
//! search entry, prompt page, status line and set of keys: type to filter,
//! ↑/↓ to move, Enter (or a double click) to act, Esc to back out, Tab to
//! switch tabs.
//!
//! This module holds the shell and everything both tabs share; the tabs
//! themselves are further `impl App` blocks in `wifi.rs` and `bt.rs`.
//!
//! The window, the theme and the widget helpers come from [`utils::gui`]:
//! code only builds the widget tree and toggles CSS classes that describe
//! state.

mod bt;
mod wifi;

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gtk::prelude::*;
use gtk::{gdk, glib};
use tokio::sync::{mpsc, oneshot};
use utils::gui::{self, label, set_class};
use utils::process::Notification;

use crate::bluez::{AdapterInfo, AgentRequest, Bluez, Device};
use crate::wifi::{Network, WifiBackend};

/// How often the lists refresh while idle. Bluetooth refreshes every tick
/// (one cheap D-Bus call); Wi-Fi, whose listing is heavier, every few.
const TICK: Duration = Duration::from_millis(1500);
const WIFI_EVERY: u32 = 3;
/// How long a manual Bluetooth rescan counts as "scanning" (discovery itself
/// runs as long as the tab is visible; this is the window in which devices
/// that went away may still drop out without the list reshuffling).
const BT_SCAN: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Wifi,
    Bluetooth,
}

impl Tab {
    fn name(self) -> &'static str {
        match self {
            Tab::Wifi => "wifi",
            Tab::Bluetooth => "bluetooth",
        }
    }

    fn other(self) -> Self {
        match self {
            Tab::Wifi => Tab::Bluetooth,
            Tab::Bluetooth => Tab::Wifi,
        }
    }
}

pub struct Options {
    /// User stylesheet loaded on top of the default one.
    pub style: PathBuf,
    /// The tab to open on.
    pub tab: Tab,
    /// Open straight into the share modal for the connected Wi-Fi network.
    pub share_connected: bool,
}

/// The two radios; either may be missing (the error explains why).
pub struct Backends {
    pub wifi: Result<Arc<dyn WifiBackend>, String>,
    pub bluez: Result<Arc<Bluez>, String>,
    /// Pairing requests from the BlueZ agent.
    pub agent_rx: mpsc::UnboundedReceiver<AgentRequest>,
}

/// Launch the GUI. Blocks until the window closes.
pub fn run(backends: Backends, opts: Options) -> glib::ExitCode {
    let rt = tokio::runtime::Handle::current();
    let style = opts.style.clone();
    gui::run(crate::PROGRAM, &style, move |gapp| {
        let ui = App::build(gapp, backends.wifi, backends.bluez, rt);
        ui.listen_agent(backends.agent_rx);
        ui.start(opts.tab, opts.share_connected);
        (ui.w.window.clone(), ui)
    })
}

/// Widgets we need to reach after construction.
struct Widgets {
    window: gtk::ApplicationWindow,
    root: gtk::Overlay,
    body: gtk::Box,
    tab_wifi: gtk::Button,
    tab_bt: gtk::Button,
    detail: gtk::Label,
    rescan: gtk::Button,
    power: gtk::Label,
    /// "lists" or "prompt".
    stack: gtk::Stack,
    /// One page per tab, named after [`Tab::name`].
    pages: gtk::Stack,
    search: gtk::Entry,
    status: gtk::Label,
    prompt_title: gtk::Label,
    prompt_subtitle: gtk::Label,
    prompt_code: gtk::Label,
    password: gtk::PasswordEntry,
    pin: gtk::Entry,
    prompt_error: gtk::Label,
    prompt_hint: gtk::Label,
    share_backdrop: gtk::Box,
    share_card: gtk::Box,
    share_title: gtk::Label,
    qr: gtk::DrawingArea,
    share_secret: gtk::Label,
}

/// One tab's list: rows are driven by ↑/↓ from the search entry, which keeps
/// the keyboard focus.
struct PageList {
    scroller: gtk::ScrolledWindow,
    list: gtk::ListBox,
    empty: gtk::Label,
}

impl PageList {
    fn new(kind: &str) -> Self {
        // A click selects; a double click (or Enter) acts.
        let (list, empty) = gui::list(&["items", kind], false);
        let scroller = gui::scrolled(&list, &["items", kind]);
        Self { scroller, list, empty }
    }

    fn selected(&self) -> Option<usize> {
        self.list.selected_row().map(|r| r.index() as usize)
    }

    /// Replace the rows and select `idx` (clamped to the last row).
    fn fill(&self, rows: Vec<gtk::ListBoxRow>, idx: usize) {
        self.list.remove_all();
        let len = rows.len();
        for row in rows {
            self.list.append(&row);
        }
        if len > 0 {
            self.select(idx.min(len - 1));
        }
    }

    fn step(&self, delta: i32) {
        let mut len = 0;
        while self.list.row_at_index(len).is_some() {
            len += 1;
        }
        if len == 0 {
            return;
        }
        let cur = self.selected().map_or(0, |i| i as i32);
        self.select((cur + delta).rem_euclid(len) as usize);
    }

    fn select(&self, idx: usize) {
        let Some(row) = self.list.row_at_index(idx as i32) else {
            return;
        };
        self.list.select_row(Some(&row));
        // Scroll just enough to keep the row visible.
        let adj = self.scroller.vadjustment();
        if let Some(b) = row.compute_bounds(&self.list) {
            let (top, bottom) = (b.y() as f64, (b.y() + b.height()) as f64);
            if top < adj.value() {
                adj.set_value(top);
            } else if bottom > adj.value() + adj.page_size() {
                adj.set_value(bottom - adj.page_size());
            }
        }
    }
}

/// A tab: its list, its own status line text, and its state.
struct Page<S> {
    list: PageList,
    status: RefCell<String>,
    /// Why this radio isn't available, if it isn't.
    unavailable: Option<String>,
    state: RefCell<S>,
}

/// An in-flight connect (or pair + connect). It doesn't block the UI: Esc
/// cancels it, and activating another network/device replaces it.
#[derive(Clone)]
struct Op {
    /// Distinguishes this attempt from earlier, canceled ones.
    id: u64,
    /// Network id / device path.
    key: String,
    pairing: bool,
}

/// The attempt in flight on a tab, shared with the background task running it:
/// once that task's D-Bus call returns it checks whether it is still the
/// current attempt and, if not, tears down a connection that came up anyway
/// (BlueZ and iwd can't always interrupt a pending connect).
type OpSlot = Arc<Mutex<Option<Op>>>;

fn current_op(slot: &OpSlot) -> Option<Op> {
    slot.lock().unwrap().clone()
}

/// Returned by an attempt that was canceled; never shown.
const CANCELED: &str = "canceled";

#[derive(Default)]
struct WifiState {
    networks: Vec<Network>,
    /// Networks currently shown in the list, in row order.
    shown: Vec<Network>,
    powered: Option<bool>,
    /// A scan is running; networks that went missing stay listed until it ends.
    scanning: bool,
    /// The QR code on display, while the share modal is open.
    share: Option<qrcode::QrCode>,
}

#[derive(Default)]
struct BtState {
    adapter: Option<AdapterInfo>,
    devices: Vec<Device>,
    /// Devices currently shown in the list, in row order.
    shown: Vec<Device>,
    /// A manual rescan is running; devices that went missing stay listed
    /// until it ends. Bumped (not just set) so an old timer can't end a newer scan.
    scanning: Option<u64>,
}

/// What the prompt page is currently asking. Dropping a pending `reply`
/// rejects the request on the BlueZ side.
enum Prompt {
    /// Passphrase for a secured Wi-Fi network without a saved profile.
    Password(Network),
    /// Yes/no for a Bluetooth pairing (optionally showing a passkey to compare).
    Confirm(oneshot::Sender<bool>),
    /// A Bluetooth PIN or passkey to type in.
    Pin {
        numeric: bool,
        reply: oneshot::Sender<Option<String>>,
    },
    /// A code shown for the user to type on the Bluetooth device.
    Passkey,
    /// Confirmation before forgetting a Bluetooth device.
    Forget(Device),
}

impl Prompt {
    fn tab(&self) -> Tab {
        match self {
            Prompt::Password(_) => Tab::Wifi,
            _ => Tab::Bluetooth,
        }
    }
}

/// Which text field the prompt page shows.
#[derive(PartialEq, Eq)]
enum Field {
    None,
    Password,
    Pin,
}

struct App {
    rt: tokio::runtime::Handle,
    w: Widgets,
    wifi_backend: Option<Arc<dyn WifiBackend>>,
    bluez: Option<Arc<Bluez>>,
    wifi: Page<WifiState>,
    bt: Page<BtState>,
    wifi_op: OpSlot,
    bt_op: OpSlot,
    last_op_id: Cell<u64>,
    tab: Cell<Tab>,
    /// A short blocking action (power, disconnect, forget) is running.
    busy: Cell<bool>,
    prompt: RefCell<Option<Prompt>>,
    /// `--share`: share the connected network once the first list arrives.
    share_on_load: Cell<bool>,
}

impl App {
    fn build(
        gapp: &gtk::Application,
        wifi: Result<Arc<dyn WifiBackend>, String>,
        bluez: Result<Arc<Bluez>, String>,
        rt: tokio::runtime::Handle,
    ) -> Rc<Self> {
        use gtk::Orientation::{Horizontal, Vertical};

        let window = gui::window(gapp, crate::PROGRAM, "Wireless");

        // ── header: tabs, detail, power ──────────────────────
        let tab_wifi = tab_button("Wi-Fi", Tab::Wifi);
        let tab_bt = tab_button("Bluetooth", Tab::Bluetooth);
        let tabs = gtk::Box::new(Horizontal, 0);
        tabs.add_css_class("tabs");
        tabs.append(&tab_wifi);
        tabs.append(&tab_bt);
        let detail = label("", &["detail"]);
        detail.set_hexpand(true);
        detail.set_xalign(1.0);
        detail.set_ellipsize(gtk::pango::EllipsizeMode::End);
        detail.set_valign(gtk::Align::Center);
        let rescan = gtk::Button::with_label("↻");
        rescan.add_css_class("rescan");
        rescan.set_can_focus(false);
        rescan.set_valign(gtk::Align::Center);
        rescan.set_tooltip_text(Some("Rescan (F5 / Ctrl+R)"));
        let power = label("", &["power"]);
        power.set_valign(gtk::Align::Center);
        power.set_tooltip_text(Some("Ctrl+P to toggle"));
        let header = gtk::Box::new(Horizontal, 0);
        header.add_css_class("header");
        header.append(&tabs);
        header.append(&detail);
        header.append(&rescan);
        header.append(&power);

        // ── list pages ───────────────────────────────────────
        let search = gtk::Entry::builder().hexpand(true).build();
        search.add_css_class("search");
        let wifi_list = PageList::new("networks");
        let bt_list = PageList::new("devices");
        let pages = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::SlideLeftRight)
            .transition_duration(150)
            .vexpand(true)
            .build();
        pages.add_named(&wifi_list.scroller, Some(Tab::Wifi.name()));
        pages.add_named(&bt_list.scroller, Some(Tab::Bluetooth.name()));
        let list_page = gtk::Box::new(Vertical, 0);
        list_page.add_css_class("list-page");
        list_page.append(&search);
        list_page.append(&pages);

        // ── prompt page ──────────────────────────────────────
        let prompt_title = label("", &["title"]);
        let prompt_subtitle = label("", &["subtitle"]);
        prompt_subtitle.set_wrap(true);
        let prompt_code = label("", &["code"]);
        let password = gtk::PasswordEntry::builder()
            .placeholder_text("Password")
            .show_peek_icon(true)
            .build();
        password.add_css_class("password");
        let pin = gtk::Entry::new();
        pin.add_css_class("pin");
        let prompt_error = label("", &["error"]);
        let prompt_hint = label("", &["hint"]);
        let prompt = gtk::Box::new(Vertical, 0);
        prompt.add_css_class("prompt");
        for w in [
            prompt_title.upcast_ref::<gtk::Widget>(),
            prompt_subtitle.upcast_ref(),
            prompt_code.upcast_ref(),
            password.upcast_ref(),
            pin.upcast_ref(),
            prompt_error.upcast_ref(),
            prompt_hint.upcast_ref(),
        ] {
            prompt.append(w);
        }

        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .transition_duration(120)
            .vexpand(true)
            .build();
        stack.add_named(&list_page, Some("lists"));
        stack.add_named(&prompt, Some("prompt"));

        let status = label("", &["status"]);

        let body = gtk::Box::new(Vertical, 0);
        body.add_css_class("body");
        body.append(&header);
        body.append(&stack);
        body.append(&status);

        // ── share modal (overlaid on the body) ───────────────
        let share_title = label("", &["title"]);
        share_title.set_xalign(0.5);
        let qr = gtk::DrawingArea::new();
        qr.add_css_class("qr");
        qr.set_halign(gtk::Align::Center);
        let scan_hint = label("Scan with your phone's camera to join", &["hint"]);
        scan_hint.set_xalign(0.5);
        let share_secret = label("", &["secret"]);
        share_secret.set_xalign(0.5);
        share_secret.set_selectable(true);
        share_secret.set_tooltip_text(Some("Hover to reveal"));
        let close_hint = label("Esc to close", &["hint", "close"]);
        close_hint.set_xalign(0.5);
        let share_card = gtk::Box::new(Vertical, 0);
        share_card.add_css_class("share-card");
        share_card.set_halign(gtk::Align::Center);
        share_card.set_valign(gtk::Align::Center);
        share_card.set_vexpand(true);
        for w in [
            share_title.upcast_ref::<gtk::Widget>(),
            qr.upcast_ref(),
            scan_hint.upcast_ref(),
            share_secret.upcast_ref(),
            close_hint.upcast_ref(),
        ] {
            share_card.append(w);
        }
        let share_backdrop = gtk::Box::new(Vertical, 0);
        share_backdrop.add_css_class("share-backdrop");
        share_backdrop.append(&share_card);
        share_backdrop.set_visible(false);

        let root = gtk::Overlay::new();
        root.add_css_class("root");
        root.set_child(Some(&body));
        root.add_overlay(&share_backdrop);
        gui::set_content(&window, &root);

        let (wifi_backend, wifi_unavailable) = split(wifi);
        let (bluez, bt_unavailable) = split(bluez);
        let app = Rc::new(Self {
            rt,
            w: Widgets {
                window,
                root,
                body,
                tab_wifi,
                tab_bt,
                detail,
                rescan,
                power,
                stack,
                pages,
                search,
                status,
                prompt_title,
                prompt_subtitle,
                prompt_code,
                password,
                pin,
                prompt_error,
                prompt_hint,
                share_backdrop,
                share_card,
                share_title,
                qr,
                share_secret,
            },
            wifi_backend,
            bluez,
            wifi: Page {
                list: wifi_list,
                status: RefCell::default(),
                unavailable: wifi_unavailable,
                state: RefCell::default(),
            },
            bt: Page {
                list: bt_list,
                status: RefCell::default(),
                unavailable: bt_unavailable,
                state: RefCell::default(),
            },
            wifi_op: OpSlot::default(),
            bt_op: OpSlot::default(),
            last_op_id: Cell::new(0),
            tab: Cell::new(Tab::Wifi),
            busy: Cell::new(false),
            prompt: RefCell::new(None),
            share_on_load: Cell::new(false),
        });
        app.connect_signals();
        app
    }

    fn connect_signals(self: &Rc<Self>) {
        let w = &self.w;

        let this = self.clone();
        w.search.connect_changed(move |_| this.render(this.tab.get(), false));

        let this = self.clone();
        w.search.connect_activate(move |_| this.activate());

        let this = self.clone();
        w.rescan.connect_clicked(move |_| {
            if this.prompt.borrow().is_none() && this.wifi.state.borrow().share.is_none() {
                this.refresh(this.tab.get(), true);
            }
        });

        for list in [&self.wifi.list.list, &self.bt.list.list] {
            let this = self.clone();
            list.connect_row_activated(move |list, row| {
                list.select_row(Some(row));
                this.activate();
            });
        }

        for (button, tab) in [(&w.tab_wifi, Tab::Wifi), (&w.tab_bt, Tab::Bluetooth)] {
            let this = self.clone();
            button.connect_clicked(move |_| this.switch_tab(tab));
        }

        // Capture phase, so shortcuts work no matter which widget has focus.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = self.clone();
        keys.connect_key_pressed(move |_, key, _, mods| {
            let sharing = this.wifi.state.borrow().share.is_some();
            let prompting = this.prompt.borrow().is_some();
            let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
            let tab = this.tab.get();
            match key {
                gdk::Key::Escape => this.escape(),
                // The share modal swallows everything else.
                _ if sharing => {}
                gdk::Key::Return | gdk::Key::KP_Enter if prompting => this.submit_prompt(),
                _ if prompting => return glib::Propagation::Proceed,
                gdk::Key::Tab | gdk::Key::ISO_Left_Tab => this.switch_tab(tab.other()),
                gdk::Key::Down => this.page_list(tab).step(1),
                gdk::Key::Up => this.page_list(tab).step(-1),
                gdk::Key::F5 => this.refresh(tab, true),
                gdk::Key::r | gdk::Key::R if ctrl => this.refresh(tab, true),
                gdk::Key::p | gdk::Key::P if ctrl => this.toggle_power(),
                gdk::Key::s | gdk::Key::S if ctrl && tab == Tab::Wifi => this.wifi_share_selected(),
                gdk::Key::d | gdk::Key::D if ctrl && tab == Tab::Bluetooth => this.bt_ask_forget(),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        w.window.add_controller(keys);

        self.wifi_connect_share_signals();

        let this = Rc::downgrade(self);
        let tick = Cell::new(0u32);
        glib::timeout_add_local(TICK, move || {
            let Some(this) = this.upgrade() else {
                return glib::ControlFlow::Break;
            };
            // Keep refreshing during a connection attempt (it can take a
            // while), but not while a prompt is up or a short action runs.
            if this.prompt.borrow().is_none() && !this.busy.get() {
                let n = tick.get().wrapping_add(1);
                tick.set(n);
                this.bt_load();
                if n.is_multiple_of(WIFI_EVERY) {
                    this.wifi_load();
                }
            }
            glib::ControlFlow::Continue
        });
    }

    fn start(self: &Rc<Self>, tab: Tab, share: bool) {
        // Open on the other tab when the requested radio isn't there at all.
        let tab = if self.page_unavailable(tab) && !self.page_unavailable(tab.other()) {
            tab.other()
        } else {
            tab
        };
        for tab in [Tab::Wifi, Tab::Bluetooth] {
            if let Some(reason) = self.page_unavailable_reason(tab) {
                self.set_status(tab, &format!("unavailable: {}", short_error(&reason)));
            }
        }
        self.share_on_load.set(share);
        self.show_tab(tab);
        self.w.search.grab_focus();
        self.wifi_rescan(false);
        self.wifi_load();
        self.bt_load();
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

    /// Run a short action on `tab` with the UI marked busy, then show `ok` (or
    /// the error) in that tab's status line and refresh it.
    fn run_action<F>(self: &Rc<Self>, tab: Tab, pending: String, ok: String, fut: F)
    where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        self.set_busy(true);
        self.set_status(tab, &pending);
        let this = self.clone();
        self.spawn(async move { fut.await.map_err(|e| e.to_string()) }, move |res| {
            this.set_busy(false);
            this.set_status(
                tab,
                &match res {
                    Ok(()) => ok,
                    Err(e) => friendly_error(&e),
                },
            );
            this.refresh(tab, false);
        });
    }

    fn next_op(&self, key: String, pairing: bool) -> Op {
        let id = self.last_op_id.get() + 1;
        self.last_op_id.set(id);
        Op { id, key, pairing }
    }

    // ── tabs ─────────────────────────────────────────────────

    /// Switch tabs on the user's request (not while a prompt or modal is up).
    fn switch_tab(self: &Rc<Self>, tab: Tab) {
        if tab == self.tab.get() || self.prompt.borrow().is_some() || self.wifi.state.borrow().share.is_some() {
            return;
        }
        self.show_tab(tab);
        // Bluetooth discovery follows the visible tab.
        self.bt_load();
    }

    fn show_tab(self: &Rc<Self>, tab: Tab) {
        self.tab.set(tab);
        self.w.pages.set_visible_child_name(tab.name());
        for (button, t) in [(&self.w.tab_wifi, Tab::Wifi), (&self.w.tab_bt, Tab::Bluetooth)] {
            if t == tab {
                button.add_css_class("active");
            } else {
                button.remove_css_class("active");
            }
        }
        self.w.search.set_placeholder_text(Some(match tab {
            Tab::Wifi => "Type to filter networks…",
            Tab::Bluetooth => "Type to filter devices…",
        }));
        // The filter belongs to the page it was typed on.
        if self.w.search.text().is_empty() {
            self.render(tab, true);
        } else {
            self.w.search.set_text(""); // re-renders via `changed`
        }
        self.w.status.set_text(&self.page_status(tab).borrow());
        self.update_header();
    }

    /// Tab buttons, the detail label and the power pill.
    fn update_header(&self) {
        let (wifi_on, wifi_connected) = {
            let s = self.wifi.state.borrow();
            (s.powered, s.networks.iter().any(|n| n.connected))
        };
        let (bt_on, bt_connected, adapter) = {
            let s = self.bt.state.borrow();
            let adapter = s.adapter.as_ref().map(|a| a.name.clone());
            (
                s.adapter.as_ref().map(|a| a.powered),
                s.devices.iter().any(|d| d.connected),
                adapter,
            )
        };
        for (button, unavailable, on, connected) in [
            (
                &self.w.tab_wifi,
                self.wifi.unavailable.is_some(),
                wifi_on,
                wifi_connected,
            ),
            (&self.w.tab_bt, self.bt.unavailable.is_some(), bt_on, bt_connected),
        ] {
            set_class(button, "unavailable", unavailable);
            set_class(button, "off", on == Some(false));
            set_class(button, "connected", connected && on != Some(false));
        }

        let (detail, on) = match self.tab.get() {
            Tab::Wifi => (self.wifi_backend.as_ref().map(|b| b.name().to_owned()), wifi_on),
            Tab::Bluetooth => (adapter, bt_on),
        };
        self.w.detail.set_text(&detail.unwrap_or_else(|| "unavailable".into()));
        let scanning = match self.tab.get() {
            Tab::Wifi => self.wifi.state.borrow().scanning,
            Tab::Bluetooth => self.bt.state.borrow().scanning.is_some(),
        };
        self.w.rescan.set_visible(on == Some(true));
        set_class(&self.w.rescan, "scanning", scanning);
        self.w.power.set_visible(on.is_some());
        self.w.power.set_text(if on == Some(true) { "on" } else { "off" });
        set_class(&self.w.power, "on", on == Some(true));
        set_class(&self.w.power, "off", on == Some(false));
        set_class(&self.w.root, "off", on == Some(false));
    }

    fn page_list(&self, tab: Tab) -> &PageList {
        match tab {
            Tab::Wifi => &self.wifi.list,
            Tab::Bluetooth => &self.bt.list,
        }
    }

    fn page_status(&self, tab: Tab) -> &RefCell<String> {
        match tab {
            Tab::Wifi => &self.wifi.status,
            Tab::Bluetooth => &self.bt.status,
        }
    }

    fn page_unavailable(&self, tab: Tab) -> bool {
        self.page_unavailable_reason(tab).is_some()
    }

    fn page_unavailable_reason(&self, tab: Tab) -> Option<String> {
        match tab {
            Tab::Wifi => self.wifi.unavailable.clone(),
            Tab::Bluetooth => self.bt.unavailable.clone(),
        }
    }

    /// The filter text, for the visible tab only.
    fn needle(&self, tab: Tab) -> String {
        if tab == self.tab.get() {
            self.w.search.text().to_lowercase()
        } else {
            String::new()
        }
    }

    fn render(self: &Rc<Self>, tab: Tab, keep_selection: bool) {
        match tab {
            Tab::Wifi => self.wifi_render(keep_selection),
            Tab::Bluetooth => self.bt_render(keep_selection),
        }
    }

    /// Reload a tab; `loud` (F5, Ctrl+R, the ↻ button) rescans and says so.
    fn refresh(self: &Rc<Self>, tab: Tab, loud: bool) {
        match tab {
            Tab::Wifi if loud => self.wifi_rescan(true),
            Tab::Wifi => self.wifi_load(),
            Tab::Bluetooth if loud => self.bt_rescan(),
            Tab::Bluetooth => self.bt_load(),
        }
    }

    // ── actions shared by both tabs ──────────────────────────

    /// What Enter / a double click on the selected row does.
    fn activate(self: &Rc<Self>) {
        if self.busy.get() || self.prompt.borrow().is_some() {
            return;
        }
        match self.tab.get() {
            Tab::Wifi => self.wifi_activate(),
            Tab::Bluetooth => self.bt_activate(),
        }
    }

    fn toggle_power(self: &Rc<Self>) {
        match self.tab.get() {
            Tab::Wifi => {
                if let Some(on) = self.wifi.state.borrow().powered {
                    self.wifi_set_power(!on);
                }
            }
            Tab::Bluetooth => {
                let on = self.bt.state.borrow().adapter.as_ref().map(|a| a.powered);
                if let Some(on) = on {
                    self.bt_set_power(!on);
                }
            }
        }
    }

    /// Esc backs out one level: modal → prompt → in-flight attempt → window.
    fn escape(self: &Rc<Self>) {
        if self.wifi.state.borrow().share.is_some() {
            self.wifi_close_share();
            return;
        }
        let prompt = self.prompt.borrow_mut().take();
        match prompt {
            Some(Prompt::Forget(_)) => {
                self.close_prompt();
                self.show_summary(Tab::Bluetooth);
            }
            Some(Prompt::Password(net)) => {
                self.close_prompt();
                if current_op(&self.wifi_op).is_some_and(|op| op.key == net.id) {
                    self.wifi_cancel_op();
                } else {
                    self.show_summary(Tab::Wifi);
                }
            }
            // A pairing prompt belongs to the attempt: backing out of it
            // cancels the whole pairing.
            Some(_) => {
                self.close_prompt();
                self.bt_cancel_op();
            }
            None => match self.tab.get() {
                Tab::Wifi if current_op(&self.wifi_op).is_some() => self.wifi_cancel_op(),
                Tab::Bluetooth if current_op(&self.bt_op).is_some() => self.bt_cancel_op(),
                _ => self.w.window.close(),
            },
        }
    }

    // ── prompt page ──────────────────────────────────────────

    fn show_prompt(self: &Rc<Self>, prompt: Prompt, title: &str, subtitle: &str, code: Option<&str>, hint: &str) {
        let tab = prompt.tab();
        let field = match prompt {
            Prompt::Password(_) => Field::Password,
            Prompt::Pin { .. } => Field::Pin,
            _ => Field::None,
        };
        // A pairing request can come in while another tab or the share modal
        // is up: bring its tab forward.
        self.wifi_close_share();
        if tab != self.tab.get() {
            self.show_tab(tab);
        }
        // Replacing an open prompt drops (and so rejects) its pending reply.
        *self.prompt.borrow_mut() = Some(prompt);

        let w = &self.w;
        w.prompt_title.set_text(title);
        w.prompt_subtitle.set_text(subtitle);
        w.prompt_code.set_text(code.unwrap_or(""));
        w.prompt_code.set_visible(code.is_some());
        w.password.set_text("");
        w.password.set_visible(field == Field::Password);
        w.pin.set_text("");
        w.pin.set_visible(field == Field::Pin);
        w.prompt_error.set_visible(false);
        w.prompt_hint.set_text(hint);
        w.root.add_css_class("prompting");
        w.stack.set_visible_child_name("prompt");
        match field {
            Field::Password => {
                w.password.grab_focus();
            }
            Field::Pin => {
                w.pin.grab_focus();
            }
            Field::None => GtkWindowExt::set_focus(&w.window, None::<&gtk::Widget>),
        }
    }

    fn close_prompt(&self) {
        *self.prompt.borrow_mut() = None;
        self.w.root.remove_css_class("prompting");
        self.w.stack.set_visible_child_name("lists");
        self.w.search.grab_focus();
    }

    fn prompt_error(&self, text: &str) {
        self.w.prompt_error.set_text(text);
        self.w.prompt_error.set_visible(true);
    }

    /// Enter on the prompt page.
    fn submit_prompt(self: &Rc<Self>) {
        let Some(prompt) = self.prompt.borrow_mut().take() else {
            return;
        };
        match prompt {
            Prompt::Password(net) => self.wifi_submit_password(net),
            Prompt::Forget(dev) => {
                self.close_prompt();
                self.bt_forget(dev);
            }
            other => self.bt_submit_prompt(other),
        }
    }

    // ── status line ──────────────────────────────────────────

    /// Set a tab's status text; it shows when that tab is visible.
    fn set_status(&self, tab: Tab, text: &str) {
        *self.page_status(tab).borrow_mut() = text.to_owned();
        if tab == self.tab.get() {
            self.w.status.set_text(text);
        }
    }

    /// Show the tab's summary unless something is in progress there.
    fn show_summary(&self, tab: Tab) {
        let op = match tab {
            Tab::Wifi => current_op(&self.wifi_op),
            Tab::Bluetooth => current_op(&self.bt_op),
        };
        if self.busy.get() || op.is_some() || self.page_unavailable(tab) {
            return;
        }
        let text = match tab {
            Tab::Wifi => self.wifi_summary(),
            Tab::Bluetooth => self.bt_summary(),
        };
        self.set_status(tab, &text);
    }

    fn set_busy(&self, busy: bool) {
        self.busy.set(busy);
        self.sync_busy();
    }

    /// `.busy` on the root while an action or a connection attempt runs.
    fn sync_busy(&self) {
        let working = self.busy.get() || current_op(&self.wifi_op).is_some() || current_op(&self.bt_op).is_some();
        set_class(&self.w.root, "busy", working);
    }
}

/// Fold a fresh listing into the one on screen without reordering it: entries
/// still present keep their place (with fresh data), new ones go to the end,
/// and gone ones are dropped — unless `keep_missing` (a scan is still running,
/// so "missing" may just mean "not seen yet"), then they stay as they were.
fn merge_stable<T, K: PartialEq>(old: Vec<T>, new: Vec<T>, keep_missing: bool, key: impl Fn(&T) -> K) -> Vec<T> {
    let mut fresh: Vec<Option<T>> = new.into_iter().map(Some).collect();
    let mut out = Vec::with_capacity(fresh.len().max(old.len()));
    for o in old {
        let k = key(&o);
        match fresh.iter_mut().find(|n| n.as_ref().is_some_and(|n| key(n) == k)) {
            Some(slot) => out.extend(slot.take()),
            None if keep_missing => out.push(o),
            None => {}
        }
    }
    out.extend(fresh.into_iter().flatten());
    out
}

fn split<T>(r: Result<T, String>) -> (Option<T>, Option<String>) {
    match r {
        Ok(v) => (Some(v), None),
        Err(e) => (None, Some(e)),
    }
}

fn tab_button(text: &str, tab: Tab) -> gtk::Button {
    use gtk::Orientation::Horizontal;

    let content = gtk::Box::new(Horizontal, 0);
    let dot = gtk::Box::new(Horizontal, 0);
    dot.add_css_class("indicator");
    dot.set_valign(gtk::Align::Center);
    content.append(&dot);
    content.append(&label(text, &["label"]));

    let button = gtk::Button::new();
    button.set_child(Some(&content));
    button.add_css_class("tab");
    button.add_css_class(tab.name());
    button.set_can_focus(false);
    button.set_tooltip_text(Some("Tab to switch"));
    button
}

/// A list row with the shared layout: indicator, name, then whatever tags.
/// `progress` ("connecting…" / "pairing…") marks the row being connected.
fn item_row(kind: &str, name: &str, progress: Option<&str>, classes: &[(&str, bool)]) -> (gtk::ListBoxRow, gtk::Box) {
    let (row, content) = gui::list_row(&["item", kind]);
    for &(class, on) in classes {
        set_class(&row, class, on);
    }
    set_class(&row, "connecting", progress.is_some());

    let name = label(name, &["name"]);
    name.set_hexpand(true);
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    content.append(&name);

    if let Some(text) = progress {
        content.append(&label(text, &["tag", "progress"]));
    }
    (row, content)
}

/// Four bars, the first `level` of them `.filled`; the meter itself carries
/// `.level-N` and a `.strong`/`.medium`/`.weak` class.
fn signal_meter(strength: u8, tooltip: &str) -> gtk::Box {
    use gtk::Orientation::Horizontal;

    let level = (strength as usize * 4).div_ceil(100).min(4);
    let meter = gtk::Box::new(Horizontal, 0);
    meter.add_css_class("signal");
    meter.add_css_class(&format!("level-{level}"));
    meter.add_css_class(if strength >= 60 {
        "strong"
    } else if strength >= 35 {
        "medium"
    } else {
        "weak"
    });
    meter.set_valign(gtk::Align::Center);
    meter.set_tooltip_text(Some(tooltip));

    for i in 0..4 {
        let bar = gtk::Box::new(Horizontal, 0);
        bar.add_css_class("bar");
        if i < level {
            bar.add_css_class("filled");
        }
        bar.set_valign(gtk::Align::End);
        meter.append(&bar);
    }
    meter
}

/// Trim the verbose D-Bus wrapping off an error for a one-line status.
fn short_error(e: &str) -> String {
    e.rsplit(':').next().unwrap_or(e).trim().to_owned()
}

/// Turn a BlueZ / iwd / NM error into something readable for the status line.
fn friendly_error(e: &str) -> String {
    let lower = e.to_lowercase();
    let known = [
        ("rfkill", "blocked by rfkill (try: rfkill unblock all)"),
        ("page-timeout", "device not reachable — is it on and nearby?"),
        ("page timeout", "device not reachable — is it on and nearby?"),
        ("host is down", "device not reachable — is it on and nearby?"),
        (
            "profile-unavailable",
            "no supported profile (is your audio server running?)",
        ),
        ("authenticationrejected", "pairing rejected"),
        ("authenticationcanceled", "pairing canceled"),
        ("authenticationfailed", "authentication failed"),
        ("authenticationtimeout", "pairing timed out"),
        ("connectionattemptfailed", "connection attempt failed"),
        ("notready", "not ready"),
        ("inprogress", "already in progress"),
    ];
    let squashed = lower.replace([' ', '.'], "");
    for (needle, msg) in known {
        if lower.contains(needle) || squashed.contains(needle) {
            return msg.to_owned();
        }
    }
    short_error(e)
}

/// Best-effort desktop notification; nothing happens without `notify-send`.
fn notify(app: &str, body: &str) {
    Notification {
        app,
        icon: None,
        critical: false,
        summary: app,
        body,
    }
    .send();
}

#[cfg(test)]
mod tests {
    use super::merge_stable;

    #[test]
    fn merge_keeps_order_drops_gone_appends_new() {
        let old = vec![("a", 1), ("b", 1), ("c", 1)];
        // The backend now reports c strongest and a new entry d; b is gone.
        let new = vec![("d", 2), ("c", 2), ("a", 2)];
        assert_eq!(
            merge_stable(old, new, false, |x| x.0),
            vec![("a", 2), ("c", 2), ("d", 2)]
        );
    }

    #[test]
    fn merge_keeps_missing_while_scanning() {
        let old = vec![("a", 1), ("b", 1), ("c", 1)];
        let new = vec![("c", 2), ("e", 2)];
        assert_eq!(
            merge_stable(old, new, true, |x| x.0),
            vec![("a", 1), ("b", 1), ("c", 2), ("e", 2)]
        );
    }

    #[test]
    fn merge_from_empty_takes_backend_order() {
        let new = vec![("x", 0), ("y", 0)];
        assert_eq!(merge_stable(Vec::new(), new, false, |x| x.0), vec![("x", 0), ("y", 0)]);
    }
}
