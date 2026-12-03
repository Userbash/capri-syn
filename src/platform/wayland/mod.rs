//! Native Wayland (`zwlr_layer_shell_v1`) desktop & stage backend for KDE Plasma (KWin)
//! and other non-Hyprland Wayland compositors.
//!
//! Uses the vendored GPUI `layer_ctl` (`PATCHES.md` PL-1..PL-4) for positioning, click-through
//! input regions, and native Wayland `KeyboardInteractivity::Exclusive` / `None` focus so chat
//! text input, Cyrillic layouts, IME (fcitx5), and mouse drag work natively without XWayland.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::{Context, Result, bail};
use gpui_kit::{Bounds, Pixels, Window, WindowKind, WindowOptions, point, px, size};
use gpui_linux::layer_ctl::{self, Commit};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde::Deserialize;

use super::linux;
use super::{Caps, Desktop, FxZ, Hint, Monitor, PointerRead, Role, SessionEv, ShapeRect, Stage, Tray, TrayEv, TrayIcon, Visible, Win, WinId, WinRect};

/// Parsed output descriptor from KDE `kscreen-doctor -j` (or fallback).
#[derive(Clone, Debug)]
struct WlMon {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
    refresh_rate: f32,
    primary: bool,
}

impl WlMon {
    fn monitor(&self) -> Monitor {
        Monitor {
            x: self.x,
            y: self.y,
            w: self.w,
            h: self.h,
            primary: self.primary,
        }
    }

    fn work_area(&self) -> Monitor {
        // Reserve a modest bottom margin (44 logical px -> device px) for a KDE Plasma panel.
        let panel_px = (44.0 * self.scale).round() as i32;
        Monitor {
            x: self.x,
            y: self.y,
            w: self.w,
            h: (self.h - panel_px).max(200),
            primary: self.primary,
        }
    }
}

#[derive(Deserialize)]
struct KScreenDoc {
    outputs: Vec<KScreenOut>,
}

#[derive(Deserialize)]
struct KScreenOut {
    #[serde(default)]
    id: i32,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    connected: bool,
    #[serde(default)]
    primary: Option<bool>,
    #[serde(default)]
    pos: Option<KScreenPos>,
    #[serde(default)]
    size: Option<KScreenSize>,
    #[serde(default)]
    scale: Option<f32>,
    #[serde(rename = "currentModeId", default)]
    current_mode_id: Option<String>,
    #[serde(default)]
    modes: Vec<KScreenMode>,
}

#[derive(Deserialize)]
struct KScreenPos {
    x: i32,
    y: i32,
}

#[derive(Deserialize)]
struct KScreenSize {
    width: i32,
    height: i32,
}

#[derive(Deserialize)]
struct KScreenMode {
    id: String,
    #[serde(rename = "refreshRate", default)]
    refresh_rate: f32,
}

fn parse_kscreen_json(raw: &str) -> Vec<WlMon> {
    let Ok(doc) = serde_json::from_str::<KScreenDoc>(raw) else { return Vec::new() };
    let enabled: Vec<KScreenOut> = doc.outputs.into_iter().filter(|o| o.enabled && o.connected).collect();
    let has_primary = enabled.iter().any(|o| o.primary == Some(true));
    let first_id = enabled.iter().map(|o| o.id).min();
    enabled
        .into_iter()
        .filter_map(|o| {
            let sz = o.size?;
            if sz.width <= 0 || sz.height <= 0 {
                return None;
            }
            let pos = o.pos.unwrap_or(KScreenPos { x: 0, y: 0 });
            let scale = o.scale.filter(|&s| s > 0.1).unwrap_or(1.0);
            let refresh_rate = o
                .current_mode_id
                .as_deref()
                .and_then(|cid| o.modes.iter().find(|m| m.id == cid))
                .map(|m| m.refresh_rate)
                .filter(|&r| r > 1.0)
                .unwrap_or(60.0);
            let primary = o.primary.unwrap_or(!has_primary && Some(o.id) == first_id);
            Some(WlMon {
                x: pos.x,
                y: pos.y,
                w: sz.width,
                h: sz.height,
                scale,
                refresh_rate,
                primary,
            })
        })
        .collect()
}

