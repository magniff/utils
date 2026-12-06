//! NetworkManager backend, talking to `org.freedesktop.NetworkManager`.
//!
//! Unlike iwd, NM takes the passphrase inline as part of the connection
//! settings, so there's no agent to publish.

use std::collections::HashMap;

use anyhow::{Context, Result};
use async_trait::async_trait;
use zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use super::{Network, Security, WifiBackend};

const SERVICE: &str = "org.freedesktop.NetworkManager";
const DEVICE_TYPE_WIFI: u32 = 2;

// AP security flag bits (NM80211ApSecurityFlags / NM80211ApFlags).
const AP_FLAG_PRIVACY: u32 = 0x1;
const SEC_KEY_MGMT_8021X: u32 = 0x200;

/// `a{sa{sv}}` connection settings we *send* (borrowed-or-owned values).
type ConnSettingsIn = HashMap<String, HashMap<String, Value<'static>>>;
/// `a{sa{sv}}` connection settings we *receive* (must be owned to deserialize).
type ConnSettingsOut = HashMap<String, HashMap<String, OwnedValue>>;

/// Extract an `ay` SSID byte array out of a received settings value.
fn ssid_bytes(v: &OwnedValue) -> Option<Vec<u8>> {
    <Vec<u8>>::try_from(v.try_clone().ok()?).ok()
}

#[zbus::proxy(
    interface = "org.freedesktop.NetworkManager",
    default_service = "org.freedesktop.NetworkManager",
    default_path = "/org/freedesktop/NetworkManager"
)]
trait Manager {
    fn get_devices(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
    fn activate_connection(
        &self,
        connection: &ObjectPath<'_>,
        device: &ObjectPath<'_>,
        specific_object: &ObjectPath<'_>,
    ) -> zbus::Result<OwnedObjectPath>;
    fn add_and_activate_connection(
        &self,
        connection: ConnSettingsIn,
        device: &ObjectPath<'_>,
        specific_object: &ObjectPath<'_>,
    ) -> zbus::Result<(OwnedObjectPath, OwnedObjectPath)>;
    #[zbus(property)]
    fn wireless_enabled(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_wireless_enabled(&self, value: bool) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.freedesktop.NetworkManager.Device",
    default_service = "org.freedesktop.NetworkManager"
)]
trait Device {
    #[zbus(property)]
    fn device_type(&self) -> zbus::Result<u32>;
    fn disconnect(&self) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.freedesktop.NetworkManager.Device.Wireless",
    default_service = "org.freedesktop.NetworkManager"
)]
trait Wireless {
    fn get_all_access_points(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
    fn request_scan(&self, options: HashMap<String, Value<'_>>) -> zbus::Result<()>;
    #[zbus(property)]
    fn active_access_point(&self) -> zbus::Result<OwnedObjectPath>;
    /// CLOCK_BOOTTIME ms of the last finished scan (-1: never).
    #[zbus(property)]
    fn last_scan(&self) -> zbus::Result<i64>;
}

#[zbus::proxy(
    interface = "org.freedesktop.NetworkManager.AccessPoint",
    default_service = "org.freedesktop.NetworkManager"
)]
trait AccessPoint {
    #[zbus(property)]
    fn ssid(&self) -> zbus::Result<Vec<u8>>;
    #[zbus(property)]
    fn strength(&self) -> zbus::Result<u8>;
    #[zbus(property)]
    fn flags(&self) -> zbus::Result<u32>;
    #[zbus(property)]
    fn wpa_flags(&self) -> zbus::Result<u32>;
    #[zbus(property)]
    fn rsn_flags(&self) -> zbus::Result<u32>;
}

#[zbus::proxy(
    interface = "org.freedesktop.NetworkManager.Settings",
    default_service = "org.freedesktop.NetworkManager",
    default_path = "/org/freedesktop/NetworkManager/Settings"
)]
trait Settings {
    fn list_connections(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
}

#[zbus::proxy(
    interface = "org.freedesktop.NetworkManager.Settings.Connection",
    default_service = "org.freedesktop.NetworkManager"
)]
trait SettingsConnection {
    fn get_settings(&self) -> zbus::Result<ConnSettingsOut>;
    fn get_secrets(&self, setting_name: &str) -> zbus::Result<ConnSettingsOut>;
}

