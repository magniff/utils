//! The Wi-Fi tab: networks from iwd / NetworkManager, inline passphrase
//! prompt, and sharing saved networks as a QR code.

use std::rc::Rc;

use gtk::prelude::*;

use super::{App, CANCELED, Prompt, Tab, current_op, item_row, label, merge_stable, notify, short_error, signal_meter};
use crate::wifi::{Network, Security};

impl App {
    pub(super) fn wifi_load(self: &Rc<Self>) {
        let Some(b) = self.wifi_backend.clone() else {
            return;
        };
        let this = self.clone();
        self.spawn(
            async move {
                let on = b.powered().await.map_err(|e| e.to_string())?;
                // A powered-off iwd device has no station to list.
                let nets = if on {
                    b.networks().await.map_err(|e| e.to_string())?
                } else {
                    Vec::new()
                };
                Ok::<_, String>((on, nets))
            },
            move |res| match res {
                Ok((on, nets)) => {
                    {
                        let mut s = this.wifi.state.borrow_mut();
                        s.powered = Some(on);
                        // Keep the rows where they are: only drop networks that
                        // went away and append new ones (never re-sort by signal).
                        let keep_missing = on && s.scanning;
                        let old = std::mem::take(&mut s.networks);
                        s.networks = merge_stable(old, nets, keep_missing, |n| (n.ssid.clone(), n.security));
                    }
                    this.wifi_render(true);
                    this.update_header();
                    this.show_summary(Tab::Wifi);
                    if this.share_on_load.take() {
                        let connected = this.wifi.state.borrow().networks.iter().find(|n| n.connected).cloned();
                        match connected {
                            Some(net) => this.wifi_share(net),
                            None => this.set_status(Tab::Wifi, "--share: not connected to a network"),
                        }
                    }
                }
                Err(e) => this.set_status(Tab::Wifi, &format!("error: {}", short_error(&e))),
            },
        );
    }

    /// Scan for networks. While the scan runs, the list keeps networks that
    /// haven't been seen again yet; once it's done, ones still missing drop out.
    pub(super) fn wifi_rescan(self: &Rc<Self>, loud: bool) {
        let Some(b) = self.wifi_backend.clone() else {
            return;
        };
        {
            let mut s = self.wifi.state.borrow_mut();
            if s.powered == Some(false) || s.scanning {
                return;
            }
            s.scanning = true;
        }
        self.update_header();
        self.show_summary(Tab::Wifi);
        let this = self.clone();
        self.spawn(async move { b.scan().await.map_err(|e| e.to_string()) }, move |res| {
            this.wifi.state.borrow_mut().scanning = false;
            this.update_header();
            match res {
                Ok(()) => this.wifi_load(),
                Err(e) if loud => {
                    this.set_status(Tab::Wifi, &format!("scan failed: {}", short_error(&e)));
                    this.wifi_load();
                }
                Err(_) => this.wifi_load(),
            }
        });
    }

    /// Rebuild the list from `networks` and the filter, keeping the selected
    /// network selected if it's still shown.
    pub(super) fn wifi_render(self: &Rc<Self>, keep_selection: bool) {
        let prev = keep_selection.then(|| self.wifi_selected()).flatten();
        let prev_idx = if keep_selection {
            self.wifi.list.selected()
        } else {
            None
        };
        let needle = self.needle(Tab::Wifi);
        let connecting = current_op(&self.wifi_op).map(|op| op.key);

        let (shown, powered, total) = {
            let s = self.wifi.state.borrow();
            let shown: Vec<Network> = s
                .networks
                .iter()
                .filter(|n| needle.is_empty() || n.ssid.to_lowercase().contains(&needle))
                .cloned()
                .collect();
            (shown, s.powered, s.networks.len())
        };

        let empty = if let Some(reason) = &self.wifi.unavailable {
            format!("No Wi-Fi: {}", short_error(reason))
        } else if powered == Some(false) {
            "Wi-Fi is off — press Enter to turn it on".into()
        } else if total == 0 {
            "No networks in range yet…".into()
        } else {
            "No networks match".into()
        };
        self.wifi.list.empty.set_text(&empty);

        let rows = shown
            .iter()
            .map(|net| {
                let progress = (connecting.as_deref() == Some(net.id.as_str())).then_some("connecting…");
                let this = Rc::downgrade(self);
                network_row(net, progress, move |net| {
                    if let Some(this) = this.upgrade() {
                        this.wifi_share(net);
                    }
                })
            })
            .collect();
        // The same network if it's still there, else the row that took its place.
        let idx = prev
            .and_then(|p| shown.iter().position(|n| n.ssid == p.ssid && n.security == p.security))
            .or(prev_idx)
            .unwrap_or(0);
        self.wifi.state.borrow_mut().shown = shown;
        self.wifi.list.fill(rows, idx);
    }

