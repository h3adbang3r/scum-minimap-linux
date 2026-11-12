// Loaded by scum-minimap into KWin: reports the active window's class.
function report(w) {
    callDBus("de.h3adbang3r.ScumMiniMap", "/ScumMiniMap", "de.h3adbang3r.ScumMiniMap", "Focus",
             w ? String(w.resourceClass) : "", w ? String(w.caption) : "");
}
var activated = workspace.windowActivated || workspace.clientActivated;
activated.connect(report);
report(workspace.activeWindow || workspace.activeClient);