pub struct NmBackend {
    conn: zbus::Connection,
    /// The first Wi-Fi device's object path.
    device: OwnedObjectPath,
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

impl NmBackend {
    pub async fn new(conn: zbus::Connection) -> Result<Self> {
        let device = find_wifi_device(&conn)
            .await?
            .context("NetworkManager is running but has no Wi-Fi device")?;
        Ok(Self { conn, device })
    }

    async fn wireless(&self) -> Result<WirelessProxy<'_>> {
        Ok(WirelessProxy::builder(&self.conn)
            .path(self.device.clone())?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?)
    }

    /// SSIDs that already have a saved connection profile.
    async fn saved_ssids(&self) -> Result<Vec<String>> {
        let settings = SettingsProxy::new(&self.conn).await?;
        let mut ssids = Vec::new();
        for path in settings.list_connections().await? {
            let conn = SettingsConnectionProxy::builder(&self.conn).path(path)?.build().await?;
            if let Ok(cfg) = conn.get_settings().await
                && let Some(ssid) = cfg
                    .get("802-11-wireless")
                    .and_then(|w| w.get("ssid"))
                    .and_then(ssid_bytes)
            {
                ssids.push(String::from_utf8_lossy(&ssid).into_owned());
            }
        }
        Ok(ssids)
    }

    /// Find a saved connection profile object path for `ssid`, if any.
    async fn saved_connection(&self, ssid: &str) -> Result<Option<OwnedObjectPath>> {
        let settings = SettingsProxy::new(&self.conn).await?;
        for path in settings.list_connections().await? {
            let conn = SettingsConnectionProxy::builder(&self.conn)
                .path(path.clone())?
                .build()
                .await?;
            if let Ok(cfg) = conn.get_settings().await {
                let matches = cfg
                    .get("802-11-wireless")
                    .and_then(|w| w.get("ssid"))
                    .and_then(ssid_bytes)
                    .map(|b| String::from_utf8_lossy(&b) == ssid)
                    .unwrap_or(false);
                if matches {
                    return Ok(Some(path));
                }
            }
        }
        Ok(None)
    }
}

