//! Detects whether SCUM is the active window. Wayland hides other windows from
//! normal clients, so a tiny KWin script reports the active window over D-Bus.

use crate::overlay::AppEvent;
use anyhow::{Context, Result};
use calloop::channel::Sender;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const BUS_NAME: &str = "de.h3adbang3r.ScumMiniMap";
const SCRIPT_NAME: &str = "scum-minimap-focus";
const SCRIPT: &str = include_str!("../kwin/focus.js");

struct FocusService {
    tx: Sender<AppEvent>,
    focused: Arc<AtomicBool>,
    classes: Vec<String>,
    verbose: bool,
}

#[zbus::interface(name = "de.h3adbang3r.ScumMiniMap")]
impl FocusService {
    fn focus(&self, class: String, caption: String, output: String) {
        let c = class.to_ascii_lowercase();
        let game = self.classes.iter().any(|g| *g == c);
        if self.verbose {
            eprintln!("active window: class={class:?} caption={caption:?} output={output:?} game={game}");
        }
        if game && !output.is_empty() {
            let _ = self.tx.send(AppEvent::GameOutput(output));
        }
        if self.focused.swap(game, Ordering::SeqCst) != game {
            let _ = self.tx.send(AppEvent::GameFocused(game));
        }
    }

    /// Called by the settings window's "Minimap neu starten" button.
    fn restart(&self) {
        let _ = self.tx.send(AppEvent::Restart);
    }
}

/// Asks a running overlay to restart itself (settings window button).
pub fn request_restart() -> Result<()> {
    let connection = zbus::blocking::Connection::session().context("no D-Bus session bus")?;
    connection
        .call_method(Some(BUS_NAME), "/ScumMiniMap", Some(BUS_NAME), "Restart", &())
        .context("the minimap is not running")?;
    Ok(())
}

/// Keeps the D-Bus connection (and so the service) alive.
pub struct FocusWatcher {
    connection: zbus::blocking::Connection,
}

impl FocusWatcher {
    pub fn start(tx: Sender<AppEvent>, focused: Arc<AtomicBool>, classes: &[String], verbose: bool) -> Result<FocusWatcher> {
        let service = FocusService {
            tx,
            focused,
            classes: classes.iter().map(|c| c.to_ascii_lowercase()).collect(),
            verbose,
        };
        let connection = zbus::blocking::connection::Builder::session()?
            .name(BUS_NAME)
            .context("another scum-minimap is already running")?
            .serve_at("/ScumMiniMap", service)?
            .build()
            .context("cannot connect to the D-Bus session bus")?;
        let watcher = FocusWatcher { connection };
        watcher.load_script().context("cannot load the KWin script (KDE Plasma required for focus detection)")?;
        Ok(watcher)
    }

    fn kwin(&self, method: &str, body: &(impl serde::Serialize + zbus::zvariant::DynamicType)) -> Result<zbus::Message> {
        Ok(self.connection.call_method(Some("org.kde.KWin"), "/Scripting", Some("org.kde.kwin.Scripting"), method, body)?)
    }

    fn load_script(&self) -> Result<()> {
        let dir = dirs::runtime_dir().unwrap_or_else(std::env::temp_dir);
        let path = dir.join("scum-minimap-focus.js");
        std::fs::write(&path, SCRIPT)?;
        let _ = self.kwin("unloadScript", &(SCRIPT_NAME,));
        let id: i32 = self.kwin("loadScript", &(path.to_string_lossy().as_ref(), SCRIPT_NAME))?.body().deserialize()?;
        if id < 0 {
            anyhow::bail!("KWin refused the script");
        }
        self.kwin("start", &())?;
        Ok(())
    }
}

impl Drop for FocusWatcher {
    fn drop(&mut self) {
        let _ = self.kwin("unloadScript", &(SCRIPT_NAME,));
    }
}
