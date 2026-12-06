//! BlueZ backend, talking to `org.bluez` on the system bus.
//!
//! State is read in one `GetManagedObjects` call per refresh, which is cheap
//! and avoids juggling property-change signals. Pairing is handled by an
//! `org.bluez.Agent1` object we serve ourselves; its requests are forwarded to
//! the UI as [`AgentRequest`]s.

use std::collections::HashMap;

use anyhow::{Context, Result};
use tokio::sync::{mpsc, oneshot};
use zvariant::{ObjectPath, OwnedObjectPath, OwnedValue};

const SERVICE: &str = "org.bluez";
const AGENT_PATH: &str = "/airhub/bt_agent";
const ADAPTER_IFACE: &str = "org.bluez.Adapter1";
const DEVICE_IFACE: &str = "org.bluez.Device1";
const BATTERY_IFACE: &str = "org.bluez.Battery1";

#[zbus::proxy(interface = "org.bluez.Adapter1", default_service = "org.bluez")]
trait Adapter1 {
    fn start_discovery(&self) -> zbus::Result<()>;
    fn stop_discovery(&self) -> zbus::Result<()>;
    fn remove_device(&self, device: &ObjectPath<'_>) -> zbus::Result<()>;
    #[zbus(property)]
    fn powered(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_powered(&self, value: bool) -> zbus::Result<()>;
}

#[zbus::proxy(interface = "org.bluez.Device1", default_service = "org.bluez")]
trait Device1 {
    fn connect(&self) -> zbus::Result<()>;
    fn disconnect(&self) -> zbus::Result<()>;
    fn pair(&self) -> zbus::Result<()>;
    fn cancel_pairing(&self) -> zbus::Result<()>;
    #[zbus(property)]
    fn paired(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn trusted(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_trusted(&self, value: bool) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.bluez.AgentManager1",
    default_service = "org.bluez",
    default_path = "/org/bluez"
)]
trait AgentManager1 {
    fn register_agent(&self, agent: &ObjectPath<'_>, capability: &str) -> zbus::Result<()>;
}

/// The adapter (local controller) as presented to the UI.
#[derive(Clone, Debug)]
pub struct AdapterInfo {
    pub name: String,
    pub powered: bool,
    pub discovering: bool,
}

/// A single remote device as presented to the UI.
#[derive(Clone, Debug)]
pub struct Device {
    /// BlueZ object path, e.g. `/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF`.
    pub path: String,
    pub address: String,
    pub name: String,
    /// freedesktop icon name BlueZ derives from the device class, e.g. `audio-headset`.
    pub icon: Option<String>,
    pub paired: bool,
    pub trusted: bool,
    pub connected: bool,
    /// Only present while the device is seen by an active discovery.
    pub rssi: Option<i16>,
    /// Battery level in percent, for devices that report it.
    pub battery: Option<u8>,
}

pub struct Snapshot {
    pub adapter: AdapterInfo,
    /// Connected first, then paired, then nearby; alphabetical within each.
    pub devices: Vec<Device>,
}

/// A pairing request from BlueZ that needs the user.
pub enum AgentRequest {
    /// Confirm that `passkey` matches the one shown on the device, or — without
    /// a passkey — simply allow the pairing.
    Confirm {
        device: String,
        passkey: Option<u32>,
        reply: oneshot::Sender<bool>,
    },
    /// Ask for a PIN code (legacy devices) or a numeric passkey.
    Input {
        device: String,
        numeric: bool,
        reply: oneshot::Sender<Option<String>>,
    },
    /// Show a code the user has to type on the device (e.g. a keyboard).
    Display { device: String, code: String },
    /// BlueZ gave up on the pending request.
    Cancel,
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Rejected(String),
    Canceled(String),
}

/// The `org.bluez.Agent1` object BlueZ calls into while pairing.
struct Agent {
    tx: mpsc::UnboundedSender<AgentRequest>,
}

impl Agent {
    fn send(&self, req: AgentRequest) -> Result<(), AgentError> {
        self.tx
            .send(req)
            .map_err(|_| AgentError::Rejected("airhub is closing".into()))
    }

    async fn confirm(&self, device: OwnedObjectPath, passkey: Option<u32>) -> Result<(), AgentError> {
        let (reply, rx) = oneshot::channel();
        self.send(AgentRequest::Confirm {
            device: device.to_string(),
            passkey,
            reply,
        })?;
        match rx.await {
            Ok(true) => Ok(()),
            _ => Err(AgentError::Rejected("rejected by user".into())),
        }
    }

    async fn input(&self, device: OwnedObjectPath, numeric: bool) -> Result<String, AgentError> {
        let (reply, rx) = oneshot::channel();
        self.send(AgentRequest::Input {
            device: device.to_string(),
            numeric,
            reply,
        })?;
        match rx.await {
            Ok(Some(text)) => Ok(text),
            _ => Err(AgentError::Canceled("canceled by user".into())),
        }
    }
}

#[zbus::interface(name = "org.bluez.Agent1")]
impl Agent {
    async fn release(&self) {}

    async fn request_pin_code(&self, device: OwnedObjectPath) -> Result<String, AgentError> {
        self.input(device, false).await
    }

    async fn display_pin_code(&self, device: OwnedObjectPath, pincode: String) -> Result<(), AgentError> {
        self.send(AgentRequest::Display {
            device: device.to_string(),
            code: pincode,
        })
    }

    async fn request_passkey(&self, device: OwnedObjectPath) -> Result<u32, AgentError> {
        let text = self.input(device, true).await?;
        text.trim()
            .parse()
            .map_err(|_| AgentError::Rejected("passkey must be a number".into()))
    }

    async fn display_passkey(&self, device: OwnedObjectPath, passkey: u32, _entered: u16) -> Result<(), AgentError> {
        self.send(AgentRequest::Display {
            device: device.to_string(),
            code: format!("{passkey:06}"),
        })
    }

    async fn request_confirmation(&self, device: OwnedObjectPath, passkey: u32) -> Result<(), AgentError> {
        self.confirm(device, Some(passkey)).await
    }

    async fn request_authorization(&self, device: OwnedObjectPath) -> Result<(), AgentError> {
        self.confirm(device, None).await
    }

    /// Profile connections are allowed silently, but only from paired devices.
    async fn authorize_service(
        &self,
        device: OwnedObjectPath,
        _uuid: String,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> Result<(), AgentError> {
        let paired = Device1Proxy::builder(conn)
            .path(device)?
            .build()
            .await?
            .paired()
            .await?;
        if paired {
            Ok(())
        } else {
            Err(AgentError::Rejected("device is not paired".into()))
        }
    }

    async fn cancel(&self) {
        let _ = self.tx.send(AgentRequest::Cancel);
    }
}

pub struct Bluez {
    conn: zbus::Connection,
    adapter: OwnedObjectPath,
}

impl Bluez {
    /// Connect to BlueZ, pick an adapter and register our pairing agent.
    pub async fn new(agent: mpsc::UnboundedSender<AgentRequest>) -> Result<Self> {
        let conn = zbus::Connection::system()
            .await
            .context("cannot connect to the system D-Bus")?;
        let objects = managed_objects(&conn)
            .await
            .context("BlueZ is not available (is bluetooth.service running?)")?;

        // Prefer a powered adapter, then the lowest-numbered one (hci0).
        let mut adapters: Vec<(&OwnedObjectPath, bool)> = objects
            .iter()
            .filter_map(|(path, ifaces)| Some((path, flag(ifaces.get(ADAPTER_IFACE)?, "Powered"))))
            .collect();
        adapters.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.as_str().cmp(b.0.as_str())));
        let adapter = adapters
            .first()
            .map(|(path, _)| (*path).clone())
            .context("no Bluetooth adapter found")?;

        // Not requested as the default agent: it only handles pairings we start.
        conn.object_server()
            .at(AGENT_PATH, Agent { tx: agent })
            .await
            .context("failed to publish pairing agent")?;
        AgentManager1Proxy::new(&conn)
            .await?
            .register_agent(&ObjectPath::try_from(AGENT_PATH)?, "KeyboardDisplay")
            .await
            .context("failed to register pairing agent with BlueZ")?;

        Ok(Self { conn, adapter })
    }

    /// Read the adapter and its devices. With `discover`, (re)start discovery
    /// if the adapter is on but not scanning; without, stop our discovery
    /// (it slows Wi-Fi down on combo chips). BlueZ also stops it when we exit.
    pub async fn poll(&self, discover: bool) -> Result<Snapshot> {
        let snap = self.snapshot().await?;
        if snap.adapter.powered && discover != snap.adapter.discovering {
            let adapter = self.adapter_proxy().await?;
            // Stopping fails harmlessly when the discovery isn't ours.
            let _ = if discover {
                adapter.start_discovery().await
            } else {
                adapter.stop_discovery().await
            };
        }
        Ok(snap)
    }

    async fn snapshot(&self) -> Result<Snapshot> {
        let objects = managed_objects(&self.conn).await?;
        let props = objects
            .get(&self.adapter)
            .and_then(|ifaces| ifaces.get(ADAPTER_IFACE))
            .context("the Bluetooth adapter disappeared")?;
        let adapter = AdapterInfo {
            name: string(props, "Alias")
                .unwrap_or_else(|| self.adapter.as_str().rsplit('/').next().unwrap_or("").to_owned()),
            powered: flag(props, "Powered"),
            discovering: flag(props, "Discovering"),
        };

        let prefix = format!("{}/", self.adapter.as_str());
        let mut devices: Vec<Device> = objects
            .iter()
            .filter(|(path, _)| path.as_str().starts_with(&prefix))
            .filter_map(|(path, ifaces)| {
                let d = ifaces.get(DEVICE_IFACE)?;
                let dev = Device {
                    path: path.as_str().to_owned(),
                    address: string(d, "Address").unwrap_or_default(),
                    name: string(d, "Alias").unwrap_or_default(),
                    icon: string(d, "Icon"),
                    paired: flag(d, "Paired"),
                    trusted: flag(d, "Trusted"),
                    connected: flag(d, "Connected"),
                    rssi: d.get("RSSI").and_then(|v| v.downcast_ref::<i16>().ok()),
                    battery: ifaces
                        .get(BATTERY_IFACE)
                        .and_then(|b| b.get("Percentage"))
                        .and_then(|v| v.downcast_ref::<u8>().ok()),
                };
                // Skip anonymous beacons and stale entries from past scans:
                // a nearby device must have a real name and be in range now.
                let nearby = d.contains_key("Name") && dev.rssi.is_some();
                (dev.paired || dev.connected || nearby).then_some(dev)
            })
            .collect();

        devices.sort_by(|a, b| {
            b.connected
                .cmp(&a.connected)
                .then(b.paired.cmp(&a.paired))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.address.cmp(&b.address))
        });
        Ok(Snapshot { adapter, devices })
    }

    /// Start discovery over: BlueZ forgets the signal of devices it found
    /// (so ones that left drop out) and reports everything in range afresh.
    pub async fn rescan(&self) -> Result<()> {
        let adapter = self.adapter_proxy().await?;
        // Fails harmlessly when we weren't discovering.
        let _ = adapter.stop_discovery().await;
        adapter.start_discovery().await?;
        Ok(())
    }

    pub async fn set_powered(&self, on: bool) -> Result<()> {
        self.adapter_proxy().await?.set_powered(on).await?;
        Ok(())
    }

    pub async fn connect(&self, path: &str) -> Result<()> {
        self.device(path).await?.connect().await?;
        Ok(())
    }

    pub async fn disconnect(&self, path: &str) -> Result<()> {
        self.device(path).await?.disconnect().await?;
        Ok(())
    }

    /// Pair, then trust the device so it may reconnect on its own later.
    pub async fn pair(&self, path: &str) -> Result<()> {
        let dev = self.device(path).await?;
        dev.pair().await?;
        if !dev.trusted().await.unwrap_or(false) {
            dev.set_trusted(true).await?;
        }
        Ok(())
    }

    /// Abort whatever is in flight for a device: a pending pairing is canceled
    /// and a pending (or just finished) connection is torn down. BlueZ answers
    /// the interrupted `Pair`/`Connect` call with an error. Best-effort.
    pub async fn abort(&self, path: &str) {
        let Ok(dev) = self.device(path).await else {
            return;
        };
        let _ = dev.cancel_pairing().await;
        let _ = dev.disconnect().await;
    }

    /// Forget a device: unpairs it and drops it from BlueZ's cache.
    pub async fn remove(&self, path: &str) -> Result<()> {
        self.adapter_proxy()
            .await?
            .remove_device(&ObjectPath::try_from(path)?)
            .await?;
        Ok(())
    }

    async fn adapter_proxy(&self) -> Result<Adapter1Proxy<'_>> {
        Ok(Adapter1Proxy::builder(&self.conn)
            .path(self.adapter.clone())?
            .build()
            .await?)
    }

    async fn device(&self, path: &str) -> Result<Device1Proxy<'_>> {
        Ok(Device1Proxy::builder(&self.conn).path(path.to_owned())?.build().await?)
    }
}

async fn managed_objects(conn: &zbus::Connection) -> Result<zbus::fdo::ManagedObjects> {
    let om = zbus::fdo::ObjectManagerProxy::builder(conn)
        .destination(SERVICE)?
        .path("/")?
        .build()
        .await?;
    Ok(om.get_managed_objects().await?)
}

fn flag(props: &HashMap<String, OwnedValue>, key: &str) -> bool {
    props
        .get(key)
        .and_then(|v| v.downcast_ref::<bool>().ok())
        .unwrap_or(false)
}

fn string(props: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    props
        .get(key)
        .and_then(|v| v.downcast_ref::<&str>().ok())
        .map(str::to_owned)
}
