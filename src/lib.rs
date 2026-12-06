//! What the utilities share: one look and one GTK shell.
//!
//! Every program here is a rofi-style panel on a Hyprland desktop. They're
//! separate binaries (`src/bin/`) built on this library:
//!
//! * [`gui`]: running a one-window GTK app, the layer-shell overlay window,
//!   the theme (the shared `style/base.css`, the program's own stylesheet on
//!   top of it, then the user's, reloaded live), and small widget helpers;
//! * [`cli`]: the command-line handling every program has (`--style`,
//!   `--dump-css`, `--help`);
//! * [`bar`]: writing a waybar icon and telling waybar to redraw it;
//! * [`meter`]: live sound levels, measured and shown;
//! * [`lock`], [`paths`], [`process`]: lock files, XDG directories, child
//!   processes and desktop notifications;

pub mod bar;
pub mod cli;
pub mod gui;
pub mod lock;
pub mod meter;
pub mod paths;
pub mod process;

use std::path::PathBuf;

/// The shared part of every program's theme: palette, panel, lists, entries,
/// buttons. A program's own stylesheet is loaded right after it.
pub const BASE_CSS: &str = include_str!("style/base.css");

/// One of the utilities.
#[derive(Clone, Copy, Debug)]
pub struct Program {
    /// Its binary (and process) name, which is also its window's CSS class,
    /// its layer-shell namespace, and the name of its directories under
    /// `$XDG_CONFIG_HOME` and `$XDG_RUNTIME_DIR`.
    pub name: &'static str,
    /// Its own stylesheet, loaded on top of [`BASE_CSS`].
    pub css: &'static str,
}

impl Program {
    /// The built-in theme: the shared base, then the program's own rules.
    /// `--dump-css` prints it.
    pub fn default_css(&self) -> String {
        format!("{BASE_CSS}\n{}", self.css)
    }

    /// The user's stylesheet: `$XDG_CONFIG_HOME/<name>/style.css`.
    pub fn style_path(&self) -> PathBuf {
        paths::config_dir().join(self.name).join("style.css")
    }

    /// `$XDG_RUNTIME_DIR/<name>`: lock files, bar icons and the like.
    pub fn runtime_dir(&self) -> PathBuf {
        paths::runtime_dir().join(self.name)
    }
}
