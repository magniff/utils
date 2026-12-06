//! What Hyprland can tell us about the screen, through `hyprctl`.

use std::process::{Command, Stdio};

/// How much of the focused monitor's top edge is reserved (by the bar), in
/// logical pixels. `None` outside Hyprland, or if `hyprctl` can't say.
pub fn reserved_top() -> Option<i32> {
    let out = Command::new("hyprctl")
        .args(["monitors", "-j"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_reserved_top(&out.stdout)
}

fn parse_reserved_top(json: &[u8]) -> Option<i32> {
    let monitors: Vec<serde_json::Value> = serde_json::from_slice(json).ok()?;
    let focused = monitors.iter().find(|m| m["focused"].as_bool() == Some(true))?;
    // [left, top, right, bottom]
    focused["reserved"].get(1)?.as_i64().map(|top| top as i32)
}

#[cfg(test)]
mod tests {
    use super::parse_reserved_top;

    #[test]
    fn reads_the_focused_monitor() {
        let json = br#"[{"name":"A","focused":false,"reserved":[0,10,0,0]},
                        {"name":"B","focused":true,"reserved":[0,44,0,0]}]"#;
        assert_eq!(parse_reserved_top(json), Some(44));
        assert_eq!(parse_reserved_top(br#"[{"focused":true}]"#), None);
        assert_eq!(parse_reserved_top(b"nope"), None);
    }
}
