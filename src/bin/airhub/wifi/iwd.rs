//! iwd backend, talking to `net.connman.iwd` on the system bus.

use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use tokio::sync::Mutex;
use zvariant::{ObjectPath, OwnedObjectPath};

use super::{Network, Security, WifiBackend};

const SERVICE: &str = "net.connman.iwd";
/// Root helper that prints one saved iwd passphrase (installed from contrib/).
/// The second path is the identical helper as installed by nwcli, airhub's
/// predecessor, so an existing install keeps working.
const SECRET_HELPERS: [&str; 2] = [
    "/usr/local/libexec/airhub-iwd-secret",
    "/usr/local/libexec/nwcli-iwd-secret",
];
const AGENT_PATH: &str = "/airhub/wifi_agent";

#[zbus::proxy(interface = "net.connman.iwd.Device", default_service = "net.connman.iwd")]
trait Device {
    #[zbus(property)]
    fn powered(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_powered(&self, value: bool) -> zbus::Result<()>;
}

#[zbus::proxy(interface = "net.connman.iwd.Station", default_service = "net.connman.iwd")]
trait Station {
    fn scan(&self) -> zbus::Result<()>;
    fn disconnect(&self) -> zbus::Result<()>;
    #[zbus(name = "GetOrderedNetworks")]
    fn get_ordered_networks(&self) -> zbus::Result<Vec<(OwnedObjectPath, i16)>>;
    #[zbus(property)]
    fn scanning(&self) -> zbus::Result<bool>;
}

#[zbus::proxy(interface = "net.connman.iwd.Network", default_service = "net.connman.iwd")]
trait Network {
    fn connect(&self) -> zbus::Result<()>;
    #[zbus(property)]
    fn name(&self) -> zbus::Result<String>;
    #[zbus(property, name = "Type")]
    fn kind(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn connected(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn known_network(&self) -> zbus::Result<OwnedObjectPath>;
}

#[zbus::proxy(
    interface = "net.connman.iwd.AgentManager",
    default_service = "net.connman.iwd",
    default_path = "/net/connman/iwd"
)]
trait AgentManager {
    fn register_agent(&self, path: &ObjectPath<'_>) -> zbus::Result<()>;
    fn unregister_agent(&self, path: &ObjectPath<'_>) -> zbus::Result<()>;
}

/// D-Bus object iwd calls back into when a secured network needs credentials.
///
/// The passphrase is staged into `slot` by [`IwdBackend::connect`] right before
/// the connect request, so the callback just hands it back.
struct PassphraseAgent {
    slot: Arc<Mutex<Option<String>>>,
}

#[zbus::interface(name = "net.connman.iwd.Agent")]
impl PassphraseAgent {
    async fn request_passphrase(&self, _network: OwnedObjectPath) -> zbus::fdo::Result<String> {
        self.slot
            .lock()
            .await
            .take()
            .ok_or_else(|| zbus::fdo::Error::Failed("no passphrase available".into()))
    }

    /// Called when iwd drops the agent (e.g. on unregister) — nothing to clean up.
    async fn release(&self) {}

    /// Called if a pending request is aborted; clear any staged secret.
    async fn cancel(&self, _reason: String) {
        *self.slot.lock().await = None;
    }
}

pub struct IwdBackend {
    conn: zbus::Connection,
    /// The Wi-Fi device; while it's powered, the same object is the station.
    station: OwnedObjectPath,
    /// Shared with the served [`PassphraseAgent`]; set just before a secured connect.
    slot: Arc<Mutex<Option<String>>>,
}

pub async fn is_running(conn: &zbus::Connection) -> bool {
    let Ok(dbus) = zbus::fdo::DBusProxy::new(conn).await else {
        return false;
    };
    let Ok(name) = SERVICE.try_into() else {
        return false;
    };
    dbus.name_has_owner(name).await.unwrap_or(false)
}

impl IwdBackend {
    pub async fn new(conn: zbus::Connection) -> Result<Self> {
        let station = find_device(&conn)
            .await?
            .context("iwd is running but has no Wi-Fi device")?;

        let slot = Arc::new(Mutex::new(None));
        conn.object_server()
            .at(AGENT_PATH, PassphraseAgent { slot: slot.clone() })
            .await
            .context("failed to publish passphrase agent")?;

        let mgr = AgentManagerProxy::new(&conn).await?;
        mgr.register_agent(&ObjectPath::try_from(AGENT_PATH)?)
            .await
            .context("failed to register passphrase agent with iwd")?;

        Ok(Self { conn, station, slot })
    }

    async fn device_proxy(&self) -> Result<DeviceProxy<'_>> {
        Ok(DeviceProxy::builder(&self.conn)
            .path(self.station.clone())?
            .build()
            .await?)
    }

    async fn station_proxy(&self) -> Result<StationProxy<'_>> {
        Ok(StationProxy::builder(&self.conn)
            .path(self.station.clone())?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?)
    }
}

#[async_trait]
impl WifiBackend for IwdBackend {
    fn name(&self) -> &'static str {
        "iwd"
    }

