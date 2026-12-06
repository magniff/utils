//! `airhub-iwd-secret <ssid>`: print the saved passphrase of one iwd network.
//!
//! iwd keeps network profiles root-only in /var/lib/iwd and offers no API to
//! read secrets back, so airhub runs this helper through pkexec when you share a
//! network as a QR code. It is deliberately tiny and std-only:
//!
//! * the only input is an SSID; the file name is derived from it the way iwd
//!   does (plain name, or `=<hex>` for anything outside `[A-Za-z0-9 _-]`), so
//!   no caller-supplied path ever reaches the filesystem;
//! * only `/var/lib/iwd/<name>.psk` is read, and only the `Passphrase=` value
//!   of its `[Security]` group is printed.
//!
//! Exit status: 0 on success (passphrase + newline on stdout), 1 otherwise
//! (reason on stderr).

use std::process::ExitCode;

const IWD_DIR: &str = "/var/lib/iwd";
const MAX_PROFILE_BYTES: u64 = 64 * 1024;

fn main() -> ExitCode {
    match run() {
        Ok(passphrase) => {
            println!("{passphrase}");
            ExitCode::SUCCESS
        }
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<String, String> {
    let mut args = std::env::args_os().skip(1);
    let (Some(ssid), None) = (args.next(), args.next()) else {
        return Err("usage: airhub-iwd-secret <ssid>".into());
    };
    let ssid = ssid.into_encoded_bytes();
    if ssid.is_empty() || ssid.len() > 32 {
        return Err("an SSID is 1 to 32 bytes".into());
    }

    let path = format!("{IWD_DIR}/{}.psk", profile_name(&ssid));
    let meta = std::fs::metadata(&path).map_err(|_| "no saved profile for this network")?;
    if !meta.is_file() || meta.len() > MAX_PROFILE_BYTES {
        return Err("unexpected profile file".into());
    }
    let text = std::fs::read_to_string(&path).map_err(|e| format!("can't read profile: {e}"))?;

    let security = group(&text, "Security");
    if security.clone().any(|(k, _)| k == "EncryptedSecurity") {
        return Err("this profile is encrypted by iwd (SystemdEncrypt)".into());
    }
    match security.clone().find(|(k, _)| *k == "Passphrase") {
        Some((_, v)) => Ok(unescape(v)),
        None if security.clone().any(|(k, _)| k == "PreSharedKey") => {
            Err("iwd only stored the derived key, not the passphrase".into())
        }
        None => Err("no passphrase stored for this network".into()),
    }
}

/// iwd's profile file name for an SSID (see iwd `storage_get_network_file_path`).
fn profile_name(ssid: &[u8]) -> String {
    let plain = ssid
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b' '));
    if plain {
        // Only [A-Za-z0-9 _-]: no '/', no '.', so it can't escape IWD_DIR.
        String::from_utf8(ssid.to_vec()).expect("ascii")
    } else {
        let hex: String = ssid.iter().map(|b| format!("{b:02x}")).collect();
        format!("={hex}")
    }
}

/// Key/value pairs of one `[name]` group of an ini-style profile.
fn group<'a>(text: &'a str, name: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> + Clone {
    let header = format!("[{name}]");
    let mut inside = false;
    text.lines().filter_map(move |line| {
        let line = line.trim_start();
        if line.starts_with('[') {
            inside = line.trim_end() == header;
            return None;
        }
        if !inside || line.starts_with('#') {
            return None;
        }
        let (k, v) = line.split_once('=')?;
        Some((k.trim_end(), v))
    })
}

/// Undo ell's l_settings string escaping (`\s` leading space, `\n`, `\t`, `\r`, `\\`).
fn unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_and_hex_profile_names() {
        assert_eq!(profile_name(b"Home_Net-5 G"), "Home_Net-5 G");
        // Anything else (dots, slashes, non-ASCII) is hex-encoded: no traversal.
        assert_eq!(profile_name(b"../x"), "=2e2e2f78");
        assert_eq!(profile_name("Café".as_bytes()), "=436166c3a9");
    }

    #[test]
    fn reads_passphrase_from_security_group_only() {
        let text = "[Settings]\nPassphrase=nope\n\n[Security]\nPreSharedKey=abcd\nPassphrase=\\shunter2\\\\x\n";
        let v = group(text, "Security").find(|(k, _)| *k == "Passphrase").unwrap().1;
        assert_eq!(unescape(v), " hunter2\\x");
    }
}
