//! KDE Plasma 6 KWin Wayland window-geometry bridge.
//!
//! Standard Wayland intentionally hides foreign toplevel coordinates from clients.
//! On KDE Plasma 6 (`org.kde.KWin /Scripting`), we register a tiny session-bus D-Bus
//! receiver (`org.synaps.CapriKwin.p<pid>`) and load a minimal KWin script that pushes
//! `workspace.stackingOrder` geometry updates whenever windows appear, move, resize,
//! minimize, fullscreen, focus, or close.
//!
//! All `Desktop` queries (`windows`, `active_window`, `toplevel_rect`, `is_fullscreen`)
//! perform an O(1) lock over the latest in-memory snapshot and never block the UI thread.
//! On non-KDE compositors where `org.kde.KWin` is absent, startup exits quietly and
//! `windows()` returns an empty vector.

use super::super::{Win, WinId, WinRect};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use zbus::blocking::Connection;

const KWIN_DEST: &str = "org.kde.KWin";
const KWIN_SCRIPTING_PATH: &str = "/Scripting";
const KWIN_SCRIPTING_IFACE: &str = "org.kde.kwin.Scripting";
const KWIN_SCRIPT_IFACE: &str = "org.kde.kwin.Script";
const RECEIVER_PATH: &str = "/Kwin";
const RECEIVER_IFACE: &str = "org.synaps.CapriKwin";

/// Reserve IDs >= 1_000_000 for foreign KWin windows so they never collide with
/// WaylandDesktop's own `next_id` counter (which starts at 1).
const FIRST_FOREIGN_ID: WinId = 1_000_000;

/// Raw window record emitted by the KWin 6 script (already in bottom → top stacking order).
#[derive(Debug, Clone, Deserialize)]
struct KwinRawWin {
    id: String,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    #[serde(default)]
    fs: bool,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    rc: String,
}

#[derive(Default)]
struct KwinState {
    windows: Vec<Win>,
    active: Option<WinId>,
    fullscreen: HashSet<WinId>,
    by_uuid: HashMap<String, WinId>,
    next_id: WinId,
}

impl KwinState {
    fn new() -> Self {
        Self { next_id: FIRST_FOREIGN_ID, ..Self::default() }
    }

    fn id_for(&mut self, uuid: &str) -> WinId {
        if let Some(&id) = self.by_uuid.get(uuid) {
            return id;
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.by_uuid.insert(uuid.to_string(), id);
        id
    }

    /// Apply a JSON snapshot pushed by KWin. Returns `true` if parsed cleanly.
    fn apply_json(&mut self, payload: &str) -> bool {
        let Ok(raw) = serde_json::from_str::<Vec<KwinRawWin>>(payload) else {
            return false;
        };
        let mut wins = Vec::with_capacity(raw.len());
        let mut active = None;
        let mut fullscreen = HashSet::new();

        for item in raw {
            if item.id.is_empty() || item.w <= 0 || item.h <= 0 || is_own_window(&item.rc) {
                continue;
            }
            let id = self.id_for(&item.id);
            if item.active {
                active = Some(id);
            }
            if item.fs {
                fullscreen.insert(id);
            }
            wins.push(Win {
                rect: WinRect { id, x: item.x, y: item.y, w: item.w, h: item.h },
                managed: true,
            });
        }

        self.windows = wins;
        self.active = active;
        self.fullscreen = fullscreen;
        true
    }
}

fn is_own_window(resource_class: &str) -> bool {
    let lc = resource_class.to_ascii_lowercase();
    lc == "synaps-avatar" || lc.starts_with("capri-")
}

/// Generate the KWin 6 JavaScript snippet targeting our unique D-Bus service name.
fn build_kwin_script(bus_name: &str) -> String {
    // Only alphanumeric, dot, underscore, hyphen allowed in D-Bus bus names.
    debug_assert!(bus_name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')));
    format!(
        r#"(function() {{
    var BUS = "{bus_name}";
    var PATH = "{RECEIVER_PATH}";
    var IFACE = "{RECEIVER_IFACE}";
    var lastPush = 0;

    function onCurrentDesktop(w, cur) {{
        if (w.onAllDesktops) return true;
        if (!cur) return true;
        var ds = w.desktops;
        if (!ds || ds.length === 0) return true;
        for (var i = 0; i < ds.length; i++) {{
            if (ds[i] === cur || (ds[i] && cur && ds[i].id === cur.id)) return true;
        }}
        return false;
    }}

    function push(force) {{
        var now = Date.now();
        if (!force && (now - lastPush) < 40) return;
        lastPush = now;
        var list = workspace.stackingOrder || workspace.windowList();
        var act = workspace.activeWindow;
        var cur = workspace.currentDesktop;
        var out = [];
        for (var i = 0; i < list.length; i++) {{
            var w = list[i];
            if (!w || !w.normalWindow || w.minimized || w.deleted) continue;
            if (!onCurrentDesktop(w, cur)) continue;
            var rc = String(w.resourceClass || "");
            if (rc === "synaps-avatar") continue;
            var g = w.frameGeometry;
            if (!g || g.width <= 0 || g.height <= 0) continue;
            out.push({{
                id: String(w.internalId),
                x: Math.round(g.x),
                y: Math.round(g.y),
                w: Math.round(g.width),
                h: Math.round(g.height),
                fs: !!w.fullScreen,
                active: !!(act && act.internalId === w.internalId),
                rc: rc
            }});
        }}
        callDBus(BUS, PATH, IFACE, "Update", JSON.stringify(out));
    }}

    function hookWindow(w) {{
        if (!w || !w.normalWindow) return;
        if (w.frameGeometryChanged) w.frameGeometryChanged.connect(function() {{ push(false); }});
        if (w.minimizedChanged) w.minimizedChanged.connect(function() {{ push(true); }});
        if (w.fullScreenChanged) w.fullScreenChanged.connect(function() {{ push(true); }});
        if (w.desktopsChanged) w.desktopsChanged.connect(function() {{ push(true); }});
        if (w.closed) w.closed.connect(function() {{ push(true); }});
    }}

    var initial = workspace.windowList();
    for (var i = 0; i < initial.length; i++) hookWindow(initial[i]);

    workspace.windowAdded.connect(function(w) {{ hookWindow(w); push(true); }});
    workspace.windowRemoved.connect(function() {{ push(true); }});
    workspace.windowActivated.connect(function() {{ push(true); }});
    if (workspace.currentDesktopChanged) workspace.currentDesktopChanged.connect(function() {{ push(true); }});
    if (workspace.stackingOrderChanged) workspace.stackingOrderChanged.connect(function() {{ push(false); }});

    push(true);
}})();
"#
    )
}