    async fn scan(&self) -> Result<()> {
        let station = self.station_proxy().await?;
        // iwd rejects a scan while one is already in flight — that's not an error for us.
        if let Err(e) = station.scan().await {
            let msg = e.to_string();
            if !msg.contains("InProgress") && !msg.contains("Busy") {
                return Err(e.into());
            }
        }
        // Scan only queues the scan; wait for Station.Scanning to drop (read
        // fresh each time, the proxy doesn't cache properties).
        super::wait_for(|| async { !station.scanning().await.unwrap_or(false) }).await;
        Ok(())
    }

    async fn networks(&self) -> Result<Vec<Network>> {
        let station = self.station_proxy().await?;
        let ordered = station.get_ordered_networks().await?;

        let mut out = Vec::with_capacity(ordered.len());
        for (path, signal) in ordered {
            let net = NetworkProxy::builder(&self.conn).path(path.clone())?.build().await?;

            let ssid = net.name().await.unwrap_or_default();
            if ssid.is_empty() {
                continue;
            }
            let security = match net.kind().await.as_deref() {
                Ok("open") => Security::Open,
                Ok("wep") => Security::Wep,
                Ok("psk") => Security::Psk,
                Ok("8021x") => Security::Enterprise,
                _ => Security::Unknown,
            };
            // KnownNetwork is absent (read error) for networks without a saved profile.
            let known = net.known_network().await.map(|p| p.as_str() != "/").unwrap_or(false);
            let connected = net.connected().await.unwrap_or(false);

            out.push(Network {
                id: path.as_str().to_owned(),
                ssid,
                strength: signal_to_pct(signal),
                security,
                known,
                connected,
            });
        }
        Ok(out)
    }

    async fn connect(&self, net: &Network, passphrase: Option<String>) -> Result<()> {
        // Stage the secret so the agent callback can satisfy iwd's request.
        *self.slot.lock().await = passphrase;

        let proxy = NetworkProxy::builder(&self.conn).path(net.id.as_str())?.build().await?;

        let result = proxy.connect().await;
        // Connect either consumed the secret or failed; don't leave it lying around.
        *self.slot.lock().await = None;
        result.with_context(|| format!("failed to connect to \"{}\"", net.ssid))?;
        Ok(())
    }

    async fn disconnect(&self) -> Result<()> {
        self.station_proxy().await?.disconnect().await?;
        Ok(())
    }

    async fn powered(&self) -> Result<bool> {
        Ok(self.device_proxy().await?.powered().await?)
    }

    async fn set_powered(&self, on: bool) -> Result<()> {
        self.device_proxy().await?.set_powered(on).await?;
        Ok(())
    }

    async fn saved_secret(&self, net: &Network) -> Result<Option<String>> {
        match net.security {
            Security::Open => return Ok(None),
            Security::Psk => {}
            _ => anyhow::bail!("only WPA-Personal networks can be shared"),
        }
        // iwd has no API for reading secrets back and keeps them root-only in
        // /var/lib/iwd, so a tiny pkexec'd helper reads the one file we need.
        let Some(helper) = SECRET_HELPERS.into_iter().find(|p| std::path::Path::new(p).exists()) else {
            anyhow::bail!("sharing needs {} (see README, Sharing)", SECRET_HELPERS[0]);
        };
        let out = tokio::process::Command::new("pkexec")
            .arg(helper)
            .arg(&net.ssid)
            .output()
            .await
            .context("failed to run pkexec")?;
        match out.status.code() {
            Some(0) => {}
            Some(126 | 127) => anyhow::bail!("polkit didn't allow reading the passphrase"),
            _ => anyhow::bail!("{}", String::from_utf8_lossy(&out.stderr).trim()),
        }
        let mut secret = String::from_utf8(out.stdout).context("passphrase isn't UTF-8")?;
        if secret.ends_with('\n') {
            secret.pop();
        }
        Ok(Some(secret))
    }
}

/// Locate the Wi-Fi device via iwd's ObjectManager at `/`. A device that is
/// powered off has no Station interface yet, so look for the Device and
/// prefer one that is already a station.
async fn find_device(conn: &zbus::Connection) -> Result<Option<OwnedObjectPath>> {
    let om = zbus::fdo::ObjectManagerProxy::builder(conn)
        .destination(SERVICE)?
        .path("/")?
        .build()
        .await?;
    let objects = om.get_managed_objects().await?;
    let mut devices: Vec<_> = objects
        .into_iter()
        .filter(|(_, ifaces)| ifaces.contains_key("net.connman.iwd.Device"))
        .map(|(path, ifaces)| (ifaces.contains_key("net.connman.iwd.Station"), path))
        .collect();
    devices.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.as_str().cmp(b.1.as_str())));
    Ok(devices.into_iter().next().map(|(_, path)| path))
}

/// iwd reports signal as `100 * dBm`. Map roughly -100 dBm → 0%, -50 dBm → 100%.
fn signal_to_pct(signal: i16) -> u8 {
    let dbm = signal as f32 / 100.0;
    (((dbm + 100.0).clamp(0.0, 50.0)) * 2.0).round() as u8
}
