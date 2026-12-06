//! Wi-Fi backend abstraction.
//!
//! A [`WifiBackend`] hides the difference between iwd and NetworkManager behind
//! a small async trait. The UI only ever talks to a `dyn WifiBackend`.

pub mod iwd;
pub mod nm;

use anyhow::Result;
use async_trait::async_trait;

/// Security type of a network, used to decide whether a passphrase is needed
/// and which lock glyph to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Security {
    Open,
    Wep,
    Psk,
    Enterprise,
    Unknown,
}

impl Security {
    /// Whether joining this network normally requires a passphrase from the user
    /// (enterprise auth is out of scope for the inline prompt for now).
    pub fn needs_passphrase(self) -> bool {
        matches!(self, Security::Wep | Security::Psk)
    }

    /// Whether a saved network of this kind can be shared as a Wi-Fi QR code
    /// (open, WEP or WPA-Personal; enterprise logins don't fit in one).
    pub fn shareable(self) -> bool {
        matches!(self, Security::Open | Security::Wep | Security::Psk)
    }
}

/// A single Wi-Fi network as presented to the UI.
#[derive(Clone, Debug)]
pub struct Network {
    /// Backend-specific opaque handle (an iwd object path, or an NM "ssid\0specific_object").
    pub id: String,
    pub ssid: String,
    /// Signal quality, normalised to 0..=100.
    pub strength: u8,
    pub security: Security,
    /// A saved profile exists for this network (so connecting won't prompt).
    pub known: bool,
    pub connected: bool,
}

/// Operations the UI needs from whichever daemon manages Wi-Fi.
#[async_trait]
pub trait WifiBackend: Send + Sync {
    /// Human-readable backend name, e.g. "iwd".
    fn name(&self) -> &'static str;

    /// Scan for networks and return once the scan has finished (or after
    /// [`SCAN_TIMEOUT`]); later [`networks`](Self::networks) calls see the results.
    async fn scan(&self) -> Result<()>;

    /// Current list of visible networks, best signal first.
    async fn networks(&self) -> Result<Vec<Network>>;

    /// Connect to `net`. `passphrase` is supplied only for secured, not-yet-known networks.
    async fn connect(&self, net: &Network, passphrase: Option<String>) -> Result<()>;

    /// Disconnect from the current network (also aborts a pending connect).
    async fn disconnect(&self) -> Result<()>;

    /// Whether the Wi-Fi radio is on.
    async fn powered(&self) -> Result<bool>;

    /// Turn the Wi-Fi radio on or off.
    async fn set_powered(&self, on: bool) -> Result<()>;

    /// The stored passphrase of a saved network, so it can be shared.
    /// `Ok(None)` means the network is open and needs no secret.
    async fn saved_secret(&self, net: &Network) -> Result<Option<String>>;
}

/// Upper bound on how long [`WifiBackend::scan`] waits for a scan to finish.
pub const SCAN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Poll `done` every 250 ms until it holds or [`SCAN_TIMEOUT`] passes.
async fn wait_for<F, Fut>(mut done: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + SCAN_TIMEOUT;
    // Give the daemon a moment to actually start before the first check.
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    while !done().await && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

/// Detect and construct whichever backend is actually running on this machine.
///
/// iwd is preferred when both are present, since NetworkManager can be installed
/// but inactive (as on the author's box).
pub async fn detect() -> Result<std::sync::Arc<dyn WifiBackend>> {
    use std::sync::Arc;

    let conn = zbus::Connection::system().await?;
    let dbus = zbus::fdo::DBusProxy::new(&conn).await?;
    let names = dbus.list_activatable_names().await?;
    let has = |n: &str| names.iter().any(|x| x.as_str() == n);

    if has("net.connman.iwd") || iwd::is_running(&conn).await {
        return Ok(Arc::new(iwd::IwdBackend::new(conn).await?));
    }
    if has("org.freedesktop.NetworkManager") || nm::is_running(&conn).await {
        return Ok(Arc::new(nm::NmBackend::new(conn).await?));
    }

    anyhow::bail!("no supported Wi-Fi backend found (need iwd or NetworkManager on the system bus)")
}