    fn wifi_selected(&self) -> Option<Network> {
        let idx = self.wifi.list.selected()?;
        self.wifi.state.borrow().shown.get(idx).cloned()
    }

    pub(super) fn wifi_activate(self: &Rc<Self>) {
        if self.wifi_backend.is_none() {
            return;
        }
        if self.wifi.state.borrow().powered == Some(false) {
            self.wifi_set_power(true);
            return;
        }
        let Some(net) = self.wifi_selected() else {
            return;
        };
        if current_op(&self.wifi_op).is_some_and(|op| op.key == net.id) {
            return; // already on it
        }
        if net.connected {
            self.wifi_cancel_op();
            self.wifi_disconnect();
        } else if net.security.needs_passphrase() && !net.known {
            let title = format!("Connect to {}", net.ssid);
            let subtitle = security_label(net.security).unwrap_or("secured");
            self.show_prompt(
                Prompt::Password(net),
                &title,
                subtitle,
                None,
                "Enter to connect · Esc to cancel",
            );
        } else {
            self.wifi_start_op(net, None);
        }
    }

    /// Enter on the passphrase prompt. The prompt stays up while connecting,
    /// so a wrong passphrase can be retyped right away.
    pub(super) fn wifi_submit_password(self: &Rc<Self>, net: Network) {
        let pass = self.w.password.text().to_string();
        let running = current_op(&self.wifi_op).is_some_and(|op| op.key == net.id);
        *self.prompt.borrow_mut() = Some(Prompt::Password(net.clone()));
        if pass.is_empty() || running || self.busy.get() {
            return;
        }
        self.w.prompt_error.set_visible(false);
        self.wifi_start_op(net, Some(pass));
    }

    /// Connect to `net`, replacing any attempt already in flight.
    fn wifi_start_op(self: &Rc<Self>, net: Network, pass: Option<String>) {
        let Some(b) = self.wifi_backend.clone() else {
            return;
        };
        let previous = self.wifi_op.lock().unwrap().take();
        let op = self.next_op(net.id.clone(), false);
        let id = op.id;
        *self.wifi_op.lock().unwrap() = Some(op);
        self.set_status(Tab::Wifi, &format!("connecting to {}… · Esc to cancel", net.ssid));

        let slot = self.wifi_op.clone();
        let this = self.clone();
        self.spawn(
            async move {
                // There's one station: drop the previous attempt first.
                if previous.is_some() {
                    let _ = b.disconnect().await;
                }
                let res = b.connect(&net, pass).await;
                let current = current_op(&slot);
                if current.as_ref().map(|op| op.id) != Some(id) {
                    // Canceled. If it connected anyway and nothing newer is
                    // under way, undo that.
                    if res.is_ok() && current.is_none() {
                        let _ = b.disconnect().await;
                    }
                    return Err(CANCELED.to_owned());
                }
                res.map(|_| net.ssid).map_err(|e| short_error(&e.to_string()))
            },
            move |res| this.wifi_finish_op(id, res),
        );
        self.sync_busy();
        self.wifi_render(true);
    }

    fn wifi_finish_op(self: &Rc<Self>, id: u64, res: Result<String, String>) {
        {
            let mut slot = self.wifi_op.lock().unwrap();
            if slot.as_ref().map(|op| op.id) != Some(id) {
                return; // canceled or replaced meanwhile
            }
            *slot = None;
        }
        self.sync_busy();
        match res {
            Ok(ssid) => {
                notify("Wi-Fi", &format!("Connected to {ssid}"));
                self.w.window.close();
            }
            Err(e) => {
                if matches!(*self.prompt.borrow(), Some(Prompt::Password(_))) {
                    self.prompt_error(&e);
                    self.w.password.set_text("");
                    self.w.password.grab_focus();
                    self.set_status(Tab::Wifi, &self.wifi_summary());
                } else {
                    self.set_status(Tab::Wifi, &format!("couldn't connect: {e}"));
                }
                self.wifi_render(true);
                self.wifi_load();
            }
        }
    }

    /// Cancel the in-flight attempt, if any: disconnecting aborts a pending
    /// connect.
    pub(super) fn wifi_cancel_op(self: &Rc<Self>) {
        if self.wifi_op.lock().unwrap().take().is_none() {
            return;
        }
        self.sync_busy();
        self.set_status(Tab::Wifi, "canceled");
        self.wifi_render(true);
        let Some(b) = self.wifi_backend.clone() else {
            return;
        };
        let this = self.clone();
        self.spawn(async move { b.disconnect().await.is_ok() }, move |_| this.wifi_load());
    }