fn query_monitors() -> Vec<WlMon> {
    if let Ok(out) = Command::new("kscreen-doctor").arg("-j").output()
        && out.status.success()
        && let Ok(s) = std::str::from_utf8(&out.stdout)
    {
        let ms = parse_kscreen_json(s);
        if !ms.is_empty() {
            return ms;
        }
    }
    vec![WlMon {
        x: 0,
        y: 0,
        w: 1920,
        h: 1080,
        scale: 1.0,
        refresh_rate: 60.0,
        primary: true,
    }]
}

pub struct WaylandDesktop {
    next_id: AtomicU32,
}

impl WaylandDesktop {
    fn mons(&self) -> Vec<WlMon> {
        query_monitors()
    }

    fn output_at(&self, cx: f32, cy: f32) -> ((i32, i32), f32) {
        let ms = self.mons();
        let best = ms
            .iter()
            .find(|m| {
                let lx = m.x as f32 / m.scale;
                let ly = m.y as f32 / m.scale;
                let lw = m.w as f32 / m.scale;
                let lh = m.h as f32 / m.scale;
                cx >= lx && cx < lx + lw && cy >= ly && cy < ly + lh
            })
            .or_else(|| ms.iter().find(|m| m.primary))
            .or_else(|| ms.first());
        best.map_or(((0, 0), 1.0), |m| ((m.x, m.y), m.scale))
    }

    fn alloc_id(&self) -> WinId {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }
}

impl Desktop for WaylandDesktop {
    fn caps(&self) -> Caps {
        Caps {
            shape_mode: false,
            target_events: false,
            fx_layers: false,
            costly_redraw: true,
            implicit_grab: true,
            goal_geometry: false,
            layout_events: false,
            host_per_output: true,
            keyboard_on_input: false,
        }
    }

    fn root_size(&self) -> (i32, i32) {
        let ms = self.mons();
        (ms.iter().map(|m| m.x + m.w).max().unwrap_or(1920), ms.iter().map(|m| m.y + m.h).max().unwrap_or(1080))
    }

    fn monitors(&self) -> Vec<Monitor> {
        self.mons().iter().map(WlMon::monitor).collect()
    }

    fn work_areas(&self, mons: &[Monitor]) -> Vec<Monitor> {
        let wm = self.mons();
        mons.iter()
            .map(|m| wm.iter().find(|w| w.monitor().rect() == m.rect()).map_or_else(|| m.clone(), WlMon::work_area))
            .collect()
    }

    fn refresh_at(&self, x: i32, y: i32) -> Option<f32> {
        self.mons().iter().find(|m| m.monitor().contains(x, y)).map(|m| m.refresh_rate)
    }

    fn windows(&self) -> Vec<Win> {
        Vec::new()
    }

    fn active_window(&self) -> Option<WinId> {
        None
    }

    fn focused_window(&self) -> Option<WinId> {
        None
    }

    fn toplevel_of(&self, _w: WinId) -> Option<WinId> {
        None
    }

    fn toplevel_rect(&self, _w: WinId) -> Option<WinRect> {
        None
    }

    fn window_exists(&self, _w: WinId) -> bool {
        false
    }

    fn is_fullscreen(&self, _w: WinId) -> bool {
        false
    }

    fn pointer(&self) -> Result<(i32, i32)> {
        bail!("wayland: global pointer query unavailable")
    }

    fn pointer_reader(&self) -> Result<PointerRead> {
        Ok(Box::new(|| None))
    }

    fn idle_ms(&self) -> Option<u32> {
        None
    }

    fn char_key_down(&self, _ch: char) -> Result<bool> {
        Ok(false)
    }

    fn compositor_running(&self) -> bool {
        true
    }

    fn watch(&self, _hint: Box<dyn Fn(Hint) + Send>) -> Result<()> {
        Ok(())
    }

    fn watch_session(&self, on: Box<dyn Fn(SessionEv) + Send>) -> Result<()> {
        linux::watch_logind(on)
    }

    fn watch_clicks(&self, _on: Box<dyn Fn(i32, i32) + Send>) -> Result<()> {
        Ok(())
    }

    fn arm_clicks(&self, _on: bool) {}

    fn tray(&self, icon: TrayIcon, instance: &str, on: Box<dyn Fn(TrayEv) + Send>) -> Result<Option<Box<dyn Tray>>> {
        linux::tray(icon, instance, on)
    }
}

