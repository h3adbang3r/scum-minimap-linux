// Loaded by scum-minimap into KWin: reports the active window's class.
function report(w) {
    callDBus("de.h3adbang3r.ScumMiniMap", "/ScumMiniMap", "de.h3adbang3r.ScumMiniMap", "Focus",
             w ? String(w.resourceClass) : "", w ? String(w.caption) : "",
             w && w.output ? String(w.output.name) : "");
}
var watched = [];
var activated = workspace.windowActivated || workspace.clientActivated;
activated.connect(function (w) {
    report(w);
    // Follow SCUM when it is moved to another monitor (Plasma 6).
    if (w && w.outputChanged && watched.indexOf(w) < 0) {
        watched.push(w);
        w.outputChanged.connect(function () { if (workspace.activeWindow === w) report(w); });
    }
});
report(workspace.activeWindow || workspace.activeClient);