    fn wifi_disconnect(self: &Rc<Self>) {
        let Some(b) = self.wifi_backend.clone() else {
            return;
        };
        self.run_action(Tab::Wifi, "disconnecting…".into(), "disconnected".into(), async move {
            b.disconnect().await
        });
    }

    pub(super) fn wifi_set_power(self: &Rc<Self>, on: bool) {
        let Some(b) = self.wifi_backend.clone() else {
            return;
        };
        if self.busy.get() {
            return;
        }
        self.wifi_cancel_op();
        let (pending, ok) = if on {
            ("turning Wi-Fi on…", "Wi-Fi on")
        } else {
            ("turning Wi-Fi off…", "Wi-Fi off")
        };
        self.run_action(
            Tab::Wifi,
            pending.into(),
            ok.into(),
            async move { b.set_powered(on).await },
        );
    }

    pub(super) fn wifi_summary(&self) -> String {
        let s = self.wifi.state.borrow();
        if s.powered == Some(false) {
            return "Wi-Fi is off · Ctrl+P to turn on".into();
        }
        let text = match s.networks.iter().find(|n| n.connected) {
            Some(n) => format!("connected: {}", n.ssid),
            None => format!("{} networks", s.networks.len()),
        };
        if s.scanning {
            format!("{text} · scanning…")
        } else {
            text
        }
    }

    // ── sharing ──────────────────────────────────────────────

    pub(super) fn wifi_connect_share_signals(self: &Rc<Self>) {
        // Clicking the dimmed area around the share card closes it.
        let click = gtk::GestureClick::new();
        let this = self.clone();
        click.connect_released(move |gesture, _, x, y| {
            let card = this.w.share_card.upcast_ref::<gtk::Widget>();
            let on_card = gesture
                .widget()
                .and_then(|w| w.pick(x, y, gtk::PickFlags::DEFAULT))
                .is_some_and(|hit| &hit == card || hit.is_ancestor(card));
            if !on_card {
                this.wifi_close_share();
            }
        });
        self.w.share_backdrop.add_controller(click);

        // The QR code is drawn in the widget's CSS `color` on its CSS
        // background; CSS padding around it is the quiet zone.
        let this = Rc::downgrade(self);
        self.w.qr.set_draw_func(move |area, cr, width, height| {
            if let Some(this) = this.upgrade()
                && let Some(code) = &this.wifi.state.borrow().share
            {
                draw_qr(area, cr, width, height, code);
            }
        });
    }

    pub(super) fn wifi_share_selected(self: &Rc<Self>) {
        if let Some(net) = self.wifi_selected() {
            self.wifi_share(net);
        }
    }

    /// Fetch the saved secret of `net` and show it as a Wi-Fi QR code.
    fn wifi_share(self: &Rc<Self>, net: Network) {
        let Some(b) = self.wifi_backend.clone() else {
            return;
        };
        if self.busy.get() || self.wifi.state.borrow().share.is_some() || !net.known || !net.security.shareable() {
            return;
        }
        self.set_status(Tab::Wifi, &format!("reading saved passphrase for {}…", net.ssid));
        let this = self.clone();
        let lookup = net.clone();
        self.spawn(
            async move { b.saved_secret(&lookup).await.map_err(|e| format!("{e:#}")) },
            move |res| match res {
                Ok(secret) => this.wifi_open_share(&net, secret),
                Err(e) => this.set_status(Tab::Wifi, &format!("can't share {}: {e}", net.ssid)),
            },
        );
    }

    fn wifi_open_share(&self, net: &Network, secret: Option<String>) {
        // A pairing prompt may have come up meanwhile; it wins.
        if self.prompt.borrow().is_some() {
            return;
        }
        let payload = wifi_qr_payload(&net.ssid, net.security, secret.as_deref());
        let code = match qrcode::QrCode::new(payload.as_bytes()) {
            Ok(code) => code,
            Err(e) => return self.set_status(Tab::Wifi, &format!("can't make a QR code: {e}")),
        };
        self.wifi.state.borrow_mut().share = Some(code);

        self.w.share_title.set_text(&format!("Share {}", net.ssid));
        match &secret {
            Some(secret) => {
                self.w.share_secret.set_text(secret);
                self.w.share_secret.remove_css_class("open");
            }
            None => {
                self.w.share_secret.set_text("open network, no password");
                self.w.share_secret.add_css_class("open");
            }
        }
        // Keep typing/clicks away from the list underneath while open.
        self.w.body.set_sensitive(false);
        self.w.share_backdrop.set_visible(true);
        self.w.root.add_css_class("sharing");
        self.w.qr.queue_draw();
        self.set_status(Tab::Wifi, &self.wifi_summary());
    }