#[derive(Clone)]
struct Surface {
    ptr: usize,
    ns: &'static str,
    output: (i32, i32),
    scale: f32,
}

type OutputOrigin = ((i32, i32), f32);

pub struct WaylandStage {
    desk: Arc<WaylandDesktop>,
    surfaces: RefCell<HashMap<WinId, Surface>>,
    dressed: RefCell<HashMap<&'static str, OutputOrigin>>,
    body: Cell<WinId>,
}

fn namespace(role: Role) -> &'static str {
    match role {
        Role::Body => "capri-body",
        Role::Reader => "capri-reader",
        Role::Chip => "capri-chip",
        Role::Line => "capri-line",
        Role::Fx => "capri-fx",
        Role::Intro => "capri-intro",
    }
}

fn compute_margins(output: (i32, i32), scale: f32, x: i32, y: i32) -> [i32; 4] {
    let l = |v: i32, o: i32| ((v - o) as f32 / scale).round() as i32;
    [l(y, output.1), 0, 0, l(x, output.0)]
}

impl WaylandStage {
    fn surface(&self, s: WinId) -> Option<Surface> {
        self.surfaces.borrow().get(&s).cloned()
    }

    fn body_surface(&self) -> Option<Surface> {
        self.surface(self.body.get())
    }
}

impl Stage for WaylandStage {
    fn dress(&self, role: Role, o: &mut WindowOptions) {
        use gpui_kit::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
        let ns = namespace(role);
        let b = o.window_bounds.map(|b| b.get_bounds()).unwrap_or_default();
        let at = b.origin;
        let (output, scale) = self.desk.output_at(f32::from(b.center().x), f32::from(b.center().y));
        self.dressed.borrow_mut().insert(ns, (output, scale));
        let m = |v: Pixels, o: i32| px(f32::from(v) - o as f32 / scale);
        o.kind = WindowKind::LayerShell(LayerShellOptions {
            namespace: ns.to_string(),
            layer: if matches!(role, Role::Line | Role::Reader) { Layer::Overlay } else { Layer::Top },
            anchor: Anchor::TOP | Anchor::LEFT,
            exclusive_zone: Some(px(-1.0)),
            margin: Some((m(at.y, output.1), px(0.0), px(0.0), m(at.x, output.0))),
            keyboard_interactivity: KeyboardInteractivity::None,
            ..Default::default()
        });
    }

