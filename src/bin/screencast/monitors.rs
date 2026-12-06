//! The outputs there are to record, from `hyprctl monitors -j`.

use std::process::{Command, Stdio};

use serde::Deserialize;

#[derive(Clone, Debug)]
pub struct Monitor {
    /// Connector name, what wf-recorder's `-o` wants: "DP-2".
    pub name: String,
    /// "Dell Inc. AW3225QF 49Q4YZ3".
    pub description: String,
    /// Size in pixels as recorded (rotation applied, scale not).
    pub width: u32,
    pub height: u32,
    pub refresh: f64,
    pub focused: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Raw {
    name: String,
    #[serde(default)]
    description: String,
    width: u32,
    height: u32,
    #[serde(default)]
    refresh_rate: f64,
    #[serde(default)]
    transform: u32,
    #[serde(default)]
    focused: bool,
    #[serde(default)]
    disabled: bool,
}

/// Every enabled monitor, or nothing when Hyprland can't be asked (then we
/// let wf-recorder pick the output).
pub fn list() -> Vec<Monitor> {
    let Ok(out) = Command::new("hyprctl")
        .args(["monitors", "-j"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    parse(&out.stdout)
}

fn parse(json: &[u8]) -> Vec<Monitor> {
    let raw: Vec<Raw> = serde_json::from_slice(json).unwrap_or_default();
    raw.into_iter()
        .filter(|m| !m.disabled && m.width > 0 && m.height > 0)
        .map(|m| {
            // Transforms 1, 3, 5 and 7 turn the picture on its side.
            let (width, height) = if m.transform % 2 == 1 {
                (m.height, m.width)
            } else {
                (m.width, m.height)
            };
            Monitor {
                name: m.name,
                description: m.description,
                width,
                height,
                refresh: m.refresh_rate,
                focused: m.focused,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_hyprctl() {
        let json = br#"[
            {"name":"DP-2","description":"Dell","width":3840,"height":2160,"refreshRate":239.99,"transform":0,"focused":true,"disabled":false},
            {"name":"HDMI-A-1","description":"Side","width":1920,"height":1080,"refreshRate":60.0,"transform":1,"focused":false,"disabled":false},
            {"name":"DP-3","description":"Off","width":1920,"height":1080,"refreshRate":60.0,"transform":0,"focused":false,"disabled":true}
        ]"#;
        let m = super::parse(json);
        assert_eq!(m.len(), 2);
        assert_eq!((m[0].width, m[0].height, m[0].focused), (3840, 2160, true));
        assert_eq!((m[1].width, m[1].height), (1080, 1920));
        assert!(super::parse(b"garbage").is_empty());
    }
}