#[async_trait]
impl WifiBackend for NmBackend {
    fn name(&self) -> &'static str {
        "NetworkManager"
    }

    async fn scan(&self) -> Result<()> {
        let wireless = self.wireless().await?;
        let before = wireless.last_scan().await.ok();
        if let Err(e) = wireless.request_scan(HashMap::new()).await {
            // NM rate-limits scans; a recent-scan rejection is harmless.
            if !e.to_string().contains("AllowedAtThisTime") {
                return Err(e.into());
            }
            return Ok(()); // no scan was started, nothing to wait for
        }
        // RequestScan only queues the scan; LastScan moves once it's done.
        if before.is_some() {
            super::wait_for(|| async { wireless.last_scan().await.ok() != before }).await;
        }
        Ok(())
    }

    async fn networks(&self) -> Result<Vec<Network>> {
        let wireless = self.wireless().await?;
        let active = wireless.active_access_point().await.ok();
        let saved = self.saved_ssids().await.unwrap_or_default();

        let mut out = Vec::new();
        for path in wireless.get_all_access_points().await? {
            let ap = AccessPointProxy::builder(&self.conn)
                .path(path.clone())?
                .build()
                .await?;

            let ssid = String::from_utf8_lossy(&ap.ssid().await.unwrap_or_default()).into_owned();
            if ssid.is_empty() {
                continue;
            }
            let flags = ap.flags().await.unwrap_or(0);
            let wpa = ap.wpa_flags().await.unwrap_or(0);
            let rsn = ap.rsn_flags().await.unwrap_or(0);
            let security = classify(flags, wpa, rsn);

            out.push(Network {
                id: path.as_str().to_owned(),
                strength: ap.strength().await.unwrap_or(0),
                known: saved.iter().any(|s| s == &ssid),
                connected: active.as_ref().map(|a| a == &path).unwrap_or(false),
                security,
                ssid,
            });
        }
        // NM lists every access point; keep one entry per SSID — the one
        // we're connected to, else the strongest — strongest first.
        out.sort_by(|a, b| b.connected.cmp(&a.connected).then(b.strength.cmp(&a.strength)));
        let mut seen = std::collections::HashSet::new();
        out.retain(|n| seen.insert(n.ssid.clone()));
        out.sort_by_key(|n| std::cmp::Reverse(n.strength));
        Ok(out)
    }

    async fn connect(&self, net: &Network, passphrase: Option<String>) -> Result<()> {
        let ap = ObjectPath::try_from(net.id.as_str())?;
        let device = self.device.as_ref();
        let manager = ManagerProxy::new(&self.conn).await?;

        // Reuse an existing profile when we have one; otherwise build a fresh one.
        if let Some(existing) = self.saved_connection(&net.ssid).await? {
            manager
                .activate_connection(&existing.as_ref(), &device, &ap)
                .await
                .with_context(|| format!("failed to activate \"{}\"", net.ssid))?;
        } else {
            let settings = build_settings(&net.ssid, net.security, passphrase);
            manager
                .add_and_activate_connection(settings, &device, &ap)
                .await
                .with_context(|| format!("failed to connect to \"{}\"", net.ssid))?;
        }
        Ok(())
    }

    async fn disconnect(&self) -> Result<()> {
        let device = DeviceProxy::builder(&self.conn)
            .path(self.device.clone())?
            .build()
            .await?;
        device.disconnect().await?;
        Ok(())
    }

    async fn powered(&self) -> Result<bool> {
        Ok(ManagerProxy::new(&self.conn).await?.wireless_enabled().await?)
    }

    async fn set_powered(&self, on: bool) -> Result<()> {
        ManagerProxy::new(&self.conn).await?.set_wireless_enabled(on).await?;
        Ok(())
    }

    async fn saved_secret(&self, net: &Network) -> Result<Option<String>> {
        if net.security == Security::Open {
            return Ok(None);
        }
        let path = self
            .saved_connection(&net.ssid)
            .await?
            .with_context(|| format!("no saved profile for \"{}\"", net.ssid))?;
        let conn = SettingsConnectionProxy::builder(&self.conn).path(path)?.build().await?;
        let secrets = conn
            .get_secrets("802-11-wireless-security")
            .await
            .context("NetworkManager refused to hand out the secret")?;
        let sec = secrets.get("802-11-wireless-security");
        let key = if net.security == Security::Wep {
            "wep-key0"
        } else {
            "psk"
        };
        let secret = sec
            .and_then(|s| s.get(key))
            .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
            .context("the passphrase isn't stored by NetworkManager (agent-owned secret?)")?;
        Ok(Some(secret))
    }
}

async fn find_wifi_device(conn: &zbus::Connection) -> Result<Option<OwnedObjectPath>> {
    let manager = ManagerProxy::new(conn).await?;
    for path in manager.get_devices().await? {
        let device = DeviceProxy::builder(conn).path(path.clone())?.build().await?;
        if device.device_type().await.unwrap_or(0) == DEVICE_TYPE_WIFI {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn classify(flags: u32, wpa: u32, rsn: u32) -> Security {
    if (wpa & SEC_KEY_MGMT_8021X) != 0 || (rsn & SEC_KEY_MGMT_8021X) != 0 {
        Security::Enterprise
    } else if wpa != 0 || rsn != 0 {
        Security::Psk
    } else if (flags & AP_FLAG_PRIVACY) != 0 {
        Security::Wep
    } else {
        Security::Open
    }
}

fn build_settings(ssid: &str, security: Security, passphrase: Option<String>) -> ConnSettingsIn {
    let mut connection = HashMap::new();
    connection.insert("id".to_owned(), Value::from(ssid.to_owned()));
    connection.insert("type".to_owned(), Value::from("802-11-wireless".to_owned()));

    let mut wireless = HashMap::new();
    wireless.insert("ssid".to_owned(), Value::from(ssid.as_bytes().to_vec()));
    wireless.insert("mode".to_owned(), Value::from("infrastructure".to_owned()));

    let mut settings: ConnSettingsIn = HashMap::new();
    settings.insert("connection".to_owned(), connection);
    settings.insert("802-11-wireless".to_owned(), wireless);

    if let Some(pass) = passphrase
        && security.needs_passphrase()
    {
        let mut sec = HashMap::new();
        let key_mgmt = if security == Security::Wep { "none" } else { "wpa-psk" };
        sec.insert("key-mgmt".to_owned(), Value::from(key_mgmt.to_owned()));
        sec.insert("psk".to_owned(), Value::from(pass));
        settings.insert("802-11-wireless-security".to_owned(), sec);
    }
    settings
}
