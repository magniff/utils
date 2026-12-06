//! Which H.264 encoder to use, and how to set it up. Shared by the recorder
//! (through wf-recorder) and the trimmer (through ffmpeg).

use std::process::{Command, Stdio};

/// The encoder asked for, else NVENC if it works on this machine, else x264.
pub fn pick(wanted: Option<&str>) -> String {
    match wanted {
        Some(e) => e.to_owned(),
        None if works("h264_nvenc") => "h264_nvenc".into(),
        None => "libx264".into(),
    }
}

/// Whether ffmpeg can encode with `encoder` here (NVENC needs an NVIDIA GPU
/// and driver, not just an ffmpeg built with it).
pub fn works(encoder: &str) -> bool {
    Command::new("ffmpeg")
        .args([
            "-v",
            "quiet",
            "-f",
            "lavfi",
            "-i",
            "color=s=256x256",
            "-frames:v",
            "1",
            "-c:v",
            encoder,
            "-f",
            "null",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// How much detail to keep, against how big the file gets.
///
/// Measured on 4K 60 fps desktop footage (with a game video playing in it),
/// VMAF against a lossless copy, NVENC p5 / x264 veryfast:
///
/// | quality  | NVENC  | Mbps | VMAF | x264   | Mbps | VMAF |
/// |----------|--------|------|------|--------|------|------|
/// | High     | cq 24  | 31   | 97.4 | crf 16 | 27   | 96.3 |
/// | Balanced | cq 30  | 18   | 95.8 | crf 18 | 23   | 95.5 |
/// | Compact  | cq 34  | 12.5 | 93.4 | crf 22 | 17   | 92.9 |
///
/// Balanced looks the same as High (VMAF ≥ 95 is about indistinguishable)
/// at a little over half the size; Compact starts to soften fine detail in
/// motion, text holds up. A still desktop takes far less than any of these.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Quality {
    Compact,
    #[default]
    Balanced,
    High,
}

impl Quality {
    pub const ALL: [Quality; 3] = [Quality::Compact, Quality::Balanced, Quality::High];

    /// For the settings file and the panel.
    pub fn name(self) -> &'static str {
        match self {
            Quality::Compact => "compact",
            Quality::Balanced => "balanced",
            Quality::High => "high",
        }
    }

    pub fn from_name(name: &str) -> Option<Quality> {
        Quality::ALL.into_iter().find(|q| q.name() == name)
    }

    /// What to expect, for a tooltip.
    pub fn hint(self) -> &'static str {
        match self {
            Quality::Compact => "Smallest files; fine detail softens in motion (~⅔ of balanced)",
            Quality::Balanced => "Looks like high at a little over half the size",
            Quality::High => "Most detail, biggest files (~1.7× balanced)",
        }
    }

    /// NVENC's constant quality and x264's CRF that look alike.
    fn levels(self) -> (u32, u32) {
        match self {
            Quality::Compact => (34, 22),
            Quality::Balanced => (30, 18),
            Quality::High => (24, 16),
        }
    }
}

/// How hard the encoder works.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    /// Recording: it only has to keep up with the screen, so spend the time
    /// on quality. (p7 makes the same file as p5, only slower.)
    Live,
    /// Trimming: someone's waiting for the file. At 4K on an RTX 4090, p1
    /// encodes ~220 fps against p3's ~140 (and p5's ~60), for ~14% more
    /// bytes than p3; decoding (NVDEC or CPU) keeps up either way.
    Fast,
}

/// Codec options as (AVOption, value): constant quality, and a keyframe every
/// `gop` frames, so the trimmer's preview can seek quickly while dragging and
/// a copied trim starts close to the chosen frame. (Keyframes every 5 s
/// would save ~10%.)
pub fn options(encoder: &str, gop: u32, speed: Speed, quality: Quality) -> Vec<(&'static str, String)> {
    let nvenc_preset = if speed == Speed::Live { "p5" } else { "p1" };
    let (cq, crf) = quality.levels();
    let mut o: Vec<(&'static str, String)> = match encoder {
        // A GPU encoder keeps up with 4K at 60+ fps. (Adaptive quantization
        // made these files bigger for no better score.)
        "h264_nvenc" => vec![
            ("preset", nvenc_preset.into()),
            ("rc", "vbr".into()),
            ("cq", cq.to_string()),
            ("b", "0".into()),
        ],
        "libx264" => vec![("preset", "veryfast".into()), ("crf", crf.to_string())],
        _ => vec![],
    };
    o.push(("g", gop.to_string()));
    o
}

/// The same options as ffmpeg command-line flags.
pub fn ffmpeg_flags(encoder: &str, gop: u32, speed: Speed, quality: Quality) -> Vec<String> {
    let mut flags = vec!["-c:v".to_owned(), encoder.to_owned()];
    for (key, value) in options(encoder, gop, speed, quality) {
        // Plain `-b` is ambiguous on the command line.
        flags.push(if key == "b" { "-b:v".into() } else { format!("-{key}") });
        flags.push(value);
    }
    flags
}

#[cfg(test)]
mod tests {
    use super::{Quality, Speed, ffmpeg_flags};

    #[test]
    fn flags() {
        assert_eq!(
            ffmpeg_flags("h264_nvenc", 60, Speed::Fast, Quality::Balanced).join(" "),
            "-c:v h264_nvenc -preset p1 -rc vbr -cq 30 -b:v 0 -g 60"
        );
        assert_eq!(
            ffmpeg_flags("libx264", 30, Speed::Live, Quality::High).join(" "),
            "-c:v libx264 -preset veryfast -crf 16 -g 30"
        );
    }

    #[test]
    fn names() {
        for q in Quality::ALL {
            assert_eq!(Quality::from_name(q.name()), Some(q));
        }
        assert_eq!(Quality::from_name("best"), None);
    }
}
