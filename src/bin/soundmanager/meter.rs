//! Live signal levels, for telling at a glance which device is playing or
//! picking up sound right now.
//!
//! Each device gets a tiny `parec` capture (8 kHz mono float) — of the sink's
//! monitor for outputs, of the source itself for inputs — and we report the
//! peak of every 25 ms block. Meter streams are tagged `stream.monitor=true`
//! (and named "Peak detect", like pavucontrol's), which the rest of the app
//! uses to keep them out of the Apps tab and out of stream moves.

use std::process::Stdio;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const RATE: u32 = 8000;
/// Samples per reported peak: 25 ms.
const BLOCK: usize = (RATE as usize) / 40;

/// One peak reading: the device name it belongs to and the absolute sample
/// peak (0.0 – 1.0, can exceed 1.0 when clipping).
pub type Reading = (String, f32);

/// Start metering `source` (a source or monitor name), reporting as `device`.
/// Aborting the returned task kills the capture.
pub fn spawn(
    rt: &tokio::runtime::Handle,
    device: String,
    source: String,
    tx: mpsc::UnboundedSender<Reading>,
) -> JoinHandle<()> {
    rt.spawn(async move {
        let Ok(mut child) = crate::pulse::die_with_parent(&mut Command::new("parec"))
            .arg(format!("--device={source}"))
            .args([
                "--raw",
                "--format=float32le",
                "--channels=1",
                &format!("--rate={RATE}"),
                "--latency-msec=25",
                "--client-name=soundmanager",
                "--stream-name=Peak detect",
                "--property=stream.monitor=true",
                "--property=media.role=Production",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        else {
            return;
        };
        let Some(mut out) = child.stdout.take() else {
            return;
        };
        let mut buf = vec![0u8; BLOCK * 4];
        while out.read_exact(&mut buf).await.is_ok() {
            let peak = buf
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b).abs())
                .fold(0.0f32, f32::max);
            if tx.send((device.clone(), peak)).is_err() {
                break;
            }
        }
        drop(child);
    })
}

/// Map a sample peak onto a 0 – 1 meter scale, linear in dB over −60…0 dBFS.
pub fn scale(peak: f32) -> f64 {
    if peak <= 0.0 {
        return 0.0;
    }
    let db = 20.0 * (peak as f64).log10();
    ((db + 60.0) / 60.0).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::scale;

    #[test]
    fn scale_is_linear_in_db() {
        assert_eq!(scale(0.0), 0.0);
        assert_eq!(scale(1.0), 1.0);
        assert_eq!(scale(2.0), 1.0);
        assert!((scale(0.1) - 2.0 / 3.0).abs() < 1e-6); // −20 dB
        assert_eq!(scale(0.0001), 0.0); // −80 dB
    }
}