    pub(super) fn wifi_close_share(&self) {
        if self.wifi.state.borrow_mut().share.take().is_none() {
            return;
        }
        self.w.share_secret.set_text("");
        self.w.share_backdrop.set_visible(false);
        self.w.root.remove_css_class("sharing");
        self.w.body.set_sensitive(true);
        self.w.search.grab_focus();
    }
}

fn network_row(net: &Network, progress: Option<&str>, on_share: impl Fn(Network) + 'static) -> gtk::ListBoxRow {
    let (row, content) = item_row(
        "network",
        &net.ssid,
        progress,
        &[
            ("connected", net.connected),
            ("saved", net.known),
            ("secured", net.security != Security::Open),
        ],
    );
    if net.known {
        content.append(&label("saved", &["tag", "saved"]));
    }
    if let Some(text) = security_label(net.security) {
        content.append(&label(text, &["tag", "security", security_class(net.security)]));
    }
    if net.known && net.security.shareable() {
        let share = gtk::Button::with_label("share");
        share.add_css_class("share");
        share.set_can_focus(false);
        share.set_valign(gtk::Align::Center);
        share.set_tooltip_text(Some("Show a QR code to join from a phone (Ctrl+S)"));
        let net = net.clone();
        share.connect_clicked(move |_| on_share(net.clone()));
        content.append(&share);
    }
    content.append(&signal_meter(net.strength, &format!("{}%", net.strength)));
    row
}

fn security_label(sec: Security) -> Option<&'static str> {
    match sec {
        Security::Open => None,
        Security::Wep => Some("wep"),
        Security::Psk => Some("wpa"),
        Security::Enterprise => Some("802.1x"),
        Security::Unknown => Some("secured"),
    }
}

fn security_class(sec: Security) -> &'static str {
    match sec {
        Security::Open => "open",
        Security::Wep => "wep",
        Security::Psk => "wpa",
        Security::Enterprise => "enterprise",
        Security::Unknown => "unknown",
    }
}

/// The de-facto standard Wi-Fi QR payload that phone cameras understand:
/// `WIFI:T:WPA;S:<ssid>;P:<pass>;;` with `\ ; , : "` backslash-escaped.
fn wifi_qr_payload(ssid: &str, security: Security, secret: Option<&str>) -> String {
    fn esc(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            if matches!(c, '\\' | ';' | ',' | ':' | '"') {
                out.push('\\');
            }
            out.push(c);
        }
        out
    }
    match secret {
        None => format!("WIFI:T:nopass;S:{};;", esc(ssid)),
        Some(pass) => {
            let kind = if security == Security::Wep { "WEP" } else { "WPA" };
            format!("WIFI:T:{kind};S:{};P:{};;", esc(ssid), esc(pass))
        }
    }
}

/// Paint `code` centred in the area, in the widget's CSS `color`, using whole
/// pixels per module so the edges stay crisp.
fn draw_qr(area: &gtk::DrawingArea, cr: &gtk::cairo::Context, width: i32, height: i32, code: &qrcode::QrCode) {
    let n = code.width() as i32;
    let module = (width.min(height) / n).max(1);
    let (ox, oy) = ((width - module * n) / 2, (height - module * n) / 2);

    let color = area.color();
    cr.set_source_rgba(
        color.red().into(),
        color.green().into(),
        color.blue().into(),
        color.alpha().into(),
    );
    cr.set_antialias(gtk::cairo::Antialias::None);
    for (i, c) in code.to_colors().iter().enumerate() {
        if *c == qrcode::Color::Dark {
            let (x, y) = (i as i32 % n, i as i32 / n);
            cr.rectangle(
                (ox + x * module).into(),
                (oy + y * module).into(),
                module.into(),
                module.into(),
            );
        }
    }
    let _ = cr.fill();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wifi_payload_escapes_specials() {
        assert_eq!(
            wifi_qr_payload(r#"a;b"#, Security::Psk, Some(r#"p:w,"\"#)),
            r#"WIFI:T:WPA;S:a\;b;P:p\:w\,\"\\;;"#
        );
        assert_eq!(wifi_qr_payload("Cafe", Security::Open, None), "WIFI:T:nopass;S:Cafe;;");
        assert_eq!(wifi_qr_payload("x", Security::Wep, Some("k")), "WIFI:T:WEP;S:x;P:k;;");
    }
}
