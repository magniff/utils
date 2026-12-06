//! The Bluetooth tab: BlueZ devices, pairing through our agent, forgetting.

use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;
use tokio::sync::mpsc;

use super::{
    App, BT_SCAN, CANCELED, Prompt, Tab, current_op, friendly_error, item_row, label, merge_stable, notify,
    short_error, signal_meter,
};
use crate::bluez::{AgentRequest, Device};

impl App {
    /// Forward pairing requests from the BlueZ agent to the prompt page.
    pub(super) fn listen_agent(self: &Rc<Self>, mut rx: mpsc::UnboundedReceiver<AgentRequest>) {
        let this = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Some(req) = rx.recv().await {
                let Some(this) = this.upgrade() else { break };
                this.bt_on_agent(req);
            }
        });
    }

    pub(super) fn bt_load(self: &Rc<Self>) {
        let Some(b) = self.bluez.clone() else {
            return;
        };
        // Discover only while the tab is visible: scanning slows Wi-Fi down on
        // combo chips, and nobody is looking at the results otherwise.
        let discover = self.tab.get() == Tab::Bluetooth;
        let this = self.clone();
        self.spawn(
            async move { b.poll(discover).await.map_err(|e| e.to_string()) },
            move |res| match res {
                Ok(snap) => {
                    {
                        let mut s = this.bt.state.borrow_mut();
                        let on = snap.adapter.powered;
                        s.adapter = Some(snap.adapter);
                        // Keep the rows where they are: only drop devices that
                        // went away and append new ones (never re-sort).
                        let keep_missing = on && s.scanning.is_some();
                        let old = std::mem::take(&mut s.devices);
                        s.devices = merge_stable(old, snap.devices, keep_missing, |d| d.path.clone());
                    }
                    this.bt_render(true);
                    this.update_header();
                    this.show_summary(Tab::Bluetooth);
                }
                Err(e) => this.set_status(Tab::Bluetooth, &format!("error: {}", friendly_error(&e))),
            },
        );
    }

    /// Restart discovery so devices that left drop out and ones in range are
    /// found afresh. For [`BT_SCAN`] the list keeps devices that haven't been
    /// seen again yet, so they don't vanish and come back at the bottom.
    pub(super) fn bt_rescan(self: &Rc<Self>) {
        let Some(b) = self.bluez.clone() else {
            return;
        };
        let id = {
            let mut s = self.bt.state.borrow_mut();
            if s.scanning.is_some() || s.adapter.as_ref().is_none_or(|a| !a.powered) {
                return;
            }
            let id = self.last_op_id.get() + 1;
            self.last_op_id.set(id);
            s.scanning = Some(id);
            id
        };
        self.update_header();
        self.show_summary(Tab::Bluetooth);
        let this = self.clone();
        self.spawn(async move { b.rescan().await.map_err(|e| e.to_string()) }, move |res| {
            if let Err(e) = res {
                this.bt_end_scan(id);
                this.set_status(Tab::Bluetooth, &format!("scan failed: {}", friendly_error(&e)));
                return;
            }
            this.bt_load();
            let this = Rc::downgrade(&this);
            glib::timeout_add_local_once(BT_SCAN, move || {
                if let Some(this) = this.upgrade() {
                    this.bt_end_scan(id);
                    this.bt_load();
                }
            });
        });
    }

    fn bt_end_scan(&self, id: u64) {
        let ended = {
            let mut s = self.bt.state.borrow_mut();
            let ours = s.scanning == Some(id);
            if ours {
                s.scanning = None;
            }
            ours
        };
        if ended {
            self.update_header();
            self.show_summary(Tab::Bluetooth);
        }
    }

    /// Rebuild the list from `devices` and the filter, keeping the selected
    /// device selected if it's still shown.
    pub(super) fn bt_render(self: &Rc<Self>, keep_selection: bool) {
        let prev = keep_selection.then(|| self.bt_selected()).flatten();
        let prev_idx = if keep_selection { self.bt.list.selected() } else { None };
        let needle = self.needle(Tab::Bluetooth);
        let op = current_op(&self.bt_op);

        let (shown, powered, total) = {
            let s = self.bt.state.borrow();
            let powered = s.adapter.as_ref().is_none_or(|a| a.powered);
            let shown: Vec<Device> = if powered {
                s.devices
                    .iter()
                    .filter(|d| {
                        needle.is_empty()
                            || d.name.to_lowercase().contains(&needle)
                            || d.address.to_lowercase().contains(&needle)
                    })
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            (shown, powered, s.devices.len())
        };

        let empty = if let Some(reason) = &self.bt.unavailable {
            format!("No Bluetooth: {}", short_error(reason))
        } else if !powered {
            "Bluetooth is off — press Enter to turn it on".into()
        } else if total == 0 {
            "Looking for devices… put yours in pairing mode".into()
        } else {
            "No devices match".into()
        };
        self.bt.list.empty.set_text(&empty);

        let rows = shown
            .iter()
            .map(|dev| {
                let progress = op
                    .as_ref()
                    .filter(|op| op.key == dev.path)
                    .map(|op| if op.pairing { "pairing…" } else { "connecting…" });
                device_row(dev, progress)
            })
            .collect();
        // The same device if it's still there, else the row that took its place.
        let idx = prev
            .and_then(|p| shown.iter().position(|d| d.path == p.path))
            .or(prev_idx)
            .unwrap_or(0);
        self.bt.state.borrow_mut().shown = shown;
        self.bt.list.fill(rows, idx);
    }

    fn bt_selected(&self) -> Option<Device> {
        let idx = self.bt.list.selected()?;
        self.bt.state.borrow().shown.get(idx).cloned()
    }

    pub(super) fn bt_activate(self: &Rc<Self>) {
        let Some(powered) = self.bt.state.borrow().adapter.as_ref().map(|a| a.powered) else {
            return;
        };
        if !powered {
            self.bt_set_power(true);
            return;
        }
        let Some(dev) = self.bt_selected() else {
            return;
        };
        if current_op(&self.bt_op).is_some_and(|op| op.key == dev.path) {
            return; // already on it
        }
        if dev.connected {
            // Picking another device always replaces the current attempt.
            self.bt_cancel_op();
            self.bt_disconnect(dev);
        } else {
            self.bt_start_op(dev);
        }
    }

    /// Connect to `dev` — pairing it first if needed — replacing any attempt
    /// already in flight.
    fn bt_start_op(self: &Rc<Self>, dev: Device) {
        let Some(b) = self.bluez.clone() else {
            return;
        };
        let pairing = !dev.paired;
        // Tear the previous attempt down in BlueZ before starting this one, so
        // the two don't fight over the radio.
        let previous = self.bt_take_op();
        let op = self.next_op(dev.path.clone(), pairing);
        let id = op.id;
        *self.bt_op.lock().unwrap() = Some(op);
        let verb = if pairing { "pairing with" } else { "connecting to" };
        self.set_status(Tab::Bluetooth, &format!("{verb} {}… · Esc to cancel", dev.name));

        let slot = self.bt_op.clone();
        let this = self.clone();
        let (path, name) = (dev.path, dev.name);
        self.spawn(
            async move {
                if let Some(old) = previous {
                    b.abort(&old.key).await;
                }
                let still_current = |slot: &super::OpSlot| current_op(slot).is_some_and(|op| op.id == id);
                if pairing {
                    b.pair(&path)
                        .await
                        .map_err(|e| format!("pairing failed: {}", friendly_error(&e.to_string())))?;
                    if !still_current(&slot) {
                        return Err(CANCELED.to_owned());
                    }
                }
                let res = b.connect(&path).await;
                let current = current_op(&slot);
                if current.as_ref().map(|op| op.id) != Some(id) {
                    // Canceled. If it connected anyway, undo that — unless a
                    // newer attempt is busy with this very device.
                    if res.is_ok() && current.is_none_or(|op| op.key != path) {
                        b.abort(&path).await;
                    }
                    return Err(CANCELED.to_owned());
                }
                res.map_err(|e| {
                    let what = if pairing {
                        "paired, but couldn't connect"
                    } else {
                        "couldn't connect"
                    };
                    format!("{what}: {}", friendly_error(&e.to_string()))
                })?;
                Ok(name)
            },
            move |res| this.bt_finish_op(id, res),
        );
        self.sync_busy();
        self.bt_render(true);
    }

    fn bt_finish_op(self: &Rc<Self>, id: u64, res: Result<String, String>) {
        if current_op(&self.bt_op).map(|op| op.id) != Some(id) {
            return; // canceled or replaced meanwhile
        }
        self.bt_take_op();
        self.sync_busy();
        match res {
            Ok(name) => {
                notify("Bluetooth", &format!("Connected to {name}"));
                self.w.window.close();
            }
            Err(e) => {
                self.set_status(Tab::Bluetooth, &e);
                self.bt_render(true);
                self.bt_load();
            }
        }
    }

    /// Drop the in-flight attempt on our side and dismiss any pairing prompt
    /// it raised; the caller aborts it in BlueZ.
    fn bt_take_op(&self) -> Option<super::Op> {
        let op = self.bt_op.lock().unwrap().take()?;
        let agent_prompt = matches!(
            *self.prompt.borrow(),
            Some(Prompt::Confirm(_) | Prompt::Pin { .. } | Prompt::Passkey)
        );
        if agent_prompt {
            self.close_prompt();
        }
        Some(op)
    }

    /// Cancel the in-flight attempt, if any, both here and in BlueZ.
    pub(super) fn bt_cancel_op(self: &Rc<Self>) {
        let Some(op) = self.bt_take_op() else {
            return;
        };
        self.sync_busy();
        self.set_status(Tab::Bluetooth, "canceled");
        self.bt_render(true);
        let Some(b) = self.bluez.clone() else {
            return;
        };
        let this = self.clone();
        self.spawn(async move { b.abort(&op.key).await }, move |()| this.bt_load());
    }

    fn bt_disconnect(self: &Rc<Self>, dev: Device) {
        let Some(b) = self.bluez.clone() else {
            return;
        };
        self.run_action(
            Tab::Bluetooth,
            format!("disconnecting {}…", dev.name),
            format!("disconnected {}", dev.name),
            async move { b.disconnect(&dev.path).await },
        );
    }

    pub(super) fn bt_set_power(self: &Rc<Self>, on: bool) {
        let Some(b) = self.bluez.clone() else {
            return;
        };
        if self.busy.get() {
            return;
        }
        self.bt_cancel_op();
        let (pending, ok) = if on {
            ("turning Bluetooth on…", "Bluetooth on")
        } else {
            ("turning Bluetooth off…", "Bluetooth off")
        };
        self.run_action(Tab::Bluetooth, pending.into(), ok.into(), async move {
            b.set_powered(on).await
        });
    }

    pub(super) fn bt_ask_forget(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let Some(dev) = self.bt_selected() else {
            return;
        };
        let title = format!("Forget {}?", dev.name);
        self.show_prompt(
            Prompt::Forget(dev),
            &title,
            "It will have to be paired again before it can reconnect.",
            None,
            "Enter to forget · Esc to cancel",
        );
    }

    pub(super) fn bt_forget(self: &Rc<Self>, dev: Device) {
        let Some(b) = self.bluez.clone() else {
            return;
        };
        // Removing the device also aborts anything BlueZ was doing with it.
        if current_op(&self.bt_op).is_some_and(|op| op.key == dev.path) {
            self.bt_take_op();
            self.sync_busy();
        }
        self.run_action(
            Tab::Bluetooth,
            format!("forgetting {}…", dev.name),
            format!("forgot {}", dev.name),
            async move { b.remove(&dev.path).await },
        );
    }

    pub(super) fn bt_summary(&self) -> String {
        let s = self.bt.state.borrow();
        if s.adapter.as_ref().is_some_and(|a| !a.powered) {
            return "Bluetooth is off · Ctrl+P to turn on".into();
        }
        let connected: Vec<String> = s
            .devices
            .iter()
            .filter(|d| d.connected)
            .map(|d| match d.battery {
                Some(b) => format!("{} ({b}%)", d.name),
                None => d.name.clone(),
            })
            .collect();
        let scanning = if s.scanning.is_some() { " · scanning…" } else { "" };
        if !connected.is_empty() {
            return format!("connected: {}{scanning}", connected.join(", "));
        }
        let paired = s.devices.iter().filter(|d| d.paired).count();
        let nearby = s.devices.len() - paired;
        format!("{paired} paired · {nearby} nearby{scanning}")
    }

    // ── pairing agent ────────────────────────────────────────

    fn bt_on_agent(self: &Rc<Self>, req: AgentRequest) {
        // Only answer for the device we're pairing with now; dropping a
        // request for anything else (e.g. a canceled attempt) rejects it.
        let device = match &req {
            AgentRequest::Confirm { device, .. }
            | AgentRequest::Input { device, .. }
            | AgentRequest::Display { device, .. } => Some(device.clone()),
            AgentRequest::Cancel => None,
        };
        if let Some(device) = &device
            && current_op(&self.bt_op).is_none_or(|op| &op.key != device)
        {
            return;
        }
        let title = device.map(|d| format!("Pair with {}", self.bt_device_name(&d)));
        let title = title.as_deref().unwrap_or_default();
        match req {
            AgentRequest::Confirm { passkey, reply, .. } => match passkey {
                Some(pk) => self.show_prompt(
                    Prompt::Confirm(reply),
                    title,
                    "Does this code match the one shown on the device?",
                    Some(&format!("{pk:06}")),
                    "Enter to confirm · Esc to reject",
                ),
                None => self.show_prompt(
                    Prompt::Confirm(reply),
                    title,
                    "The device asks to pair with this computer.",
                    None,
                    "Enter to allow · Esc to reject",
                ),
            },
            AgentRequest::Input { numeric, reply, .. } => {
                let subtitle = if numeric {
                    "Enter the passkey shown on the device."
                } else {
                    "Enter the device's PIN code (often 0000 or 1234)."
                };
                self.show_prompt(
                    Prompt::Pin { numeric, reply },
                    title,
                    subtitle,
                    None,
                    "Enter to submit · Esc to cancel",
                );
            }
            AgentRequest::Display { code, .. } => self.show_prompt(
                Prompt::Passkey,
                title,
                "Type this code on the device, then press its Enter key.",
                Some(&code),
                "Esc to cancel",
            ),
            AgentRequest::Cancel => {
                let agent_prompt = matches!(
                    *self.prompt.borrow(),
                    Some(Prompt::Confirm(_) | Prompt::Pin { .. } | Prompt::Passkey)
                );
                if agent_prompt {
                    self.close_prompt();
                }
            }
        }
    }

    /// Enter on a pairing prompt (already taken out of `self.prompt`).
    pub(super) fn bt_submit_prompt(self: &Rc<Self>, prompt: Prompt) {
        match prompt {
            Prompt::Confirm(reply) => {
                let _ = reply.send(true);
                self.close_prompt();
            }
            Prompt::Pin { numeric, reply } => {
                let text = self.w.pin.text().trim().to_owned();
                let problem = if text.is_empty() {
                    Some("enter a code first")
                } else if numeric && text.parse::<u32>().is_err() {
                    Some("the passkey is a number")
                } else {
                    None
                };
                if let Some(problem) = problem {
                    self.prompt_error(problem);
                    *self.prompt.borrow_mut() = Some(Prompt::Pin { numeric, reply });
                    return;
                }
                let _ = reply.send(Some(text));
                self.close_prompt();
            }
            // Nothing to answer: the device finishes the pairing.
            other => *self.prompt.borrow_mut() = Some(other),
        }
    }

    /// Display name for a device object path, falling back to its address.
    fn bt_device_name(&self, path: &str) -> String {
        self.bt
            .state
            .borrow()
            .devices
            .iter()
            .find(|d| d.path == path)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| {
                let tail = path.rsplit('/').next().unwrap_or(path);
                tail.trim_start_matches("dev_").replace('_', ":")
            })
    }
}

