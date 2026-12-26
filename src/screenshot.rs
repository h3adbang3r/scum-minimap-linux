//! Screenshot of one monitor through KWin's ScreenShot2 D-Bus interface.
//!
//! KWin only answers programs whose desktop file lists
//! `X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2` and whose
//! `Exec` names the program by its full path
//! (packaging/scum-minimap-settings.desktop).

use crate::watch::Image;
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::io::Read;
use std::os::fd::{AsFd, OwnedFd};
use zbus::zvariant::{Fd, OwnedValue, Value};

pub fn screenshot(output: &str) -> Result<Image> {
    let conn = zbus::blocking::Connection::session().context("no D-Bus session bus")?;
    let (mut reader, writer) = std::io::pipe().context("pipe")?;
    // KWin writes while it answers: read at the same time.
    let read = std::thread::spawn(move || {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).map(|_| buf)
    });
    let writer: OwnedFd = writer.into();
    let mut options: HashMap<&str, Value> = HashMap::new();
    options.insert("native-resolution", Value::from(false));
    options.insert("include-cursor", Value::from(false));
    let reply = conn.call_method(
        Some("org.kde.KWin"),
        "/org/kde/KWin/ScreenShot2",
        Some("org.kde.KWin.ScreenShot2"),
        "CaptureScreen",
        &(output, options, Fd::from(writer.as_fd())),
    );
    drop(writer);
    let reply = match reply {
        Ok(r) => r,
        Err(e) => {
            let _ = read.join();
            if e.to_string().contains("NoAuthorized") || e.to_string().to_lowercase().contains("not authorized") {
                bail!("KWin erlaubt keinen Screenshot (Desktop-Datei mit X-KDE-DBUS-Restricted-Interfaces fehlt?): {e}");
            }
            bail!("KWin-Screenshot fehlgeschlagen: {e}");
        }
    };
    let results: HashMap<String, OwnedValue> = reply.body().deserialize().context("KWin reply")?;
    let bytes = read.join().map_err(|_| anyhow::anyhow!("reader thread"))?.context("reading the screenshot")?;
    let num = |k: &str| results.get(k).and_then(|v| u32::try_from(v).ok()).with_context(|| format!("KWin reply without {k}"));
    let (width, height, stride, format) = (num("width")?, num("height")?, num("stride")? as usize, num("format")?);
    // QImage::Format: RGB32/ARGB32(_Premultiplied) are B,G,R,A in memory, RGBX/RGBA8888 R,G,B,A.
    let bgra = match format {
        4..=6 => true,
        16..=18 => false,
        other => bail!("unbekanntes Bildformat {other}"),
    };
    if bytes.len() < stride * height as usize {
        bail!("Screenshot unvollständig");
    }
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height as usize {
        let row = &bytes[y * stride..y * stride + width as usize * 4];
        for p in row.chunks_exact(4) {
            if bgra {
                rgba.extend_from_slice(&[p[2], p[1], p[0], 255]);
            } else {
                rgba.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
        }
    }
    Ok(Image { width, height, rgba })
}