struct KwinReceiver {
    state: Arc<Mutex<KwinState>>,
}

#[zbus::interface(name = "org.synaps.CapriKwin")]
impl KwinReceiver {
    fn update(&self, payload: String) {
        if let Ok(mut g) = self.state.lock() {
            g.apply_json(&payload);
        }
    }
}

/// Background KWin 6 window-geometry tracker. Safe to construct on any Wayland compositor.
pub struct KwinTracker {
    state: Arc<Mutex<KwinState>>,
    stop: Arc<AtomicBool>,
    script_name: String,
    script_path: PathBuf,
}

impl KwinTracker {
    pub fn start() -> Self {
        let state = Arc::new(Mutex::new(KwinState::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let pid = std::process::id();
        let bus_name = format!("org.synaps.CapriKwin.p{pid}");
        let script_name = format!("capri_win_tracker_{pid}");
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let script_path = runtime_dir.join(format!("{script_name}.js"));

        let st = Arc::clone(&state);
        let st_stop = Arc::clone(&stop);
        let s_name = script_name.clone();
        let s_path = script_path.clone();

        let _ = thread::Builder::new().name("kwin-window-tracker".into()).spawn(move || {
            run_tracker_loop(&bus_name, &s_name, &s_path, st, st_stop);
        });

        Self { state, stop, script_name, script_path }
    }

    pub fn windows(&self) -> Vec<Win> {
        self.state.lock().map(|g| g.windows.clone()).unwrap_or_default()
    }

    pub fn active_window(&self) -> Option<WinId> {
        self.state.lock().ok().and_then(|g| g.active)
    }

    pub fn toplevel_rect(&self, w: WinId) -> Option<WinRect> {
        self.state.lock().ok().and_then(|g| g.windows.iter().find(|win| win.rect.id == w).map(|win| win.rect))
    }

    pub fn window_exists(&self, w: WinId) -> bool {
        self.state.lock().map(|g| g.windows.iter().any(|win| win.rect.id == w)).unwrap_or(false)
    }

    pub fn is_fullscreen(&self, w: WinId) -> bool {
        self.state.lock().map(|g| g.fullscreen.contains(&w)).unwrap_or(false)
    }
}

impl Drop for KwinTracker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(conn) = Connection::session() {
            let _ = conn.call_method(
                Some(KWIN_DEST),
                KWIN_SCRIPTING_PATH,
                Some(KWIN_SCRIPTING_IFACE),
                "unloadScript",
                &(&self.script_name,),
            );
        }
        let _ = std::fs::remove_file(&self.script_path);
    }
}

fn write_script_file(path: &PathBuf, content: &str) -> std::io::Result<()> {
    let mut f = OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(path)?;
    f.write_all(content.as_bytes())
}