fn device_row(dev: &Device, progress: Option<&str>) -> gtk::ListBoxRow {
    let (row, content) = item_row(
        "device",
        &dev.name,
        progress,
        &[
            ("connected", dev.connected),
            ("paired", dev.paired),
            ("trusted", dev.trusted),
        ],
    );
    row.set_tooltip_text(Some(&dev.address));
    if let Some(kind) = dev.icon.as_deref().and_then(kind_label) {
        content.append(&label(kind, &["tag", "kind"]));
    }
    if dev.paired {
        content.append(&label("paired", &["tag", "paired"]));
    }
    if let Some(pct) = dev.battery {
        let tag = label(&format!("{pct}%"), &["tag", "battery"]);
        if pct <= 20 {
            tag.add_css_class("low");
        }
        tag.set_tooltip_text(Some("battery"));
        content.append(&tag);
    }
    if let Some(rssi) = dev.rssi {
        // Map roughly -100 dBm → 0%, -50 dBm → 100%.
        let strength = ((rssi as f32 + 100.0).clamp(0.0, 50.0) * 2.0).round() as u8;
        content.append(&signal_meter(strength, &format!("{rssi} dBm")));
    }
    row
}

/// Short device-type tag from the icon name BlueZ derives from the device class.
fn kind_label(icon: &str) -> Option<&'static str> {
    Some(match icon {
        "audio-headset" => "headset",
        "audio-headphones" => "headphones",
        "audio-card" => "speaker",
        "input-keyboard" => "keyboard",
        "input-mouse" => "mouse",
        "input-gaming" => "gamepad",
        "input-tablet" => "tablet",
        "phone" => "phone",
        "computer" => "computer",
        "video-display" => "display",
        "printer" => "printer",
        "modem" => "modem",
        "network-wireless" => "network",
        i if i.starts_with("camera") => "camera",
        _ => return None,
    })
}