    fn adopt(&self, role: Role, window: &Window) -> Result<WinId> {
        let ptr = match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Wayland(h)) => h.surface.as_ptr() as usize,
            other => bail!("not a Wayland window ({other:?}): GPUI and the Wayland backend disagree"),
        };
        let ns = namespace(role);
        let (output, scale) = self.dressed.borrow().get(ns).copied().unwrap_or(((0, 0), 1.0));
        let id = self.desk.alloc_id();
        self.surfaces.borrow_mut().insert(id, Surface { ptr, ns, output, scale });
        if role == Role::Fx {
            layer_ctl::set_input_region(ptr, Some(&[]));
        }
        if role == Role::Body {
            if self.body.get() == 0 {
                self.body.set(id);
            } else {
                layer_ctl::set_input_region(ptr, Some(&[]));
            }
        }
        Ok(id)
    }

    fn body(&self) -> WinId {
        self.body.get()
    }

    fn set_body(&self, s: WinId) {
        if let Some(old) = self.body_surface() {
            layer_ctl::set_input_region(old.ptr, Some(&[]));
        }
        self.body.set(s);
    }

    fn move_to(&self, x: i32, y: i32) -> Result<()> {
        if let Some(s) = self.body_surface() {
            layer_ctl::set_margin(s.ptr, compute_margins(s.output, s.scale, x, y), Commit::WithFrame);
        }
        Ok(())
    }

    fn raise(&self) -> Result<()> {
        Ok(())
    }

    fn place(&self, s: WinId, x: i32, y: i32, _w: i32, _h: i32) -> Result<()> {
        if let Some(s) = self.surface(s) {
            layer_ctl::set_margin(s.ptr, compute_margins(s.output, s.scale, x, y), Commit::WithFrame);
        }
        Ok(())
    }

    fn set_shapes(&self, input: Option<&[ShapeRect]>, _visible: Option<Visible<'_>>) -> Result<()> {
        let (Some(s), Some(input)) = (self.body_surface(), input) else { return Ok(()) };
        let k = 1.0 / s.scale;
        let rects: Vec<Bounds<Pixels>> = input
            .iter()
            .map(|r| Bounds::new(point(px(r.0 as f32 * k), px(r.1 as f32 * k)), size(px(r.2 as f32 * k), px(r.3 as f32 * k))))
            .collect();
        layer_ctl::set_input_region(s.ptr, Some(&rects));
        Ok(())
    }

    fn shape_of(&self, s: WinId, input: &[ShapeRect], _visible: Visible<'_>) -> Result<()> {
        let s = self.surface(s).context("not one of her surfaces")?;
        let k = 1.0 / s.scale;
        let rects: Vec<Bounds<Pixels>> = input
            .iter()
            .map(|r| Bounds::new(point(px(r.0 as f32 * k), px(r.1 as f32 * k)), size(px(r.2 as f32 * k), px(r.3 as f32 * k))))
            .collect();
        layer_ctl::set_input_region(s.ptr, Some(&rects));
        Ok(())
    }

    fn set_icon(&self, _s: WinId, _data: &[u32]) -> Result<()> {
        Ok(())
    }

    fn fx_show(&self, _layer: usize, _rgb: u32, _origin: (i32, i32), _size: (i32, i32), _rects: Option<&[ShapeRect]>, _z: FxZ) -> Result<()> {
        Ok(())
    }
    fn fx_hide(&self, _layer: usize) {}
    fn fx_hide_all(&self) {}
    fn flush(&self) {}

    /// Native Wayland `zwlr_layer_surface_v1::set_keyboard_interactivity(Exclusive)`:
    /// KWin Wayland hands keyboard focus directly to the layer surface (supporting Cyrillic,
    /// fcitx5 IME, Ctrl+V, Backspace, Enter natively).
    fn grab_keyboard(&self, s: WinId) -> Result<()> {
        let s = self.surface(s).context("not one of her surfaces")?;
        if !layer_ctl::set_keyboard_interactivity(s.ptr, layer_ctl::KeyboardInteractivity::Exclusive) {
            bail!("{}: not a layer surface", s.ns);
        }
        Ok(())
    }

    fn release_keyboard(&self, s: WinId, _to: Option<WinId>) -> Result<()> {
        let s = self.surface(s).context("not one of her surfaces")?;
        layer_ctl::set_keyboard_interactivity(s.ptr, layer_ctl::KeyboardInteractivity::None);
        Ok(())
    }
}

pub fn connect() -> Result<(Arc<WaylandDesktop>, WaylandStage)> {
    if std::env::var_os("WAYLAND_DISPLAY").is_none_or(|v| v.is_empty()) {
        bail!("wayland: WAYLAND_DISPLAY is unset");
    }
    let desk = Arc::new(WaylandDesktop { next_id: AtomicU32::new(1) });
    let stage = WaylandStage {
        desk: desk.clone(),
        surfaces: RefCell::default(),
        dressed: RefCell::default(),
        body: Cell::new(0),
    };
    Ok((desk, stage))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kscreen_doctor_json_with_scale_and_refresh() {
        let raw = r#"{
            "outputs": [
                {
                    "id": 1,
                    "name": "DP-3",
                    "enabled": true,
                    "connected": true,
                    "primary": null,
                    "pos": {"x": 0, "y": 0},
                    "scale": 1.25,
                    "size": {"width": 2560, "height": 1440},
                    "currentModeId": "1",
                    "modes": [{"id": "1", "refreshRate": 144.0}]
                }
            ]
        }"#;
        let ms = parse_kscreen_json(raw);
        assert_eq!(ms.len(), 1);
        assert_eq!((ms[0].w, ms[0].h), (2560, 1440));
        assert!((ms[0].scale - 1.25).abs() < 1e-4);
        assert!((ms[0].refresh_rate - 144.0).abs() < 1e-4);
        assert!(ms[0].primary);
        assert!(ms[0].work_area().h < 1440);
    }

    #[test]
    fn margins_convert_device_px_to_logical_px() {
        assert_eq!(compute_margins((0, 0), 1.25, 1250, 625), [500, 0, 0, 1000]);
    }
}
