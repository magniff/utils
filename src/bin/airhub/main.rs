mod bluez;
mod ui;
mod wifi;

use std::process::ExitCode;
use std::sync::Arc;

use ui::Tab;
use utils::cli::Cli;
use utils::{Program, gui};

const PROGRAM: Program = Program {
    name: "airhub",
    css: include_str!("style.css"),
};

const USAGE: &str = "\
usage: airhub [wifi | bluetooth] [--share] [--style <file.css>] [--dump-css]

  wifi, bluetooth     the tab to open on (default: wifi)
      --share         open with a QR code for the connected Wi-Fi network
  -s, --style <file>  stylesheet to load on top of the default theme
                      (default: $XDG_CONFIG_HOME/airhub/style.css)
      --dump-css      print the default theme and exit
  -h, --help          show this help";

fn main() -> anyhow::Result<ExitCode> {
    gui::use_renderer(gui::Renderer::Software);
    let mut cli = Cli::new(PROGRAM, USAGE);
    let mut tab = None;
    let mut share_connected = false;
    while let Some(arg) = cli.arg()? {
        match arg.as_str() {
            "wifi" | "wi-fi" => tab = Some(Tab::Wifi),
            "bluetooth" | "bt" => tab = Some(Tab::Bluetooth),
            "--share" => share_connected = true,
            other => return Err(cli.unknown(other)),
        }
    }
    if share_connected && tab == Some(Tab::Bluetooth) {
        anyhow::bail!("--share shares a Wi-Fi network; it can't open on the bluetooth tab");
    }
    let style = cli.style();

    // zbus needs a tokio runtime; GTK owns the main thread, so D-Bus calls are
    // spawned onto this runtime and their results handed back to the GTK loop.
    let runtime = tokio::runtime::Runtime::new()?;
    // Bluetooth pairing requests arrive on the runtime and are forwarded to
    // the UI through this channel.
    let (agent_tx, agent_rx) = tokio::sync::mpsc::unbounded_channel();
    let (wifi, bluez) = runtime.block_on(async { tokio::join!(wifi::detect(), bluez::Bluez::new(agent_tx)) });
    // Either radio may be missing; that tab then explains why.
    let wifi = wifi.map_err(|e| format!("{e:#}"));
    let bluez = bluez.map(Arc::new).map_err(|e| format!("{e:#}"));
    if let (Err(w), Err(b)) = (&wifi, &bluez) {
        anyhow::bail!("no wireless radio available\n  Wi-Fi: {w}\n  Bluetooth: {b}");
    }

    // Keep the runtime alive for the duration of the app: the served agents
    // and all proxy calls are driven by it.
    let _guard = runtime.enter();
    let code = ui::run(
        ui::Backends { wifi, bluez, agent_rx },
        ui::Options {
            style,
            tab: tab.unwrap_or(Tab::Wifi),
            share_connected,
        },
    );
    Ok(ExitCode::from(code.value() as u8))
}