fn run_tracker_loop(
    bus_name: &str,
    script_name: &str,
    script_path: &PathBuf,
    state: Arc<Mutex<KwinState>>,
    stop: Arc<AtomicBool>,
) {
    let Ok(conn) = zbus::blocking::connection::Builder::session()
        .and_then(|b| b.name(bus_name))
        .and_then(|b| b.serve_at(RECEIVER_PATH, KwinReceiver { state }))
        .and_then(|b| b.build())
    else {
        return;
    };

    let js = build_kwin_script(bus_name);
    if write_script_file(script_path, &js).is_err() {
        return;
    }

    // Unload any stale script with the same name before loading.
    let _ = conn.call_method(
        Some(KWIN_DEST),
        KWIN_SCRIPTING_PATH,
        Some(KWIN_SCRIPTING_IFACE),
        "unloadScript",
        &(script_name,),
    );

    let Some(path_str) = script_path.to_str() else {
        let _ = std::fs::remove_file(script_path);
        return;
    };

    let reply = conn.call_method(
        Some(KWIN_DEST),
        KWIN_SCRIPTING_PATH,
        Some(KWIN_SCRIPTING_IFACE),
        "loadScript",
        &(path_str, script_name),
    );
    let Ok(msg) = reply else {
        // Not running under KDE KWin; clean up quietly.
        let _ = std::fs::remove_file(script_path);
        return;
    };
    let Ok(script_id) = msg.body().deserialize::<i32>() else {
        let _ = std::fs::remove_file(script_path);
        return;
    };
    if script_id < 0 {
        let _ = std::fs::remove_file(script_path);
        return;
    }

    let obj_path = format!("/Scripting/Script{script_id}");
    if conn.call_method(Some(KWIN_DEST), obj_path.as_str(), Some(KWIN_SCRIPT_IFACE), "run", &()).is_err() {
        let _ = conn.call_method(
            Some(KWIN_DEST),
            KWIN_SCRIPTING_PATH,
            Some(KWIN_SCRIPTING_IFACE),
            "unloadScript",
            &(script_name,),
        );
        let _ = std::fs::remove_file(script_path);
        return;
    }

    // Keep the D-Bus connection alive so KWin's callDBus("Update", ...) keeps arriving.
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stacking_order_filters_own_and_zero_sized_windows() {
        let mut st = KwinState::new();
        let json = r#"[
            {"id":"{aaa}","x":10,"y":20,"w":800,"h":600,"fs":false,"active":false,"rc":"com.brave.Browser"},
            {"id":"{own}","x":0,"y":0,"w":500,"h":700,"fs":false,"active":false,"rc":"synaps-avatar"},
            {"id":"{zero}","x":0,"y":0,"w":0,"h":100,"fs":false,"active":false,"rc":"foo"},
            {"id":"{bbb}","x":100,"y":50,"w":1200,"h":900,"fs":true,"active":true,"rc":"org.kde.konsole"}
        ]"#;
        assert!(st.apply_json(json));
        assert_eq!(st.windows.len(), 2);
        assert_eq!(st.windows[0].rect.x, 10);
        assert_eq!(st.windows[0].rect.w, 800);
        assert!(st.windows[0].managed);
        assert_eq!(st.windows[1].rect.x, 100);
        assert_eq!(st.windows[1].rect.w, 1200);
        assert_eq!(st.active, Some(st.windows[1].rect.id));
        assert!(!st.fullscreen.contains(&st.windows[0].rect.id));
        assert!(st.fullscreen.contains(&st.windows[1].rect.id));
    }

    #[test]
    fn preserves_stable_ids_across_updates_and_never_reuses_closed_ids() {
        let mut st = KwinState::new();
        assert!(st.apply_json(r#"[{"id":"{u1}","x":0,"y":0,"w":400,"h":300,"fs":false,"active":true,"rc":"a"}]"#));
        let id1 = st.windows[0].rect.id;
        assert!(id1 >= FIRST_FOREIGN_ID);

        // Window moves and second window opens
        assert!(st.apply_json(r#"[
            {"id":"{u1}","x":50,"y":60,"w":400,"h":300,"fs":false,"active":false,"rc":"a"},
            {"id":"{u2}","x":200,"y":100,"w":500,"h":400,"fs":false,"active":true,"rc":"b"}
        ]"#));
        assert_eq!(st.windows[0].rect.id, id1);
        assert_eq!(st.windows[0].rect.x, 50);
        let id2 = st.windows[1].rect.id;
        assert_ne!(id1, id2);

        // First window closes, third window opens -> never reuses id1
        assert!(st.apply_json(r#"[
            {"id":"{u2}","x":200,"y":100,"w":500,"h":400,"fs":false,"active":false,"rc":"b"},
            {"id":"{u3}","x":10,"y":10,"w":300,"h":200,"fs":false,"active":true,"rc":"c"}
        ]"#));
        let id3 = st.windows[1].rect.id;
        assert_ne!(id3, id1);
        assert_ne!(id3, id2);
    }

    #[test]
    fn rejects_malformed_json_without_clobbering_previous_snapshot() {
        let mut st = KwinState::new();
        assert!(st.apply_json(r#"[{"id":"{u1}","x":5,"y":6,"w":400,"h":300,"fs":false,"active":true,"rc":"a"}]"#));
        assert!(!st.apply_json("not valid json {{{"));
        assert_eq!(st.windows.len(), 1);
        assert_eq!(st.windows[0].rect.x, 5);
    }

    #[test]
    fn generated_kwin_script_targets_given_bus_name() {
        let s = build_kwin_script("org.synaps.CapriKwin.p42");
        assert!(s.contains(r#"var BUS = "org.synaps.CapriKwin.p42";"#));
        assert!(s.contains("workspace.stackingOrder"));
        assert!(s.contains("callDBus(BUS, PATH, IFACE, \"Update\""));
    }
}
