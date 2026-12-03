//! The avatar view: paints the current frame and the HUD (status tag, speech bubble,
//! menu, hearts), runs the effects, handles pointer input and placement (ground, perch,
//! teleport), and keeps the X input/bounding shape in step with what is drawn. State
//! changes go through `apply` (commands), `tick` (time) or the pointer handlers.

#[path = "brainview.rs"]
mod brainview;
#[path = "ragview.rs"]
mod ragview;
#[path = "lineview.rs"]
mod lineview;
#[path = "voiceview.rs"]
mod voiceview;
#[path = "arriveview.rs"]
mod arriveview;
#[path = "artview.rs"]
mod artview;
#[path = "motionview.rs"]
mod motionview;
#[path = "introview.rs"]
pub(crate) mod introview;
#[path = "cutinview.rs"]
mod cutinview;
#[path = "menuview.rs"]
mod menuview;

use crate::anim::{Animator, Looped, Mood, Rng, Seq};
use crate::variants::PoolKey;
use crate::control::Command;
use crate::edges;
use crate::frames::{Frame, Geometry, NoteMasks};
use crate::fx::{self, BodyPlan, Bolt, Glint, Glitch, GlitchKind, Transition};
use crate::pack::{MoodSpec, MusicSpec, Pack, PerchSpec, Steps};
use crate::platform::{Os, Role, WatchEvent, WinRect};
use crate::session::{Act, Body, Link, Once, PromptView};
use crate::shape::{self, ShapeRect};
use crate::state;
use crate::ticker::Ticker;
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use synaps_client::{Client, ClientOptions};

/// lachy's stills at her size: her portrait (the Line), capri.png (the menu header), the cursor
/// over her head. Each optional: a pack without `anim/` (or a file that failed) has none.
pub struct Stills {
    pub face: Option<Arc<RenderImage>>,
    /// Her face in the Line per mood (`moods.json` `lineFaces`, local images), by mood key.
    pub moods: std::collections::HashMap<String, Arc<RenderImage>>,
    pub capri: Option<Arc<RenderImage>>,
    pub capri_path: Option<std::path::PathBuf>,
    pub cursor: Option<crate::platform::PointerImage>,
}

/// The menu header's height (logical px) and the cursor's (her head-hover pointer).
const MENU_HEADER_PX: f32 = 96.0;
/// Her first words wait this long after the frames are in (the launch lands first), then
/// look again this often until nothing else is on.
const FIRST_WORDS_AFTER: Duration = Duration::from_millis(1_500);
const FIRST_WORDS_RETRY: Duration = Duration::from_millis(700);
const FIRST_WORDS_WITHIN: Duration = Duration::from_secs(180);
/// Her first words wait at most this long for a look at her brain (a fresh install's are
/// about it); none by then, the usual ones.
const FIRST_WORDS_CREDS: Duration = Duration::from_secs(8);
/// Her first words' button with no brain: the Line on Settings ▸ Brain. A chip line of her
/// own words (`say`), never a command to copy.
const SET_ME_UP: &str = crate::line::SET_ME_UP;
/// Her right-click menu's width, and its maker's mark's type size (logical px).
const MENU_W: f32 = 210.0;
/// The menu's picture row: the picture and its padding.
const MENU_HEADER_H: f32 = MENU_HEADER_PX + 8.0;
const MARK_PX: f32 = 9.0;
const CURSOR_PX: f32 = 32.0;

/// A mood's face for the Line: the mood, its image (path, sha256), and its square (centre, size).
type MoodFace = (String, (std::path::PathBuf, Option<String>), Option<((u32, u32), u32)>);

impl Stills {
    fn decode(
        st: &std::collections::HashMap<String, (std::path::PathBuf, Option<String>)>,
        moods: &[MoodFace],
        sf: f32,
    ) -> Stills {
        // A mood's face: its square (eyes and mouth) at a whole-number scale, or all of it.
        let at = |name: &str, (p, sha): &(std::path::PathBuf, Option<String>), crop: Option<((u32, u32), u32)>, h: f32| {
            let px = (h * sf).round() as u32;
            let r = match crop {
                Some((c, s)) => crate::frames::face_tile(p, sha.as_deref(), c, s, px),
                None => crate::frames::still(p, sha.as_deref(), px),
            };
            match r {
                Ok(i) => Some(i),
                Err(e) => {
                    elog!("synaps-avatar: still `{name}`: {e:#}");
                    None
                }
            }
        };
        let get = |name: &str, h: f32| {
            let (p, sha) = st.get(name)?;
            match crate::frames::still(p, sha.as_deref(), (h * sf).round() as u32) {
                Ok(i) => Some(i),
                Err(e) => {
                    elog!("synaps-avatar: still `{name}`: {e:#}");
                    None
                }
            }
        };
        Stills {
            face: get("face", crate::line::FACE_PX).map(crate::frames::still_image),
            capri: get("capri", MENU_HEADER_PX).map(crate::frames::still_image),
            capri_path: st.get("capri").map(|s| std::fs::canonicalize(&s.0).unwrap_or_else(|_| s.0.clone())),
            // Its tip is the opaque box's top-left corner.
            cursor: get("cursor", CURSOR_PX).map(|i| crate::frames::still_pointer(&i, (0.0, 0.0), 1)),
            moods: moods.iter().filter_map(|(m, f, c)| Some((m.clone(), crate::frames::still_image(at(m, f, *c, crate::line::FACE_PX)?)))).collect(),
        }
    }
}

/// Window layout in device pixels (the display server works in these; GPUI gets them / scale factor).
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub sf: f32,
    pub geo: Geometry,
    pub win_w: i32,
    pub win_h: i32,
    pub avatar_x: i32,
    pub avatar_y: i32,
    /// Ground point (the feet) inside the window.
    pub ground_x: i32,
    pub ground_y: i32,
    /// Seat point of the perch frames inside the window (sitting on an edge).
    pub seat_y: Option<i32>,
    /// How far the lowest frame pixel reaches below the ground point.
    pub foot_pad: i32,
}

use crate::bubblefit;
use crate::theme::{self, Cut, Fill, Pal, Plate, glyph, tracked};

// Logical px. The HUD's styling is capri-syn's own.
const MARGIN: f32 = 8.0;
/// `SA_FRAME_LOG`: every change of the frame on screen goes to the log (critic timing).
fn frame_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SA_FRAME_LOG").is_some())
}

/// Her work area (`her_area`) for her window at this origin, in this placement.
type AreaMemo = ((i32, i32), Placement, Option<WinRect>);

/// After falling asleep or waking, a change of art family is the light swap this long (the
/// wake, a stretch and the greeting fit in it).
const QUIET_SEAMS: Duration = Duration::from_secs(8);
const TOP_MARGIN: f32 = 6.0;
const BODY_FONT: f32 = 20.0;
/// The command chip's face (the Line's and the reader's).
const MONO: &str = "DejaVu Sans Mono";
const LINE_H: f32 = 27.0;
/// The bubble grows to this many lines (and scrolls with the wheel past them).
const LINES_PER_PAGE: usize = 8;
/// A long reply (more lines than the bubble, or code) shows its opening lines and READ.
const OPENING_LINES: usize = 3;
/// Replies shorter than this type out; longer ones appear at once.
const TYPE_MAX_CHARS: usize = 160;
const PAD_T: f32 = 11.0;
const PAD_B: f32 = 8.0;
const PAD_L: f32 = 20.0;
const PAD_R: f32 = 15.0;
const HEADER_H: f32 = 12.0;
const HEADER_GAP: f32 = 8.0;
const FOOTER_GAP: f32 = 5.0;
const FOOTER_H: f32 = 21.0;
const PANEL_MIN_W: f32 = 340.0;
const PANEL_MAX_W: f32 = 470.0;
const PANEL_MAX_H: f32 = PAD_T + HEADER_H + HEADER_GAP + LINES_PER_PAGE as f32 * LINE_H + FOOTER_GAP + FOOTER_H + PAD_B;
const CUT: f32 = 18.0;
/// The menu's chamfers.
const MENU_CUT: Cut = Cut::Corners(12.0);
/// The mane slivers' height over the bubble's top edge.
const SLIVER_H: f32 = 8.0;
const TAIL_H: f32 = 16.0;
const TIP_GAP: f32 = 2.0;
const TAG_FONT: f32 = 13.0;
/// WORKING's sweep: it crosses the red block in `SWEEP_STEPS` steps of `SWEEP_STEP_MS`, once
/// every `SWEEP_EVERY_MS` (no redraws between).
const SWEEP_EVERY_MS: u64 = 2_400;
const SWEEP_STEPS: u64 = 10;
const SWEEP_STEP_MS: u64 = 70;
/// Clear air between the status tag and the hair right under it (logical px).
const TAG_GAP: f32 = 13.0;
/// The width of hair the tag clears at least (logical px).
const TAG_HAIR_W: f32 = 220.0;
const MIN_WIDTH: f32 = 500.0;
/// Everything that touches a perch edge keeps this far from the window's corners (logical px).
const EDGE_MARGIN: f32 = 60.0;
/// Where a perch sits by default, as a fraction of the window's width.
const PERCH_AT: f32 = 0.75;
/// Feet stay this far above the monitor's bottom edge (device px).
const GROUND_ROOM: i32 = 6;
/// The most a perch slides sideways to stay on an exposed stretch (logical px).
const LAND_SLIDE: f32 = 16.0;

/// x intervals, root px.
type Ranges = Vec<(i32, i32)>;

/// The point of `ranges` (inclusive) nearest `x`.
fn nearest_in(ranges: &[(i32, i32)], x: i32) -> Option<i32> {
    ranges.iter().map(|&(a, b)| x.clamp(a, b)).min_by_key(|&v| (v - x).abs())
}

impl Layout {
    pub fn new(pack: &Pack, sf: f32, body_height: f32) -> Layout {
        let geo = Geometry::new(pack, body_height * sf);
        let d = |l: f32| (l * sf).round() as i32;
        let win_w = (geo.width as i32).max(d(MIN_WIDTH));
        let avatar_x = (win_w - geo.width as i32) / 2;
        // Room above the highest frame for the bubble and its tail.
        let min_top = pack
            .frames
            .iter()
            .filter(|f| !pack.fx_frame(f))
            .map(|f| geo.to_device(0, f.bounds.y + pack.offset(f).1).1)
            .fold(f32::MAX, f32::min);
        let avatar_y = d(TOP_MARGIN + PANEL_MAX_H + TAIL_H + TIP_GAP) - min_top.round() as i32;
        let c = pack.catalog.canonical_anchor;
        let (gx, gy) = geo.to_device(c.x, c.y);
        let seat_y = pack.behaviour.perch.as_ref().and_then(|p| pack.index.get(&p.base)).map(|&i| {
            let f = &pack.frames[i];
            let (dx, dy) = pack.offset(f);
            avatar_y + geo.to_device(f.anchor.x + dx, f.anchor.y + dy).1.round() as i32
        });
        // Standing frames only (seat-anchored ones hang over an edge, not the floor).
        let foot_pad = pack
            .frames
            .iter()
            .filter(|f| f.anchor.name == "ground")
            .map(|f| {
                let (_, dy) = pack.offset(f);
                (geo.to_device(0, f.bounds.y + f.bounds.height + dy).1 - gy).ceil() as i32
            })
            .max()
            .unwrap_or(0)
            .max(0);
        Layout {
            sf,
            geo,
            foot_pad,
            win_w,
            // Room under the feet for the ragdoll's stretch (the shape hides it otherwise).
            win_h: avatar_y + geo.height as i32 + d(ragview::DRAG_PAD_B),
            avatar_x,
            avatar_y,
            ground_x: avatar_x + gx.round() as i32,
            ground_y: avatar_y + gy.round() as i32,
            seat_y,
        }
    }

    fn lp(&self, d: i32) -> Pixels {
        px(d as f32 / self.sf)
    }
}

/// An image's offset and size inside the avatar rect (device px).
type ImageBox = ((i32, i32), (i32, i32));

#[derive(Clone, Debug)]
struct Wrapped {
    /// Char ranges of the wrapped lines (a line keeps its trailing space).
    lines: Vec<(usize, usize)>,
    /// Per line: a paragraph that is one command (its chip). Never read off a line alone: a
    /// paragraph opening with a long code span wraps into a line that looks like one.
    chips: Vec<bool>,
    /// Widest line, logical px.
    width: f32,
    /// Each line's width, logical px (a chip's: its chip's).
    widths: Vec<f32>,
    /// The width it was wrapped to (the bubble's text box): wrapped again when that changes.
    at: f32,
}

struct Bubble {
    text: Vec<char>,
    shown: usize,
    per_tick: usize,
    next_char: Option<Instant>,
    hide_at: Option<Instant>,
    wrap: Option<Wrapped>,
    /// The first line shown (the wheel scrolls it); None: from the top.
    page: Option<usize>,
    /// The reply as written (markdown), for the reader.
    raw: String,
    collapsed: bool,
    /// A session reply: it collapses to the chip instead of vanishing, and the mood is the
    /// session's business.
    stream: bool,
    /// The turn still runs: more text may come.
    more: bool,
    /// Its size as laid out: as wide and tall as what it says; streaming, it grows in steps and
    /// never shrinks until the turn ends (`bubblefit`).
    fit: bubblefit::Grow,
    /// Its command chips that have shown since it was last `away` (where each starts in `text`):
    /// one waits for the box to hold it whole until it first shows, then never hides
    /// (`Bubble::page_shows`).
    chips_seen: Vec<usize>,
    /// This reply's number: a new one in an open bubble pulses, streaming text doesn't.
    serial: u64,
    /// The session turn it shows (0: her own words, `say`).
    turn: u64,
    /// Rows that fit between her head and the top of her work area (`LINES_PER_PAGE` with room).
    cap: usize,
}

/// How long a typed-out bubble stays open.
fn hold_for(chars: usize) -> Duration {
    Duration::from_millis((3_000 + 45 * chars.min(240) as u64).min(12_000))
}

/// Laid-out bubble buttons (for test clicks via `state`).
type Buttons = Rc<RefCell<Vec<(&'static str, Bounds<Pixels>)>>>;

/// The attached Synaps session.
pub struct SessionLink {
    pub client: Client,
    pub link: Link,
    /// The body as last applied.
    shown: Option<Body>,
    /// Shutting down: Detach + Bye are on their way.
    closing: bool,
    /// How to make the client again (after its thread stopped or a long outage).
    options: ClientOptions,
    /// Where her session id is remembered (profile or socket).
    key: String,
    /// Bumped per client: a stopped pump of an old client is not news.
    generation: u64,
    respawn_at: Option<Instant>,
}

/// Re-create the client when it has been offline this long (its own reconnects gave up,
/// or the tunnel is still coming back). `SA_RESPAWN_AFTER=<secs>` for tests.
fn respawn_after() -> Duration {
    std::env::var("SA_RESPAWN_AFTER").ok().and_then(|v| v.parse().ok()).map_or(Duration::from_secs(90), Duration::from_secs_f64)
}
/// After the client's thread stopped by itself, start a new one this soon.
const RESPAWN_SOON: Duration = Duration::from_secs(5);
/// Her quit's bound: her bye, the daemon told (800 ms at most), her state saved, GPUI's teardown;
/// still here after this, she ends at once (`platform::quit_watchdog`).
const QUIT_WITHIN: Duration = Duration::from_secs(2);

/// The text field in the bubble.
struct InputBox {
    text: String,
    /// The window that had the keyboard (`_NET_ACTIVE_WINDOW`): it gets it back.
    prev: Option<u32>,
    /// Escape pressed once while a turn runs: a second one within a second aborts.
    esc_at: Option<Instant>,
    /// Answering this secret prompt (masked) instead of sending a message.
    secret: Option<u64>,
    /// Its width as laid out: in steps, no flip at a step's edge (`bubblefit::Field`).
    size: bubblefit::Field,
}

struct PromptUi {
    view: PromptView,
    shown_at: Instant,
    /// Its buttons take clicks from here (`PROMPT_ARM` after it shows, or after they change).
    arm_at: Instant,
    /// Cut to fit once: stays so until answered (its one-click ALLOW must not come back under
    /// his cursor as she moves).
    cut: bool,
    /// Its go button as last drawn.
    go: Option<Go>,
    /// Escape or the chevron: hidden behind the chip, still pending.
    dismissed: bool,
    /// From the dev `prompt` command: answers go nowhere.
    fake: bool,
}

/// Buttons of a prompt ignore clicks this long after it shows, or after they change (a click
/// meant for something else must not answer it).
const PROMPT_ARM: Duration = Duration::from_millis(400);

/// A prompt's go button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Go {
    /// A secret: type it.
    Answer,
    /// Risky, or cut to fit: the Line, whole.
    Review,
    Allow,
}

impl PromptUi {
    fn new(view: PromptView, now: Instant, fake: bool) -> Self {
        PromptUi { view, shown_at: now, arm_at: now + PROMPT_ARM, cut: false, go: None, dismissed: false, fake }
    }

    /// Shown again (from behind the chip, or after she was carried): its buttons arm again.
    fn reshow(&mut self, now: Instant) {
        self.dismissed = false;
        self.shown_at = now;
        self.arm_at = now + PROMPT_ARM;
    }

    /// Put down while she is carried: whether it showed (it shows again where she lands).
    fn carry(&mut self) -> bool {
        !std::mem::replace(&mut self.dismissed, true)
    }

    /// She landed: shown again if it showed when he picked her up, its buttons armed again (the
    /// click that dropped her, or the next one, must not answer it).
    fn land(&mut self, showed: bool, now: Instant) {
        if showed {
            self.reshow(now);
        }
    }

    /// The session's news for the same prompt: new words re-arm its buttons (a click meant for
    /// the old ones must not answer these).
    fn update(&mut self, view: &PromptView, now: Instant) {
        if self.view != *view {
            self.view = view.clone();
            self.arm_at = self.arm_at.max(now + PROMPT_ARM);
        }
    }

    /// Its go button this frame, `cut` it is cut to fit now. Once cut it stays cut; a change of
    /// button re-arms them all.
    fn go(&mut self, cut: bool, now: Instant) -> Go {
        self.cut |= cut;
        let go = if self.view.secret {
            Go::Answer
        } else if self.cut || crate::line::risky(&self.view) {
            Go::Review
        } else {
            Go::Allow
        };
        if self.go.is_some_and(|g| g != go) {
            self.arm_at = self.arm_at.max(now + PROMPT_ARM);
        }
        self.go = Some(go);
        go
    }

    fn armed(&self, now: Instant) -> bool {
        now >= self.arm_at
    }

    /// A click on ALLOW now answers yes.
    fn allows(&self, now: Instant) -> bool {
        self.go == Some(Go::Allow) && self.armed(now)
    }
}
/// Escape twice within this, while a turn runs, aborts it. One Escape closes the field
/// when it runs out.
const ESC_AGAIN: Duration = Duration::from_millis(1_000);
const INPUT_MAX: usize = 4_000;

impl Bubble {
    /// More lines than the bubble holds (here: under the top of her work area), or code: the
    /// opening lines plus READ.
    fn long(&self) -> bool {
        self.wrap.as_ref().is_some_and(|w| w.lines.len() > self.cap.clamp(1, LINES_PER_PAGE)) || self.raw.contains("```") || self.raw.contains("~~~")
    }

    /// Lines the bubble shows at once.
    fn rows(&self) -> usize {
        let total = self.wrap.as_ref().map_or(1, |w| w.lines.len().max(1));
        if self.long() { OPENING_LINES.min(total).min(self.cap.max(1)) } else { total.min(LINES_PER_PAGE) }
    }

    /// How far its words may type out now, toward `upto`: not into a line of the page the box as
    /// drawn doesn't hold while it grows to hold it (`Grow::waits`, bounded): it waits for the box
    /// to grow around it, never cut by it; a chip too, shown or not (its face grows as it types).
    /// Its wrap stale (new text, wrapped on the next frame): no further than shown meanwhile (not
    /// drawn as a reply, it isn't wrapped: on).
    fn typed_to(&self, upto: usize, now: Instant) -> usize {
        let Some(w) = self.wrap.as_ref().filter(|w| w.lines.last().is_some_and(|&(_, e)| e >= self.text.len())) else {
            return if !self.collapsed && self.fit.drawing(now) { self.shown.min(upto) } else { upto };
        };
        let (top, _) = self.pages();
        let (rows, long) = (self.rows(), self.long());
        for (i, &(start, _)) in w.lines.iter().enumerate().skip(top) {
            let row = i - top;
            if start >= upto || (long && row >= rows) {
                break;
            }
            if self.fit.waits(self.room_need(i, w.widths.get(i).copied().unwrap_or(0.0), false), row, now) {
                return start.max(self.shown).min(upto);
            }
        }
        upto
    }

    /// What of each line of its page shows now (logical px): a line typed out whole, its width as
    /// wrapped; the one still typing, what of it is typed (`body_w`: the body's face); a chip,
    /// its chip's.
    fn page_widths(&self, body_w: &dyn Fn(&str) -> f32) -> Vec<f32> {
        let Some(w) = &self.wrap else { return Vec::new() };
        let (top, _) = self.pages();
        w.lines
            .iter()
            .enumerate()
            .skip(top)
            .take(self.rows())
            .take_while(|&(_, &(s, _))| s < self.shown)
            .map(|(i, &(s, e))| {
                let whole = w.widths.get(i).copied().unwrap_or(0.0);
                if e <= self.shown || w.chips.get(i) == Some(&true) {
                    whole
                } else {
                    let end = self.shown.min(self.text.len());
                    body_w(self.text[s.min(end)..end].iter().collect::<String>().trim_end())
                }
            })
            .collect()
    }

    /// What line `i` of its wrap, `lw` px of it showing, needs the box to grow to (`line_need`):
    /// its last, a chip the collapse key sits beside once the turn ends, that key's room too,
    /// while the turn runs as well (the box doesn't grow as the key joins it).
    fn need(&self, i: usize, lw: f32) -> f32 {
        let by_key = !self.long() && self.ends_on_chip() && self.wrap.as_ref().is_some_and(|w| i + 1 == w.lines.len());
        line_need(lw, by_key)
    }

    /// What line `i`, `lw` px of it showing, needs of the box as drawn to show (`line_room`): a
    /// chip the room it is drawn whole in (`chip_text` cuts it to the box as drawn), beside the
    /// collapse key if it ends the reply (that key's room is kept for it while it streams:
    /// `reply_size`). `showing`: to show (`page_shows`), not to type (`typed_to`): a chip that has
    /// shown never waits to show again (`chips_seen`), so it never hides.
    fn room_need(&self, i: usize, lw: f32, showing: bool) -> f32 {
        let Some(w) = self.wrap.as_ref().filter(|w| w.chips.get(i) == Some(&true)) else { return line_room(lw) };
        if showing && w.lines.get(i).is_some_and(|l| self.chips_seen.contains(&l.0)) {
            return 0.0;
        }
        let by_key = !self.long() && self.ends_on_chip() && i + 1 == w.lines.len();
        if by_key { line_need(lw, true) } else { line_room(lw) }
    }

    /// What the words it shows need (`widths`: `page_widths`), (width, rows): the box never keeps
    /// them waiting for a step (`bubblefit::Ask::hold`).
    fn hold(&self, widths: &[f32]) -> (f32, usize) {
        let (top, _) = self.pages();
        match widths.iter().enumerate().map(|(k, &lw)| self.need(top + k, lw)).reduce(f32::max) {
            Some(w) => (w, widths.len()),
            None => (0.0, 0),
        }
    }

    /// Which lines of its page show in the box as drawn (`Grow::draw`; `widths`: what of each
    /// shows, `page_widths`): one it doesn't hold waits while the box grows to hold it
    /// (`Grow::waits`, the same need its words wait on as they type), and every line under it
    /// with it: never cut, no gap. One the box will never hold (wider than the most, as shaped)
    /// shows once the box is as wide as it gets. A chip waits as a line does until it first
    /// shows (a caption's, her own words': never cut in the middle as the box grows), then never
    /// (`room_need`): it is kept in `chips_seen`.
    fn page_shows(&mut self, widths: &[f32], now: Instant) -> Vec<bool> {
        let (top, _) = self.pages();
        let mut gone = false;
        let shows: Vec<bool> = widths
            .iter()
            .enumerate()
            .map(|(k, &lw)| {
                gone = gone || self.fit.waits(self.room_need(top + k, lw, true), k, now);
                !gone
            })
            .collect();
        if let Some(w) = &self.wrap {
            // Shown, and in a row the box as drawn holds.
            for (k, _) in shows.iter().enumerate().take(self.fit.drawn_rows()).filter(|&(_, &s)| s) {
                if w.chips.get(top + k) == Some(&true)
                    && let Some(&(start, _)) = w.lines.get(top + k)
                    && !self.chips_seen.contains(&start)
                {
                    self.chips_seen.push(start);
                }
            }
        }
        shows
    }

    /// Not drawn as a reply this frame (the stub, a prompt or the text field has the panel, or it
    /// is closed): drawn again, its words wait afresh for the box (`bubblefit::Grow::away`), its
    /// chips too, as they did before they first showed.
    fn away(&mut self) {
        self.fit.away();
        self.chips_seen.clear();
    }

    /// Its text from now on: the chips that showed (`chips_seen`, where each starts) are kept
    /// only where it is unchanged (Shady, #144: a rewrite left stale offsets). `same`: how much
    /// of it is.
    fn retext(&mut self, text: Vec<char>) -> usize {
        let same = self.text.iter().zip(&text).take_while(|(a, c)| a == c).count();
        self.chips_seen.retain(|&s| s < same);
        self.text = text;
        same
    }

    /// A spoken reply's caption so far (`voiceview`): all of it at once, the turn still on.
    fn caption(&mut self, text: &str) {
        self.retext(text.chars().collect());
        self.shown = self.text.len();
        self.wrap = None;
        self.page = None;
        self.more = true;
        self.collapsed = false;
        self.hide_at = None;
        self.next_char = None;
    }

    /// The spoken turn over: its reply whole (as said, if it came), held for reading.
    fn caption_done(&mut self, reply: &str, now: Instant) {
        if !reply.is_empty() {
            self.retext(reply.chars().collect());
            self.shown = self.text.len();
            self.wrap = None;
            self.page = None;
        }
        self.more = false;
        self.reveal_all_if_long();
        if !self.collapsed {
            self.hide_at = Some(now + hold_for(self.text.len()));
        }
    }

    /// (first line shown, line count). Before wrapping: (0, 1).
    fn pages(&self) -> (usize, usize) {
        let Some(w) = &self.wrap else { return (0, 1) };
        let total = w.lines.len().max(1);
        (self.page.unwrap_or(0).min(total.saturating_sub(self.rows())), total)
    }

    /// Lines in the reader: the raw reply's.
    fn read_lines(&self) -> usize {
        self.raw.lines().count().max(self.wrap.as_ref().map_or(1, |w| w.lines.len()))
    }

    /// The revealed text in view, one string per line.
    fn page_lines(&self) -> Vec<String> {
        let Some(w) = &self.wrap else { return Vec::new() };
        let (top, _) = self.pages();
        w.lines
            .iter()
            .skip(top)
            .take(self.rows())
            .take_while(|&&(s, _)| s < self.shown)
            .map(|&(s, e)| self.text[s..e.min(self.shown)].iter().collect::<String>().trim_end().to_string())
            .collect()
    }

    /// Which of `page_lines` are command chips (as wrapped: a paragraph that is one command).
    fn page_chips(&self) -> Vec<bool> {
        let Some(w) = &self.wrap else { return Vec::new() };
        let (top, _) = self.pages();
        let n = self.page_lines().len();
        (top..top + n).map(|i| w.chips.get(i).copied().unwrap_or(false)).collect()
    }

    /// Which of `page_lines` are chips that copy: typed out to their end, the turn over. Before
    /// that a chip is what has come so far (`rm -rf ~/build` before `/tmp` streams in).
    fn page_chips_whole(&self) -> Vec<bool> {
        let Some(w) = &self.wrap else { return Vec::new() };
        let (top, _) = self.pages();
        let chips = self.page_chips();
        chips.iter().enumerate().map(|(k, &c)| c && !self.more && w.lines.get(top + k).is_some_and(|&(_, e)| self.shown >= e)).collect()
    }

    /// The page's lines, its last one ending "…" when the text goes on past the page (r21: it
    /// was cut mid-sentence with no sign).
    fn page_lines_marked(&self) -> Vec<String> {
        let mut lines = self.page_lines();
        let (top, total) = self.pages();
        // A command chip there stays whole (its "…" would be copied as part of it); READ or
        // the pager says there is more.
        if top + self.rows() < total
            && self.shown >= self.text.len()
            && self.page_chips().last() != Some(&true)
            && let Some(last) = lines.last_mut()
        {
            *last = goes_on(last);
        }
        lines
    }

    /// Its last line is one command (its chip) and no code: with nothing else for the footer,
    /// the collapse key sits on the chip's row.
    fn ends_on_chip(&self) -> bool {
        !self.raw.contains("```") && !self.raw.contains("~~~") && self.wrap.as_ref().is_some_and(|w| w.chips.last() == Some(&true))
    }

    /// He put it away (the chevron). Whole and finished: read, the turn to mark heard (no strip
    /// when the next reply replaces it). Still streaming or typing: not yet, its end leaves
    /// the strip (`ended_unseen`).
    fn put_away(&mut self) -> Option<u64> {
        self.collapsed = true;
        self.hide_at = None;
        (self.stream && self.turn > 0 && !self.more && self.shown >= self.text.len()).then_some(self.turn)
    }

    /// A session reply still out in it (or put down only while she is carried): the strip it
    /// leaves if the bubble goes now, replaced or dropped (#68). Behind the chip, it had its turn.
    fn open_reply(&self, carried_open: bool) -> Option<(u64, Vec<char>)> {
        (self.stream && (!self.collapsed || carried_open) && !self.text.is_empty()).then(|| (self.turn, self.text.clone()))
    }

    /// Type out short text only; anything longer appears at once.
    fn reveal_all_if_long(&mut self) {
        if self.text.len() >= TYPE_MAX_CHARS {
            self.shown = self.text.len();
        }
    }
}

/// Where her menu's top left goes (window-local logical px, `x` and `y` its allowed ranges: her
/// work area less its size), in one placement: under the click, moved as far as it must to fit;
/// 12 px under her tag (`tag`: x0, y0, x1, y1) where it would run into it and there is room;
/// then off her face (`face`) if that put it over it: beside the face (the click's side first),
/// else under it, else above it, the first of those clear of the tag too (else the first); over
/// it only when none fits.
fn menu_at(click: (f32, f32), (w, h): (f32, f32), (min_x, max_x): (f32, f32), (min_y, max_y): (f32, f32), face: Option<(f32, f32, f32, f32)>, tag: Option<(f32, f32, f32, f32)>) -> (f32, f32) {
    let x = click.0.min(max_x).max(min_x);
    // Taller than its room: its bottom (Quit) stays in view.
    let y = click.1.max(min_y).min(max_y);
    let on_tag = |x: f32, y: f32| menu_hits_tag((x, y), (w, h), tag);
    let y = match tag {
        Some(t) if on_tag(x, y) && t.3 + MENU_TAG_GAP <= max_y => t.3 + MENU_TAG_GAP,
        _ => y,
    };
    let Some(f) = face else { return (x, y) };
    let (f0, f1, f2, f3) = f;
    let over = |x: f32, y: f32| x < f2 + MENU_FACE_GAP && x + w > f0 - MENU_FACE_GAP && y < f3 + MENU_FACE_GAP && y + h > f1 - MENU_FACE_GAP;
    if !over(x, y) {
        return (x, y);
    }
    menu_off_face((x, y), (w, h), (min_x, max_x), (min_y, max_y), f, tag, click.0 >= (f0 + f2) / 2.0).unwrap_or((x, y))
}

/// The menu keeps this far off her face.
const MENU_FACE_GAP: f32 = 8.0;

/// Off her face (`f`), for a menu at `p` over it: beside it (`right_first`: its right side
/// first), else under it, else above it, inside `x`/`y`; the first of those clear of her tag
/// too, else the first. None: nowhere off it fits.
fn menu_off_face(p: (f32, f32), (w, h): (f32, f32), (min_x, max_x): (f32, f32), (min_y, max_y): (f32, f32), (f0, f1, f2, f3): (f32, f32, f32, f32), tag: Option<(f32, f32, f32, f32)>, right_first: bool) -> Option<(f32, f32)> {
    let (right, left) = (f2 + MENU_FACE_GAP, f0 - MENU_FACE_GAP - w);
    let sides = if right_first { [right, left] } else { [left, right] };
    let mut ways: Vec<(f32, f32)> = sides.into_iter().filter(|&sx| sx >= min_x && sx <= max_x).map(|sx| (sx, p.1)).collect();
    if f3 + MENU_FACE_GAP <= max_y {
        ways.push((p.0, f3 + MENU_FACE_GAP));
    }
    if f1 - MENU_FACE_GAP - h >= min_y {
        ways.push((p.0, f1 - MENU_FACE_GAP - h));
    }
    ways.iter().copied().find(|&q| !menu_hits_tag(q, (w, h), tag)).or_else(|| ways.first().copied())
}

/// Her open menu's place, decided once per opening (keyed by its click): whether it goes
/// without its picture to keep clear of her tag (her tag bobs a pixel: decided every frame,
/// the rows jumped under him at the threshold), and where (x, y; moved once off her face):
/// its side never changes while it is open, whatever her pose does.
#[derive(Clone, Copy, Debug)]
struct MenuPlace {
    at: Point<Pixels>,
    squeezed: bool,
    pos: Option<(f32, f32, bool)>,
}

/// The menu keeps this far under her tag.
const MENU_TAG_GAP: f32 = 12.0;

/// A menu at `(x, y)`, `w`×`h`, runs into her tag (or the gap under it).
fn menu_hits_tag((x, y): (f32, f32), (w, h): (f32, f32), tag: Option<(f32, f32, f32, f32)>) -> bool {
    tag.is_some_and(|(t0, t1, t2, t3)| x < t2 && x + w > t0 && y < t3 + MENU_TAG_GAP && y + h > t1)
}

/// A menu `h` tall (with its picture) clicked open at `click` would run into her tag with no
/// room under it (her feet on the screen's bottom): it goes without its picture, and so lower.
fn menu_tag_squeezed(click: (f32, f32), (w, h): (f32, f32), (min_x, max_x): (f32, f32), (min_y, max_y): (f32, f32), tag: Option<(f32, f32, f32, f32)>) -> bool {
    let at = (click.0.min(max_x).max(min_x), click.1.max(min_y).min(max_y));
    tag.is_some_and(|t| t.3 + MENU_TAG_GAP > max_y) && menu_hits_tag(at, (w, h), tag)
}

/// Where a menu `h` tall may put its top left (window-local logical px): inside her window's
/// part on her monitor (`span`; `win_h` tall) and her work area (`area`: x, y, w, h), 4 px in.
/// Also the height it has there.
fn menu_ranges(span: (f32, f32), win_h: f32, area: Option<(f32, f32, f32, f32)>, h: f32) -> ((f32, f32), (f32, f32), f32) {
    let (mut x0, mut y0, mut x1, mut y1) = (span.0, 0.0f32, span.1, win_h);
    if let Some((ax, ay, aw, ah)) = area {
        x0 = x0.max(ax);
        y0 = y0.max(ay);
        x1 = x1.min(ax + aw);
        y1 = y1.min(ay + ah);
    }
    ((x0 + 4.0, x1 - MENU_W - 4.0), (y0 + 4.0, y1 - h - 4.0), y1 - y0 - 8.0)
}

/// Whether the menu's picture fits in `room`, from its last measured height (`sig`'s low bit:
/// it had the picture). Not measured yet: it does.
fn menu_header_fits(sig: u32, h: f32, room: f32) -> bool {
    let with = if sig & 1 == 1 || h <= 0.0 { h } else { h + MENU_HEADER_H };
    with <= room
}

/// The menu's top left inside its ranges (`menu_at`'s). Where it can't fit: its left and its
/// bottom (Quit) stay in view.
fn menu_inside((x, y): (f32, f32), (min_x, max_x): (f32, f32), (min_y, max_y): (f32, f32)) -> (f32, f32) {
    (x.min(max_x).max(min_x), y.max(min_y).min(max_y))
}

/// An open menu at `at` that her face (after a pose change) is now under: off it by the same
/// placement as an opening's ([`menu_off_face`], clear of her tag too), across the face (its
/// far side) first; else None (it stays).
fn menu_reflow(at: (f32, f32), (w, h): (f32, f32), x: (f32, f32), y: (f32, f32), face: Option<(f32, f32, f32, f32)>, tag: Option<(f32, f32, f32, f32)>) -> Option<(f32, f32)> {
    let f = face?;
    let (f0, f1, f2, f3) = f;
    let over = at.0 < f2 && at.0 + w > f0 && at.1 < f3 && at.1 + h > f1;
    if !over {
        return None;
    }
    // The face in the menu's right half: across it is its right.
    menu_off_face(at, (w, h), x, y, f, tag, (f0 + f2) / 2.0 > at.0 + w / 2.0)
}

/// `text` in lines broken where `breaks` says (byte offsets in a paragraph; GPUI's wrapper at
/// `wrap_w`), the widest as `width` measures it. With `chip`: a paragraph that is one command
/// stays one line, its width its chip's (at most `wrap_w`: the chip fits itself, `chip_text`).
/// A paragraph is broken as it will be once more comes after it (`then_space`): GPUI counts a
/// word's trailing space against its line, so a last word that fits only without one moved
/// down as the next word came, and the box had grown for it for good (Shady, #144: 470 for a
/// stream that fit 437). Its lines never reflow as a stream grows.
fn wrap_lines(text: &[char], wrap_w: f32, chip: Option<&dyn Fn(&str) -> f32>, mut breaks: impl FnMut(&str) -> Vec<usize>, width: impl Fn(&str) -> f32) -> Wrapped {
    let s: String = text.iter().collect();
    let mut lines = Vec::new();
    let mut chips = Vec::new();
    let mut widths = Vec::new();
    let mut base = 0usize;
    for para in s.split('\n') {
        let n = para.chars().count();
        if let Some(cw) = chip
            && let Some(c) = crate::line::command(para)
        {
            lines.push((base, base + n));
            chips.push(true);
            widths.push(cw(c).min(wrap_w));
            base += n + 1;
            continue;
        }
        let mut start = 0usize;
        let found = match para.chars().last() {
            Some(c) if then_space(c) => breaks(&format!("{para} ")),
            _ => breaks(para),
        };
        for ix in found.into_iter().filter(|&ix| ix < para.len()).chain(std::iter::once(para.len())) {
            let t = para[start..ix].trim_end();
            lines.push((base + para[..start].chars().count(), base + para[..ix].chars().count()));
            chips.push(false);
            widths.push(if t.is_empty() { 0.0 } else { width(t) });
            start = ix;
        }
        base += n + 1;
    }
    let width = widths.iter().copied().fold(0.0, f32::max);
    Wrapped { lines, chips, width, widths, at: wrap_w }
}

/// What comes after `c` as more text streams in is a space (or a new line): its words are spaced.
/// Not after a space, nor in a script that breaks between its characters with none (CJK, kana,
/// fullwidth forms): there the next character comes straight after it.
fn then_space(c: char) -> bool {
    !c.is_whitespace() && !matches!(c, '\u{2E80}'..='\u{A4CF}' | '\u{F900}'..='\u{FAFF}' | '\u{FE30}'..='\u{FE4F}' | '\u{FF00}'..='\u{FFEF}' | '\u{20000}'..='\u{3FFFF}')
}

/// Her first words have waited `FIRST_WORDS_CREDS` for a look at her login (`deadline`: their
/// window's end, `FIRST_WORDS_WITHIN` after the first try's due time).
fn creds_waited(now: Instant, deadline: Instant) -> bool {
    deadline.saturating_duration_since(now) + FIRST_WORDS_CREDS <= FIRST_WORDS_WITHIN
}

/// A streaming reply's turn just ended (`was_more`, more no longer) behind the chip: he put it
/// away (or it went) before its end, which he hasn't seen.
fn ended_unseen(was_more: bool, b: &Bubble) -> bool {
    was_more && !b.more && b.stream && b.collapsed && !b.text.is_empty()
}

/// The text box (logical px) of a bubble in `span`: the widest it may be, less its padding.
fn text_box_for((l, r): (f32, f32)) -> f32 {
    (r - l - 2.0 * MARGIN).min(PANEL_MAX_W) - PAD_L - PAD_R - 2.0
}

/// A line's need over its own width: the bubble's padding, and a little air.
const TEXT_PAD: f32 = PAD_L + PAD_R + 2.0;

/// What a line `lw` px wide needs the bubble to grow to: its padding and air (`TEXT_PAD`); on the
/// collapse key's row (`by_key`: a chip, no footer), that key and its air too (`chip_last_room`).
/// The box grows to it (`Bubble::hold`, `bubble_w`); its words type and its lines show by
/// `line_room`, the air short of it.
fn line_need(lw: f32, by_key: bool) -> f32 {
    if by_key { lw + PAD_L + (PAD_R - 4.0) + bubblefit::CHEVRON_W + bubblefit::FOOT_AIR } else { lw + TEXT_PAD }
}

/// What a line `lw` px wide needs of the box as drawn to show whole: the room its words are drawn
/// in (the body: `PAD_L` in, `PAD_R` from the right edge, its overflow clipped).
fn line_room(lw: f32) -> f32 {
    lw + PAD_L + PAD_R
}

/// The abort key's words.
const ABORT: &str = "✕ ABORT";

/// Laid-out width of `tracked(s, spacing)` in `family` at `size`/`weight` (logical px).
fn tracked_w(family: &SharedString, s: &str, size: f32, weight: FontWeight, spacing: f32, window: &Window) -> f32 {
    if s.is_empty() {
        return 0.0;
    }
    // `tracked` lays out one box per glyph: no kerning, each box rounded up.
    let f = Font { weight, ..font(family.clone()) };
    s.chars()
        .map(|c| {
            let t = if c == ' ' { "\u{00A0}".to_string() } else { c.to_string() };
            let run = TextRun { len: t.len(), font: f.clone(), color: black(), background_color: None, underline: None, strikethrough: None };
            f32::from(window.text_system().layout_line(&t, px(size), &[run], None).width).ceil() + spacing
        })
        .sum()
}

/// Laid-out width of `s` in the bubble's body face (`family`, semibold, `BODY_FONT`): as
/// `wrap_text` measures its lines.
fn body_width(family: &SharedString, s: &str, window: &Window) -> f32 {
    if s.is_empty() {
        return 0.0;
    }
    let f = Font { weight: FontWeight::SEMIBOLD, ..font(family.clone()) };
    let run = TextRun { len: s.len(), font: f, color: black(), background_color: None, underline: None, strikethrough: None };
    f32::from(window.text_system().layout_line(s, px(BODY_FONT), &[run], None).width)
}

/// The bubble footer's words as measured, by (words, type, scale).
type FootMemo = RefCell<std::collections::HashMap<(String, FootType, u32), f32>>;

/// The width of a footer's words in their type (`FootType::face`, as `render` draws them), in
/// `family` at scale `sf`, rounded up to a whole px; measured once into `memo`.
fn foot_w(memo: &FootMemo, family: &SharedString, sf: f32, t: &str, k: FootType, window: &Window) -> f32 {
    let key = (t.to_string(), k, sf.to_bits());
    if let Some(&w) = memo.borrow().get(&key) {
        return w;
    }
    let (size, weight, track) = k.face();
    let w = tracked_w(family, t, size, weight, track, window).ceil();
    let mut memo = memo.borrow_mut();
    if memo.len() > 512 {
        memo.clear();
    }
    memo.insert(key, w);
    w
}
const _: () = assert!(bubblefit::READ_GLYPH_W == theme::GLYPH_W);

/// The bubble's width (logical px) for text whose widest line is `text_w`; its floor what its
/// header (`header`) and footer (`foot`) need, whole; at most `max_w`. (width, floor). Measured
/// widths rounded up to whole px: a box laid out a hair short of its words cuts them. The one
/// size decision: `render` and the tests lay out by it.
fn bubble_w(text_w: f32, header: f32, foot: &bubblefit::Foot, max_w: f32) -> (f32, f32) {
    let floor = header.ceil().max(foot.need().ceil()).min(max_w);
    (bubblefit::width(text_w.ceil() + TEXT_PAD, floor, max_w), floor)
}

/// What a bubble's header needs (logical px). A reply's (`label_gives_way`): its status at its
/// shortest step (`status_steps`: `fit_header` shortens it so before it cuts it; hands-free's
/// countdown, not its whole line), its label giving way. Else (a prompt's title, the field's
/// name, the reader's stub, all it shows): its status whole and its label whole, with air.
fn header_need(label: &HeaderLabel, status: &str, label_gives_way: bool, cw: &dyn Fn(char, bool) -> f32) -> f32 {
    let chrome = PAD_L + PAD_R + HEADER_GAPS;
    if label_gives_way {
        let least = status_steps(status).iter().map(|s| header_status_w(s, cw)).fold(f32::MAX, f32::min);
        chrome + least + bubblefit::SLACK
    } else {
        chrome + header_status_w(status, cw) + header_text_w(&label.whole(), false, cw) + 32.0
    }
}

/// What the footer's words are drawn in: a text key's, READ's, the field's note, the pager's count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum FootType {
    Key,
    Read,
    Note,
    Count,
}

impl FootType {
    /// (size, weight, letter spacing): `render` draws them in this, and measures them in it
    /// (the count measured bold: never narrower).
    fn face(self) -> (f32, FontWeight, f32) {
        match self {
            FootType::Key => (10.0, FontWeight::BOLD, 1.2),
            FootType::Read => (11.5, FontWeight::EXTRA_BOLD, 1.3),
            FootType::Note => (9.5, FontWeight::BOLD, 1.3),
            FootType::Count => (11.5, FontWeight::BOLD, 0.0),
        }
    }
}

/// READ's words (CLOSE READER's while the reader is open), with its line count or without.
fn read_label(b: &Bubble, open: bool, count: bool) -> String {
    let key = if open { "CLOSE READER" } else { "READ" };
    if count { format!("{key} · {} LINES", b.read_lines()) } else { key.to_string() }
}

/// A reply's footer, and what of it shows where she is.
#[derive(Clone, Debug, PartialEq)]
struct ReplyFoot {
    foot: bubblefit::Foot,
    /// The pager (‹ 2/3 ›): gone where its keys need its room (the wheel still pages).
    pager: bool,
    /// READ's line count: gone where even then they need more.
    read_count: bool,
}

/// A reply's footer as `render` lays it out (`tw`: the width of words in a part's type): ABORT
/// while the turn runs, READ when it is long, the collapse key; the pager at its left when it
/// pages. The reader open, the stub's: ABORT while the turn runs and CLOSE READER. Ending on a
/// chip, the chip and the collapse key on its row. In `max_w`, the pager goes first, then READ's
/// count. Laid out only as far as the first that fits.
fn reply_foot(b: &Bubble, stub: bool, busy: bool, chip_last: bool, max_w: f32, tw: &dyn Fn(&str, FootType) -> f32) -> ReplyFoot {
    use bubblefit::{CHEVRON_W, Foot, SPACER_W, pager, read_key, text_key};
    let edge = PAD_R - 4.0;
    if chip_last && !stub {
        return ReplyFoot { foot: chip_foot(b), pager: false, read_count: true };
    }
    let (_, total) = b.pages();
    let rows = b.rows().max(1);
    let n = total.div_ceil(rows);
    let lay = |count: bool, paged: bool| {
        let mut keys = Vec::new();
        if busy {
            keys.extend([text_key(tw(ABORT, FootType::Key)), SPACER_W]);
        }
        if b.long() {
            keys.push(read_key(count_w(&read_label(b, stub, count), FootType::Read, tw)));
            if !stub {
                keys.push(SPACER_W);
            }
        }
        if !stub {
            keys.push(CHEVRON_W);
        }
        let (inset, left) = if paged { (PAD_L - 4.0, pager(count_w(&format!("{n}/{n}"), FootType::Count, tw))) } else { (PAD_L, 0.0) };
        ReplyFoot { foot: Foot { inset, left, keys, edge }, pager: paged, read_count: count }
    };
    let paged = !stub && total > rows;
    let tries: &[(bool, bool)] = if paged { &[(true, true), (true, false), (false, false)] } else { &[(true, false), (false, false)] };
    tries.iter().map(|&(count, paged)| lay(count, paged)).find(|f| f.foot.need() <= max_w).unwrap_or_else(|| lay(false, false))
}

/// The footer of a reply ending on a chip: the chip, and the collapse key on its row.
fn chip_foot(b: &Bubble) -> bubblefit::Foot {
    let chip = b.wrap.as_ref().and_then(|w| w.widths.last().copied()).unwrap_or(0.0).ceil();
    bubblefit::Foot { inset: PAD_L, left: chip, keys: vec![bubblefit::CHEVRON_W], edge: PAD_R - 4.0 }
}

/// `t`'s width in `ty` with every digit as wide as its widest (`tw`: the width of words in a
/// type): a count (READ · N LINES, the pager's) resizes nothing until it gains a digit.
fn count_w(t: &str, ty: FootType, tw: &dyn Fn(&str, FootType) -> f32) -> f32 {
    if !t.contains(|c: char| c.is_ascii_digit()) {
        return tw(t, ty);
    }
    let wide = ('0'..='9').map(|d| (tw(&d.to_string(), ty), d)).fold((f32::MIN, '0'), |a, d| if d.0 > a.0 { d } else { a }).1;
    tw(&t.chars().map(|c| if c.is_ascii_digit() { wide } else { c }).collect::<String>(), ty)
}

/// A reply's size this frame: laid out at `w` × `rows`, its fit and floor, its footer, and whether
/// the collapse key sits on its last row (a chip's) with no footer.
#[derive(Clone, Debug, PartialEq)]
struct ReplySize {
    w: f32,
    rows: usize,
    fit_w: f32,
    floor: f32,
    foot: ReplyFoot,
    chip_last: bool,
}

/// A reply's size this frame, as `render` lays it out (and the tests, by the same code): `head`
/// its header's need now, `stub` the reader open, `busy` the turn running, `fixed` a shaped
/// window (no compositor), `max_w` the most it may take where she is, `tw` its footer's words'
/// widths, `body_w` its body's (what it shows never waits for a step). Its width hugs its widest
/// line, between its floor (its header, the widest it has needed in this reply, and every key its
/// footer holds, whole) and `max_w`; its rows hug its lines, up to a page; streaming, it grows in
/// steps (`bubblefit::Grow`). The stub: its floor, never narrower while it is open (`Grow::stub`).
#[allow(clippy::too_many_arguments)]
fn reply_size(b: &mut Bubble, head: f32, stub: bool, busy: bool, fixed: bool, max_w: f32, now: Instant, tw: &dyn Fn(&str, FootType) -> f32, body_w: &dyn Fn(&str) -> f32) -> ReplySize {
    let chip_last = !stub && !busy && !b.long() && b.ends_on_chip();
    let foot = reply_foot(b, stub, busy, chip_last, max_w, tw);
    if stub {
        let (_, floor) = bubble_w(0.0, head, &foot.foot, max_w);
        b.away();
        return ReplySize { w: b.fit.stub(floor, max_w), rows: 0, fit_w: floor, floor, foot, chip_last };
    }
    let head = b.fit.head(head);
    let (fit_w, floor) = bubble_w(b.wrap.as_ref().map_or(0.0, |w| w.width), head, &foot.foot, max_w);
    // Ending on a chip while the turn runs: the collapse key's room on its row is kept for it (its
    // footer at the turn's end), so the box doesn't grow as the key joins it.
    let fit_w = if !b.long() && b.ends_on_chip() { fit_w.max(chip_foot(b).need().ceil().min(max_w)) } else { fit_w };
    let hold = b.hold(&b.page_widths(body_w));
    let ask = bubblefit::Ask { fit: (fit_w, b.rows().max(1)), floor, hold, long: b.long(), more: b.stream && b.more, fixed, max_w };
    let (w, rows) = b.fit.next(ask, now);
    ReplySize { w, rows, fit_w, floor, foot, chip_last }
}

/// A reply's keys that come with its growing (READ, the pager: `foot`, `reply_size`'s) wait while
/// the box as drawn is short of them and growing to hold them (`Grow::waits`), as its lines do:
/// never drawn past it (the rest of its keys were in the box before it grew). The stub, the chip's
/// row: none.
fn keys_wait(b: &Bubble, foot: &ReplyFoot, chip_last: bool, now: Instant) -> bool {
    !chip_last && b.fit.waits(foot.foot.need(), 0, now)
}

/// A prompt's footer: DENY and its go key (ANSWER and DENY for a secret), the collapse key.
fn prompt_foot(secret: bool, go: Option<Go>, tw: &dyn Fn(&str, FootType) -> f32) -> bubblefit::Foot {
    use bubblefit::{CHEVRON_W, SPACER_W, text_key};
    let key = |t: &str| text_key(tw(t, FootType::Key));
    let go = match go {
        Some(Go::Review) => "REVIEW ▸",
        Some(Go::Answer) => "ANSWER",
        _ => "ALLOW",
    };
    let pair = if secret { [key("ANSWER"), key("DENY")] } else { [key("DENY"), key(go)] };
    bubblefit::Foot { inset: PAD_L, left: 0.0, keys: vec![pair[0], pair[1], SPACER_W, CHEVRON_W], edge: PAD_R - 4.0 }
}

/// The room a command chip on the last row has beside the collapse key there (`w` the bubble's):
/// what the footer's need leaves it, less nothing more (its floor holds `bubblefit::SLACK` over
/// that: a chip measured at the floor fits with that to spare, never by a rounding hair).
fn chip_last_room(w: f32) -> f32 {
    w - PAD_L - (PAD_R - 4.0) - bubblefit::CHEVRON_W - bubblefit::FOOT_AIR
}

/// Rows a bubble whose bottom is at `bottom` holds under `top` (window-local logical px), with
/// its footer or without: none fit (she is right under the bar), its opening lines, over her.
fn rows_room(bottom: f32, top: f32, footer: bool) -> usize {
    let chrome = PAD_T + HEADER_H + HEADER_GAP + PAD_B + if footer { FOOTER_GAP + FOOTER_H } else { 0.0 };
    match ((bottom - top - chrome) / LINE_H + 0.02).floor() {
        f if f >= 1.0 => (f as usize).min(LINES_PER_PAGE),
        _ => OPENING_LINES,
    }
}

/// The rows a reply gets under `top`: one that ends on a command chip and fits whole has no
/// footer (the collapse key is on the chip's row), so that row is its too. `busy`: the turn
/// runs (its abort key is in the footer).
fn reply_cap(b: &Bubble, bottom: f32, top: f32, busy: bool) -> usize {
    let with = rows_room(bottom, top, true);
    if busy || !b.ends_on_chip() {
        return with;
    }
    let without = rows_room(bottom, top, false);
    let n = b.wrap.as_ref().map_or(1, |w| w.lines.len().max(1));
    if n <= without { without } else { with }
}

/// The highest the bubble's top goes (window-local logical px) with her window's top at
/// `win_y` (device px): under the top of her work area (`area_y`, the bar), never above her
/// window.
fn top_under(area_y: Option<i32>, win_y: i32, sf: f32) -> f32 {
    TOP_MARGIN.max(area_y.map_or(f32::MIN, |y| (y - win_y) as f32 / sf + MARGIN))
}

/// `SA_LAYOUT_PROBE`: `state` carries the bubble's layout as drawn (tests, the r57 sweep).
fn layout_probe() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SA_LAYOUT_PROBE").is_some())
}

/// `s` whole if it `fits`, else as much of its start (two thirds) and end as fits around "…".
fn fit_middle(s: &str, fits: impl Fn(&str) -> bool) -> String {
    if fits(s) {
        return s.to_string();
    }
    let c: Vec<char> = s.chars().collect();
    let cut = |keep: usize| {
        let head = (keep * 2).div_ceil(3);
        let tail = keep - head;
        format!("{}…{}", c[..head].iter().collect::<String>(), c[c.len() - tail..].iter().collect::<String>())
    };
    // The most kept that fits (fits is monotonic in what is kept).
    let (mut lo, mut hi) = (0usize, c.len().saturating_sub(1));
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if fits(&cut(mid)) { lo = mid } else { hi = mid - 1 }
    }
    cut(lo)
}

/// `line` with "…" in place of its last word(s): at least three characters give way, so it is
/// never wider than the wrapped line it replaces.
fn goes_on(line: &str) -> String {
    let mut t = line.trim_end();
    let full = t.chars().count();
    while full - t.chars().count() < 3 {
        match t.trim_end().rfind(' ') {
            // A word goes, never the line's last (an indented one kept only its indent: "…").
            Some(i) if !t[..i].trim().is_empty() => t = t[..i].trim_end(),
            // One short word: the line is far from full, it keeps the word ("guess…", not "gue…").
            _ if full <= 8 => return format!("{}…", line.trim_end().trim_end_matches(['.', ',', ';', ':', '-', '—', '!', '?'])),
            _ => {
                let keep = full.saturating_sub(3);
                return format!("{}…", line.chars().take(keep).collect::<String>().trim_end());
            }
        }
    }
    format!("{}…", t.trim_end_matches([',', ';', ':', '-', '—', '.']))
}

const TYPE_TICK: Duration = Duration::from_millis(35);
const HEARTS_MS: u64 = 1_150;
/// The effect layer of the teleport bolt: one plain red line (LOCKED #1).
const BOLT_LAYER: usize = 0;
/// The bubble and tag come back this long after a loud teleport has reformed her.
const HUD_AFTER_TELEPORT: Duration = Duration::from_millis(200);
/// After a landing: her first sparkle, breath step and blink this soon.
const LIFE_SPARKLE: Duration = Duration::from_millis(150);
const LIFE_BREATH: Duration = Duration::from_millis(300);
const LIFE_BLINK_MS: u32 = 500;
/// A drawn floor leave from another stand drawing starts this many cells in (inside its tear).
const LEAVE_CUT_IN: usize = 2;
/// First effect layer of the hearts: a rim and a fill per heart.
const HEART_LAYER: usize = 6;
/// The contact shadow under a perch, stacked right below the avatar window.
const SHADOW_LAYER: usize = 14;
/// Over her while a drawn touchdown is its red silhouette (`sync_cover`).
const COVER_LAYER: usize = GLINT_LAYER + 2 * GLINTS_MAX + 3;
/// It comes this long after an arrival's last frame (the pose's present lands a frame later).
const SHADOW_AFTER_ARRIVAL: Duration = Duration::from_millis(50);
/// Music notes: an outline and a fill layer each, at most seven notes.
const NOTE_LAYER: usize = 15;
const NOTES_MAX: usize = 7;
/// Notes are drawn this much larger than Capri's canvas sizes (our figure is smaller).
const NOTE_SCALE: f32 = 1.15;
/// The farthest a pose step moves any row (nod, breath, sway), logical px. Posed frames
/// paint the art at this reach (and half of it) in 8 directions underneath the bands: the
/// bounding shape is set when a frame paints but its present lands up to a frame later, so
/// where a nod or sway step grows the shape, the strip shows the previous present (black
/// rim on the hair for one frame without this).
const POSE_REACH: f32 = 5.0;
/// Notes fade toward this tint (no alpha without a compositor).
const NOTE_TINT: u32 = 0x3a4656;
/// Note animation rate (shaped X windows without a compositor: no GPUI redraw).
const NOTE_TICK: Duration = Duration::from_millis(40);
/// Hair glints: a glow and a core layer each, at most four at once. Effect layers like the
/// hearts: without a compositor shaped X windows (a glint costs no GPUI redraw), else painted
/// in her window (`Os::fx_staged`).
const GLINT_LAYER: usize = NOTE_LAYER + 2 * NOTES_MAX;
const GLINTS_MAX: usize = 4;
/// A glint's smallest size, of its full size; its hot centre (a 3 px core, the arms' inner
/// half), and its pink edge (the arms' outer half).
const GLINT_MIN: f32 = 0.4;
const GLINT_HOT: u32 = 0xfff6fa;
const GLINT_EDGE: u32 = 0xff7ab8;
/// When a glint can't show (a glitch, a turn, a frame without hair), the next try.
const GLINT_RETRY_MS: u64 = 300;
/// A bob or sway step (1-2 px) alone waits this long for another redraw to ride on (a
/// blink, the other axis): at rest every pose step was a render of its own.
const POSE_SLACK: Duration = Duration::from_millis(250);
/// How long a glint step waits for a frame drawn anyway, where every redraw is a full present
/// (`Os::redraw_costly`). Idle draws a breath or blink step every ~260 ms, so a glint's 560 ms life
/// shows on two or three of those; alone (a still pose) it steps at this pace.
const GLINT_SLACK: Duration = Duration::from_millis(600);

/// Device px of the largest note sprite for this geometry.
pub fn note_px(geo: &Geometry) -> u32 {
    (120.0 * geo.scale * NOTE_SCALE).ceil().max(8.0) as u32
}

struct MusicOn {
    t0: Instant,
    /// Autonomy sessions end on their own; `music on` runs until `music off`.
    until: Option<Instant>,
    /// A player's tempo (MPRIS metadata), over the pack's.
    bpm: Option<f32>,
    /// Started by a playing media player (it stops with it).
    auto: bool,
    /// She dances until then (B2c: music with energy, on the floor); rolled once a session.
    dance_until: Option<Instant>,
    dance_rolled: bool,
}

impl MusicOn {
    /// A player went quiet: when this session comes off (`None`: it stays). Only a player's
    /// own music stops with it; `music on` by hand and timed sessions keep their own ends.
    fn quiet_stop(m: Option<&MusicOn>, now: Instant) -> Option<Instant> {
        m.is_some_and(|m| m.auto).then_some(now + MUSIC_GRACE)
    }

    /// The music the ragdoll took at a grab, back at the landing (`None`: it ended while she
    /// was carried). A timed session only within its end; a player's only while it still
    /// plays (or its grace runs: `stopping`); `music on` by hand always. Keeps `auto` and
    /// `bpm`: a player's music stays one (a later quiet stops it).
    fn after_carry(self, now: Instant, playing: bool, stopping: bool) -> Option<MusicOn> {
        if self.until.is_some_and(|u| u <= now) || (self.auto && !playing && !stopping) {
            return None;
        }
        Some(self)
    }

    /// A playing player's headphones go on now (the tick): none on yet, she is `ready` (loaded,
    /// idle, placed) and not carried. The landing brings back what the grab took; a rebuild
    /// mid-drag cut a glitch and rolled a dance under his hand.
    fn player_due(playing: bool, music: Option<&MusicOn>, ready: bool, carried: bool) -> bool {
        playing && music.is_none() && ready && !carried
    }

    /// The landing: the music the grab took back on (`after_carry`), and her stop after it.
    /// Nothing when a session mood began meanwhile (`!idle`: the tick puts a player's back on
    /// later). A player's that still plays takes its tempo now and drops a stop left from a
    /// quiet before it played again; hand and timed music drop it too (it was a player's
    /// stop). One in its grace keeps it, to come off on time.
    fn land(carried: Option<MusicOn>, now: Instant, player: crate::media::Playback, stop_at: Option<Instant>, idle: bool) -> (Option<MusicOn>, Option<Instant>) {
        let stopping = stop_at.is_some_and(|t| t > now);
        let Some(mut m) = carried.filter(|_| idle).and_then(|m| m.after_carry(now, player.playing, stopping)) else {
            return (None, stop_at);
        };
        if m.auto && player.playing {
            m.bpm = player.bpm.or(m.bpm);
        }
        let stop = if m.auto && !player.playing { stop_at } else { None };
        (Some(m), stop)
    }
}

/// After a player pauses or stops, the headphones stay this long (a track change, a seek).
const MUSIC_GRACE: Duration = Duration::from_secs(5);
const FRAME_FAST: Duration = Duration::from_millis(16);
/// The least jump that glides (logical px; less snaps).
const GLIDE_MIN: f32 = 24.0;
/// Moves closer together than this are a stream (a live drag): she snaps to each.
const GLIDE_STREAM: Duration = Duration::from_millis(150);
const FRAME_FX: Duration = Duration::from_millis(33);
/// Milliseconds since `t0` (0 before it).
fn now_ms(t0: Instant, now: Instant) -> f32 {
    now.saturating_duration_since(t0).as_secs_f32() * 1000.0
}

/// An idle weight shift (`@lean`): the upper body this far (px at 1x).
const LEAN_BEAT_PX: i32 = 14;
/// How often, at most, what keeps her still is looked at between beats.
const RESTLESS_LOOK: Duration = Duration::from_millis(250);

/// An idle beat's identity (`life::Beats`: never the same twice running, wherever it sits in
/// the list).
fn beat_key(steps: &[crate::pack::Step]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    format!("{steps:?}").hash(&mut h);
    h.finish()
}

/// Music's (`beat_key`'s place for it).
const MUSIC_BEAT: u64 = u64::MAX;

/// What the view sees that may keep her still (`Avatar::restless_quiet`).
struct StillSeen<'a> {
    /// `Avatar::brain_busy`'s names.
    busy: &'a [&'static str],
    /// The bubble up is her own unprompted words (not a session reply).
    own_words: bool,
    /// Sleepy, or the brain's nap.
    asleep: bool,
    /// Hands-free, listening or speaking.
    voice: bool,
    /// A reaction keeping up with the pointer.
    following: bool,
    /// The menu's HIDE or the fullscreen hide (parked is `busy`'s `hidden`).
    hidden: bool,
}

/// `life::Still` from what the view sees.
fn still_of(s: &StillSeen) -> crate::life::Still {
    let has = |n: &str| s.busy.contains(&n);
    let own_bubble = has("bubble") && s.own_words;
    crate::life::Still {
        asleep: s.asleep,
        held: s.busy.iter().any(|b| crate::brain::HOLDERS.contains(b) && !(*b == "bubble" && own_bubble)),
        session: has("session"),
        voice: s.voice,
        following: s.following,
        own_bubble,
        moving: s.busy.iter().any(|b| matches!(*b, "teleport" | "intro" | "music" | "reaction")),
        hidden: s.hidden || has("hidden"),
        nothing: false,
    }
}

/// `still_of` with her `busy` names as `keep` keeps them, DND counting as hidden when `dnd`
/// (`Avatar::still_now`: the restless idle keeps all and ignores DND; the held rotation drops
/// music, its state, and keeps still under DND).
fn still_kept(seen: StillSeen, busy: &[&'static str], keep: impl Fn(&str) -> bool, dnd: bool) -> crate::life::Still {
    let busy: Vec<&'static str> = busy.iter().copied().filter(|&b| keep(b)).collect();
    still_of(&StillSeen { busy: &busy, hidden: seen.hidden || dnd, ..seen })
}

/// Where her idle beats come from (`Avatar::activities`): none here; the hang fidgets; the perch's
/// activities; standing, the activities and the micro-fidgets in force (her band's, else the
/// pack's), then `life.poses`.
enum ActivityPlace<'a> {
    Nothing,
    Hang,
    Perch(&'a PerchSpec),
    Stand(&'a [Vec<crate::pack::Step>], &'a [Vec<crate::pack::Step>]),
}

/// An idle beat that changes her outline (a hop, a hand on her hip, arms crossed, her chin on
/// her hand, a point, a shrug), not just her face.
fn gesture(steps: &[crate::pack::Step]) -> bool {
    use crate::pack::Step;
    const BODY: [&str; 7] = ["hand_on_hip", "arms_crossed", "chin_rest", "idle-point", "idle-shrug", "point_", "shrug"];
    steps.iter().flat_map(Step::leaves).any(|s| match s {
        Step::Clip(id) => id == "@hop" || BODY.iter().any(|b| id.starts_with(b)),
        Step::Hold { frame, .. } => BODY.iter().any(|b| frame.starts_with(b)),
        Step::Repeat(_) => false,
    })
}

/// A bend toward the pointer eases in over this, and back upright over `BEND_OUT` (r43).
const BEND_IN: Duration = Duration::from_millis(600);
pub(super) const BEND_OUT: Duration = Duration::from_millis(900);
/// The hair above her brow trails a bend by this much (r44: 1-2 frames of a 10 fps look).
const HAIR_LAG: Duration = Duration::from_millis(140);
/// ONLINE at night: its red this far toward the panel.
const NIGHT_TAG_DIM: f32 = 0.45;
/// Into a drawn sleep whose cells are still decoding: the drawing before holds this long.
const SLEEP_DECODE_HOLD: Duration = Duration::from_millis(100);
/// A quiet arrival's sliver widens back into her over ~3 frames.
const SLIVER: Duration = Duration::from_millis(100);

struct Press {
    root: (i32, i32),
    origin: (i32, i32),
    head: bool,
    dragging: bool,
}

/// What may end her press other than its own release reaching `Avatar::mouse_up`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ender {
    /// A left release on a body host she isn't showing in (`Avatar::release_elsewhere`).
    ReleaseElsewhere,
    /// A left press on her (`Avatar::mouse_down`): the held one's release never reached her.
    Press,
    /// `drop` (`Avatar::apply`).
    Drop,
}

/// What an `Ender` does to her press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ends {
    /// No press of his held: it does what it does alone (a `drop` meets a scripted hold, if any,
    /// and is refused: `drop_reply`).
    Nothing,
    /// The press ends as a lost one does (`Avatar::press_lost`: a drag lets her go with its
    /// velocity), and the ender is spent on it.
    Press,
    /// The press ends so, then the ender goes on as it would alone.
    PressThen,
}

/// The rules for a press whose release may never reach her. A release on a host she left is
/// the press's own (it went down there). A new press ends a held drag and is spent on that: it
/// neither catches her nor counts as a tap (no click reaction, no talk field), with a rigid rag
/// too, whose let-go isn't a flight to catch. One that ends a tap (nothing of it shows) goes on
/// as a press. `drop` ends any.
fn press_ends(press: Option<&Press>, e: Ender) -> Ends {
    match (press, e) {
        (None, _) => Ends::Nothing,
        (Some(p), Ender::Press) if !p.dragging => Ends::PressThen,
        (Some(_), _) => Ends::Press,
    }
}

/// `drop`'s answer while she is held: a press of his let go, or a scripted hold refused.
fn drop_reply(e: Ends) -> &'static str {
    if e == Ends::Nothing { "error: held" } else { "ok released" }
}

#[cfg(test)]
mod press_end_tests {
    use super::{Ender, Ends, Press, drop_reply, press_ends};

    fn press(dragging: bool) -> Press {
        Press { root: (0, 0), origin: (0, 0), head: false, dragging }
    }

    /// A release on a body host she isn't showing in ends the press there: a drag is let go
    /// (not held on with the button up), a tap just ends. Before, no listener of hers was on
    /// that host, and the press stayed held.
    #[test]
    fn a_release_on_a_host_she_left_ends_the_press() {
        assert_eq!(press_ends(Some(&press(true)), Ender::ReleaseElsewhere), Ends::Press);
        assert_eq!(press_ends(Some(&press(false)), Ender::ReleaseElsewhere), Ends::Press);
        assert_eq!(press_ends(None, Ender::ReleaseElsewhere), Ends::Nothing, "no press: nothing to end");
    }

    /// A new press while one is held: the held one ends first. Ending a drag spends it (no catch,
    /// no tap: the talk field doesn't open for the click that let her go); ending a tap, it goes
    /// on. Before, a new press left the old one held.
    #[test]
    fn a_press_while_one_is_held_ends_the_held_one() {
        assert_eq!(press_ends(Some(&press(true)), Ender::Press), Ends::Press, "a held drag: let go, the click spent on it");
        assert_eq!(press_ends(Some(&press(false)), Ender::Press), Ends::PressThen, "a held tap: ended, the new press goes on");
        assert_eq!(press_ends(None, Ender::Press), Ends::Nothing, "a press alone is a press");
    }

    /// `drop` while she's held: a press of his is let go (`ok released`), a scripted hold is
    /// refused (`error: held`). Before, both were refused.
    #[test]
    fn drop_lets_go_of_his_press_not_of_a_script() {
        assert_eq!(drop_reply(press_ends(Some(&press(true)), Ender::Drop)), "ok released");
        assert_eq!(drop_reply(press_ends(Some(&press(false)), Ender::Drop)), "ok released");
        assert_eq!(drop_reply(press_ends(None, Ender::Drop)), "error: held", "held by a script, no press of his");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placement {
    Ground,
    /// Standing in the air (a float spot), not clamped to the floor.
    Float,
    /// A brain approach pose (hang, cling, peek): this frame, whatever the mood.
    Pose { frame: usize },
    /// On `win`'s top edge; `dx` = seat (or feet) x minus the window's left edge.
    Perch { win: u32, sit: bool, dx: i32 },
}

impl Placement {
    /// The same place for a loop's exit: the same window top (along it or not), the same pose.
    fn same_spot(self, o: Placement) -> bool {
        match (self, o) {
            (Placement::Perch { win, sit, .. }, Placement::Perch { win: w, sit: s, .. }) => win == w && sit == s,
            _ => self == o,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leg {
    Vanish,
    Bolt(Instant),
    Appear,
}

struct Teleport {
    /// Seeds the vanish glitch, the bolt and the landing glitch.
    seed: u64,
    leg: Leg,
    to: (i32, i32),
    place: Placement,
    bolt: Option<Bolt>,
    moved: bool,
    /// The brain's `glitch` arrival: vanish, then land there (no bolt).
    no_bolt: bool,
    /// A passive move: a shorter dissolve, a ~150 ms rebuild with little fringing, and the
    /// tag back with the body.
    quiet: bool,
    /// A drawn leave (`perchLeave` / `floorLeave`) plays until then; then the bolt.
    leave_until: Option<Instant>,
}

pub struct Avatar {
    pack: Arc<Pack>,
    pub layout: Layout,
    os: Rc<Os>,
    name: SharedString,
    font: SharedString,
    frames: Vec<Option<Frame>>,
    loaded: bool,
    anim: Animator,
    mood: Mood,
    mood_then: Option<(Instant, Mood)>,
    next_activity: Option<Instant>,
    /// `SA_FRAME_LOG`: the frame last logged (each change is a line).
    frame_logged: usize,
    /// Her energy's band changed: her idle layer follows at the next calm moment.
    band_relayer: bool,
    autonomy_started: bool,
    rng: Rng,
    bubble: Option<Bubble>,
    hearts: Option<(Instant, Point<Pixels>)>,
    /// The pack's heart sprite (`click.hearts`), decoded after the frames; None: drawn hearts.
    heart_sprite: Option<Rc<crate::frames::EffectMask>>,
    /// The HUD stays down until then (a beat after a teleport).
    hud_after: Option<Instant>,
    /// Woken: the stand-up plays until then, and no move starts before it ends.
    waking_until: Option<Instant>,
    /// The work-area top (root px) for the hearts burst that started at the key.
    hearts_area: (Option<Instant>, Option<i32>),
    /// The bubble panel and tag as last painted: a part of the HUD only goes into the X shape
    /// once it has been painted where it is (present lag: else stale pixels show for a frame).
    panel_last: Rc<Cell<Option<PanelGeom>>>,
    /// The tag's bounds last frame and for how many frames in a row they have been laid out.
    tag_last: Rc<Cell<(Option<Bounds<Pixels>>, u8)>>,
    /// Click reaction in progress: the status tag steps aside until then.
    reaction_until: Option<Instant>,
    menu: Option<(Point<Pixels>, Instant)>,
    press: Option<Press>,
    streak: (u32, Instant),
    /// Window position without the bob/hop offset.
    origin: (i32, i32),
    /// Where the window was put (origin + offset): the last move asked for (under picom one
    /// can wait a moment: `Os::shown_at` is where the window is).
    applied: (i32, i32),
    /// The next move of her window is a landing: out at once (`Os::move_now`).
    landing: bool,
    ticker: Ticker,
    _tick_loop: Task<()>,
    last_shape: Rc<RefCell<(Vec<ShapeRect>, Vec<ShapeRect>)>>,
    /// The bounding rects of the 2 paints before the last (dev `shape`: a present lands up to
    /// two frames after its paint).
    shape_hist: Rc<RefCell<[Vec<ShapeRect>; 2]>>,
    /// The drawing the last render painted (a change not laid underneath ahead lays it
    /// underneath once).
    drawn_last: Option<DrawnLast>,
    /// The cut of her frames (`anim`'s deadline) a render has already laid underneath ahead.
    precut: Option<Instant>,
    /// An idle beat (an activity) plays until then: a reaction to the pointer may cut it short.
    beat_until: Option<Instant>,
    /// Shown mirrored (ground and seat frames only: grip poses are side-specific).
    pub(super) flip: bool,
    /// A turn's squeeze in progress: (start, the flip it turns to). The art swaps halfway.
    turn: Option<(Instant, bool)>,
    /// Shape mode: the turn's painted frames so far (`facing::turn_band`).
    turn_frame: u32,
    /// Turns so far, the last one's reason, and when.
    turns: u32,
    turn_why: &'static str,
    pub(super) last_turn: Option<Instant>,
    /// Drag facing (hysteresis on the drag's own pointer velocity).
    pub(super) turner: crate::facing::Turner,
    pub(super) mirror_cfg: crate::settings::MirrorSettings,
    /// The art faces right unmirrored (the pack's `facing`).
    art_right: bool,
    /// Per frame: may mirror (anchored at the ground or a seat).
    flippable: Vec<bool>,
    t_start: Instant,
    /// SA_TIMING=1: when Enter sent the last turn, and whether its first reply text came in.
    timing: Option<Option<(Instant, bool)>>,
    first_frame: Rc<Cell<bool>>,
    focus: FocusHandle,
    focus_probe: Option<String>,
    /// `SA_LAYOUT_PROBE`: the bubble as last laid out (`state`'s `panel_layout`): its box, each
    /// line's width in the face it is drawn in, the room it had.
    panel_probe: Option<serde_json::Value>,
    /// The bubble header as GPUI last painted it (`SA_LAYOUT_PROBE`, `state`'s
    /// `panel_layout.header_px`): its words, the room, the widths it used next to the model's.
    header_px: Rc<RefCell<serde_json::Value>>,
    /// The bubble footer's words as measured (`foot_w`), by (words, type, scale): once, not
    /// every frame.
    foot_memo: FootMemo,
    warmed: bool,
    /// lachy's stills, decoded after the frames (`Stills`); her head-hover pointer is on.
    pub(super) stills: Option<Rc<Stills>>,
    pointer_on: bool,
    /// Horizontal device-px range of the window that is on the avatar's monitor.
    vis: (i32, i32),
    // Life and effects.
    bob_t0: Instant,
    hop: Option<Instant>,
    next_hop: Option<Instant>,
    /// A perch glide: since, the offset it started from, and the curve (`glide_offset`).
    glide: Option<(Instant, (i32, i32), crate::platform::MoveAnim)>,
    /// When the perch window last moved.
    perch_moved: Option<Instant>,
    /// Her body hosts (`Caps::host_per_output`): id, view, window. Empty: one window.
    hosts: Vec<crate::host::Host>,
    /// The monitors changed: hosts to open or close (`hosts_sync`).
    hosts_stale: bool,
    /// Effect hosts (`crate::host`): what reaches outside her window.
    fx_hosts: Vec<crate::host::FxHost>,
    glitch: Option<Glitch>,
    /// Frames drawn in the current glitch (keyed by its start): each gets a new pattern.
    glitch_step: Cell<(Option<Instant>, u64)>,
    /// The time the glitch's next step was laid at (underneath): that step is laid at it
    /// again when it's drawn, so it's exactly what was painted under the last frame.
    glitch_at: Cell<Option<Instant>>,
    next_glitch: Option<Instant>,
    /// A quiet teleport's arrival: a sliver widening back into her (from this time).
    sliver: Option<Instant>,
    squash: Option<Instant>,
    /// An idle beat's weight shift (`@lean` in an activity): from, how long, which way.
    lean_beat: Option<(Instant, Duration, i32)>,
    /// Her idle beats' rounds (`activity_pick`).
    beats: crate::life::Beats,
    /// When they come, the tangents, hyperfocus and boredom (`life::Restless`), and where a cued
    /// glance looks (a window that came forward; None: the pointer).
    restless: crate::life::Restless,
    glance_at: Option<(i32, i32)>,
    /// When what keeps her still was last looked at (`RESTLESS_LOOK`).
    restless_seen: Option<Instant>,
    /// Her upper body bent toward the pointer (r42, a linger or a wiggle): px at 1x at her neck
    /// from, to, since (eased over `BEND_IN` / `BEND_OUT`).
    bend: (f32, f32, Instant),
    glints: Vec<Glint>,
    next_glint: Option<Instant>,
    teleport: Option<Teleport>,
    /// Arrival sequences, the deep nap, the air kiss (arriveview).
    arrive: arriveview::ArriveState,
    /// The variant pools on screen and the strips' pixels (artview).
    art: artview::ArtState,
    intro: introview::IntroState,
    cutins: cutinview::CutInState,
    /// Body not drawn (between dematerialise and materialise).
    hidden: bool,
    quitting: bool,
    /// A guard tripped: quit with exit code 2.
    fatal: bool,
    /// The open panel's bottom edge (logical px). While it is open it never moves down,
    /// and a prompt or the text field doesn't move at all: buttons stay under the pointer
    /// when her pose changes.
    panel_bottom: Option<f32>,
    /// A prompt panel's height while that prompt is up (a re-wrap never shrinks it: the
    /// summon's panel dropped a line, 16 px, when her header changed at the settle).
    prompt_h: Option<(Instant, f32)>,
    /// Quit at the next tick (from where there is no `cx`).
    quit_requested: bool,
    placement: Placement,
    /// Where she was when the layer was last set: a loop ended anywhere else is cut, not
    /// played out (its exit is drawn for where she was).
    layer_place: Placement,
    /// Ground point to fall back to when a perch ends.
    home: (i32, i32),
    /// What touches a perch edge, x relative to the seat (sitting) / feet (standing).
    contact: [Option<(i32, i32)>; 2],
    /// Contact shadow: rects for the frame it was built from (and whether that frame was
    /// mirrored: a turn mirrors the shadow with her), and where it is shown.
    shadow: Option<((usize, bool), Vec<ShapeRect>)>,
    shadow_at: Option<(i32, i32)>,
    /// The red cover over a drawn touchdown's silhouette is up (`sync_cover`).
    cover_on: bool,
    /// Last laid-out width of the status tag (logical px), to place the next one.
    tag_w: Rc<Cell<f32>>,
    /// Her menu's height as last painted (logical px; 0: not yet): it opens upward when it
    /// wouldn't fit under the click.
    menu_h: Rc<Cell<(u32, f32)>>,
    /// The open menu's place, decided once per opening.
    menu_place: Option<MenuPlace>,
    /// `[hud]`: the bubble's and tag's glitch and motion.
    hud_cfg: crate::settings::HudSettings,
    /// The tag's (and pill's) glitch and width.
    tag_fx: crate::hud::TagFx<TagShow>,
    /// The open bubble's size and glitch.
    panel_fx: crate::hud::PanelFx,
    /// A bubble leaving: drawn from what it last showed.
    ghost: Option<crate::hud::Ghost<GhostSnap>>,
    /// What the open bubble showed last frame (the ghost's snapshot when it closes).
    panel_last_snap: Option<GhostSnap>,
    /// A reply just replaced in the open bubble: its lines, crossing out.
    panel_old: Option<Vec<String>>,
    /// Opening out of the tag (or the pill): its width (kept past the frame it was taken).
    pill_open_from: Option<(f32, f32)>,
    /// The tag as last drawn (with `pill_last`): what the bubble grows out of.
    pill_last_show: Option<TagShow>,
    /// The pill's content as the bubble opened out of it (held: a status change meanwhile
    /// doesn't swap its words mid-open).
    pill_open_show: Option<TagShow>,
    /// Bubbles made: each reply's own number (a new one in an open bubble pulses).
    bubble_serial: u64,
    /// The tag's resting hair line and column while she stays put (her place, the
    /// lowest-reaching row, her head's x).
    tag_pin: Cell<Option<(TagPinKey, i32, i32)>>,
    /// The tag's bottom edge, easing while she stays put.
    tag_y: Option<(TagPinKey, crate::hud::Tween)>,
    /// The pill's size as last shown (the bubble opens out of it).
    pill_last: Option<(f32, f32)>,
    /// `SA_HUD_PROF`: each frame's main-thread time while the HUD moves, and whether this
    /// frame records it.
    hud_paint: Rc<RefCell<Vec<f32>>>,
    hud_busy_paint: bool,
    /// `SA_HUD_PROF`: frame times while the HUD moves.
    hud_prof: Option<Vec<(Instant, f32)>>,
    /// The HUD's top while a bubble is up: (resting frame, avatar-local device px).
    hud_top: Cell<Option<(usize, i32)>>,
    /// Last laid-out box of the status tag (window logical px), to tear it in a glitch.
    tag_box: Cell2,
    /// The HUD's next motion step (the flag's flip, the thinking slivers, the rec dot's blink,
    /// the unread pill's nudge), set by the frame that shows it.
    motion_at: Cell<Option<Instant>>,
    music: Option<MusicOn>,
    /// The desktop art's motions (`motionview`).
    motion: motionview::MotionState,
    notes: Vec<NoteMasks>,
    notes_shown: usize,
    glints_shown: usize,
    /// When the note layers last moved.
    notes_at: Instant,
    /// When the glint layers last moved to their samples, and how many glints there were.
    glints_at: (Instant, usize),
    /// Breath/sway/nod as last drawn.
    pose_last: fx::Pose,
    /// A pose step not drawn yet, since (POSE_SLACK).
    pose_wait: Option<Instant>,
    /// A glint step not drawn yet, since (GLINT_SLACK; only where a redraw is costly).
    glint_wait: Option<Instant>,
    session: Option<SessionLink>,
    input: Option<InputBox>,
    /// Text typed but not sent (closed field, refused input).
    draft: String,
    prompt_ui: Option<PromptUi>,
    /// The user's line of the running turn.
    echo: Option<String>,
    /// Status label for one mood (`WORKING · bash`).
    label_override: Option<(Mood, String)>,
    /// A short note in the input footer, until then.
    hint: Option<(String, Instant)>,
    _subs: Vec<Subscription>,
    /// Laid-out bubble buttons (window logical px), for the dev `state` (test clicks).
    buttons: Buttons,
    /// The READER window (a long reply), its X id, and who had the keyboard before it.
    reader: Option<(WindowHandle<crate::reader::Reader>, u32, Option<u32>)>,
    /// Her body box the reader was placed beside (she moves: it follows), and its place.
    reader_at: Option<(WinRect, crate::beside::Place)>,
    /// The LINE (the conversation window), when open.
    line: Option<lineview::LineWin>,
    /// The summon key went down then (`talk press`): a tap or a hold at release.
    talk_down: Option<Instant>,
    /// The talk key went down on an open Line: a tap (not a hold) closes it at key-up.
    tap_closes: bool,
    /// Push-to-talk and spoken replies (the `capri-voice` sidecar).
    voice: voiceview::VoiceState,
    /// What he sent this run, oldest first (the Line's ↑).
    sent: Vec<String>,
    /// A missed reply (or a refused message): one line on her tag until he acknowledges it.
    unseen: lineview::Unseen,
    /// A refused message to hand back to the open Line.
    line_restore_text: Option<String>,
    /// Her first launch ever (`state::first_meeting`, read before the heartbeat writes).
    first_meeting: bool,
    /// When to try her first words (once she has landed and nothing else is on), and when to
    /// give up for this launch (she tries again at the next).
    first_words: Option<(Instant, Instant)>,
    /// How long the last Line took to open (ms).
    line_opened_ms: Option<u128>,
    /// The perch window unmapped; she falls if it isn't back within the grace.
    perch_gone: Option<edges::PerchGone>,
    /// The player stopped: the headphones come off at this time (MUSIC_GRACE).
    music_stop_at: Option<Instant>,
    /// What the media players add up to, last heard.
    player: crate::media::Playback,
    /// HIDE from her menu: vanishing (false) or hidden (true); the process keeps running.
    parked: Option<bool>,
    /// The restore chip's window while she is hidden, and where (device px).
    chip: Option<WindowHandle<crate::chip::Chip>>,
    chip_rect: Option<(i32, i32, i32, i32, u32)>,
    /// Restore asked for where there was no window context (a session summon).
    unpark_req: Option<&'static str>,
    /// QUIT in the menu was clicked once: a second click before this exits.
    quit_armed: Option<Instant>,
    /// The bubble's command chip (`synaps login`) was clicked: copied.
    cmd_copied: Option<String>,
    /// The wheel's fractional lines over the bubble.
    wheel: Cell<f32>,
    /// The speech panel as last laid out (window logical px): the reader keeps clear of it.
    panel_rect: Cell<Option<(f32, f32, f32, f32)>>,
    /// The cat brain (None: SA_NO_BRAIN).
    brain: Option<brainview::BrainHost>,
    /// Carried, flung, landing (None: not ragdolling).
    rag: Option<ragview::Rag>,
    /// settings.toml `[ragdoll] strength` (read at start and by `settings reload`).
    rag_strength: crate::ragdoll::Strength,
    /// Ticks run so far (wake-ups), for the dev `state`.
    view_ticks: u64,
    /// Renders and window moves since start (`brain state`, the perf meters).
    renders: u64,
    /// Her line on the Settings page (a change made, or why not): until it goes to chat.
    prefs_says: Option<String>,
    /// settings.toml writes, one at a time off the UI thread.
    prefs_io: lineview::PrefsIo,
    /// The last look at her brain for the Settings page (her local server, the logins here).
    brain_look: lineview::BrainLook,
    /// A sign-in from her Brain screen, running (`provider::signin`), and what the page shows of
    /// it (running, or why it failed).
    signin: Option<crate::provider::signin::Run>,
    signing: Option<crate::provider::signin::Signing>,
    /// Why her menu's last ATTENTION click didn't stick, on its row.
    menu_save: crate::line::MenuSave,
    /// That line as the open menu (its click) last said it: its room is kept till it closes.
    menu_why: Option<(Point<Pixels>, &'static str)>,
    /// Her work area this frame (`render`): None outside one; keyed by where she is.
    area_memo: Cell<Option<Option<AreaMemo>>>,
    moves: u64,
    /// The held drag's window follow (ragview::rag_follow, once a frame): last move, the
    /// shortest gap between moves, and the pointer change it last saw (`Os::pointer_seq`).
    follow_at: Option<Instant>,
    follow_period: Duration,
    follow_seq: u64,
    /// The grip it followed with (a turn moves the grip: the next frame follows at once).
    follow_grip: Option<(i32, i32)>,
}

pub struct Init {
    pub pack: Arc<Pack>,
    pub layout: Layout,
    pub os: Rc<Os>,
    pub name: String,
    pub origin: (i32, i32),
    pub t_start: Instant,
    pub focus_probe: bool,
}

/// A period with ±25 % jitter, never under 250 ms (a 0 in the pack must not spin).
fn jitter(rng: &mut Rng, ms: u64) -> Duration {
    Duration::from_millis(((ms as f32 * rng.range(0.75, 1.3)) as u64).max(250))
}

impl Avatar {
    pub fn new(init: Init, window: &mut Window, cx: &mut Context<Self>) -> Avatar {
        let pack = init.pack;
        let art_right = pack.behaviour.art_faces_right();
        let flippable = pack.frames.iter().map(|f| matches!(f.anchor.name.as_str(), "ground" | "seat" | "grip")).collect();
        let default = pack.frame(&pack.catalog.default_sprite).unwrap_or(0);
        let font = pack.behaviour.font.clone().unwrap_or_else(|| "Fira Sans".into());
        let vis = Self::visible_range(&init.os, &init.layout, init.origin);
        let (ticker, wake) = Ticker::start();
        let tick_loop = cx.spawn(async move |this, cx| {
            while wake.recv().await.is_ok() {
                if this.update(cx, |v, cx| v.tick(cx)).is_err() {
                    break;
                }
            }
        });
        // Keyboard focus went elsewhere (a click on another window): close the field,
        // keep the text.
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() && this.input.is_some() {
                this.close_input(false);
                cx.notify();
                this.schedule(cx);
            }
        });
        let l = init.layout;
        let home = (init.origin.0 + l.ground_x, init.origin.1 + l.ground_y);
        let now = Instant::now();
        let mut rng = Rng::seeded();
        // A one-shot beat's repeat counts roll on from her own rng.
        pack.seed_rolls(rng.next());
        let mut a = Avatar {
            frames: (0..pack.frames.len()).map(|_| None).collect(),
            anim: Animator::new(default),
            name: init.name.to_uppercase().into(),
            font: font.into(),
            pack,
            layout: l,
            os: init.os,
            loaded: false,
            mood: Mood::Idle,
            mood_then: None,
            next_activity: None,
            frame_logged: usize::MAX,
            band_relayer: false,
            autonomy_started: false,
            rng,
            bubble: None,
            hearts: None,
            heart_sprite: None,
            hud_after: None,
            waking_until: None,
            hearts_area: (None, None),
            panel_last: Rc::new(Cell::new(None)),
            tag_last: Rc::new(Cell::new((None, 0))),
            reaction_until: None,
            menu: None,
            press: None,
            streak: (0, now),
            origin: init.origin,
            applied: init.origin,
            landing: false,
            ticker,
            _tick_loop: tick_loop,
            last_shape: Rc::new(RefCell::new((vec![(0, 0, 1, 1)], vec![]))),
            shape_hist: Rc::new(RefCell::new([Vec::new(), Vec::new()])),
            drawn_last: None,
            precut: None,
            beat_until: None,
            flip: false,
            turn: None,
            turn_frame: 0,
            turns: 0,
            turn_why: "",
            last_turn: None,
            turner: Default::default(),
            mirror_cfg: crate::settings::Settings::load().map(|s| s.mirror).unwrap_or_default(),
            voice: voiceview::VoiceState::new(crate::settings::Settings::load().map(|s| s.voice).unwrap_or_default()),
            art_right,
            flippable,
            t_start: init.t_start,
            timing: std::env::var_os("SA_TIMING").map(|_| None),
            first_frame: Rc::new(Cell::new(false)),
            focus: cx.focus_handle(),
            focus_probe: init.focus_probe.then(String::new),
            panel_probe: None,
            header_px: Rc::default(),
            foot_memo: RefCell::default(),
            warmed: false,
            stills: None,
            pointer_on: false,
            vis,
            bob_t0: now,
            hop: None,
            next_hop: None,
            glide: None,
            perch_moved: None,
            hosts: Vec::new(),
            hosts_stale: false,
            fx_hosts: Vec::new(),
            glitch: None,
            glitch_step: Cell::new((None, 0)),
            glitch_at: Cell::new(None),
            next_glitch: None,
            sliver: None,
            squash: None,
            lean_beat: None,
            beats: crate::life::Beats::default(),
            restless: crate::life::Restless::new(Rng::seeded().next(), 0.0),
            glance_at: None,
            restless_seen: None,
            bend: (0.0, 0.0, Instant::now()),
            glints: Vec::new(),
            next_glint: None,
            teleport: None,
            arrive: Default::default(),
            intro: introview::IntroState::new(),
            first_words: None,
            first_meeting: state::first_meeting(),
            cutins: cutinview::CutInState::default(),
            art: artview::ArtState::new(std::env::var("SA_ART_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or_else(|| Rng::seeded().next())),
            hidden: false,
            quitting: false,
            fatal: false,
            panel_bottom: None,
            prompt_h: None,
            quit_requested: false,
            placement: Placement::Ground,
            layer_place: Placement::Ground,
            home,
            contact: [None, None],
            shadow: None,
            shadow_at: None,
            cover_on: false,
            tag_w: Rc::new(Cell::new(150.0)),
            menu_h: Rc::new(Cell::new((0, 0.0))),
            menu_place: None,
            hud_cfg: crate::settings::Settings::load().map(|s| s.hud).unwrap_or_default(),
            tag_fx: Default::default(),
            panel_fx: Default::default(),
            ghost: None,
            panel_last_snap: None,
            panel_old: None,
            pill_open_from: None,
            pill_open_show: None,
            pill_last_show: None,
            bubble_serial: 0,
            hud_prof: None,
            hud_paint: Rc::new(RefCell::new(Vec::new())),
            hud_busy_paint: false,
            pill_last: None,
            tag_pin: Cell::new(None),
            tag_y: None,
            hud_top: Cell::new(None),
            tag_box: Rc::new(Cell::new(None)),
            motion_at: Cell::new(None),
            music: None,
            motion: Default::default(),
            notes: Vec::new(),
            notes_shown: 0,
            glints_shown: 0,
            glints_at: (Instant::now(), 0),
            notes_at: Instant::now(),
            pose_last: fx::Pose::default(),
            pose_wait: None,
            glint_wait: None,
            session: None,
            input: None,
            draft: String::new(),
            prompt_ui: None,
            echo: None,
            label_override: None,
            hint: None,
            _subs: vec![activation],
            buttons: Rc::default(),
            reader: None,
            reader_at: None,
            line: None,
            talk_down: None,
            tap_closes: false,
            sent: Vec::new(),
            unseen: Default::default(),
            line_restore_text: None,
            line_opened_ms: None,
            perch_gone: None,
            parked: None,
            music_stop_at: None,
            player: crate::media::Playback::default(),
            chip: None,
            chip_rect: None,
            unpark_req: None,
            quit_armed: None,
            cmd_copied: None,
            wheel: Cell::new(0.0),
            panel_rect: Cell::new(None),
            brain: None,
            rag: None,
            rag_strength: crate::ragdoll::Strength(crate::settings::Settings::load().map_or(0.5, |s| s.ragdoll.strength)),
            view_ticks: 0,
            renders: 0,
            prefs_says: None,
            prefs_io: Default::default(),
            brain_look: Default::default(),
            signin: None,
            signing: None,
            menu_save: Default::default(),
            menu_why: None,
            area_memo: Cell::new(None),
            moves: 0,
            follow_at: None,
            follow_period: Duration::from_millis(16),
            follow_seq: 0,
            follow_grip: None,
        };
        if std::env::var_os("SA_NO_BRAIN").is_none() {
            a.brain_start();
        }
        a
    }

    pub fn set_notes(&mut self, notes: Vec<NoteMasks>) {
        self.notes = notes;
    }

    // ---- music --------------------------------------------------------------------

    fn music_spec(&self) -> Option<&MusicSpec> {
        self.pack.behaviour.music.as_ref()
    }

    /// The music pose for the current placement, if music is on and the pack has it.
    fn music_frame(&self) -> Option<usize> {
        self.music.as_ref()?;
        if let Some(i) = self.dance_frame() {
            return Some(i);
        }
        if let Some(i) = self.art_music_frame() {
            return Some(i);
        }
        if let Some(s) = self.music_loop() {
            return s.first().map(|f| f.0);
        }
        let spec = self.music_spec()?;
        let idx = |id: &str| self.pack.index.get(id).copied();
        if self.sitting() {
            spec.window.as_deref().and_then(idx).filter(|&i| self.pack.frames[i].anchor.name == "seat")
        } else {
            idx(&spec.floor).filter(|&i| self.pack.frames[i].anchor.name == "ground")
        }
    }

    /// Music on a window top with the pack's `music.windowLoop` (worn, its cells in): its loop,
    /// instead of the `window` frame (unless the held rotation is on a perch strip now).
    fn music_loop(&self) -> Option<Looped> {
        if self.music.is_none() || !self.sitting() || matches!(self.perch_tune(), Some(artview::Tune::Strip(..))) {
            return None;
        }
        self.window_loop()
    }

    /// `music.windowLoop` as it would play now (worn, its cells in), wherever she is.
    fn window_loop(&self) -> Option<Looped> {
        self.loop_seq(Some(&self.music_spec()?.window_loop))
    }

    fn music_on(&mut self, now: Instant, until: Option<Instant>) -> anyhow::Result<()> {
        let Some(spec) = self.music_spec() else { anyhow::bail!("this pack has no music") };
        if !self.pack.index.contains_key(&spec.floor) {
            anyhow::bail!("music frame `{}` is missing from the pack", spec.floor);
        }
        if self.mood != Mood::Idle {
            self.set_mood(Mood::Idle, now);
        }
        let was = self.music.replace(MusicOn { t0: now, until, bpm: None, auto: false, dance_until: None, dance_rolled: false });
        self.relayer(now);
        if was.is_none() && self.loaded && self.teleport.is_none() {
            self.glitch = Glitch::for_cut(Transition::Music, now, self.rng.next());
        }
        Ok(())
    }

    /// A media player started (`playing`) or stopped: real LISTENING, off after a grace.
    fn playback(&mut self, p: crate::media::Playback, now: Instant) -> String {
        self.player = p;
        // Music started under an unprompted reply: she stops.
        self.voice_guard();
        if p.playing && (self.mood != Mood::Idle || !self.loaded || self.rag.is_some()) {
            // The session's mood first; the headphones go on when she is idle again (tick).
            // Carried: the landing brings them back (`MusicOn::land`).
            return "ok (later)".into();
        }
        if p.playing {
            self.music_stop_at = None;
            match &mut self.music {
                Some(m) if m.until.is_none() && !m.auto => {} // `music on` by hand: left alone
                Some(m) => {
                    m.until = None;
                    m.auto = true;
                    m.bpm = p.bpm;
                }
                None => {
                    if let Err(e) = self.music_on(now, None) {
                        return format!("error: {e}");
                    }
                    if let Some(m) = &mut self.music {
                        m.auto = true;
                        m.bpm = p.bpm;
                    }
                    if p.bpm.is_none() && !p.video {
                        self.voice_send(serde_json::json!({"op": "bpm-probe"}));
                    }
                }
            }
            self.dance_decide(now);
            if p.video { "ok listening (video)".into() } else { "ok listening".into() }
        } else {
            if let Some(t) = MusicOn::quiet_stop(self.music.as_ref(), now) {
                self.music_stop_at = Some(t);
            }
            "ok quiet".into()
        }
    }

    fn music_off(&mut self, now: Instant) {
        self.music_stop_at = None;
        if self.music.take().is_some() {
            // Out of a dance: the light seam (a burst over a moving drawing smeared her legs).
            let t = if self.motion_cell(self.shown_frame()) { Transition::Motion } else { Transition::Music };
            self.relayer(now);
            self.update_notes(now);
            if self.loaded && self.teleport.is_none() {
                self.glitch = Glitch::for_cut(t, now, self.rng.next());
            }
        }
    }

    /// Move the note layers to `now`; unmap the ones not in use.
    fn update_notes(&mut self, now: Instant) {
        let mut used = 0;
        let show = self.loaded && !self.hidden && !self.quitting && self.teleport.is_none() && !self.notes.is_empty();
        if let (true, Some(m), Some(fi), Some(spec)) = (show, self.music.as_ref(), self.music_frame(), self.music_spec()) {
            let src = &self.pack.frames[fi];
            // A strip's emitters are keyed by the strip, in cell px.
            let strip = src.cell.as_ref().zip(self.pack.anim.as_ref()).map(|(c, a)| &a.strips[c.strip]);
            let scaled: Vec<[i32; 2]> = strip
                .and_then(|s| Some((s, spec.emitters.get(&s.name)?)))
                .map(|(s, e)| e.iter().map(|p| [(p[0] as f32 * s.k).round() as i32, (p[1] as f32 * s.k).round() as i32]).collect())
                .unwrap_or_default();
            let emitters = if strip.is_some() { scaled.as_slice() } else { spec.emitters.get(&src.id).map(Vec::as_slice).unwrap_or(&[]) };
            let (ox, oy) = self.pack.offset(src);
            let l = self.layout;
            let beat = 60.0 / self.music.as_ref().and_then(|m| m.bpm).unwrap_or(spec.bpm).clamp(40.0, 240.0);
            let parts = fx::music_notes(now.saturating_duration_since(m.t0).as_secs_f32(), beat, emitters);
            let base = (self.applied.0 + l.avatar_x, self.applied.1 + l.avatar_y);
            for n in parts.iter().take(NOTES_MAX) {
                // No alpha: fade by shrinking and stepping the colour toward a dim tint, then
                // pop out. Four steps, no dither.
                if n.alpha < 0.14 {
                    continue;
                }
                let k = if n.alpha > 0.8 {
                    1.0
                } else if n.alpha > 0.55 {
                    0.72
                } else if n.alpha > 0.32 {
                    0.48
                } else {
                    0.28
                };
                let sprite = &self.notes[n.sprite % self.notes.len()];
                let (dx, dy) = l.geo.to_device(n.x.round() as i32 + ox, n.y.round() as i32 + oy);
                let dx = if self.mirrored(fi) { l.geo.width as f32 - dx } else { dx };
                let size = ((n.size * l.geo.scale * NOTE_SCALE * (0.55 + 0.45 * k)).round() as i32).clamp(4, sprite.size as i32);
                let o = (base.0 + dx.round() as i32 - size / 2, base.1 + dy.round() as i32 - size / 2);
                let ai = frames_angle(n.deg);
                let (outline, fill) = &sprite.variants[ai];
                let scale = sprite.size as f32 / size as f32;
                let runs = |mask: &crate::frames::Mask| {
                    let mut out = Vec::new();
                    for y in 0..size {
                        let mut x = 0;
                        let on = |x: i32| mask.get((x as f32 * scale) as i32, (y as f32 * scale) as i32);
                        while x < size {
                            if on(x) {
                                let s0 = x;
                                while x < size && on(x) {
                                    x += 1;
                                }
                                out.push((s0 as i16, y as i16, (x - s0) as u16, 1u16));
                            } else {
                                x += 1;
                            }
                        }
                    }
                    out
                };
                let (ro, rf) = (runs(outline), runs(fill));
                let (lo, lf) = (NOTE_LAYER + 2 * used, NOTE_LAYER + 2 * used + 1);
                self.os.fx_set(lf, mix_rgb(NOTE_TINT, sprite.fill_rgb, k), o, (size, size), &rf).ok();
                self.os.fx_set_below(lo, lf, mix_rgb(NOTE_TINT, sprite.outline_rgb, k), o, (size, size), &ro).ok();
                used += 1;
            }
        }
        for k in used..self.notes_shown {
            self.os.fx_unmap(NOTE_LAYER + 2 * k);
            self.os.fx_unmap(NOTE_LAYER + 2 * k + 1);
        }
        if used > 0 || self.notes_shown > 0 {
            self.os.flush();
        }
        self.notes_shown = used;
        self.notes_at = now;
    }

    /// A glint sample (or a glint's end) has passed since the layers last moved.
    fn glint_step_due(&self, now: Instant) -> bool {
        let life_ms = self.pack.behaviour.life.sparkle_ms;
        let (at, n) = self.glints_at;
        self.glints.len() != n || self.glints.iter().any(|g| g.next_sample(at, life_ms).is_some_and(|t| t <= now))
    }

    /// Move the glint layers to `now`; unmap the ones not in use.
    fn update_glints(&mut self, now: Instant) {
        let life_ms = self.pack.behaviour.life.sparkle_ms;
        let show = self.loaded
            && !self.hidden
            && !self.quitting
            && self.glitch.is_none()
            && self.teleport.is_none()
            && self.squash.is_none()
            && self.rag.is_none()
            && self.turn.is_none();
        let l = self.layout;
        let base = ((self.applied.0 + l.avatar_x) as f32, (self.applied.1 + l.avatar_y) as f32);
        let mut used = 0;
        // Only on her: a glint picked on one frame's hair isn't left in the air when the
        // frame changes under it (a landing's crouch, a pose).
        // A glint that couldn't show yet (a dip, a glitch) starts its life now: it never pops in
        // grown, a lone white cross (r34).
        if show {
            for g in self.glints.iter_mut().filter(|g| !g.live) {
                g.live = true;
                g.t0 = g.t0.max(now);
            }
        }
        let body = self.frame_or_default(self.shown_frame()).map(|f| &f.mask);
        if show {
            for g in &self.glints {
                if used >= GLINTS_MAX {
                    break;
                }
                // All of it on her hair, or not at all.
                if !body.is_some_and(|m| g.reach().iter().all(|&(x, y)| m.get(x.round() as i32, y.round() as i32))) {
                    continue;
                }
                let Some(sc) = g.scale(now, life_ms).filter(|&v| v > 0.02) else { continue };
                let (dx, dy) = g.offset(now, life_ms);
                // Never smaller than ~40 % (a 1-3 px star vanished into her hair's glitter).
                let (cx, cy, r) = (base.0 + g.x + dx, base.1 + g.y + dy, g.size * (GLINT_MIN + (1.0 - GLINT_MIN) * sc));
                let place = |pts: Vec<(f32, f32)>| {
                    let x0 = pts.iter().map(|p| p.0).fold(f32::MAX, f32::min).floor() as i32;
                    let y0 = pts.iter().map(|p| p.1).fold(f32::MAX, f32::min).floor() as i32;
                    let x1 = pts.iter().map(|p| p.0).fold(f32::MIN, f32::max).ceil() as i32;
                    let y1 = pts.iter().map(|p| p.1).fold(f32::MIN, f32::max).ceil() as i32;
                    let local: Vec<(f32, f32)> = pts.iter().map(|&(x, y)| (x - x0 as f32, y - y0 as f32)).collect();
                    let mut rows = Vec::new();
                    shape::poly_rows(&local, &mut rows);
                    ((x0, y0), (x1 - x0, y1 - y0), rows)
                };
                let (core, glow) = (GLINT_LAYER + 2 * used + 1, GLINT_LAYER + 2 * used);
                // A solid near-white core (3 px) with arms 2 px at the base tapering to points,
                // pink only on their outer half: a hot centre fading into her hair (r36: a 1 px
                // pink cross vanished into it; main's flat white star read as a stamp). 1-bit
                // windows, no alpha: two layers.
                let sf = l.sf;
                let (k, b) = (1.5 * sf, 1.6 * sf);
                let (o, sz, rows) = place(fx::glint_star(cx, cy, (r * 0.5).max(2.6 * sf), k, b, g.spin));
                self.os.fx_set(core, GLINT_HOT, o, sz, &rows).ok();
                let (o, sz, rows) = place(fx::glint_star(cx, cy, r, k, b, g.spin));
                self.os.fx_set_below(glow, core, GLINT_EDGE, o, sz, &rows).ok();
                used += 1;
            }
        }
        for k in used..self.glints_shown {
            self.os.fx_unmap(GLINT_LAYER + 2 * k);
            self.os.fx_unmap(GLINT_LAYER + 2 * k + 1);
        }
        if used > 0 || self.glints_shown > 0 {
            self.os.flush();
        }
        self.glints_shown = used;
        self.glints_at = (now, self.glints.len());
    }

    // ---- idle/music body motion --------------------------------------------------------

    fn pose_active(&self) -> bool {
        self.loaded
            && !self.hidden
            && !self.quitting
            && self.teleport.is_none()
            && self.press.is_none()
            && self.squash.is_none()
            && self.glitch.is_none()
            && !self.art_shows_strip()
    }

    /// Her bend toward the pointer now (px at 1x), eased.
    pub(super) fn bend_px(&self, now: Instant) -> f32 {
        let (from, to, t0) = self.bend;
        let ease = if to == 0.0 { BEND_OUT } else { BEND_IN };
        let k = (now.saturating_duration_since(t0).as_secs_f32() / ease.as_secs_f32()).min(1.0);
        from + (to - from) * k * k * (3.0 - 2.0 * k)
    }

    /// Bend toward the pointer (0: straighten up), from wherever she is now.
    pub(super) fn bend_to(&mut self, px: f32, now: Instant) {
        if (self.bend.1 - px).abs() < 0.05 {
            return;
        }
        self.bend = (self.bend_px(now), px, now);
    }

    fn bending(&self, now: Instant) -> bool {
        self.bend.1 != 0.0 || now < self.bend.2 + BEND_OUT + HAIR_LAG
    }

    fn pose_at(&self, now: Instant) -> fx::Pose {
        let mut p = self.pose_at_body(now);
        // Bent toward the pointer: on any art, on her feet on the floor (feet planted).
        if self.loaded && !self.hidden && self.teleport.is_none() && self.rag.is_none() && self.placement == Placement::Ground && self.standing() {
            p.bend = (self.bend_px(now) * self.layout.sf).round() as i32;
            p.bend_hair = (self.bend_px(now.checked_sub(HAIR_LAG).unwrap_or(now)) * self.layout.sf).round() as i32;
            if p.bend != 0 || p.bend_hair != 0 {
                p.swing = 0;
                p.kick = 0;
            }
        }
        p
    }

    fn pose_at_body(&self, now: Instant) -> fx::Pose {
        // Before and after a walk: her lean (on any art; feet planted).
        if let Some(sway) = self.motion.lean.and_then(|l| l.px(now, self.layout.sf))
            && self.loaded
            && !self.hidden
            && self.teleport.is_none()
            && self.rag.is_none()
        {
            return fx::Pose { sway, ..fx::Pose::default() };
        }
        if !self.pose_active() {
            return fx::Pose::default();
        }
        let sf = self.layout.sf;
        if let (Some(m), Some(spec), Some(_)) = (&self.music, self.music_spec(), self.music_frame()) {
            // Held on twos (12 fps) like Capri's music body.
            let hold = 1000.0 / 12.0;
            let t = (now.saturating_duration_since(m.t0).as_secs_f32() * 1000.0 / hold).floor() * hold;
            let beats = t / (60_000.0 / self.music.as_ref().and_then(|m| m.bpm).unwrap_or(spec.bpm).clamp(40.0, 240.0));
            let p = beats.fract();
            // Head down on the beat and back up (4 px), the upper body tilting side to side
            // over two beats (4 px at the top of the hair).
            let nod = (4.0 * sf * (0.5 + 0.5 * (p * std::f32::consts::TAU).cos())).round() as i32;
            let sway = (4.0 * sf * (beats * std::f32::consts::PI).sin()).round() as i32;
            return fx::Pose { breath: 0, nod, sway, ..fx::Pose::default() };
        }
        if self.posed() {
            // Hanging: no breath or hair sway (they'd pull the hands off the grip), a slow
            // pendulum instead, kicked by the bid emotes.
            let (swing, kick, kick_right) = self.hang_swing(now);
            return fx::Pose { swing, kick, kick_right, ..fx::Pose::default() };
        }
        let life = &self.pack.behaviour.life;
        let (bob_px, bob_period_ms, sway_px, droop, lean) = self.breath_now(now);
        let t = now.saturating_duration_since(self.bob_t0);
        let breath = fx::bob(t, bob_px, bob_period_ms);
        // In 2 px steps once it's wide enough: every step is a redraw.
        let sway = if sway_px > 0 && life.sway_period_ms > 0 {
            let step = if sway_px >= 4 { 2.0 } else { 1.0 };
            let v = sway_px as f32 * (t.as_secs_f32() * 1000.0 / life.sway_period_ms as f32 * std::f32::consts::TAU).sin();
            ((v / step).round() * step) as i32
        } else {
            0
        };
        fx::Pose { breath, nod: droop, sway: sway + lean, ..fx::Pose::default() }
    }

    /// Her breath now (bob px, period ms, sway px) and, tired and standing on the floor, her
    /// head's droop and lean (device px): her energy band's, else `life`'s.
    fn breath_now(&self, now: Instant) -> (i32, u64, i32, i32, i32) {
        let life = &self.pack.behaviour.life;
        let e = self.pack.behaviour.energy.band(self.band());
        let standing = self.placement == Placement::Ground && self.standing();
        let sf = self.layout.sf;
        let px = |v: i32| if standing { (v as f32 * sf).round() as i32 } else { 0 };
        // A slow nod, on her feet or on the floor (dozing).
        let nod = if self.placement == Placement::Ground && e.nod_px > 0 && e.nod_period_ms > 0 {
            let t = now_ms(self.bob_t0, now) / e.nod_period_ms as f32;
            let u = (0.5 - 0.5 * (t * std::f32::consts::TAU).cos()).powf(3.0);
            (e.nod_px as f32 * sf * u).round() as i32
        } else {
            0
        };
        // An idle beat's weight shift: eased in and out, in 2 px steps.
        let lean = self.lean_beat.filter(|_| standing).map_or(0, |(t0, d, px)| {
            let (t, n) = (now_ms(t0, now), d.as_secs_f32() * 1000.0);
            let k = (t / 260.0).min(1.0).min(((n - t) / 260.0).max(0.0));
            let v = px as f32 * sf * k * k * (3.0 - 2.0 * k);
            ((v / 2.0).round() * 2.0) as i32
        });
        let perch_sway = match self.placement {
            Placement::Perch { sit: true, .. } if !self.asleep() => {
                crate::motion::perch_sway_px(now.saturating_duration_since(self.bob_t0).as_millis() as u64, sf, crate::motion::SwayPose::SitEdge)
            }
            Placement::Pose { .. } if !self.asleep() => {
                crate::motion::perch_sway_px(now.saturating_duration_since(self.bob_t0).as_millis() as u64, sf, crate::motion::SwayPose::HangOrCling)
            }
            _ => 0,
        };
        (
            e.bob_px.unwrap_or(life.bob_px),
            e.bob_period_ms.unwrap_or(life.bob_period_ms),
            e.sway_px.unwrap_or(life.sway_px),
            px(e.droop_px) + nod,
            px(e.lean_px) + lean + perch_sway,
        )
    }

    /// An activity's `@hop` (a small hop in place, a squash as she lands) and `@lean` (a
    /// weight shift for the activity's length), by day: no new art.
    fn activity_beats(&mut self, steps: &[crate::pack::Step], len: Duration, now: Instant) {
        use crate::pack::Step;
        let has = |id: &str| steps.iter().any(|s| matches!(s, Step::Clip(c) if c == id));
        let standing = self.placement == Placement::Ground && self.standing();
        if has("@hop") && standing && self.hop_allowed() && self.hop.is_none() {
            // The squash on the big beat's landing; the little beat after it is the rebound
            // (r42: a squash at the end read as a slump).
            self.hop = Some(now);
            self.squash = Some(now + Duration::from_millis((fx::HOP_MS * fx::HOP_LAND_AT) as u64));
        }
        if has("@lean") && standing {
            let dir = if self.rng.pick(2) == 0 { 1 } else { -1 };
            self.lean_beat = Some((now, len.max(Duration::from_millis(1600)), dir * LEAN_BEAT_PX));
        }
    }

    /// The next idle beat (`life::Beats`): a gesture and a face beat take turns (more gestures as
    /// she gets bored, `stage`). None: only the one just played (never twice running).
    fn activity_pick(&mut self, n: usize, stage: usize) -> Option<usize> {
        // An idle pose (`life.poses`) or a hang fidget changes her outline: a gesture.
        let poses = &self.pack.behaviour.life.poses;
        let hanging = self.hanging();
        let all = self.activities();
        let gesture: Vec<bool> = all.iter().take(n).map(|a| hanging || gesture(a) || poses.values().any(|p| p.as_slice() == *a)).collect();
        let keys: Vec<u64> = all.iter().take(n).copied().map(beat_key).collect();
        self.beats.pick_at(&gesture, &keys, stage, &mut self.rng)
    }

    /// Seconds on `life::Restless`'s clock.
    fn restless_secs(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.t_start).as_secs_f64()
    }

    /// The gap between her idle beats: her band's (`energy.<band>.gapMs`), else `MICRO_GAP_MS`.
    fn restless_gap(&self) -> [u64; 2] {
        self.pack.behaviour.energy.band(self.band()).gap_ms.unwrap_or(crate::life::MICRO_GAP_MS)
    }

    /// Why she keeps still now (`life::quiet`): asleep; busy (her session working: hyperfocus;
    /// a holder he raised, `brain::HOLDERS`; the voice; a reaction that follows the pointer); or
    /// off (her own words in a bubble, a move, a reaction, music, the intro, hidden by the menu
    /// or a fullscreen window, a mood without autonomy, no beats here).
    fn restless_quiet(&self) -> crate::life::Quiet {
        let q = crate::life::quiet(self.still_now(|_| true, false));
        // Nothing to play here, looked at last (`activities` builds a list).
        if q == crate::life::Quiet::No && (self.next_activity.is_none() || !self.has_activities()) {
            return crate::life::Quiet::Off;
        }
        q
    }

    /// What keeps her still, as the view sees it (`life::quiet`, `life::shift_quiet`): her
    /// `brain_busy` names that `keep` keeps; hidden counts DND too when `dnd`.
    fn still_now(&self, keep: impl Fn(&str) -> bool, dnd: bool) -> crate::life::Still {
        let fs = self.brain.as_ref().is_some_and(|h| h.fs != brainview::FsHide::Shown);
        let seen = StillSeen {
            busy: &[],
            own_words: self.bubble.as_ref().is_some_and(|b| !b.stream && b.turn == 0),
            asleep: self.mood == Mood::Sleepy || self.brain.as_ref().is_some_and(|h| h.brain.napping()),
            voice: self.voice.hf.is_some() || self.voice_listening() || self.voice_speaking(),
            following: self.following(),
            hidden: self.hidden || fs,
        };
        still_kept(seen, &self.brain_busy(), keep, dnd && self.dnd_on())
    }

    /// A glance at `at`: the steps that play and their frames. The pack's glance (`brain.glance`,
    /// else the look); one whose strip isn't in yet (asked for now): the look this time. Empty:
    /// nothing to play.
    fn glance_seq(&self, at: (i32, i32)) -> (Vec<crate::pack::Step>, Seq) {
        let steps = self.pack.glance_steps();
        let seq = self.flat(&self.resolve_steps_at(&steps, at));
        if seq.is_empty() && !self.pack.behaviour.brain.glance.is_empty() {
            let look = vec![crate::pack::Step::Clip("@look".into())];
            let seq = self.flat(&self.resolve_steps_at(&look, at));
            return (look, seq);
        }
        (steps, seq)
    }

    /// Play the idle beat `life::Restless` says is due.
    fn restless_beat(&mut self, beat: crate::life::Beat, rt: f64, gap: [u64; 2], now: Instant) {
        use crate::life::Beat;
        let target = self.glance_at.take();
        // A tangent: a glance (`brain.glance`, else the look) at a window that came forward, else the pointer;
        // standing only (the look frames are hers on her feet), else a beat as usual.
        if let Beat::Glance { cued } = beat
            && self.placement == Placement::Ground
            && self.standing()
        {
            let at = target.filter(|_| cued).unwrap_or_else(|| self.brain_cursor());
            // Turned toward it only if something plays, then resolved again for that side.
            let (mut played, mut seq) = self.glance_seq(at);
            if !seq.is_empty() && self.mirror_cfg.own {
                self.face(at.0 > self.ground().0, "look", now, false);
                (played, seq) = self.glance_seq(at);
            }
            let len: u64 = seq.iter().map(|s| s.1 as u64).sum();
            if !seq.is_empty() {
                self.anim.play(seq, now);
                // What played (the look when the glance fell back to it): not that again next.
                self.beats.mark(beat_key(&played));
            }
            self.restless.played(rt, len as f64 / 1000.0, gap);
            self.next_activity = Some(now + Duration::from_millis(len));
            self.beat_until = Some(now + Duration::from_millis(len));
            self.autonomy_started = true;
            return;
        }
        if matches!(beat, Beat::Glance { .. }) {
            // Not on her feet: a plain beat instead.
            self.restless.unglance();
        }
        // Music, never twice running either.
        let music = self
            .music_spec()
            .filter(|m| m.activity_chance > 0.0 && self.mood == Mood::Idle && self.music.is_none() && !self.posed() && self.beats.last() != Some(MUSIC_BEAT))
            .map(|m| (m.activity_chance, m.activity_ms));
        if let Some((chance, ms)) = music
            && self.rng.range(0.0, 1.0) < chance
            && self.music_on(now, Some(now + Duration::from_millis(ms))).is_ok()
        {
            self.beats.mark(MUSIC_BEAT);
            self.autonomy_started = true;
            self.restless.played(rt, 0.0, gap);
            return;
        }
        let n = self.activities().len();
        let Some(i) = self.activity_pick(n, self.restless.stage(rt)) else {
            // Only the one just played: a turn skipped.
            self.restless.played(rt, 0.0, gap);
            return;
        };
        // The one picked, cloned once (the list itself is borrowed).
        let steps = self.activities().get(i).map(|s| s.to_vec()).unwrap_or_default();
        let seq = self.flat(&self.resolve_steps(&steps));
        let len: u64 = seq.iter().map(|s| s.1 as u64).sum();
        self.activity_beats(&steps, Duration::from_millis(len), now);
        self.anim.play(seq, now);
        self.beat_until = Some(now + Duration::from_millis(len));
        self.autonomy_started = true;
        self.restless.played(rt, len as f64 / 1000.0, gap);
        self.next_activity = Some(now + Duration::from_millis(len));
    }

    fn pose_next_change(&self, now: Instant) -> Option<Instant> {
        let (bob_px, _, sway_px, droop, lean) = self.breath_now(now);
        let bend = self.bending(now);
        if !bend && (!self.pose_active() || (self.music_frame().is_none() && bob_px <= 0 && sway_px <= 0 && droop == 0 && lean == 0 && !self.posed())) {
            return None;
        }
        let cur = self.pose_at(now);
        let step = Duration::from_millis(20);
        (1..=100).map(|k| now + step * k).find(|&t| self.pose_at(t) != cur).or(Some(now + Duration::from_secs(2)))
    }

    /// The rows a pose acts on for frame `fi`.
    fn pose_rows(&self, fi: usize, f: &Frame) -> fx::PoseRows {
        let l = &self.layout;
        let seat = self.pack.frames[fi].anchor.name == "seat";
        let line = if seat { l.seat_y.unwrap_or(l.ground_y) } else { l.ground_y } - l.avatar_y;
        let span = (line - f.top).max(1) as f32;
        let waist = line - (span * if seat { 0.3 } else { 0.5 }) as i32;
        let neck = f.face.1 + (span * 0.04) as i32;
        let music = self.music.is_some() && self.music_frame() == Some(fi);
        let grip = match self.placement {
            Placement::Pose { frame } if frame == fi => self.anchor_px(fi).1 - l.avatar_y,
            _ => 0,
        };
        let knee = self.knee_row(fi, f);
        let split = f.head_x;
        fx::PoseRows {
            y0: -l.avatar_y,
            h: l.geo.height as i32,
            top: f.top,
            shear_end: if music { waist } else { f.face.0 },
            neck,
            brow: f.face.0,
            waist,
            grip,
            knee,
            split,
        }
    }

    /// Frames arrive from the background decoder: the default first, then the rest.
    pub fn add_frames(&mut self, decoded: Vec<(usize, Frame)>, complete: bool, cx: &mut Context<Self>) {
        let first = !self.frames.iter().any(Option::is_some);
        for (i, f) in decoded {
            self.frames[i] = Some(f);
        }
        let now = Instant::now();
        // Materialise with a glitch, like Capri coming online; with a launch intro she stays
        // hidden until the frames are in, then arrives on the bolt.
        if first && !self.launch_hold() {
            self.glitch = Some(Glitch::new(GlitchKind::Appear, now, self.rng.next()));
        }
        if first && self.arrive.launch_wait && !state::load_hidden() {
            self.intro_prepare(cx);
        }
        if complete && !self.loaded && state::load_hidden() {
            // Hidden last time (HIDE): stay hidden, the chip shows where she is.
            self.parked = Some(true);
            self.hidden = true;
            self.glitch = None;
            self.open_chip(cx);
        }
        if complete && !self.loaded {
            self.loaded = true;
            self.contact = [self.measure_contact(true), self.measure_contact(false)];
            self.set_mood(Mood::Idle, now);
            let held = self.arrive.launch_wait;
            if held && !self.launch_intro(now, cx) && self.parked.is_none() {
                self.hidden = false;
                self.glitch = Some(Glitch::new(GlitchKind::Appear, now, self.rng.next()));
            }
            self.heartbeat_start(cx);
            if self.first_meeting {
                self.first_words = Some((now + FIRST_WORDS_AFTER, now + FIRST_WORDS_WITHIN));
            }
            self.stills_decode(cx);
            self.burst_decode(cx);
            self.hearts_decode(cx);
            self.outfit_start(now);
            let win = self.os.body();
            self.set_icon_on(win);
            self.next_glint = Some(now + Duration::from_millis(700));
            self.bob_t0 = now;
            // Moods held back until the frames were in.
            if let Some(s) = &mut self.session {
                s.shown = None;
            }
            self.sync_body(now);
        }
        cx.notify();
        self.schedule(cx);
    }

    /// The pack's heart sprite (`click.hearts`), off the main thread; one that fails: the drawn
    /// hearts, as without one.
    fn hearts_decode(&mut self, cx: &mut Context<Self>) {
        let Some(src) = self.pack.behaviour.click.hearts.as_ref().and_then(|id| self.pack.effects.get(id)).cloned() else { return };
        // As tall as the biggest drawn heart is wide, at her scale (the mask is resampled per size).
        let h = (40.0 * self.layout.sf).round().max(8.0) as u32;
        cx.spawn(async move |this, cx| {
            let r = crate::off_thread(move || crate::frames::decode_effect(&src.path, src.sha256.as_deref(), h)).await;
            this.update(cx, |v, _| match r {
                Ok(m) => v.heart_sprite = Some(Rc::new(m)),
                Err(e) => elog!("synaps-avatar: heart sprite unavailable (drawn hearts): {e:#}"),
            })
            .ok();
        })
        .detach();
    }

    /// lachy's stills, off the main thread (a few ms each).
    fn stills_decode(&mut self, cx: &mut Context<Self>) {
        let Some(anim) = self.pack.anim.as_ref() else { return };
        let st = anim.stills.clone();
        // The Line's faces per mood: those whose image the pack has.
        let moods: Vec<MoodFace> = self.pack.behaviour.line_faces.iter().filter_map(|(m, f)| Some((m.clone(), anim.mochi.get(f.image())?.clone(), f.crop()))).collect();
        if st.is_empty() && moods.is_empty() {
            return;
        }
        let sf = self.layout.sf;
        cx.spawn(async move |this, cx| {
            let s = crate::off_thread(move || Ok(Stills::decode(&st, &moods, sf))).await;
            this.update(cx, |v, cx| {
                if let Ok(s) = s {
                    v.stills = Some(Rc::new(s));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Her head under the pointer: lachy's cursor (a headpat waiting to happen). Applied on every
    /// move over it (GPUI sets its own when a HUD element's changes).
    fn hover_pointer(&mut self, p: Point<Pixels>) {
        let Some(c) = self.stills.as_ref().and_then(|s| s.cursor.as_ref()) else { return };
        let on = self.hit(p) == Some(true) && self.press.is_none() && self.rag.is_none();
        if on {
            self.os.pointer_image(Some(c));
        } else if self.pointer_on {
            self.os.pointer_image(None);
        }
        self.pointer_on = on;
    }

    /// A speech panel is open: the text field, a pending prompt, or a reply.
    pub(super) fn panel_up(&self) -> bool {
        self.input.is_some() || self.prompt_ui.as_ref().is_some_and(|p| !p.dismissed) || self.bubble.as_ref().is_some_and(|b| !b.collapsed)
    }

    fn spec(&self, m: Mood) -> Option<&MoodSpec> {
        self.pack.behaviour.moods.get(m.key())
    }

    fn perch_spec(&self) -> Option<&PerchSpec> {
        self.pack.behaviour.perch.as_ref()
    }

    fn sitting(&self) -> bool {
        matches!(self.placement, Placement::Perch { sit: true, .. })
    }

    fn frame_or_default(&self, i: usize) -> Option<&Frame> {
        self.fr(i).or_else(|| self.fr(self.pack.frame(&self.pack.catalog.default_sprite).ok()?))
    }

    /// Frame `i` as shown: mirrored while she faces the other way (if it may mirror).
    pub(super) fn fr(&self, i: usize) -> Option<&Frame> {
        let own = self.frames.get(i).and_then(Option::as_ref);
        // A strip's cell mirrored: its mirrorArt twin (decoded mirrored). Either way round, the
        // other set mirrored on the fly stands in until the right one is in.
        let twin = self.pack.twin(i).and_then(|t| self.frames.get(t)).and_then(Option::as_ref);
        if self.mirrored(i) {
            return twin.or_else(|| own.map(Frame::mirrored));
        }
        own.or_else(|| twin.map(Frame::mirrored))
    }

    /// Frame `i` is shown mirrored: she faces the other way from the way it was drawn (a
    /// strip may be drawn facing the other way from the pack's art).
    pub(super) fn mirrored(&self, i: usize) -> bool {
        let drawn_other = match (self.pack.frames.get(i).and_then(|f| f.cell.as_ref()), &self.pack.anim) {
            (Some(c), Some(a)) => a.strips[c.strip].faces_right != self.art_right,
            _ => false,
        };
        self.flippable.get(i).copied().unwrap_or(false) && self.flip != drawn_other
    }

    /// She faces right (or will, once a turn in progress is through).
    pub(super) fn facing_right(&self) -> bool {
        crate::facing::faces_right(self.art_right, self.turn.map_or(self.flip, |t| t.1))
    }

    /// Turn to face `right`. `snap`: at once (a drag, a departure); else the turn's squeeze
    /// (`[mirror] turn_ms`), where the art swaps edge-on.
    pub(super) fn face(&mut self, right: bool, why: &'static str, now: Instant, snap: bool) {
        // Her cold shoulder holds her back to him through every turn she makes on her own
        // (moves face their way; a drag or a fling is his).
        let right = match self.cold_away() {
            Some(away) if matches!(why, "look" | "arrive" | "needs_you" | "cold") => away,
            _ => right,
        };
        // In the air or landing she keeps the way she was flung (and her chain its grip).
        if self.facing_right() == right || (self.rag.is_some() && !self.rag_held()) {
            return;
        }
        let to = crate::facing::mirrored_for(self.art_right, right);
        self.turns += 1;
        self.turn_why = why;
        self.last_turn = Some(now);
        // (A light seam is one frame: the squeeze turn goes on over it, r42.)
        let still = self.loaded && !self.hidden && self.rag.is_none() && self.teleport.is_none() && self.glitch.is_none_or(|g| g.kind == GlitchKind::Seam);
        // Grip poses don't mirror: nothing to squeeze, the art swaps when she next stands.
        let shows = self.flippable.get(self.anim.frame()).copied().unwrap_or(false);
        if snap || self.mirror_cfg.turn_ms == 0 || !still || !shows {
            self.turn = None;
            self.set_flip(to);
        } else {
            self.turn = Some((now, to));
            self.turn_frame = 0;
        }
    }

    /// The flip she is turning to (or shows).
    pub(super) fn turn_target(&self) -> bool {
        self.turn.map_or(self.flip, |t| t.1)
    }

    pub(super) fn turn_busy(&self) -> bool {
        self.turn.is_some()
    }

    /// The frame on screen may mirror (not a grip pose).
    pub(super) fn can_mirror_now(&self) -> bool {
        self.flippable.get(self.anim.frame()).copied().unwrap_or(false)
    }

    /// Swap the art now. Glints in flight and a held drag's grip follow it.
    fn set_flip(&mut self, f: bool) {
        if self.flip == f {
            return;
        }
        self.flip = f;
        let aw = self.layout.geo.width as f32;
        for g in &mut self.glints {
            g.x = aw - g.x;
        }
        self.rag_mirrored();
    }

    /// The turn's (sx, sy) at `at` (`facing::turn_shape` over `turn_ms`), and the flip shown then.
    fn turn_at(&self, at: Instant) -> Option<((f32, f32), bool)> {
        if !self.os.composited() {
            return None;
        }
        let (t0, to) = self.turn?;
        let ms = self.mirror_cfg.turn_ms.max(1) as f32;
        let u = at.saturating_duration_since(t0).as_secs_f32() * 1000.0 / ms;
        let shown = if u >= crate::facing::TURN_SWAP_U { to } else { self.flip };
        crate::facing::turn_shape(u).map(|k| (k, shown))
    }

    /// Frame `i` as drawn in the pack (never mirrored), else the default sprite.
    fn raw_frame_or_default(&self, i: usize) -> Option<&Frame> {
        self.frames
            .get(i)
            .and_then(|f| f.as_ref())
            .or_else(|| self.fr(i))
            .or_else(|| self.frames.get(self.pack.frame(&self.pack.catalog.default_sprite).ok()?)?.as_ref())
    }

    /// Advance a turn: the art swaps edge-on (`facing::TURN_SWAP_U`), it ends at `turn_ms`.
    fn step_turn(&mut self, now: Instant) -> bool {
        let Some((t0, to)) = self.turn else { return false };
        // Anything else taking her over (a glitch, a teleport, a grab) ends it at once.
        if self.glitch.is_some() || self.teleport.is_some() || self.rag.is_some() || self.hidden {
            self.turn = None;
            self.set_flip(to);
            return true;
        }
        if !self.os.composited() {
            match crate::facing::turn_band(self.turn_frame) {
                Some((_, new)) => {
                    let shown = if new { to } else { !to };
                    if shown != self.flip {
                        self.set_flip(shown);
                    }
                }
                None => {
                    self.turn = None;
                    self.set_flip(to);
                }
            }
            return true;
        }
        let ms = now.saturating_duration_since(t0).as_secs_f32() * 1000.0;
        let full = self.mirror_cfg.turn_ms as f32;
        // The art swaps on the turn's own clock (stepped or not).
        let shown = self.turn_at(now).map_or(to, |t| t.1);
        if shown != self.flip {
            self.set_flip(shown);
        }
        if ms >= full {
            self.turn = None;
        }
        true
    }

    /// A looped list's frames: its entry, loop and exit (a plain list: all loop). Each part
    /// flattens once, as any steps do (mirroring, x2, per-frame ms and keys apply inside it);
    /// the cells and the outfit are asked of the whole, so one part missing is none of it.
    fn loop_seq(&self, l: Option<&Steps>) -> Option<Looped> {
        let parts = l?.parts();
        let [entry, body, exit] = parts.each_ref().map(|p| self.pack.flatten(p));
        let missing = parts.iter().zip([&entry, &body, &exit]).any(|(p, f)| !p.is_empty() && f.is_empty());
        if missing || body.is_empty() || ![&entry, &body, &exit].into_iter().all(|s| self.seq_ready(s)) {
            return None;
        }
        Some(Looped { entry, body, exit })
    }

    /// The loop on screen ends here without its exit: an interruption (a drag, a teleport,
    /// sleep) or a move (the exit is drawn for where she was).
    fn loop_cut(&self, m: Mood) -> bool {
        m == Mood::Sleepy || self.rag.is_some() || self.teleport.is_some() || !self.placement.same_spot(self.layer_place)
    }

    /// The mood layer goes on the animator (a loop that ended plays its exit unless cut).
    fn apply_layer(&mut self, m: Mood, now: Instant) {
        let (base, looping) = self.layer(m);
        let rests = self.art_rests(m);
        if self.loop_cut(m) {
            self.anim.cut(now);
        }
        self.layer_place = self.placement;
        self.anim.set_layer_looped(base, looping, rests, now);
    }

    fn autonomy_gap(&mut self) -> Duration {
        // Her energy's own gaps (BRIEF-alive S11: 5-9 / 7-12 / 12-25 s), after the first.
        if self.autonomy_started
            && let Some([lo, hi]) = self.pack.behaviour.energy.band(self.band()).gap_ms
        {
            return Duration::from_millis(self.rng.range(lo as f32, hi.max(lo) as f32) as u64);
        }
        let a = &self.pack.catalog.autonomy;
        let life = &self.pack.behaviour.life;
        let base = if self.autonomy_started {
            life.activity_gap_ms.unwrap_or(a.activity_gap_ms)
        } else {
            life.first_activity_ms.unwrap_or(a.first_activity_ms)
        };
        Duration::from_millis(((base as f32 * self.rng.range(0.75, 1.35)) as u64).max(500))
    }

    /// Base frame and loop for a mood, given where the avatar is (standing or perched).
    fn layer(&self, m: Mood) -> (usize, Option<Looped>) {
        let default = self.pack.frame(&self.pack.catalog.default_sprite).unwrap_or(0);
        // A strip variant on screen (a perch, a sleep): its own loops for every mood.
        if let Some(l) = self.art_layer(m) {
            return l;
        }
        if let Some(l) = self.dance_layer() {
            return l;
        }
        if let Some(i) = self.music_frame() {
            return (i, self.music_loop().filter(|s| s.first().map(|f| f.0) == Some(i)));
        }
        if let Some(i) = self.voice_layer() {
            return (i, None);
        }
        if let Some(i) = self.perch_sleep_frame(m) {
            return (i, None);
        }
        if self.sitting()
            && let Some(p) = self.perch_spec()
        {
            let id = p.moods.get(m.key()).unwrap_or(&p.base);
            return (self.pack.index.get(id).copied().unwrap_or(default), None);
        }
        if let Some(l) = self.brain_layer(m) {
            return l;
        }
        // Idle, low on energy: her tired face (the band's idle), else the mood's own.
        if m == Mood::Idle
            && let Some(t) = &self.pack.behaviour.energy.band(self.band()).idle
            && let Some(&b) = self.pack.index.get(&t.base)
        {
            return (b, self.loop_seq(t.r#loop.as_ref()));
        }
        let spec = self.spec(m);
        let base = spec.and_then(|s| self.pack.index.get(&s.base).copied()).unwrap_or(default);
        (base, self.loop_seq(spec.and_then(|s| s.r#loop.as_ref())))
    }

    /// Her idle beats here (borrowed from the pack: nothing cloned): hanging, the pack's hang
    /// fidgets; perched, its perch activities (none: one perch frame, §6.2); standing, the
    /// activities (her band's), her micro-fidgets (`life.fidgets`, her band's) and her idle poses
    /// (`life.poses`).
    fn activities(&self) -> Vec<&[crate::pack::Step]> {
        let b = &self.pack.behaviour;
        let (own, fidgets) = match self.activity_place() {
            ActivityPlace::Nothing => return Vec::new(),
            ActivityPlace::Hang => return b.brain.hang_fidgets.values().map(Vec::as_slice).collect(),
            ActivityPlace::Perch(p) => return p.activities.iter().map(Vec::as_slice).collect(),
            ActivityPlace::Stand(own, fidgets) => (own, fidgets),
        };
        own.iter().chain(fidgets).chain(b.life.poses.values()).map(Vec::as_slice).collect()
    }

    /// She has idle beats here (`activities`, without building the list: asked every tick).
    fn has_activities(&self) -> bool {
        match self.activity_place() {
            ActivityPlace::Nothing => false,
            ActivityPlace::Hang => !self.pack.behaviour.brain.hang_fidgets.is_empty(),
            ActivityPlace::Perch(p) => !p.activities.is_empty(),
            ActivityPlace::Stand(own, fidgets) => !own.is_empty() || !fidgets.is_empty() || !self.pack.behaviour.life.poses.is_empty(),
        }
    }

    /// Which idle beats are hers here (`activities`).
    fn activity_place(&self) -> ActivityPlace<'_> {
        let b = &self.pack.behaviour;
        if self.hanging() {
            return ActivityPlace::Hang;
        }
        // Standing clips would break a hang or a floor sit; a strip variant blinks on its own.
        if self.posed() || (!self.sitting() && !self.standing()) || self.art_strip().is_some() {
            return ActivityPlace::Nothing;
        }
        match self.perch_spec() {
            Some(p) if self.sitting() => ActivityPlace::Perch(p),
            _ => {
                let band = b.energy.band(self.band());
                let own = if band.activities.is_empty() { &b.activities } else { &band.activities };
                let fidgets = if band.fidgets.is_empty() { &b.life.fidgets } else { &band.fidgets };
                ActivityPlace::Stand(own, fidgets)
            }
        }
    }

    /// Hanging from a top bar or a window (the pack's `hang` pose).
    pub(super) fn hanging(&self) -> bool {
        matches!(self.placement, Placement::Pose { frame } if self.brain_pose("hang") == Some(frame))
    }

    /// Her energy's band now (mid without a brain or a time of day).
    pub(super) fn band(&self) -> crate::life::Band {
        self.brain.as_ref().and_then(|h| h.brain.band(h.bnow(Instant::now()))).unwrap_or(crate::life::Band::Mid)
    }

    pub fn set_mood(&mut self, m: Mood, now: Instant) {
        if m != Mood::Idle {
            self.music = None;
            self.music_stop_at = None;
        }
        let prev = self.mood;
        // Waking: a changed outfit goes on before any of her frames are picked (she wakes in it),
        // under the wake's cut (`outfit_wake`).
        if prev == Mood::Sleepy && m != prev {
            self.outfit_wake(now);
        }
        let shown_before = self.anim.frame();
        self.cutin_mood(prev, m, now);
        // NEEDS YOU while she's hidden under a fullscreen window: a desktop notification with
        // lachy's capri.png (he can't see her tag).
        if m == Mood::NeedsYou
            && prev != m
            && self.loaded
            && self.brain.as_ref().is_some_and(|h| h.fs != brainview::FsHide::Shown)
        {
            let image = self.stills.as_ref().and_then(|s| s.capri_path.clone());
            crate::notify::send(format!("{} // NEEDS YOU", self.name.to_uppercase()), "Waiting on you behind the fullscreen window.".into(), image);
        }
        // NEEDS YOU: she looks at him (his pointer).
        if m == Mood::NeedsYou && prev != m && self.mirror_cfg.own && self.loaded {
            let x = self.origin.0 + self.layout.ground_x;
            if let Some(r) = crate::facing::toward(x, self.brain_cursor().0, (crate::facing::DEAD_PX * self.layout.sf) as i32) {
                self.face(r, "needs_you", now, false);
            }
        }
        let mut seq: Seq = Vec::new();
        // The pools see the new mood (a sleep pool in or out). A strip variant has its own way
        // in and out: the mood's CapriCore entry/exit don't play over it.
        let was_strip = self.art_strip().is_some();
        let floor_strip_sleep = prev == Mood::Sleepy && m != prev && was_strip && self.placement == Placement::Ground;
        self.mood = m;
        self.art_sync(now);
        // Out of a lachy floor sleep: its drawn wake (it stands her in the bridge drawing).
        // A stretch due after the nap replaces it (one seam into the stretch, not two).
        let drawn_wake = floor_strip_sleep && self.art.floor_strip && self.art_transition("wake").is_some() && !self.stretch_pending(now);
        self.mood = prev;
        let to_strip = self.art_strip().is_some();
        // An arrival sequence (the launch intro) plays through; the mood's entry follows it.
        let arriving = self.arriving(now);
        // Out of her sleep lying on a window top: she sits up there a beat before anything
        // moves her.
        if prev == Mood::Sleepy && m != prev && self.perch_sleep_frame(prev).is_some() {
            self.waking_until = Some(now + arriveview::SIT_UP);
        }
        if !self.sitting() && !self.posed() {
            if m != prev
                && !was_strip
                && let Some(exit) = self.spec(prev).and_then(|s| s.exit.clone())
            {
                seq.extend(self.flat(&exit));
                // Out of her sleep: she stands up before anything moves her.
                if prev == Mood::Sleepy {
                    let ms: u64 = seq.iter().map(|s| s.1 as u64).sum();
                    self.waking_until = Some(now + Duration::from_millis(ms));
                }
            }
            if !to_strip && let Some(entry) = self.spec(m).and_then(|s| s.entry.clone()) {
                seq.extend(self.flat(&entry));
            }
        }
        self.apply_layer(m, now);
        if !seq.is_empty() && arriving {
            self.anim.then(seq, now);
        } else if !seq.is_empty() {
            self.anim.play(seq, now);
        } else if m != prev && !arriving {
            self.anim.stop_oneshot(now);
        }
        // A change of signal (its tone key: the colours are one red now) glitches, like
        // Capri's state bursts.
        // Speaking comes and goes with every reply; that alone is not worth a burst.
        let chatter = m == Mood::Talking || prev == Mood::Talking;
        // Into or out of her sleep: one light glitch on the swap frame, the tag whole, and the
        // family changes right after it (the wake, a stretch, the greeting) the same.
        let sleep_cut = m != prev && (m == Mood::Sleepy || prev == Mood::Sleepy);
        if sleep_cut && self.loaded && self.teleport.is_none() {
            self.art.quiet_seams = Some(now + QUIET_SEAMS);
            // Into a drawn sleep still decoding (~20-40 ms): the drawing before holds until it's
            // in, so the cut is straight into it (r39: a frame of the pack's floor sit first).
            let mut at = now;
            if m == Mood::Sleepy && to_strip && self.art_layer(m).is_none() && self.rag.is_none() && !arriving {
                self.anim.play(vec![(shown_before, SLEEP_DECODE_HOLD.as_millis() as u32)], now);
                self.art.cut_hold = Some(now + SLEEP_DECODE_HOLD);
                at = now + SLEEP_DECODE_HOLD;
            }
            match &mut self.rag {
                Some(r) => r.pending_glitch = r.pending_glitch.or(Some(GlitchKind::Seam)),
                None => self.glitch = Glitch::for_cut(Transition::Sleep, at, self.rng.next()),
            }
        } else if m != prev && !chatter && !drawn_wake && self.loaded && self.teleport.is_none() && self.status_of(m).key != self.status_of(prev).key {
            // A summon (into or out of NEEDS YOU): the big burst. Any other: the light seam (r42),
            // the tag's new word says it.
            let summon = m == Mood::NeedsYou || prev == Mood::NeedsYou;
            let t = if summon { Transition::Summon } else { Transition::Mood };
            match &mut self.rag {
                // Carried: kept (the strongest) and fired after the landing.
                Some(r) => r.pending_glitch = Some(if summon || r.pending_glitch == Some(GlitchKind::Big) { GlitchKind::Big } else { GlitchKind::Seam }),
                None => self.glitch = Glitch::for_cut(t, now, self.rng.next()),
            }
        }
        self.mood = m;
        if drawn_wake {
            self.art.floor_strip = false;
            self.play_drawn_wake(now);
        }
        let spec = self.spec(m).cloned();
        self.mood_then = spec
            .as_ref()
            .and_then(|s| s.then.as_ref())
            .and_then(|t| Some((now + Duration::from_millis(t.after_ms), Mood::parse(&t.mood)?)));
        let autonomous = spec.as_ref().map_or(m == Mood::Idle, |s| s.autonomy);
        self.next_activity = if autonomous && self.pack.catalog.autonomy.enabled && self.has_activities() {
            Some(now + self.autonomy_gap())
        } else {
            None
        };
        self.next_hop = spec.as_ref().and_then(|s| s.hop_every_ms).filter(|&p| p > 0).map(|p| now + jitter(&mut self.rng, p) / 2);
        if self.rag.is_some() {
            self.next_activity = None;
        }
        self.next_glitch = spec.as_ref().and_then(|s| s.glitch_every_ms).filter(|&p| p > 0).map(|p| now + jitter(&mut self.rng, p));
    }

    /// Re-apply the current mood's layer after the placement changed (no entry/exit).
    fn relayer(&mut self, now: Instant) {
        self.art.fits.borrow_mut().clear();
        self.art_sync(now);
        let before = self.anim.frame();
        self.apply_layer(self.mood, now);
        // An arrival sequence plays through the landing's relayer, a walk through its pool's
        // art coming in, a stand-up out of her sleep through the nap's end, a cut's hold.
        let holding = self.art.cut_hold.is_some_and(|t| now < t);
        if !self.arriving(now) && !self.brain_walking() && !self.waking(now) && !holding {
            self.anim.stop_oneshot(now);
        }
        self.lying_cut(before, now);
        let autonomous =
            self.music.is_none() && self.spec(self.mood).map_or(self.mood == Mood::Idle, |s| s.autonomy) && self.has_activities();
        let next = if autonomous { Some(now + self.autonomy_gap()) } else { None };
        self.next_activity = next;
    }

    /// `SA_HUD_PROF=1`: while the HUD moves, each frame's start and render time; when it
    /// settles, the frame intervals (missed: over 25 ms) and render times, in the log.
    fn hud_prof_note(&mut self, now: Instant, busy: bool) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("SA_HUD_PROF").is_some()) {
            return;
        }
        let v = self.hud_prof.get_or_insert_with(Vec::new);
        if busy || !v.is_empty() {
            v.push((now, now.elapsed().as_secs_f32() * 1000.0));
        }
        if busy || v.len() < 3 {
            if !busy {
                v.clear();
            }
            return;
        }
        let q = |mut x: Vec<f32>, f: f32| {
            x.sort_by(f32::total_cmp);
            x[((x.len() - 1) as f32 * f) as usize]
        };
        let gaps: Vec<f32> = v.windows(2).map(|w| w[1].0.duration_since(w[0].0).as_secs_f32() * 1000.0).collect();
        let r: Vec<f32> = std::mem::take(&mut *self.hud_paint.borrow_mut());
        let r = if r.is_empty() { vec![0.0] } else { r };
        elog!(
            "hud-prof: {} frames over {:.0} ms; interval p50 {:.1} p95 {:.1} max {:.1} ms, {} over 25 ms; frame (render+layout+paint) p50 {:.2} p95 {:.2} max {:.2} ms",
            v.len(),
            v.last().unwrap().0.duration_since(v[0].0).as_secs_f32() * 1000.0,
            q(gaps.clone(), 0.5),
            q(gaps.clone(), 0.95),
            q(gaps.clone(), 1.0),
            gaps.iter().filter(|&&g| g > 25.0).count(),
            q(r.clone(), 0.5),
            q(r.clone(), 0.95),
            q(r, 1.0)
        );
        v.clear();
    }

    fn status_of(&self, m: Mood) -> Status {
        let spec = self.spec(m);
        let key = spec.and_then(|s| s.tone.clone()).unwrap_or_default();
        Status {
            label: spec.and_then(|s| s.status.clone()).unwrap_or_else(|| m.default_status().into()),
            tone: self.pack.tone(spec.and_then(|s| s.tone.as_deref())),
            invert: spec.is_some_and(|s| s.invert),
            glyph: spec.and_then(|s| s.glyph.clone()).unwrap_or_else(|| "dot".into()),
            plate: spec.and_then(|s| s.plate.as_deref()).and_then(Plate::parse).unwrap_or_default(),
            key,
        }
    }

    fn hidden_reason(&self) -> Option<&'static str> {
        if self.parked.is_some() {
            Some("user")
        } else if self.brain.as_ref().is_some_and(|h| h.fs != brainview::FsHide::Shown) {
            Some("fullscreen")
        } else if !self.hidden {
            None
        } else if self.teleport.is_some() {
            Some("teleport")
        } else {
            Some("other")
        }
    }

    /// Her tag. While the Line waits for his key or a click (the desktop didn't hand her the
    /// keyboard), it says how to type.
    fn status(&self) -> Status {
        let mut s = self.status_now();
        if self.line.as_ref().is_some_and(|l| l.waiting) {
            s.label = format!("{} · {} TO TYPE", s.label, self.summon_label());
        }
        s
    }

    fn status_now(&self) -> Status {
        if let Some(s) = self.voice_status() {
            return s;
        }
        if let (Some(_), Some(spec)) = (&self.music, self.music_spec()) {
            return Status {
                label: spec.status.clone().unwrap_or_else(|| "LISTENING".into()),
                tone: self.pack.tone(spec.tone.as_deref()),
                invert: false,
                glyph: spec.glyph.clone().unwrap_or_else(|| "note".into()),
                plate: spec.plate.as_deref().and_then(Plate::parse).unwrap_or(Plate::Arrow),
                key: spec.tone.clone().unwrap_or_else(|| "music".into()),
            };
        }
        // Sulking (and her cold shoulder after it): the pack's sulk word, not ONLINE.
        if self.mood == Mood::Idle
            && self.brain.as_ref().is_some_and(|h| h.sulky())
            && let Some(ss) = &self.pack.behaviour.brain.sulk_status
        {
            return Status {
                label: ss.status.clone(),
                tone: self.pack.tone(ss.tone.as_deref()),
                invert: false,
                glyph: ss.glyph.clone().unwrap_or_else(|| "dot".into()),
                plate: Plate::default(),
                key: ss.tone.clone().unwrap_or_default(),
            };
        }
        let mut s = self.status_of(self.mood);
        if let Some((m, l)) = &self.label_override
            && *m == self.mood
        {
            s.label = l.clone();
        }
        if self.voice_wake_idle() && s.glyph == "dot" {
            s.glyph = "mic".into();
        }
        s
    }

    // ---- perch shadow ---------------------------------------------------------------

    /// Contact sliver for a perch: a dark band a few px thick on the window face right under
    /// the edge, under every column where the figure touches the edge (seat, thighs, the
    /// planted hand: opaque in the rows just above the line), widened by a pixel each side,
    /// minus the legs hanging in front. Each stretch tapers to 1 px at its ends (a soft
    /// contact, not a hard bar). 1-bit friendly: no dither. Avatar-local device px.
    fn shadow_rects(&self, frame: usize) -> Vec<ShapeRect> {
        let l = &self.layout;
        let Some(p) = self.perch_spec() else { return Vec::new() };
        let (Some(f), Some(seat)) = (self.fr(frame), l.seat_y) else { return Vec::new() };
        let thick = (p.sliver_px * l.sf).round() as i32;
        if thick <= 0 {
            return Vec::new();
        }
        let line = seat - l.avatar_y;
        let (w, h) = (f.mask.w as i32, f.mask.h as i32);
        let touch_rows = (line - (3.0 * l.sf).round() as i32).max(0)..line.min(h);
        let pad = l.sf.round().max(1.0) as i32;
        let mut under = vec![false; w as usize];
        for x in 0..w {
            if touch_rows.clone().any(|y| f.mask.get(x, y)) {
                for k in (x - pad).max(0)..=(x + pad).min(w - 1) {
                    under[k as usize] = true;
                }
            }
        }
        // Thickness per column: 1 px at a stretch's ends, `thick` from `ramp` px in.
        let ramp = (4.0 * l.sf).round().max(1.0) as i32;
        let mut depth = vec![0i32; w as usize];
        let mut x = 0;
        while x < w {
            if !under[x as usize] {
                x += 1;
                continue;
            }
            let a = x;
            while x < w && under[x as usize] {
                x += 1;
            }
            for c in a..x {
                let d = (c - a).min(x - 1 - c);
                depth[c as usize] = (1 + d * (thick - 1) / ramp).min(thick);
            }
        }
        let mut out = Vec::new();
        for y in line.max(0)..(line + thick).min(h) {
            let mut x = 0;
            let on = |x: i32| depth[x as usize] > (y - line) && !f.mask.get(x, y);
            while x < w {
                if !on(x) {
                    x += 1;
                    continue;
                }
                let s0 = x;
                while x < w && on(x) {
                    x += 1;
                }
                out.push((s0 as i16, y as i16, (x - s0) as u16, 1));
            }
        }
        out
    }

    /// Show, move or hide the contact shadow to match the placement.
    fn sync_shadow(&mut self) {
        let now = Instant::now();
        // None under an arrival's touchdown (a dark bar under the crouch's hand right after the
        // contact): it comes a beat after her pose is on screen, the pose's own.
        let settled = self.arrive.until.is_none_or(|t| now >= t + SHADOW_AFTER_ARRIVAL);
        let want = self.sitting() && self.loaded && !self.hidden && self.teleport.is_none() && settled && !self.quitting && self.press.is_none() && self.rag.is_none();
        // The resting frame of the current layer (music swaps the pose), else the perch base.
        let shown = self.anim.base();
        let base = Some(shown)
            .filter(|&i| self.pack.frames.get(i).is_some_and(|f| f.anchor.name == "seat"))
            .or_else(|| self.perch_spec().and_then(|p| self.pack.index.get(&p.base).copied()));
        let (Some(base), true) = (base, want) else {
            if self.shadow_at.take().is_some() {
                self.os.fx_unmap(SHADOW_LAYER);
                self.os.flush();
            }
            return;
        };
        let key = (base, self.mirrored(base));
        if self.shadow.as_ref().map(|s| s.0) != Some(key) {
            self.shadow = Some((key, self.shadow_rects(base)));
            if self.shadow_at.take().is_some() {
                self.os.fx_unmap(SHADOW_LAYER);
            }
        }
        let l = self.layout;
        let at = (self.applied.0 + l.avatar_x, self.applied.1 + l.avatar_y);
        if self.shadow_at != Some(at) {
            let rects = self.shadow.as_ref().map(|s| s.1.clone()).unwrap_or_default();
            let reshape = self.shadow_at.is_none();
            // Cut off at the window's bottom edge: the shadow falls on the window, not past it.
            let win = match self.placement {
                Placement::Perch { win, .. } => self.os.toplevel_rect(win),
                _ => None,
            };
            let h = win.map_or(l.geo.height as i32, |r| (r.y + r.h - at.1).clamp(1, l.geo.height as i32));
            let rgb = self.perch_spec().and_then(|p| u32::from_str_radix(p.sliver.trim_start_matches('#'), 16).ok()).unwrap_or(0x05060a);
            self.os.fx_under(SHADOW_LAYER, rgb, at, (l.geo.width as i32, h), reshape.then_some(&rects[..])).ok();
            self.shadow_at = Some(at);
        }
    }

    /// Unmap every effect layer (the shadow too).
    fn fx_hide_all(&mut self) {
        self.os.fx_hide();
        self.shadow_at = None;
        self.cover_on = false;
    }

    /// A drawn touchdown's red silhouette, server-painted over her as well: her window shows
    /// its old pixels inside a shape that grows until its present lands (r34: the bolt's
    /// stretch onto a lachy perch read as an empty edge, then a smear). Shape mode only.
    fn sync_cover(&mut self, shape: &[ShapeRect], size: (i32, i32), red: bool) {
        if !red {
            if std::mem::take(&mut self.cover_on) {
                self.os.fx_unmap(COVER_LAYER);
                self.os.flush();
            }
            return;
        }
        let l = self.layout;
        let at = (self.applied.0 + l.avatar_x, self.applied.1 + l.avatar_y);
        self.os.fx_set(COVER_LAYER, fx::BOLT_RED, at, size, shape).ok();
        self.os.flush();
        self.cover_on = true;
    }

    fn fx_hide_bolt(&self) {
        self.os.fx_unmap(BOLT_LAYER);
        self.os.flush();
    }

    // ---- timing -------------------------------------------------------------------

    fn hop_allowed(&self) -> bool {
        self.loaded
            && !matches!(self.placement, Placement::Perch { sit: true, .. } | Placement::Pose { .. })
            && self.press.is_none()
            && self.rag.is_none()
            && self.teleport.is_none()
            && self.music.is_none()
            // A loop's exit is drawn for where she is: no hop under it.
            && !self.anim.in_exit()
    }

    fn next_deadline(&self) -> Option<Instant> {
        let now = Instant::now();
        let mut t: Option<Instant> = None;
        let mut take = |d: Option<Instant>| {
            if let Some(d) = d {
                t = Some(t.map_or(d, |t| t.min(d)));
            }
        };
        take(self.anim.deadline());
        take(self.os.settle_due());
        // A press: a look at the button now and then, however still she is (`Os::press_lost`).
        take(self.os.press_due(self.press.is_some(), now));
        // A frame before each cut of her frames: a render that lays the next drawing
        // underneath (the look-ahead), so the cut's new outline never shows pixels the window
        // hasn't drawn (r43: a held wave frame cut to the next showed the SLEEPING tag of
        // seconds before and dashed edges along her arm for a frame).
        if let Some(d) = self.anim.deadline().filter(|&d| self.precut != Some(d) && !self.hidden) {
            take(Some(d.checked_sub(FRAME_FX).unwrap_or(d).max(now)));
        }
        take(self.kiss_deadline());
        take(self.art.deadline());
        take(self.dance_deadline());
        take(self.burst_deadline());
        take(self.voice_deadline(now));
        if !self.anim.busy()
            && let (Some(at), Some(due)) = (self.next_activity, self.restless.due())
        {
            take(Some(at.max(self.t_start + Duration::from_secs_f64(due.max(0.0)))));
        }
        take(self.mood_then.map(|m| m.0));
        if let Some(b) = &self.bubble {
            take(b.next_char);
            take(b.hide_at);
        }
        if let Some((t0, _)) = self.hearts {
            take(Some((now + FRAME_FX).min(t0 + Duration::from_millis(HEARTS_MS))));
        }
        take(self.reaction_until);
        take(self.perch_gone.map(|g| g.due()));
        take(self.quit_armed);
        take(self.first_words.map(|f| f.0));
        take(self.music_stop_at);
        if self.unpark_req.is_some() {
            take(Some(now));
        }
        take(self.hud_after.filter(|&t| t > now));
        take(self.motion_at.get());
        take(self.menu.map(|m| m.1));
        take(self.brain_look_due(now).map(|t| t.max(now)));
        take(self.signin.as_ref().map(|r| r.next(now)));
        if let Some(s) = &self.session {
            take(s.link.deadline(now));
            take(s.respawn_at);
            take(s.link.offline_for(now).map(|d| now + respawn_after().saturating_sub(d)));
        }
        if self.quit_requested {
            take(Some(now));
        }
        take(self.hint.as_ref().map(|h| h.1));
        take(self.input.as_ref().and_then(|i| i.esc_at).map(|t| t + ESC_AGAIN));
        take(self.prompt_ui.as_ref().map(|p| p.arm_at).filter(|&t| t > now));
        if self.glitch.is_some() {
            // As often as GPUI presents, so every presented frame has a new pattern.
            take(Some(now + FRAME_FAST));
        }
        if self.teleport.as_ref().is_some_and(|t| matches!(t.leg, Leg::Bolt(_))) {
            take(Some(now + FRAME_FAST));
        }
        take(self.next_glitch);
        if self.squash.is_some() || self.sliver.is_some() || self.turn.is_some() || self.arrive.unfold.is_some() || self.motion.lean.is_some() {
            take(Some(now + FRAME_FAST));
        }
        take(self.teleport.as_ref().and_then(|t| t.leave_until));
        take(self.arrive.red_until.filter(|&t| t > now));
        take(self.cutins.due());
        take(self.arrive.until.map(|t| t + SHADOW_AFTER_ARRIVAL).filter(|&t| t > now));
        // Glints: at their slice centres (fx::GLINT_STEPS per life), not a free-running tick;
        // a step waiting for company (GLINT_SLACK) at the end of its wait.
        let life_ms = self.pack.behaviour.life.sparkle_ms;
        match self.glint_wait {
            Some(t) => take(Some(t + GLINT_SLACK)),
            None => take(self.glints.iter().filter_map(|g| g.next_sample(now, life_ms)).min()),
        }
        take(self.next_glint);
        // One wake per pose step, at its slack's end (not one at the step and one after).
        match self.pose_wait {
            Some(t) => take(Some(t + POSE_SLACK)),
            None => take(self.pose_next_change(now).map(|t| t + POSE_SLACK)),
        }
        if self.music.is_some() {
            take(Some(now + NOTE_TICK));
            take(self.music.as_ref().and_then(|m| m.until));
        }
        if self.glide.is_some() {
            take(Some(now + FRAME_FAST));
        }
        if self.hosts_stale {
            take(Some(now + Duration::from_millis(250)));
        }
        if self.hop.is_some() {
            take(Some(now + FRAME_FAST));
        } else if self.hop_allowed() {
            take(self.next_hop);
        }
        take(self.brain_deadline(now));
        take(self.rag_deadline(now));
        take(self.follow_deadline(now));
        if self.swing_on() {
            take(self.brain.as_ref().and_then(|h| h.swing.as_ref()).map_or(Some(now), |s| Some(s.due)));
        }
        t
    }

    /// A body host of hers (`crate::host`).
    pub fn add_host(&mut self, h: crate::host::Host) {
        self.hosts.push(h);
    }

    pub fn set_fx_hosts(&mut self, fx: Vec<crate::host::FxHost>) {
        self.fx_hosts = fx;
    }

    /// She moved to another host: it shows her, the others nothing. The monitors changed:
    /// a dormant host for each new one, the hosts of the ones gone closed.
    fn hosts_sync(&mut self, cx: &mut Context<Self>) {
        crate::host::fx_hosts_sync(cx, &self.os, &mut self.fx_hosts);
        if self.hosts.is_empty() {
            return;
        }
        if std::mem::take(&mut self.hosts_stale) {
            let gone = self.os.hosts_gone();
            for (id, _, w) in self.hosts.iter().filter(|h| gone.contains(&h.0)) {
                elog!("synaps-avatar: body host 0x{id:x} closed (its monitor went away)");
                w.update(cx, |_, window, _| window.remove_window()).ok();
            }
            self.hosts.retain(|h| !gone.contains(&h.0));
            let me = cx.entity();
            let size = (self.layout.win_w, self.layout.win_h);
            for m in self.os.hosts_wanted() {
                match crate::host::open_dormant(cx, &self.os, &me, &m, size, self.layout.sf) {
                    Some(h) => self.hosts.push(h),
                    None => self.hosts_stale = true,
                }
            }
            let fx = std::mem::take(&mut self.fx_hosts);
            crate::host::close_fx_hosts(cx, fx);
            self.fx_hosts = crate::host::open_fx_hosts(cx, &self.os, self.layout.sf);
            // Where she is now picks the host (hers may be gone).
            self.applied = (i32::MIN, i32::MIN);
            self.apply_offset(Instant::now());
        }
        if let Some(active) = self.os.take_host_change() {
            for (id, v, _) in &self.hosts {
                v.update(cx, |h, cx| {
                    h.active = *id == active;
                    cx.notify();
                })
                .ok();
            }
            cx.notify();
        }
    }

    fn schedule(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        self.hosts_sync(cx);
        // A pool in or out by a path that didn't relayer (a move along, a teleport's target).
        if self.art_sync(now) && self.loaded && self.layer(self.mood).0 != self.anim.base() {
            self.relayer(now);
        }
        self.art_seam(now);
        self.art_fetch(cx);
        self.cutin_fetch(cx);
        self.sync_shadow();
        self.sync_pointer_watch();
        self.tray_sync();
        if self.os.fx_take_dirty() {
            cx.notify();
        }
        self.ticker.set(self.next_deadline());
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        self.view_ticks += 1;
        // A press whose release never reached her (a grab elsewhere took it): the server has
        // had the button up a while, so it ends here, as a release would (`Os::press_lost`).
        if self.os.press_lost(self.press.is_some(), now) {
            elog!("synaps-avatar: press lost (the button is up, no release came)");
            self.press_lost(now);
        }
        // An input region or a move held apart from the other (`Os::settle`), first: a move
        // this tick then waits out a region sent now. Her drag in hand (a press, a scripted
        // drag) moves at once and holds her region until it ends.
        self.os.set_held(self.press.is_some(), self.rag_script_held());
        self.os.settle().ok();

        if self.sliver.is_some_and(|t| now.saturating_duration_since(t) > SLIVER) {
            self.sliver = None;
        }
        let before = self.anim.frame();
        let mut dirty = self.anim.tick(now);
        if let Some(d) = self.anim.deadline()
            && self.precut != Some(d)
            && now + FRAME_FX >= d
        {
            self.precut = Some(d);
            dirty |= now < d && !self.hidden && self.anim.frame_at(d) != self.anim.frame();
        }
        self.voice_keepalive(now, cx);
        if dirty {
            self.lying_cut(before, now);
        }
        dirty |= self.step_kiss(now);
        dirty |= self.art_tick(now);
        dirty |= self.dance_tick(now);
        self.burst_tick(now);
        dirty |= self.voice_tick(now, cx);
        dirty |= self.step_turn(now);
        if let Some((at, m)) = self.mood_then
            && at <= now
        {
            self.set_mood(m, now);
            dirty = true;
        }
        if self.band_relayer && self.mood == Mood::Idle && !self.anim.busy() && !self.asleep() && self.rag.is_none() && self.teleport.is_none() {
            self.band_relayer = false;
            self.relayer(now);
            dirty = true;
        }
        // Her idle beats (`life::Restless`): every few seconds, a tangent now and then, none
        // while her session works, a holder is up or she sleeps. `next_activity` arms them (an
        // autonomous mood with beats here) and holds them off (a reaction, a click).
        // The cheap checks first: an idle animation, and a beat due or `RESTLESS_LOOK` since
        // what keeps her still was last looked at (a hold coming and going between beats).
        let rt = self.restless_secs(now);
        // Due: a beat's time has come, or nothing is scheduled outside a hold (the first one).
        // In a hold nothing is: what ends it is looked at every `RESTLESS_LOOK`.
        let due = self.next_activity.is_some_and(|at| at <= now) && self.restless.due().map_or(!self.restless.holding(), |d| d <= rt);
        if !self.anim.busy() && (due || self.restless_seen.is_none_or(|t| now.saturating_duration_since(t) >= RESTLESS_LOOK)) {
            self.restless_seen = Some(now);
            let quiet = self.restless_quiet();
            let gap = self.restless_gap();
            if self.restless.poll(rt, quiet, gap)
                && self.next_activity.is_some_and(|at| at <= now)
                && let Some(beat) = self.restless.pick(rt)
            {
                self.restless_beat(beat, rt, gap, now);
                dirty = true;
            }
        }
        let mut typed_out = false;
        let mut stream = false;
        if let Some(b) = &mut self.bubble {
            stream = b.stream;
            if let Some(at) = b.next_char
                && at <= now
            {
                // A stream keeps pace with the text as it arrives.
                let step = if b.stream { ((b.text.len() - b.shown) / 6).max(b.per_tick) } else { b.per_tick };
                // Not into a line its box doesn't hold yet: that waits for the box to grow.
                b.shown = b.typed_to((b.shown + step).min(b.text.len()), now);
                dirty = true;
                if b.shown == b.text.len() {
                    b.next_char = None;
                    typed_out = true;
                    if !b.more {
                        b.hide_at = Some(now + hold_for(b.text.len()));
                    }
                } else {
                    b.next_char = Some(now + TYPE_TICK);
                }
            }
            if let Some(at) = b.hide_at
                && at <= now
            {
                if b.stream {
                    // The last reply stays behind the chip; unseen, it leaves a strip.
                    b.collapsed = true;
                    b.hide_at = None;
                    let (turn, text) = (b.turn, b.text.clone());
                    self.reply_missed(turn, &text);
                } else {
                    self.bubble = None;
                }
                dirty = true;
            }
        }
        // Keep SPEAKING up a beat after the last word, then settle.
        if typed_out && !stream && self.mood == Mood::Talking {
            self.mood_then = Some((now + Duration::from_millis(1_400), Mood::Idle));
        }
        if let Some((t0, _)) = self.hearts {
            dirty = true;
            if now.duration_since(t0) >= Duration::from_millis(HEARTS_MS) {
                self.hearts = None;
            }
        }
        if let Some(t) = self.reaction_until
            && t <= now
        {
            self.reaction_until = None;
            dirty = true;
        }
        if self.hud_after.is_some_and(|t| t <= now) {
            self.hud_after = None;
            dirty = true;
        }
        if let Some((_, until)) = self.menu
            && until <= now
        {
            self.menu = None;
            dirty = true;
        }
        if self.hint.as_ref().is_some_and(|h| h.1 <= now) {
            self.hint = None;
            dirty = true;
        }
        // One Escape during a turn: the field closes when the second didn't come.
        if self.input.as_ref().and_then(|i| i.esc_at).is_some_and(|t| t + ESC_AGAIN <= now) {
            self.close_input(true);
            dirty = true;
        }
        if self.prompt_ui.as_ref().is_some_and(|p| p.arm_at <= now && p.arm_at + FRAME_FAST > now) {
            dirty = true;
        }
        if let Some(s) = &self.session
            && !s.closing
            && (s.respawn_at.is_some_and(|t| t <= now) || s.link.offline_for(now).is_some_and(|d| d >= respawn_after()))
        {
            self.respawn(now, cx);
            dirty = true;
        }
        if self.quit_requested && !self.quitting {
            self.quit_requested = false;
            self.vanish_quit(now);
            dirty = true;
        }
        if let Some(why) = self.unpark_req.take() {
            dirty |= self.unpark(why, now, cx);
        }
        if self.music_stop_at.is_some_and(|t| now >= t) {
            self.music_off(now);
            dirty = true;
        }
        let ready = self.loaded && self.mood == Mood::Idle && self.parked != Some(false);
        if MusicOn::player_due(self.player.playing, self.music.as_ref(), ready, self.rag.is_some()) {
            let p = self.player;
            self.playback(p, now);
            dirty = true;
        }
        if self.quit_armed.is_some_and(|t| now >= t) {
            self.quit_armed = None;
            dirty = true;
        }
        // The HUD's next motion step (render books the next one).
        if self.motion_at.get().is_some_and(|t| now >= t) {
            self.motion_at.set(None);
            dirty = true;
        }
        if let Some(acts) = self.session.as_mut().map(|s| s.link.tick(now)) {
            self.run_acts(acts);
            // Her model's credentials, when due: a small file, on its own schedule (`creds`).
            let news = self.session.as_mut().and_then(|s| {
                let q = s.link.creds_due(now)?;
                let (c, again, model_set) = crate::creds::check(&q);
                s.link.set_synaps_model(model_set);
                Some(s.link.set_creds(c, again, now))
            });
            // A login since (his terminal's `synaps login`): the open Settings page sees it.
            if news == Some(true) {
                self.brain_news(cx);
            }
            let before = self.mood;
            self.sync_body(now);
            dirty |= self.mood != before;
        }
        // A sign-in to another account (his terminal's): the open Brain screen's look sees it.
        self.brain_look_tick(now, cx);
        // Hers, from the Brain screen: what Synaps says.
        self.sign_in_tick(now, cx);

        // Effects.
        if let Some(g) = self.glitch {
            dirty = true;
            if g.done(now) {
                self.glitch = None;
                self.glitch_done(now, cx);
            }
        }
        if let Some(at) = self.next_glitch
            && at <= now
        {
            if self.glitch.is_none() && self.teleport.is_none() && self.loaded {
                self.glitch = Some(Glitch::new(GlitchKind::Burst, now, self.rng.next()));
                dirty = true;
            }
            let p = self.spec(self.mood).and_then(|s| s.glitch_every_ms).filter(|&p| p > 0);
            self.next_glitch = p.map(|p| now + jitter(&mut self.rng, p));
        }
        if let Some(t0) = self.squash {
            dirty = true;
            if self.squash_at(t0, now).is_none() {
                self.squash = None;
                self.arrive.squash_end = None;
            }
        }
        let life_ms = self.pack.behaviour.life.sparkle_ms;
        if !self.glints.is_empty() {
            self.glints.retain(|g| g.scale(now, life_ms).is_some());
        }
        if let Some(at) = self.next_glint
            && at <= now
        {
            self.spawn_glints(now);
        }
        if self.teleport.as_ref().is_some_and(|t| matches!(t.leg, Leg::Vanish) && t.leave_until.is_some_and(|u| u <= now)) {
            self.vanish_done(now);
            dirty = true;
        }
        dirty |= self.step_teleport(now);
        if let Some(Leg::Bolt(t0)) = self.teleport.as_ref().map(|t| t.leg) {
            self.intro_bolt_drawn(now.saturating_duration_since(t0), cx);
        }
        if self.music.as_ref().and_then(|m| m.until).is_some_and(|u| u <= now) {
            self.music_off(now);
            dirty = true;
        }

        // Window offset: the attention hop moves the window, no redraw.
        if let Some(at) = self.next_hop
            && at <= now
            && self.hop.is_none()
        {
            if self.hop_allowed() {
                self.hop = Some(now);
            }
            let p = self.spec(self.mood).and_then(|s| s.hop_every_ms).filter(|&p| p > 0);
            self.next_hop = p.map(|p| now + jitter(&mut self.rng, p));
        }
        if let Some(t0) = self.hop
            && fx::hop(now.duration_since(t0), 1.0).is_none()
        {
            self.hop = None;
        }
        dirty |= self.check_perch_gone(now);
        dirty |= self.rag_follow_due();
        dirty |= self.rag_tick(now);
        dirty |= self.swing_tick(now);
        if self.loaded {
            dirty |= self.brain_tick(now);
        }
        if self.first_words.is_some_and(|f| f.0 <= now) {
            dirty |= self.first_words_try(now);
        }
        self.apply_offset(now);
        self.panels_follow(cx);
        let costly = self.os.redraw_costly();
        if !costly {
            self.update_notes(now);
            self.update_glints(now);
        }
        self.update_marker(now);
        // Any redraw draws the current pose (render latches it); a pose step alone waits
        // POSE_SLACK for company.
        let pose = self.pose_at(now);
        // Her bend toward the pointer eases over 0.6-0.9 s: every step is drawn (waiting for
        // company held it back until it was over, r42).
        if pose.bend != self.pose_last.bend || pose.bend_hair != self.pose_last.bend_hair {
            dirty = true;
        }
        if pose != self.pose_last && !dirty {
            // Since when this pose has held (20 ms steps back): the step's time, even when
            // this tick is the first to see it.
            if self.pose_wait.is_none() {
                let held = (1..=20)
                    .map_while(|k| now.checked_sub(Duration::from_millis(20 * k)))
                    .take_while(|&t| self.pose_at(t) == pose)
                    .last();
                self.pose_wait = Some(held.unwrap_or(now));
            }
            let since = self.pose_wait.unwrap_or(now);
            dirty = now.saturating_duration_since(since) + Duration::from_millis(20) >= POSE_SLACK;
        }
        // Where every redraw is a full present, a glint step rides the next frame drawn anyway
        // (the breath and blink steps) and waits GLINT_SLACK at most.
        let glint_step = costly && self.glint_step_due(now);
        if glint_step && !dirty {
            let since = *self.glint_wait.get_or_insert(now);
            dirty = now.saturating_duration_since(since) + Duration::from_millis(20) >= GLINT_SLACK;
        }
        // Latched here, not in render: a wait left set until GPUI got round to rendering
        // was a past deadline (it spun ~900 ticks/s).
        if dirty || pose == self.pose_last {
            self.pose_last = pose;
            self.pose_wait = None;
        }
        if dirty || !glint_step {
            self.glint_wait = None;
        }
        // Notes ride the frames drawn anyway too, and move at least every fourth note tick
        // (6 fps; X11 without a compositor moves them at 25 without a redraw). Measured in the rig: music at 12 fps
        // drew 500 frames a minute (1.3 % CPU), the same idle without it 186.
        if costly && !dirty && self.music.is_some() && now.saturating_duration_since(self.notes_at) + Duration::from_millis(5) >= 4 * NOTE_TICK {
            dirty = true;
        }
        if costly && dirty {
            self.update_notes(now);
            self.update_glints(now);
        }
        // Effects painted in her own window (no effect surfaces on this desktop) need a frame.
        if dirty || self.os.fx_take_dirty() {
            cx.notify();
        }
        self.schedule(cx);
    }

    fn spawn_glints(&mut self, now: Instant) {
        let [lo, hi] = self.pack.behaviour.energy.band(self.band()).sparkle_every_ms.unwrap_or(self.pack.behaviour.life.sparkle_every_ms);
        if hi == 0 || self.pack.behaviour.life.sparkle_ms == 0 {
            self.next_glint = None;
            return;
        }
        // One at a time on an even beat (r32: pairs and long random gaps left dead stretches);
        // when she can't show one now, soon again rather than a whole gap later.
        let gap = (self.rng.range(lo as f32, hi.max(lo) as f32) as u64).max(250);
        self.next_glint = Some(now + Duration::from_millis(GLINT_RETRY_MS));
        if !self.loaded || self.hidden || self.teleport.is_some() || self.rag.is_some() || self.arriving(now) || self.glitch.is_some() || self.turn.is_some() {
            return;
        }
        let n = self.frame_or_default(self.shown_frame()).map_or(0, |f| f.glints.len());
        if n == 0 {
            return;
        }
        // A point where all of it stays on the hair (a few tries; else none this beat).
        let sf = self.layout.sf;
        let tries: Vec<(usize, f32, f32, f32)> = (0..6)
            .map(|_| {
                let (i, spin) = (self.rng.pick(n), self.rng.range(-0.25, 0.25));
                let travel = self.rng.range(6.0, 10.0) * sf;
                let dir = if self.rng.range(0.0, 1.0) < 0.5 { -1.0 } else { 1.0 };
                (i, spin, travel * dir, self.rng.range(8.0, 9.5) * sf)
            })
            .collect();
        let Some(f) = self.frame_or_default(self.shown_frame()) else { return };
        let pick = tries.into_iter().map(|(i, spin, travel, size)| {
            let (x, y) = f.glints[i];
            Glint {
                t0: now,
                x: x as f32,
                y: y as f32,
                // Big enough to read over her hair's own glitter, a quarter under main's.
                size,
                spin,
                // A little travel along its long arm (the strand it sits on).
                drift: (spin.cos() * travel, spin.sin() * travel),
                live: false,
            }
        });
        let fits = |g: &Glint| g.reach().iter().all(|&(x, y)| f.mask.get(x.round() as i32, y.round() as i32));
        if let Some(g) = pick.into_iter().find(fits) {
            self.next_glint = Some(now + Duration::from_millis(gap));
            self.glints.push(g);
        }
    }

    /// The vanish is over (its glitch, or a drawn leave): the bolt, or straight there.
    fn vanish_done(&mut self, now: Instant) {
        let Some(tp) = &mut self.teleport else { return };
        tp.leave_until = None;
        let (to, place, seed, no_bolt) = (tp.to, tp.place, tp.seed, tp.no_bolt);
        if no_bolt {
            // Vanished: appear there at once, the landing glitch reassembles her.
            self.land(to, place, now);
            self.hidden = false;
            self.glitch = Some(self.land_glitch(now, seed));
            self.arrive_appeared(now);
            if let Some(tp) = &mut self.teleport {
                tp.moved = true;
                tp.leg = Leg::Appear;
            }
            return;
        }
        self.hidden = true;
        // In the bolt nothing of her shows: a changed outfit goes on here.
        self.outfit_swap("teleport", now);
        let from = self.center_root(self.origin);
        let to = self.center_root(to);
        let bolt = Bolt::new(from, to, seed ^ 0xb017_5eed, 220.0 * self.layout.sf);
        if let Some(tp) = &mut self.teleport {
            tp.bolt = Some(bolt);
            tp.leg = Leg::Bolt(now);
        }
    }

    fn glitch_done(&mut self, now: Instant, cx: &mut Context<Self>) {
        if self.quitting {
            self.quit(cx);
            return;
        }
        if self.parked == Some(false) {
            self.parked_done(cx);
            return;
        }
        let Some(leg) = self.teleport.as_ref().map(|t| t.leg) else { return };
        match leg {
            Leg::Vanish => self.vanish_done(now),
            Leg::Appear => {
                self.teleport_done(now);
                if self.placement == Placement::Ground {
                    state::save_ground(self.ground());
                }
            }
            Leg::Bolt(_) => {}
        }
    }

    /// The bolt leg of a teleport. True if the view must redraw.
    fn step_teleport(&mut self, now: Instant) -> bool {
        let Some(tp) = &mut self.teleport else { return false };
        let Leg::Bolt(t0) = tp.leg else { return false };
        let u = now.duration_since(t0).as_secs_f32() * 1000.0 / fx::BOLT_MS;
        let (to, place, mut moved, seed) = (tp.to, tp.place, tp.moved, tp.seed);
        let mut redraw = false;
        // Onto a window top in a drawn pose (lachy's perch): she is there, its red silhouette,
        // from the moment the bolt reaches her (no stretch of bare trail before she forms).
        // A frame before, it is painted (still outside her shape): when the shape takes it in,
        // the screen has it already (no dark first frame).
        let mut early = false;
        let quiet = self.teleport.as_ref().is_some_and(|t| t.quiet);
        let pre = FRAME_FX.as_secs_f32() * 1000.0 / fx::BOLT_MS;
        if (fx::BOLT_ARRIVE - pre..fx::BOLT_LAND).contains(&u) && self.hidden && !quiet && self.arrive.pending() && matches!(place, Placement::Perch { sit: true, .. }) {
            if !moved {
                moved = true;
                if let Some(tp) = &mut self.teleport {
                    tp.moved = true;
                }
                self.land(to, place, now);
            }
            if self.drawn_touchdown(now) {
                early = u >= fx::BOLT_ARRIVE;
                self.arrive.prepaint = !early;
                redraw = true;
            }
        }
        // The trail is short and closing in: the landing glitch starts under it.
        if (u >= fx::BOLT_LAND || early) && self.hidden {
            self.hidden = false;
            self.arrive.prepaint = false;
            self.glitch = Some(self.land_glitch(now, seed));
            if self.teleport.as_ref().is_some_and(|t| t.quiet) {
                self.sliver = Some(now);
            }
            if !moved {
                moved = true;
                if let Some(tp) = &mut self.teleport {
                    tp.moved = true;
                }
                self.land(to, place, now);
            }
            self.arrive_appeared(now);
            redraw = true;
        }
        // The trail has drained into her: the landing glitch finishes the teleport.
        if u >= fx::BOLT_END {
            self.fx_hide_bolt();
            if self.glitch.is_none() {
                // The landing already finished (a stalled frame): done.
                self.teleport_done(now);
                if self.placement == Placement::Ground {
                    state::save_ground(self.ground());
                }
            } else if let Some(tp) = &mut self.teleport {
                tp.leg = Leg::Appear;
            }
            return true;
        }
        let Some(tp) = &self.teleport else { return redraw };
        if let Some(b) = &tp.bolt {
            let (bx, by, bw, bh) = b.bbox();
            let o = (bx, by);
            // One plain red layer, nothing else (LOCKED #1). A passive move draws a short
            // thin shard instead of the full strike (r7: the zig-zag was the loudest frame).
            let poly = if tp.quiet { b.streak(u, 90.0 * self.layout.sf, 6.0 * self.layout.sf) } else { b.frame(u) };
            self.os.fx_set(BOLT_LAYER, fx::BOLT_LINE, o, (bw, bh), &fx::bolt_rects(&poly, o)).ok();
            self.os.flush();
        }
        if u >= fx::BOLT_ARRIVE && !moved {
            if let Some(tp) = &mut self.teleport {
                tp.moved = true;
            }
            self.land(to, place, now);
        }
        redraw
    }

    /// Land at the teleport target (window moved while the body is hidden).
    /// `arrive` where she appears (a teleport's landing, a placed move, a drop-in): her window
    /// goes there at once (`Os::move_now`), never held for her input region.
    fn land(&mut self, to: (i32, i32), place: Placement, now: Instant) {
        self.landing = true;
        self.arrive(to, place, now);
    }

    fn arrive(&mut self, to: (i32, i32), place: Placement, now: Instant) {
        let was_sitting = self.sitting();
        self.placement = place;
        self.set_origin(to);
        match place {
            Placement::Perch { win, .. } => self.os.set_target(win),
            _ => self.os.set_target(0),
        }
        if was_sitting != self.sitting() || self.brain.is_some() {
            self.relayer(now);
        }
        // Set down somewhere (not by a brain move: its landing knows what she came for; not at
        // a walk's end: she stops facing the way she walked):
        // near a monitor's edge she faces into the screen; perched, the window's middle.
        if self.mirror_cfg.own && self.loaded && !self.brain_in_flight() && !self.brain_walking() {
            let l = self.layout;
            let (x, y) = (to.0 + l.ground_x, to.1 + l.ground_y);
            let dead = (crate::facing::DEAD_PX * l.sf) as i32;
            let m = self.os.monitor_at(x, y - 1);
            let face = crate::facing::inward(x, m.x, m.w).or_else(|| match place {
                Placement::Perch { win, .. } => self.os.toplevel_rect(win).and_then(|r| crate::facing::toward(x, r.x + r.w / 2, dead)),
                _ => None,
            });
            if let Some(r) = face {
                self.face(r, "arrive", now, false);
            }
        }
    }

    fn center_root(&self, o: (i32, i32)) -> (f32, f32) {
        let l = &self.layout;
        ((o.0 + l.avatar_x) as f32 + l.geo.width as f32 / 2.0, (o.1 + l.avatar_y) as f32 + l.geo.height as f32 * 0.55)
    }

    // ---- commands -------------------------------------------------------------------

    pub fn apply(&mut self, cmd: Command, cx: &mut Context<Self>) -> String {
        let now = Instant::now();
        // While she is carried: placing commands are refused; in the air or landing, the rag
        // gives way first. hide/quit always win.
        if self.rag.is_some() {
            let places = matches!(cmd, Command::Pos(..) | Command::Perch { .. } | Command::Unperch | Command::Drop);
            if places && self.rag_held() {
                // `drop` is a release: a press of his that held her and whose release never
                // reached her ends here, as a lost one does (`press_ends`); a scripted hold is
                // refused.
                let e = if matches!(cmd, Command::Drop) { press_ends(self.press.as_ref(), Ender::Drop) } else { Ends::Nothing };
                if e != Ends::Nothing {
                    self.press_lost(now);
                    cx.notify();
                    self.schedule(cx);
                }
                return drop_reply(e).into();
            }
            if places || matches!(cmd, Command::Hide | Command::Quit) {
                self.rag_cancel(now);
            }
        }
        // His own icon put in or taken out: read again with settings.toml.
        if matches!(cmd, Command::SettingsReload) {
            self.icon_reload();
        }
        let reply = match cmd {
            Command::Mood(m) => {
                self.set_mood(m, now);
                "ok".into()
            }
            Command::Gallery => {
                let mut clips: Vec<&str> = self.pack.catalog.clips.iter().map(|c| c.id.as_str()).collect();
                clips.sort_unstable();
                let moods: Vec<&str> = crate::anim::Mood::ALL.iter().map(|m| m.key()).collect();
                serde_json::json!({
                    "moods": moods,
                    "clips": clips,
                    "poses": self.pack.poses.len(),
                    "frames": self.pack.index.len(),
                })
                .to_string()
            }
            Command::Clip(id) => {
                let steps = [crate::pack::Step::Clip(id.clone())];
                let seq = self.flat(&steps);
                if seq.is_empty() {
                    match self.pack.frame(&id) {
                        // Never a frame the outfit she wears doesn't draw (`Pack::wears`).
                        Ok(i) if !self.pack.wears(i) => format!("error: `{id}` isn't drawn in the outfit she wears (`{}`)", self.pack.outfit_id()),
                        Ok(i) => {
                            self.anim.play(vec![(i, 1_500)], now);
                            "ok (frame)".into()
                        }
                        Err(_) => format!("error: no clip, action or frame `{id}`"),
                    }
                } else {
                    self.anim.play(seq, now);
                    "ok".into()
                }
            }
            Command::Say(text) => {
                self.say(text, now);
                "ok".into()
            }
            Command::Pos(x, y, instant) => {
                let o = Self::clamp(&self.os, &self.layout, (x - self.layout.ground_x, y - self.layout.ground_y));
                let (dx, dy) = (o.0 - self.origin.0, o.1 - self.origin.1);
                self.home = (o.0 + self.layout.ground_x, o.1 + self.layout.ground_y);
                if instant || !self.loaded || dx * dx + dy * dy < 48 * 48 {
                    self.teleport = None;
                    self.hidden = false;
                    self.fx_hide_bolt();
                    self.land(o, Placement::Ground, now);
                    state::save_ground(self.ground());
                } else {
                    self.start_teleport(o, Placement::Ground, now);
                }
                format!("ok {} {}", self.home.0, self.home.1)
            }
            Command::Perch { sit, win } => match self.perch(sit, win, now) {
                Ok(r) => format!("ok perch 0x{:x} {} {} {}x{}", r.id, r.x, r.y, r.w, r.h),
                Err(e) => format!("error: {e}"),
            },
            Command::Menu => {
                self.brain_touch(crate::brain::Touch::Menu);
                self.menu = Some((self.head_point(), now + Duration::from_secs(8)));
                "ok".into()
            }
            Command::MenuPick(item) => self.menu_do(item, crate::menu::Via::Tray, cx),
            Command::TrayOpen => self.tray_open(cx),
            Command::Drop => {
                if self.teleport.is_some() {
                    "error: teleporting".into()
                } else {
                    if matches!(self.placement, Placement::Perch { .. }) {
                        let was_sitting = self.sitting();
                        self.placement = Placement::Ground;
                        self.os.set_target(0);
                        if was_sitting {
                            self.relayer(now);
                        }
                    }
                    self.drop_here(now);
                    match self.placement {
                        Placement::Perch { win, dx, .. } => format!("ok perch 0x{win:x} dx {dx}"),
                        _ => "ok ground".into(),
                    }
                }
            }
            Command::Stack => {
                let stack: Vec<_> = self.os.stack().into_iter().map(|(r, e)| serde_json::json!([format!("0x{:x}", r.id), r.x, r.y, r.w, r.h, e])).collect();
                let areas: Vec<_> = self.os.work_areas().into_iter().map(|m| serde_json::json!([m.x, m.y, m.w, m.h])).collect();
                serde_json::json!({ "stack": stack, "areas": areas }).to_string()
            }
            Command::Unperch => {
                if matches!(self.placement, Placement::Perch { .. }) {
                    self.fall("unperch", now);
                    "ok".into()
                } else {
                    "error: not perched".into()
                }
            }
            Command::Shape => {
                let h = self.shape_hist.borrow();
                serde_json::json!({ "composited": self.os.composited(), "input": self.last_shape.borrow().0, "bounding": self.last_shape.borrow().1, "before": [h[0], h[1]] }).to_string()
            }
            Command::State => {
                let reader = self.reader.as_ref().and_then(|(h, xid, _)| h.read_with(cx, |r, _| (*xid, r.scroll_info(), r.buttons())).ok());
                let line = self.line_json(cx);
                let s = self.state_json(reader);
                match serde_json::from_str::<serde_json::Value>(&s) {
                    Ok(mut v) => {
                        v["line"] = line;
                        v["unread"] = serde_json::json!(self.unseen.strip.as_ref().map(|u| serde_json::json!({ "n": u.n, "text": u.text, "refused": u.refused, "shown": self.unread_shown().is_some() })));
                        v["voice"] = self.voice_state_json();
                        v.to_string()
                    }
                    Err(_) => s,
                }
            }
            Command::Hide => {
                self.park(now);
                "ok hidden".into()
            }
            Command::Show => {
                if self.unpark("show", now, cx) { "ok shown".into() } else { "ok (not hidden)".into() }
            }
            Command::Quit => {
                self.quit(cx);
                "bye".into()
            }
            Command::Face(to) => {
                let right = to.unwrap_or(!self.facing_right());
                self.face(right, "ctl", now, false);
                format!("ok facing={}", if right { "right" } else { "left" })
            }
            Command::Glitch => {
                match &mut self.rag {
                    Some(r) => r.pending_glitch = Some(GlitchKind::Big),
                    None => self.glitch = Some(Glitch::new(GlitchKind::Big, now, self.rng.next())),
                }
                "ok".into()
            }
            Command::Drag(ops) => self.drag_cmd(ops, now),
            Command::Art { pool, id } => self.art_force(&pool, &id, now),
            Command::Intro { skip } => self.intro_command(skip, now, cx),
            Command::Walk(x, scoot) => self.walk_to(x, scoot, now),
            Command::Music(on, bpm) => {
                if on {
                    match self.music_on(now, None) {
                        Ok(()) => {
                            if let Some(m) = &mut self.music {
                                m.bpm = bpm.or(m.bpm);
                            }
                            self.dance_decide(now);
                            "ok".into()
                        }
                        Err(e) => format!("error: {e}"),
                    }
                } else {
                    self.music_off(now);
                    "ok".into()
                }
            }
            Command::Page(d) => self.page(d, now),
            Command::Playback(p) => self.playback(p, now),
            Command::Scroll(d) => self.scroll_bubble(d, now),
            Command::Reader(op) => self.reader_cmd(op, cx),
            Command::Collapse(c) => match &mut self.bubble {
                Some(b) => {
                    b.collapsed = c;
                    if b.next_char.is_none() {
                        b.hide_at = Some(now + Duration::from_secs(10));
                    }
                    "ok".into()
                }
                None => "error: no bubble".into(),
            },
            Command::Watch(WatchEvent::Click(x, y)) => {
                self.line_click_elsewhere(x, y, cx);
                "ok".into()
            }
            Command::Watch(WatchEvent::Escape) => {
                self.intro_skip("esc", cx);
                "ok".into()
            }
            Command::Watch(ev) => {
                self.watch(ev, now);
                "ok".into()
            }
            Command::Submit(text) => match self.send(text) {
                Ok(()) => "ok".into(),
                Err(e) => format!("error: {e}"),
            },
            Command::Talk(press) => {
                if press {
                    self.talk_press(cx)
                } else {
                    self.talk_release(cx)
                }
            }
            Command::TalkTap => self.talk_tap(cx),
            Command::TalkToggle => self.voice_toggle(cx),
            Command::TalkHandsfree(on) => {
                if on {
                    self.voice_hf_start(cx)
                } else if self.voice.hf.is_some() {
                    self.voice_hf_end("HANDS-FREE OFF", cx);
                    "ok hands-free off".into()
                } else {
                    "ok (not hands-free)".into()
                }
            }
            Command::TalkCancel => {
                if self.voice_listening() {
                    self.voice_cancel(cx);
                    "ok cancelled".into()
                } else {
                    "ok (no mic)".into()
                }
            }
            Command::LineClose => {
                if self.line.is_some() {
                    self.close_line(true, cx);
                    "ok".into()
                } else {
                    "error: no line".into()
                }
            }
            Command::Copy => self.copy_last_reply(cx),
            Command::Abort => match &self.session {
                Some(_) => {
                    self.abort();
                    "ok".into()
                }
                None => "error: no session".into(),
            },
            Command::FakePromptOff => {
                if self.prompt_ui.as_ref().is_some_and(|p| p.fake) {
                    self.answer(None);
                    "ok".into()
                } else {
                    "error: no dev prompt".into()
                }
            }
            Command::Brain(c) => self.brain_cmd(c, now),
            // An open Settings page shows what she runs with now (a lock, the wake word).
            Command::SettingsReload => {
                let r = self.settings_reload(now);
                self.line_push(cx);
                r
            }
            Command::SettingsPage(page) => {
                use crate::line::Page;
                let page = [Page::Chat, Page::Settings, Page::Brain].into_iter().find(|p| p.key() == page).unwrap_or(Page::Chat);
                self.show_line_page(page, cx)
            }
            Command::Tap { head } => {
                if self.hidden || self.teleport.is_some() || !self.loaded {
                    "error: not there".into()
                } else {
                    let at = self.tap_point(head);
                    self.click_reaction(head, at, now);
                    self.brain_touch(if head { crate::brain::Touch::Headpat } else { crate::brain::Touch::Click });
                    "ok".into()
                }
            }
            Command::FakePrompt { secret, text } => {
                let view = PromptView { id: 0, title: if secret { "password required".into() } else { "Confirm tool call".into() }, text, secret };
                self.prompt_ui = Some(PromptUi::new(view, now, true));
                self.set_mood(Mood::NeedsYou, now);
                "ok".into()
            }
        };
        if let Some(t) = self.next_activity
            && t < now + Duration::from_secs(4)
        {
            self.next_activity = Some(now + Duration::from_secs(4));
        }
        cx.notify();
        self.schedule(cx);
        reply
    }

    /// Her first words, once in her life (touchpoint 7): who she is and how to call her. Not a
    /// word about what runs her: the first minute is hers, unless she has no brain (no login
    /// for her model): then it's the one thing to do, with `SET ME UP ▸`. Waits until she has
    /// landed, nothing else is on and her login was looked at (`FIRST_WORDS_CREDS` at most);
    /// if he found the Line first, he knows the key and she skips it. A key only when she bound
    /// it herself (Windows): his WM may have none (GNOME, KDE), and a click on her always works.
    fn first_words_try(&mut self, now: Instant) -> bool {
        if self.line.is_some() {
            self.first_words = None;
            state::save_met();
            elog!("synaps-avatar: first words: skipped (he opened the Line first)");
            return false;
        }
        let busy = self.hidden
            || self.parked.is_some()
            || self.teleport.is_some()
            || self.glitch.is_some()
            || self.intro_playing()
            || self.arriving(now)
            || self.rag.is_some()
            || self.bubble.as_ref().is_some_and(|b| !b.collapsed)
            || self.input.is_some()
            || self.prompt_ui.is_some()
            || self.menu.is_some()
            || self.session.as_ref().is_some_and(|s| s.link.busy())
            || self.brain_moving()
            || (self.first_words.is_some_and(|f| !creds_waited(now, f.1)) && self.session.as_ref().is_some_and(|s| !s.link.creds_settled()));
        if busy {
            self.first_words = self.first_words.filter(|f| now < f.1).map(|f| (now + FIRST_WORDS_RETRY, f.1));
            if self.first_words.is_none() {
                elog!("synaps-avatar: first words: never a quiet moment; next launch");
            }
            return false;
        }
        self.first_words = None;
        state::save_met();
        let name = self.pack.name.trim();
        let mut c = name.chars();
        let name = c.next().map_or_else(|| "Capri".to_string(), |f| f.to_uppercase().chain(c).collect());
        let text = match self.os.bound_key_label(crate::platform::KeyEv::Summon, self.voice.cfg.key) {
            _ if self.no_brain() => format!("Hey. I'm {name}. Give me a brain and I'll talk back.\n`{SET_ME_UP}`"),
            Some(k) => format!("Hey. I'm {name}. Tap {k} when you want me. Headpats also accepted."),
            None => format!("Hey. I'm {name}. Click me when you want me. Headpats also accepted."),
        };
        elog!("synaps-avatar: first words: {text}");
        self.say(text, now);
        true
    }

    fn say(&mut self, text: String, now: Instant) {
        // The bubble shows it as a session reply would be (markdown cleaned); the reader
        // gets it as written.
        let raw = text;
        let text: Vec<char> = crate::session::clean(&raw).chars().collect();
        // Reveal in at most ~5 s however long the text is.
        let per_tick = (text.len() / (5_000 / TYPE_TICK.as_millis() as usize)).max(2);
        let long = text.len() >= TYPE_MAX_CHARS;
        self.bubble_gone();
        self.bubble = Some(Bubble {
            // Long: all at once, finished by the next tick like a typed-out reply (the hold,
            // SPEAKING settling to idle).
            shown: if long { text.len() } else { 0 },
            text,
            per_tick,
            next_char: Some(now),
            hide_at: None,
            wrap: None,
            page: None,
            raw,
            collapsed: false,
            stream: false,
            more: false,
            fit: bubblefit::Grow::default(),
            chips_seen: Vec::new(),
            serial: {
                self.bubble_serial += 1;
                self.bubble_serial
            },
            turn: 0,
            cap: LINES_PER_PAGE,
        });
        if self.mood != Mood::Talking {
            self.set_mood(Mood::Talking, now);
        } else {
            self.mood_then = None;
        }
    }

    /// Scroll the bubble by `d` views (`page next|prev`).
    fn page(&mut self, d: i32, now: Instant) -> String {
        let rows = self.bubble.as_ref().map_or(1, |b| b.rows()) as i32;
        self.scroll_bubble(d * rows, now)
    }

    /// Scroll the bubble by `d` lines (the wheel).
    fn scroll_bubble(&mut self, d: i32, now: Instant) -> String {
        let Some(b) = &mut self.bubble else { return "error: no bubble".into() };
        let (cur, total) = b.pages();
        let next = (cur as i32 + d).clamp(0, total.saturating_sub(b.rows()) as i32) as usize;
        b.page = Some(next);
        b.collapsed = false;
        if b.next_char.is_none() {
            b.hide_at = Some(now + Duration::from_secs(10));
        }
        format!("ok line {}/{}", next + 1, total)
    }

    /// The UI's palette (for panels drawn elsewhere: the reader, the Line, the chip).
    fn reader_pal(&self) -> Pal {
        self.pack.palette()
    }

    /// Where the reader goes (device px): beside her and her bubble (`beside::place`: the
    /// roomier side of her monitor, whole inside her work area), clear of the cursor if the
    /// other side has room; up to 40 % of the monitor wide and 60 % tall.
    fn reader_rect(&self, raw: &str) -> crate::beside::Place {
        let l = self.layout;
        let sf = l.sf;
        let mut body = self.her_body();
        // Her and her bubble: the reader goes beside both.
        if let Some((px_, py_, pw, ph)) = self.panel_rect.get() {
            let (x0, y0) = (self.applied.0 + (px_ * sf) as i32, self.applied.1 + (py_ * sf) as i32);
            let (x1, y1) = (x0 + (pw * sf) as i32, y0 + (ph * sf) as i32);
            let (bx1, by1) = (body.right().max(x1), body.bottom().max(y1));
            body.x = body.x.min(x0);
            body.y = body.y.min(y0);
            body.w = bx1 - body.x;
            body.h = by1 - body.y;
        }
        let (bcx, bcy) = body.center();
        let m = self.os.monitor_at(bcx, bcy);
        let area = self.her_area().unwrap_or(WinRect { id: 0, x: m.x, y: m.y, w: m.w, h: m.h });
        let gap = (12.0 * sf) as i32;
        let min_w = (420.0 * sf) as i32;
        let w = ((0.40 * m.w as f32) as i32).max(min_w).min(area.w);
        let cursor = self.os.pointer().ok();
        let floor = self.placement == Placement::Ground;
        let at = |w: i32| {
            let est = (crate::reader::estimate_height(&crate::reader::parse(raw), w as f32 / sf) * sf) as i32;
            let h = est.clamp((180.0 * sf) as i32, (0.60 * m.h as f32) as i32).min(area.h);
            crate::beside::place(area, body, crate::beside::Panel { w, min_w, h, min_h: (180.0 * sf) as i32 }, gap, floor, cursor)
        };
        // Squeezed narrower beside her: measured again at that width.
        let p = at(w);
        if p.rect.w < w { at(p.rect.w) } else { p }
    }

    /// The open reader and Line follow her (a drag, a summon, a fall), once she has landed.
    fn panels_follow(&mut self, cx: &mut Context<Self>) {
        if (self.line.is_none() && self.reader.is_none()) || self.teleport.is_some() || self.rag.is_some() || self.press.is_some() || self.brain_in_flight() {
            return;
        }
        let her = self.her_body();
        if self.line.as_ref().is_some_and(|l| l.her != her) {
            self.line_follow(None, cx);
        }
        if let Some((was, _)) = self.reader_at
            && was != her
            && let Some((h, xid, _)) = &self.reader
        {
            let (h, xid) = (*h, *xid);
            let raw = self.bubble.as_ref().map(|b| if b.raw.trim().is_empty() { b.text.iter().collect::<String>() } else { b.raw.clone() }).unwrap_or_default();
            let p = self.reader_rect(&raw);
            let r = p.rect;
            if self.reader_at.is_none_or(|(_, q)| q.rect != r) {
                self.os.place(xid, r.x, r.y, r.w, r.h).ok();
            }
            self.reader_at = Some((her, p));
            let t = Some((p.side, p.tail as f32 / self.layout.sf));
            h.update(cx, |rd, _, cx| rd.set_tail(t, cx)).ok();
        }
    }

    /// Open the reader on the current reply (or bring the open one up to date).
    fn open_reader(&mut self, take_focus: bool, cx: &mut Context<Self>) -> String {
        let Some(b) = &self.bubble else { return "error: no reply".into() };
        let raw = if b.raw.trim().is_empty() { b.text.iter().collect::<String>() } else { b.raw.clone() };
        if let Some((h, _, _)) = &self.reader {
            h.update(cx, |r, _, cx| r.set_text(raw, cx)).ok();
            return "ok (open)".into();
        }
        // Tests on the live desktop never take the keyboard (SA_READER_NOFOCUS).
        let take_focus = take_focus && std::env::var_os("SA_READER_NOFOCUS").is_none();
        let sf = self.layout.sf;
        let place = self.reader_rect(&raw);
        let (x, y, w, h) = (place.rect.x, place.rect.y, place.rect.w, place.rect.h);
        let bounds = Bounds::new(point(px(x as f32 / sf), px(y as f32 / sf)), size(px(w as f32 / sf), px(h as f32 / sf)));
        let options = self.os.window_options(Role::Reader, bounds, take_focus);
        let prev = if take_focus { self.os.prev_focus() } else { None };
        let me = cx.entity().downgrade();
        let (title, font, pal) = (self.name.to_uppercase(), self.font.clone(), self.reader_pal());
        let xid = Rc::new(Cell::new(0u32));
        let (xid2, os) = (xid.clone(), self.os.clone());
        let opened = cx.open_window(options, move |window, cx| {
            xid2.set(os.adopt(Role::Reader, window).unwrap_or(0));
            let on_close: crate::reader::OnClose = Box::new(move |restore, cx: &mut App| {
                me.update(cx, |a, cx| a.reader_closed(restore, cx)).ok();
            });
            cx.new(|cx| crate::reader::Reader::new(raw, title, font, pal, on_close, window, cx))
        });
        match opened {
            Ok(handle) => {
                let xid = xid.get();
                if take_focus && xid != 0 {
                    self.os.grab_keyboard(xid).ok();
                }
                self.reader = Some((handle, xid, prev));
                self.reader_at = Some((self.her_body(), place));
                let t = Some((place.side, place.tail as f32 / sf));
                handle.update(cx, |r, _, cx| r.set_tail(t, cx)).ok();
                if let Some(b) = &mut self.bubble {
                    b.hide_at = None;
                }
                elog!("synaps-avatar: reader open at {x},{y} {w}x{h} (0x{xid:x})");
                format!("ok reader {x},{y} {w}x{h}")
            }
            Err(e) => format!("error: reader: {e:#}"),
        }
    }

    /// The reader closed (Esc, ✕, a click elsewhere): `restore` hands the keyboard back.
    fn reader_closed(&mut self, restore: bool, cx: &mut Context<Self>) {
        let Some((_, xid, prev)) = self.reader.take() else { return };
        self.reader_at = None;
        if restore
            && std::env::var_os("SA_READER_NO_RESTORE").is_none()
            && let Some(w) = prev
        {
            self.os.release_keyboard(xid, Some(w)).ok();
        }
        if let Some(b) = &mut self.bubble
            && b.next_char.is_none()
            && !b.more
        {
            b.hide_at = Some(Instant::now() + Duration::from_secs(6));
        }
        cx.notify();
        self.schedule(cx);
    }

    /// Close the reader from here (deferred: it calls back into this view).
    fn close_reader(&mut self, restore: bool, cx: &mut Context<Self>) {
        if let Some((h, _, _)) = &self.reader {
            let h = *h;
            cx.defer(move |cx| {
                h.update(cx, |r, window, cx| r.close(restore, window, cx)).ok();
            });
        }
    }

    /// `reader open|close|copy [n]|scroll <px>|state`.
    fn reader_cmd(&mut self, op: crate::control::ReaderOp, cx: &mut Context<Self>) -> String {
        use crate::control::ReaderOp;
        match op {
            ReaderOp::Open { focus } => self.open_reader(focus, cx),
            ReaderOp::Close => {
                self.close_reader(false, cx);
                "ok".into()
            }
            ReaderOp::Copy(n) => match &self.reader {
                Some((h, _, _)) => h.update(cx, |r, _, cx| r.copy_block(n, cx)).unwrap_or_else(|e| format!("error: {e}")),
                None => "error: no reader".into(),
            },
            ReaderOp::Scroll(dy) => match &self.reader {
                Some((h, _, _)) => h.update(cx, |r, _, cx| r.scroll_by(dy, cx)).map_or_else(|e| format!("error: {e}"), |_| "ok".into()),
                None => "error: no reader".into(),
            },
        }
    }

    /// A click on the reply skips the typing.
    fn skip_typing(&mut self, now: Instant) -> bool {
        let Some(b) = &mut self.bubble else { return false };
        if b.shown >= b.text.len() {
            return false;
        }
        // The tick finishes it like a typed-out reply (the hold, SPEAKING settling).
        b.shown = b.text.len();
        b.next_char = Some(now);
        true
    }

    /// The end: vanish, then exit (QUIT, `quit_requested`).
    fn vanish_quit(&mut self, now: Instant) {
        self.brain_save(now, true);
        self.menu = None;
        self.bubble = None;
        self.quitting = true;
        self.glitch = Some(Glitch::new(GlitchKind::Vanish, now, self.rng.next()));
    }

    /// HIDE: she glitches out and stays out (the process keeps running); a chip at the edge
    /// of her monitor brings her back, as do a session summon and `show`.
    fn park(&mut self, now: Instant) {
        if self.parked.is_some() || self.quitting {
            return;
        }
        self.brain_save(now, true);
        self.menu = None;
        self.quit_armed = None;
        self.fold_reply();
        if self.input.is_some() {
            self.close_input(true);
        }
        self.parked = Some(false);
        state::save_hidden(true);
        elog!("synaps-avatar: hidden (HIDE); the chip brings her back");
        if self.hidden {
            // Already out of sight (a fullscreen hide): parked at once.
            self.parked = Some(true);
            self.unpark_req = None;
        } else {
            self.glitch = Some(Glitch::new(GlitchKind::Vanish, now, self.rng.next()));
        }
    }

    /// The vanish is over: hidden, and the chip up.
    fn parked_done(&mut self, cx: &mut Context<Self>) {
        self.parked = Some(true);
        self.hidden = true;
        self.fx_hide_all();
        self.open_chip(cx);
    }

    /// Back from HIDE with the appear glitch where she was. False: she wasn't hidden.
    fn unpark(&mut self, why: &str, now: Instant, cx: &mut Context<Self>) -> bool {
        if self.parked.is_none() {
            return false;
        }
        self.parked = None;
        self.unpark_req = None;
        state::save_hidden(false);
        if let Some(h) = self.chip.take() {
            h.update(cx, |_, window, _| window.remove_window()).ok();
        }
        self.chip_rect = None;
        elog!("synaps-avatar: shown again ({why})");
        let fs_hidden = self.brain.as_ref().is_some_and(|h| h.fs != brainview::FsHide::Shown);
        if !fs_hidden {
            self.hidden = false;
            self.glitch = Some(Glitch::new(GlitchKind::Appear, now, self.rng.next()));
        }
        cx.notify();
        self.schedule(cx);
        true
    }

    /// The restore chip: her name and a dot at the bottom corner of her monitor's work
    /// area (the side nearer her), on top, never taking the keyboard.
    fn open_chip(&mut self, cx: &mut Context<Self>) {
        if self.chip.is_some() {
            return;
        }
        let l = self.layout;
        let sf = l.sf;
        let (gx, gy) = self.ground();
        let m = self.os.monitor_at(gx, gy.saturating_sub(10));
        let area = self.her_area().unwrap_or(WinRect { id: 0, x: m.x, y: m.y, w: m.w, h: m.h });
        let (cw, ch) = ((crate::chip::SIZE.0 * sf) as i32, (crate::chip::SIZE.1 * sf) as i32);
        let pad = (14.0 * sf) as i32;
        let right = gx >= area.x + area.w / 2;
        let x = if right { area.right() - cw - pad } else { area.x + pad };
        let y = area.bottom() - ch - pad;
        let bounds = Bounds::new(point(px(x as f32 / sf), px(y as f32 / sf)), size(px(crate::chip::SIZE.0), px(crate::chip::SIZE.1)));
        let options = self.os.window_options(Role::Chip, bounds, false);
        let me = cx.entity().downgrade();
        let (name, font, pal) = (self.name.clone(), self.font.clone(), self.reader_pal());
        let xid = Rc::new(Cell::new(0u32));
        let (xid2, os) = (xid.clone(), self.os.clone());
        match cx.open_window(options, move |window, cx| {
            xid2.set(os.adopt(Role::Chip, window).unwrap_or(0));
            let on_click: crate::chip::OnClick = Box::new(move |cx: &mut App| {
                me.update(cx, |a, cx| {
                    a.unpark("chip", Instant::now(), cx);
                })
                .ok();
            });
            cx.new(|_| crate::chip::Chip::new(name, font, pal, on_click))
        }) {
            Ok(h) => {
                self.chip = Some(h);
                self.chip_rect = Some((x, y, cw, ch, xid.get()));
                elog!("synaps-avatar: restore chip at {x},{y} {cw}x{ch}");
            }
            Err(e) => elog!("synaps-avatar: restore chip: {e:#}"),
        }
    }

    fn quit(&mut self, cx: &mut Context<Self>) {
        // A sign-in running goes with her (Synaps killed, its callback port let go).
        if let Some(mut r) = self.signin.take() {
            r.kill();
        }
        if self.session.as_ref().is_some_and(|s| s.closing) {
            return;
        }
        // Bounded (Windows): whatever holds her teardown (on his box, once, a quit said bye and
        // she stayed, her exe pinned), she's gone `QUIT_WITHIN` from here, with her exit code.
        crate::platform::quit_watchdog(QUIT_WITHIN, if self.fatal { 2 } else { 0 });
        // Detach + Bye first, so the daemon drops us from the roster now; the pump ends
        // when the connection thread stops (or give it 800 ms).
        if let Some(s) = &mut self.session {
            s.closing = true;
            if s.client.shutdown().is_ok() {
                let (tx, rx) = async_channel::bounded::<()>(1);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(800));
                    tx.send_blocking(()).ok();
                });
                cx.spawn(async move |this, cx| {
                    rx.recv().await.ok();
                    this.update(cx, |v, cx| v.finish_quit(cx)).ok();
                })
                .detach();
                return;
            }
        }
        self.finish_quit(cx);
    }

    /// A client's connection thread stopped: the end of a quit, or (by itself) a client to
    /// make again.
    pub fn session_closed(&mut self, generation: u64, cx: &mut Context<Self>) {
        let Some(s) = &mut self.session else { return };
        if s.closing {
            self.finish_quit(cx);
        } else if s.generation == generation {
            elog!("synaps-avatar: the session client stopped; a new one in {} s", RESPAWN_SOON.as_secs());
            s.respawn_at = Some(Instant::now() + RESPAWN_SOON);
            cx.notify();
            self.schedule(cx);
        }
    }

    fn finish_quit(&mut self, cx: &mut Context<Self>) {
        if self.placement == Placement::Ground && self.teleport.is_none() {
            state::save_ground(self.ground());
        }
        self.save_seen();
        // The last outfit change, if its write is still going (`state::save_outfit`).
        state::flush();
        self.fx_hide_all();
        self.os.tray_remove();
        std::fs::remove_file(crate::control::socket_path()).ok();
        // Tests only (tests/windows/test-quit.ps1): a teardown that holds, so her bound is seen
        // ending her.
        if let Some(ms) = std::env::var("SA_TEST_QUIT_STALL_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
            elog!("synaps-avatar: quit: holding {ms} ms (SA_TEST_QUIT_STALL_MS)");
            std::thread::sleep(Duration::from_millis(ms));
        }
        if self.fatal {
            crate::platform::exit_now(2);
        }
        cx.quit();
    }

    fn state_json(&self, reader: Option<crate::reader::ReaderState>) -> String {
        let sf = self.layout.sf;
        let frame = self.frame_or_default(self.shown_frame()).map(|f| f.id.clone()).unwrap_or_default();
        let (gx, gy) = self.ground();
        let m = self.os.monitor_at(gx, gy - 1);
        let (page, pages) = self.bubble.as_ref().map_or((0, 0), |b| {
            let (p, n) = b.pages();
            (p + 1, n)
        });
        let placement = match self.placement {
            Placement::Ground => serde_json::json!({ "kind": "ground" }),
            Placement::Perch { win, sit, dx } => serde_json::json!({ "kind": if sit { "sit" } else { "stand" }, "win": win, "dx": dx }),
            Placement::Float => serde_json::json!({ "kind": "float" }),
            Placement::Pose { frame } => serde_json::json!({ "kind": "pose", "frame": self.pack.frames.get(frame).map(|f| f.id.clone()) }),
        };
        let facing = serde_json::json!({ "right": self.facing_right(), "mirrored": self.flip, "turns": self.turns, "why": self.turn_why });
        let mut v = serde_json::json!({
            "mood": self.mood.key(),
            "xid": self.os.body(),
            "monitor": { "x": m.x, "y": m.y, "w": m.w, "h": m.h },
            "frame": frame,
            "rag": self.rag_json(),
            "status": self.status().label,
            "window": { "x": self.origin.0, "y": self.origin.1, "w": self.layout.win_w, "h": self.layout.win_h },
            "ground": [gx, gy],
            "avatar": { "x": self.origin.0 + self.layout.avatar_x, "y": self.origin.1 + self.layout.avatar_y,
                        "w": self.layout.geo.width, "h": self.layout.geo.height },
            "bubble": self.bubble.as_ref().map(|b| b.text.iter().collect::<String>()),
            "page": [page, pages],
            "read": self.bubble.as_ref().is_some_and(|b| b.long()),
            "hidden_by_user": self.parked.is_some(),
            // Why she isn't drawn: "user" (HIDE), "fullscreen" (hid for a fullscreen window:
            // `hidden_cover` is it), "teleport" (between the legs), "other"; null when shown.
            "hidden": self.hidden_reason(),
            "hidden_cover": self.brain.as_ref().filter(|h| h.fs != brainview::FsHide::Shown).and_then(|h| h.fs_cover).map(|w| format!("0x{w:x}")),
            "chip": self.chip_rect.map(|r| [r.0 as i64, r.1 as i64, r.2 as i64, r.3 as i64, r.4 as i64]),
            "reader": reader.map(|(xid, (scroll, max), buttons)| {
                let g = self.os.toplevel_rect(xid).map_or((0, 0, 0, 0), |r| (r.x, r.y, r.w, r.h));
                let b: serde_json::Map<String, serde_json::Value> = buttons
                    .into_iter()
                    .map(|(id, r)| (id, serde_json::json!([g.0 + (r[0] * sf) as i32, g.1 + (r[1] * sf) as i32, (r[2] * sf) as i32, (r[3] * sf) as i32])))
                    .collect();
                serde_json::json!({ "xid": xid, "rect": [g.0, g.1, g.2, g.3], "scroll": scroll, "max": max, "buttons": b })
            }),
            "collapsed": self.bubble.as_ref().is_some_and(|b| b.collapsed),
            "placement": placement,
            "teleporting": self.teleport.is_some(),
            "glitch": self.glitch.is_some(),
            "composited": self.os.composited(),
            "facing": facing,
            "compositor": self.os.compositor_running(),
            "composited_forced": self.os.forced_mode(),
            "loaded": self.loaded,
            "counters": { "ticks": self.view_ticks, "renders": self.renders, "moves": self.moves },
            "scale_factor": self.layout.sf,
            "focus_probe": self.focus_probe,
            "music": self.music.is_some(),
            "session": self.session.as_ref().map(|s| {
                let b = s.link.body(Instant::now());
                serde_json::json!({ "live": b.live, "busy": b.busy, "mood": b.mood.key(), "label": b.label, "reply": b.reply,
                                    "echo": b.echo, "prompt": b.prompt.map(|p| p.title),
                                    "mode": format!("{:?}", s.link.mode()).to_lowercase(), "client": s.generation })
            }),
            "input": self.input.as_ref().map(|i| serde_json::json!({ "len": i.text.chars().count(), "secret": i.secret.is_some(),
                                                                       "prev": i.prev, "esc": i.esc_at.is_some() })),
            "draft": self.draft.chars().count(),
            "prompt_ui": self.prompt_ui.as_ref().map(|p| serde_json::json!({ "title": p.view.title, "dismissed": p.dismissed })),
            "buttons": self.buttons.borrow().iter().copied().chain(self.tag_box.get().map(|b| ("chip", b))).map(|(id, b)| {
                let sf = self.layout.sf;
                let (x, y) = (self.origin.0 as f32 + f32::from(b.origin.x) * sf, self.origin.1 as f32 + f32::from(b.origin.y) * sf);
                (id.to_string(), serde_json::json!([x.round() as i32, y.round() as i32, (f32::from(b.size.width) * sf) as i32, (f32::from(b.size.height) * sf) as i32]))
            }).collect::<serde_json::Map<_, _>>(),
        });
        v["art"] = self.art_json();
        if let Some(s) = &self.session {
            // Her brain as she reads it (outside the macro above: its recursion limit).
            v["session"]["creds"] = format!("{:?}", s.link.creds()).into();
            v["session"]["here"] = s.link.local().into();
            v["session"]["trouble"] = s.link.trouble().map(|t| t.key()).into();
        }
        v["panel_layout"] = self.panel_probe.clone().filter(|_| self.panel_up()).into();
        // The header as last painted (its words may be newer than the layout's).
        if let Some(p) = v["panel_layout"].as_object_mut() {
            p.insert("header_px".into(), self.header_px.borrow().clone());
        }
        v["motion"] = self.motion_json();
        v["intro"] = self.intro_json();
        v.to_string()
    }


    // ---- session ---------------------------------------------------------------------

    /// Start the session client and pump its events into the view.
    pub fn connect_session(&mut self, options: ClientOptions, link: Link, key: String, cx: &mut Context<Self>) {
        let (client, rx) = match Client::spawn(options.clone()) {
            Ok(c) => c,
            Err(e) => {
                elog!("synaps-avatar: cannot start the session client: {e}");
                crate::platform::exit_now(1);
            }
        };
        self.session = Some(SessionLink { client, link, shown: None, closing: false, options, key, generation: 0, respawn_at: None });
        self.pump(rx, 0, cx);
        self.sync_body(Instant::now());
        cx.notify();
        self.schedule(cx);
    }

    /// Drain a client's events in batches whether or not the window draws (lynx's H4: a
    /// hidden overlay that only applied events in render would let the queue grow).
    fn pump(&mut self, rx: async_channel::Receiver<synaps_client::Event>, generation: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            while let Ok(first) = rx.recv().await {
                let mut batch = Vec::with_capacity(rx.len() + 1);
                batch.push(first);
                while batch.len() < 1024
                    && let Ok(e) = rx.try_recv()
                {
                    batch.push(e);
                }
                if this.update(cx, |v, cx| v.session_events(generation, batch, cx)).is_err() {
                    return;
                }
                YieldNow(false).await;
            }
            this.update(cx, |v, cx| v.session_closed(generation, cx)).ok();
        })
        .detach();
    }

    /// A new client in place of one that stopped or stayed offline too long.
    fn respawn(&mut self, now: Instant, cx: &mut Context<Self>) {
        let Some(s) = &mut self.session else { return };
        s.respawn_at = None;
        let (client, rx) = match Client::spawn(s.options.clone()) {
            Ok(c) => c,
            Err(e) => {
                elog!("synaps-avatar: cannot start a new session client: {e}");
                s.respawn_at = Some(now + respawn_after());
                return;
            }
        };
        let old = std::mem::replace(&mut s.client, client);
        old.shutdown().ok();
        s.generation += 1;
        s.link.reconnect(now);
        let generation = s.generation;
        elog!("synaps-avatar: new session client (#{generation})");
        self.pump(rx, generation, cx);
    }

    /// A batch of daemon events (the pump drains the channel whether or not we draw).
    pub fn session_events(&mut self, generation: u64, batch: Vec<synaps_client::Event>, cx: &mut Context<Self>) {
        let now = Instant::now();
        let Some(s) = &mut self.session else { return };
        if s.generation != generation {
            return; // an old client's last words
        }
        let mut acts = Vec::new();
        for ev in batch {
            acts.extend(s.link.on_event(ev, now));
        }
        self.run_acts(acts);
        self.sync_body(now);
        if let Some(t) = self.line_restore_text.take()
            && !self.line_restore(t.clone(), cx)
        {
            self.draft = t;
        }
        self.line_push(cx);
        cx.notify();
        self.schedule(cx);
    }

    fn run_acts(&mut self, acts: Vec<Act>) {
        let Some(s) = &mut self.session else { return };
        for a in acts {
            let r = match a {
                Act::Attach(id, mode) => {
                    if std::env::var_os("SA_DEBUG").is_some() {
                        elog!("synaps-avatar: attach {id} as {mode:?}");
                    }
                    s.client.attach(id, mode).map(|seq| s.link.attaching(seq))
                }
                Act::Create(o) => s.client.create(o).map(|seq| s.link.attaching(seq)),
                Act::Resume(name, o) => s.client.resume(name, o).map(|seq| s.link.attaching(seq)),
                Act::List => s.client.list_sessions(),
                Act::Resync => s.client.resync(),
                Act::Submit(t) => s.client.submit(t),
                Act::Steer(t) => s.client.steer(t),
                Act::Answer(id, v) => s.client.answer(id, v.map(crate::session::Secret::take)),
                Act::Abort => s.client.abort(),
                Act::Detach => s.client.detach(),
                Act::Set(setting) => s.client.set(setting).map(drop),
                Act::EngineCommand(name, arg) => s.client.engine_command(name, arg).map(drop),
                Act::Query(q) => s.client.query(q).map(drop),
                Act::Remember(id) => {
                    state::remember_session(&s.key, &id);
                    Ok(())
                }
                Act::Fatal(msg) => {
                    elog!("synaps-avatar: {msg}");
                    self.fatal = true;
                    self.quit_requested = true;
                    Ok(())
                }
            };
            if let Err(e) = r {
                elog!("synaps-avatar: {e}");
            }
        }
    }

    /// Bring the body in line with the session: a mood only when the session's changes (so
    /// an entry clip or glitch plays once per real change), the reply into the bubble, the
    /// pending prompt into its panel.
    fn sync_body(&mut self, now: Instant) {
        let Some(s) = &mut self.session else { return };
        if s.closing {
            return;
        }
        let b = s.link.body(now);
        let once = s.link.take_once();
        let prev = s.shown.replace(b.clone());
        for o in once {
            match o {
                Once::Appear => {
                    if self.loaded {
                        self.glitch = Some(Glitch::new(GlitchKind::Appear, now, self.rng.next()));
                    }
                }
                Once::Restore(t) => {
                    elog!("synaps-avatar: input not accepted; kept as a draft");
                    if self.line.is_some() {
                        // Back into the Line's field, with the reason.
                        self.line_restore_text = Some(t);
                    } else {
                        match &mut self.input {
                            Some(i) if i.secret.is_none() && i.text.is_empty() => i.text = t,
                            _ => self.draft = t,
                        }
                        // Seen where he looks: her tag, until he acknowledges it.
                        self.unseen.refused("NOT SENT · draft kept · $mod+c".into());
                    }
                    self.hint = Some(("NOT SENT · TEXT KEPT".into(), now + Duration::from_secs(4)));
                }
            }
        }
        if self.loaded && prev.as_ref().map(|p| p.mood) != Some(b.mood) {
            self.set_mood(b.mood, now);
        }
        let (pp, pm) = (prev.as_ref().and_then(|p| p.prompt.as_ref().map(|x| x.id)), prev.as_ref().map(|p| p.mood));
        // Hidden (HIDE): a session that needs him brings her back.
        if self.parked.is_some() && b.prompt.is_some() && pp != b.prompt.as_ref().map(|x| x.id) {
            self.unpark_req = Some("summon");
        }
        if pp != b.prompt.as_ref().map(|x| x.id) || pm != Some(b.mood) {
            self.brain_session(pp, b.prompt.as_ref().map(|x| x.id), pm, b.mood);
        }
        self.label_override = b.label.clone().map(|l| (b.mood, l));
        self.echo = b.echo.clone();
        if prev.as_ref().map(|p| &p.prompt) != Some(&b.prompt) {
            match (&mut self.prompt_ui, &b.prompt) {
                (Some(u), Some(p)) if u.view.id == p.id && !u.fake => u.update(p, now),
                _ => {
                    if self.input.as_ref().is_some_and(|i| i.secret.is_some() && i.secret != b.prompt.as_ref().map(|p| p.id)) {
                        self.close_input(true);
                    }
                    self.prompt_ui = b.prompt.clone().map(|view| PromptUi::new(view, now, false));
                }
            }
        }
        let new_turn = prev.as_ref().map(|p| p.turn) != Some(b.turn);
        if new_turn || prev.as_ref().is_some_and(|p| p.reply != b.reply || p.busy != b.busy) {
            self.stream_reply(&b, new_turn, now);
        }
        // A prompt that came up mid-reply stops an unprompted one.
        self.voice_guard();
    }

    /// The session's reply into the bubble: a new turn opens a new one (an old reply, on
    /// attach, goes straight behind the chip); growing text types on from what is shown.
    fn stream_reply(&mut self, b: &Body, new_turn: bool, now: Instant) {
        if new_turn {
            self.cmd_copied = None;
            // The reply it replaces (cut off, its hold not yet out) leaves its strip first (#68).
            self.bubble_gone();
            if b.reply.is_empty() && !b.busy {
                self.bubble = self.bubble.take().filter(|x| !x.stream);
                return;
            }
            self.bubble = Some(Bubble {
                text: Vec::new(),
                shown: 0,
                per_tick: 2,
                next_char: None,
                hide_at: None,
                wrap: None,
                page: None,
                raw: String::new(),
                collapsed: !b.busy,
                stream: true,
                more: b.busy,
                fit: bubblefit::Grow::default(),
                chips_seen: Vec::new(),
                serial: {
                    self.bubble_serial += 1;
                    self.bubble_serial
                },
                turn: b.turn,
                cap: LINES_PER_PAGE,
            });
        }
        // A spoken turn: its sentences go to the sidecar; the bubble is the caption.
        if self.voice_reply(b, new_turn) {
            return;
        }
        if let Some(Some((t0, got))) = &mut self.timing
            && !*got
            && !b.reply.is_empty()
        {
            *got = true;
            elog!("timing: first reply text from the daemon {} ms after Enter", t0.elapsed().as_millis());
        }
        let annoyed = b.mood == Mood::Annoyed;
        let carried = self.rag_hides_bubble();
        let Some(bb) = self.bubble.as_mut().filter(|x| x.stream) else { return };
        let text: Vec<char> = b.reply.chars().collect();
        if text != bb.text {
            bb.wrap = None;
        }
        let same = bb.retext(text);
        // An old reply (on attach) shows whole; a failed turn's line (it never showed as busy:
        // `session::QUIET_START`) types out like any reply.
        bb.shown = if new_turn && !b.busy && b.trouble.is_none() { bb.text.len() } else { bb.shown.min(same) };
        bb.raw = b.raw.clone();
        bb.reveal_all_if_long();
        let was_more = std::mem::replace(&mut bb.more, b.busy);
        if (annoyed || b.trouble.is_some()) && !b.busy {
            // The reason (aborted, error, no login) must be seen.
            bb.collapsed = false;
        }
        if bb.shown < bb.text.len() {
            bb.next_char = Some(bb.next_char.unwrap_or(now));
            bb.hide_at = None;
        } else if b.busy {
            bb.hide_at = None;
        } else if bb.hide_at.is_none() && !bb.collapsed {
            bb.hide_at = Some(now + hold_for(bb.text.len()));
        }
        // Put away while it streamed: its end came behind the chip, unseen.
        if ended_unseen(was_more, bb) && !carried {
            let (turn, text) = (bb.turn, bb.text.clone());
            self.reply_missed(turn, &text);
        }
    }

    // ---- input -----------------------------------------------------------------------

    /// Open the text field (or a masked one for a secret prompt) and take the keyboard.
    fn open_input(&mut self, secret: Option<u64>, window: &mut Window, cx: &mut Context<Self>) {
        if self.input.as_ref().is_some_and(|i| i.secret != secret) {
            self.close_input(false);
        }
        if self.input.is_none() {
            let prev = self.os.prev_focus();
            let text = if secret.is_some() { String::new() } else { std::mem::take(&mut self.draft) };
            self.input = Some(InputBox { text, prev, esc_at: None, secret, size: bubblefit::Field::default() });
            if let Some(s) = &mut self.session {
                let acts = s.link.set_typing(true, Instant::now());
                self.run_acts(acts);
            }
        }
        if let Err(e) = self.os.grab_keyboard(self.os.body()) {
            elog!("synaps-avatar: cannot take the keyboard: {e:#}");
        }
        window.focus(&self.focus, cx);
        cx.notify();
        self.schedule(cx);
    }

    /// Close the field. Its text stays as the draft (never a secret's). `restore`: give
    /// the keyboard back to the window that had it.
    fn close_input(&mut self, restore: bool) {
        let Some(i) = self.input.take() else { return };
        if i.secret.is_none() {
            self.draft = i.text;
        }
        if let Some(s) = &mut self.session {
            let acts = s.link.set_typing(false, Instant::now());
            self.run_acts(acts);
        }
        if restore {
            self.os.release_keyboard(self.os.body(), i.prev).ok();
        }
    }

    /// Send a message (submit, or steer while a turn runs).
    fn send(&mut self, text: String) -> Result<(), String> {
        self.brain_touch(crate::brain::Touch::Submit);
        let text = text.trim().to_string();
        if text.is_empty() {
            return Err("empty".into());
        }
        let Some(s) = &mut self.session else { return Err("no session (--no-session)".into()) };
        let acts = s.link.submit(text, Instant::now())?;
        self.run_acts(acts);
        if let Some(t) = &mut self.timing {
            *t = Some((Instant::now(), false));
        }
        Ok(())
    }

    fn abort(&mut self) {
        self.brain_aborted();
        if let Some(s) = &mut self.session {
            let acts = s.link.abort(Instant::now());
            self.run_acts(acts);
        }
    }

    /// Open a native OS modal password dialog (`kdialog --password` / `zenity --password`)
    /// on Linux so sudo/secret passwords are entered directly into the desktop modal, never in chat.
    fn open_secret_modal(&mut self, id: u64, title: String, text: String, cx: &mut Context<Self>) -> bool {
        #[cfg(target_os = "linux")]
        {
            if !has_system_password_dialog() {
                return false;
            }
            let dialog_title = if title.trim().is_empty() { "Капри — Ввод пароля".to_string() } else { format!("Капри — {title}") };
            let prompt_msg = if text.trim().is_empty() { "Введите пароль:".to_string() } else { text };
            let task = cx.background_executor().spawn(async move { ask_secret_system_dialog(&dialog_title, &prompt_msg) });
            cx.spawn(async move |this, cx| {
                let res = task.await;
                let _ = this.update(cx, |this, cx| {
                    if this.prompt_ui.as_ref().is_some_and(|u| u.view.id == id) {
                        match res {
                            Some(Some(pw)) if !pw.is_empty() => this.answer(Some(pw)),
                            Some(_) => this.answer(None),
                            None => {}
                        }
                        cx.notify();
                        this.schedule(cx);
                    }
                });
            })
            .detach();
            true
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (id, title, text, cx);
            false
        }
    }

    fn answer(&mut self, value: Option<String>) {
        let Some(u) = self.prompt_ui.take() else { return };
        self.brain_touch(crate::brain::Touch::PromptAnswer);
        if !u.fake
            && let Some(s) = &mut self.session
        {
            let acts = s.link.answer(u.view.id, value, Instant::now());
            self.run_acts(acts);
        } else {
            // A dev prompt: back to the session's mood (or idle).
            let m = self.session.as_ref().and_then(|s| s.shown.as_ref()).map_or(Mood::Idle, |b| b.mood);
            self.set_mood(m, Instant::now());
        }
    }

    fn input_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.brain_touch(crate::brain::Touch::Typing);
        let now = Instant::now();
        let busy = self.session.as_ref().is_some_and(|s| s.link.busy());
        let k = &ev.keystroke;
        let ctrl = k.modifiers.control || k.modifiers.platform;
        let Some(i) = &mut self.input else { return };
        if k.key != "escape" {
            i.esc_at = None;
        }
        match k.key.as_str() {
            "escape" => {
                if i.secret.is_some() {
                    // No answer: it stays pending behind the chip.
                    if let Some(u) = &mut self.prompt_ui {
                        u.dismissed = true;
                    }
                    self.close_input(true);
                } else if busy && i.esc_at.is_some() {
                    self.abort();
                    self.close_input(true);
                } else if busy {
                    i.esc_at = Some(now);
                } else {
                    self.close_input(true);
                }
            }
            "enter" if !k.modifiers.shift => {
                let text = std::mem::take(&mut i.text);
                if let Some(id) = i.secret {
                    if !text.is_empty() && self.prompt_ui.as_ref().is_some_and(|u| u.view.id == id) {
                        self.answer(Some(text));
                    }
                    self.close_input(true);
                } else if text.trim().is_empty() {
                    self.close_input(true);
                } else {
                    match self.send(text.clone()) {
                        Ok(()) => self.close_input(true),
                        Err(e) => {
                            if let Some(i) = &mut self.input {
                                i.text = text;
                            }
                            self.hint = Some((format!("NOT SENT · {}", e.to_uppercase()), now + Duration::from_secs(4)));
                        }
                    }
                }
            }
            "backspace" if ctrl => {
                let t = i.text.trim_end().len();
                let cut = i.text[..t].rfind(char::is_whitespace).map_or(0, |p| p + 1);
                i.text.truncate(cut);
            }
            "backspace" => {
                i.text.pop();
            }
            "u" if ctrl => i.text.clear(),
            "v" if ctrl => {
                if let Some(t) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    let room = INPUT_MAX.saturating_sub(i.text.chars().count());
                    i.text.extend(t.chars().map(|c| if c.is_control() { ' ' } else { c }).take(room));
                }
            }
            _ => {
                if let Some(c) = keystroke_insert_text(&k.key, k.key_char.as_deref(), ctrl, k.modifiers.alt)
                    && i.text.chars().count() < INPUT_MAX
                {
                    i.text.push_str(c);
                }
            }
        }
        let _ = window;
        cx.notify();
        self.schedule(cx);
    }

    // ---- placement -------------------------------------------------------------------

    pub fn ground(&self) -> (i32, i32) {
        (self.origin.0 + self.layout.ground_x, self.origin.1 + self.layout.ground_y)
    }
}

/// Extract printable text to insert into the chat input box from a GPUI keystroke.
/// Falls back to single-character `key` when XKB/IME leaves `key_char` empty.
fn keystroke_insert_text<'a>(key: &'a str, key_char: Option<&'a str>, ctrl: bool, alt: bool) -> Option<&'a str> {
    if ctrl || alt {
        return None;
    }
    let candidate = key_char
        .filter(|s| !s.is_empty())
        .or_else(|| (key.chars().count() == 1).then_some(key))?;
    (!candidate.chars().any(char::is_control)).then_some(candidate)
}

#[cfg(target_os = "linux")]
fn has_system_password_dialog() -> bool {
    std::path::Path::new("/usr/bin/kdialog").exists() || std::path::Path::new("/usr/bin/zenity").exists()
}

#[cfg(target_os = "linux")]
fn ask_secret_system_dialog(title: &str, prompt: &str) -> Option<Option<String>> {
    use std::process::Command;
    let out = if std::path::Path::new("/usr/bin/kdialog").exists() {
        Command::new("/usr/bin/kdialog").args(["--title", title, "--password", prompt]).output().ok()?
    } else if std::path::Path::new("/usr/bin/zenity").exists() {
        Command::new("/usr/bin/zenity").args(["--password", "--title", title]).output().ok()?
    } else {
        return None;
    };
    if out.status.success() {
        let s = String::from_utf8_lossy(&out.stdout).trim_end_matches(['\r', '\n']).to_string();
        Some(Some(s))
    } else {
        Some(None)
    }
}

impl Avatar {

    /// Keep the avatar (not the bubble area) in the work area under it (the monitor minus
    /// docks); feet no lower than its bottom edge.
    pub fn clamp(os: &Os, l: &Layout, (x, y): (i32, i32)) -> (i32, i32) {
        let (aw, ah) = (l.geo.width as i32, l.geo.height as i32);
        let (cx, cy) = (x + l.avatar_x + aw / 2, y + l.avatar_y + ah / 2);
        let m = os.area_at(cx, cy);
        let ax = (x + l.avatar_x).clamp(m.x, (m.x + m.w - aw).max(m.x));
        let gy = (y + l.ground_y).min(m.y + m.h - l.foot_pad - GROUND_ROOM);
        let top = gy - l.ground_y + l.avatar_y;
        let gy = if top < m.y { gy + (m.y - top) } else { gy };
        (ax - l.avatar_x, gy - l.ground_y)
    }

    pub fn default_origin(os: &Os, l: &Layout) -> (i32, i32) {
        let m = os.primary_area();
        let x = m.x + m.w - (l.avatar_x + l.geo.width as i32) - (24.0 * l.sf) as i32;
        let y = m.y + m.h - l.foot_pad - GROUND_ROOM - l.ground_y;
        (x, y)
    }

    /// Which part of the window is on the avatar's monitor; the bubble stays inside it.
    fn visible_range(os: &Os, l: &Layout, o: (i32, i32)) -> (i32, i32) {
        let m = os.monitor_at(o.0 + l.avatar_x + l.geo.width as i32 / 2, o.1 + l.avatar_y + l.geo.height as i32 / 2);
        ((m.x - o.0).max(0), (m.x + m.w - o.0).min(l.win_w))
    }

    /// Move the window (origin without offsets) and keep the bob/hop offset on top.
    fn set_origin(&mut self, o: (i32, i32)) {
        self.origin = o;
        self.vis = Self::visible_range(&self.os, &self.layout, o);
        self.apply_offset(Instant::now());
    }

    fn move_to(&mut self, o: (i32, i32), persist: bool) {
        let o = Self::clamp(&self.os, &self.layout, o);
        self.set_origin(o);
        if persist {
            state::save_ground(self.ground());
        }
    }

    /// What's left of a perch glide (`Os::perch_glide`): on the compositor's move curve, so she
    /// rides the window (an overshoot included).
    fn glide_offset(&self, now: Instant) -> (i32, i32) {
        let Some((t0, (dx, dy), a)) = self.glide.filter(|_| matches!(self.placement, Placement::Perch { .. })) else { return (0, 0) };
        let k = 1.0 - a.progress(now.saturating_duration_since(t0).as_secs_f32() * 1000.0 / a.ms);
        ((dx as f32 * k).round() as i32, (dy as f32 * k).round() as i32)
    }

    fn apply_offset(&mut self, now: Instant) {
        let hop = self.hop.and_then(|t| fx::hop(now.saturating_duration_since(t), 16.0 * self.layout.sf)).unwrap_or(0);
        if self.glide.is_some_and(|(t0, _, a)| now.saturating_duration_since(t0).as_secs_f32() * 1000.0 >= a.ms) {
            self.glide = None;
        }
        let g = self.glide_offset(now);
        let pos = (self.origin.0 + g.0, self.origin.1 + g.1 - hop + self.drop_in_offset(now) + self.float_bob(now));
        let landing = std::mem::take(&mut self.landing);
        if pos != self.applied {
            self.moves += 1;
            if landing {
                self.os.move_now(pos.0, pos.1).ok();
            } else {
                self.os.move_to(pos.0, pos.1).ok();
            }
            // Held right after a region change (`Os::settle`): a wake when it may go out.
            if let Some(t) = self.os.settle_due() {
                self.ticker.wake_by(t);
            }
            self.applied = pos;
            if ragview::atomic_log() {
                elog!("atomic move {:.6} {},{}", ragview::mono_s(), pos.0, pos.1);
            }
        }
    }

    fn start_teleport(&mut self, to: (i32, i32), place: Placement, now: Instant) {
        // She looks the way she is about to go.
        if self.mirror_cfg.own && self.loaded {
            let dead = (crate::facing::DEAD_PX * self.layout.sf) as i32;
            if let Some(r) = crate::facing::toward(self.origin.0, to.0, dead) {
                self.face(r, "travel", now, true);
            }
        }
        self.os.set_target(0);
        self.menu = None;
        self.hop = None;
        self.fold_reply();
        let seed = self.rng.next();
        self.glitch = Some(Glitch::new(GlitchKind::Vanish, now, seed));
        self.arrive_reset();
        // Leaving the art on screen with its own drawn leave: that, then the bolt (no glitch).
        let leave = self.drawn_leave();
        let leave_until = leave.as_ref().map(|s| now + Duration::from_millis(s.iter().map(|x| x.1 as u64).sum()));
        if let Some(seq) = leave {
            self.glitch = None;
            self.anim.play(seq, now);
        }
        self.teleport = Some(Teleport { seed, leg: Leg::Vanish, to, place, bolt: None, moved: false, no_bolt: false, quiet: false, leave_until });
        if self.brain.as_ref().is_some_and(|h| h.settings.brain.teleport_sound) {
            self.voice_send(serde_json::json!({"op": "sfx", "name": "teleport"}));
        }
    }

    /// The drawn leave for the art on screen: lachy's perch → `perchLeave`; a lachy stand →
    /// `floorLeave` (from its first frame on the legacy drawing it starts from, else cut into
    /// its tear). None: the glitch's vanish.
    fn drawn_leave(&self) -> Option<Seq> {
        if self.sitting() && self.art_strip_is(PoolKey::Perch) {
            return self.art_transition("perchLeave");
        }
        if self.placement != Placement::Ground || !self.standing() || !self.art_strip_is(PoolKey::Stand) {
            return None;
        }
        let seq = self.art_transition("floorLeave")?;
        let same = self.pack.art_of(self.shown_frame()) == self.pack.art_of(seq[0].0);
        Some(if same { seq } else { seq.into_iter().skip(LEAVE_CUT_IN).collect() })
    }

    /// A teleport, quiet (passive moves) or not. A quiet one never has a drawn leave.
    fn start_teleport_q(&mut self, to: (i32, i32), place: Placement, now: Instant, quiet: bool) {
        self.start_teleport(to, place, now);
        if quiet && let Some(tp) = &mut self.teleport {
            tp.quiet = true;
            if tp.leave_until.take().is_some() {
                self.anim.stop_oneshot(now);
            }
            self.glitch = Some(Glitch::soft(GlitchKind::Vanish, now, tp.seed));
        }
    }

    /// The landing glitch of the teleport in flight.
    fn land_glitch(&self, now: Instant, seed: u64) -> Glitch {
        if self.teleport.as_ref().is_some_and(|t| t.quiet) {
            Glitch::soft(GlitchKind::Land, now, seed ^ 0x1a4d)
        } else {
            Glitch::new(GlitchKind::Land, now, seed ^ 0x1a4d)
        }
    }

    /// The HUD comes back a beat after a loud teleport has fully reformed her, and never
    /// before a drawn arrival has formed her (`arrive.formed`).
    fn teleport_done(&mut self, now: Instant) {
        let quiet = self.teleport.as_ref().is_some_and(|t| t.quiet);
        let formed = self.arrive.formed.take().filter(|&t| t > now);
        self.teleport = None;
        self.arrive_reset();
        self.life_after_landing(now);
        if !quiet {
            self.hud_after = Some((now + HUD_AFTER_TELEPORT).max(formed.unwrap_or(now)));
        } else if formed.is_some() {
            self.hud_after = formed;
        }
    }

    /// Landed: her idle life starts at once, not after a still hold: a sparkle, a breath step
    /// and a blink within half a second.
    fn life_after_landing(&mut self, now: Instant) {
        self.next_glint = Some(now + LIFE_SPARKLE);
        let period = self.pack.behaviour.life.bob_period_ms;
        if period > 0 {
            // The breath's first 1 px step (a sixth of its period in) lands LIFE_BREATH from now.
            let back = Duration::from_millis(period / 6).saturating_sub(LIFE_BREATH);
            self.bob_t0 = now.checked_sub(back).unwrap_or(now);
        }
        self.anim.rest_soon(LIFE_BLINK_MS, now);
    }

    /// Window origin that puts the seat (or the feet) on `r`'s top edge at `r.x + dx`.
    fn perch_origin(&self, r: &WinRect, sit: bool, dx: i32) -> (i32, i32) {
        let l = &self.layout;
        let x = r.x + dx;
        match (sit, l.seat_y) {
            (true, Some(sy)) => (x - l.ground_x, r.y - sy),
            _ => (x - l.ground_x, r.y - l.ground_y),
        }
    }

    /// What touches the edge line in the perch frame (seat, thighs, planted hands) and
    /// the legs hanging below it: x extent relative to the seat (or feet), device px.
    fn measure_contact(&self, sit: bool) -> Option<(i32, i32)> {
        let id = if sit { self.perch_spec()?.base.clone() } else { self.pack.catalog.default_sprite.clone() };
        self.contact_of(*self.pack.index.get(&id)?, sit)
    }

    /// The feet's (or seat's) span about the ground x, as she faces now.
    fn contact_at(&self, sit: bool) -> Option<(i32, i32)> {
        self.contact[sit as usize].map(|(lo, hi)| if self.flip { (-hi, -lo) } else { (lo, hi) })
    }

    fn contact_of(&self, fi: usize, sit: bool) -> Option<(i32, i32)> {
        let l = &self.layout;
        let f = self.frames.get(fi)?.as_ref()?;
        let line = if sit { l.seat_y? } else { l.ground_y } - l.avatar_y;
        let cx = l.ground_x - l.avatar_x;
        let (mut lo, mut hi) = (i32::MAX, i32::MIN);
        let from = if sit { line - (8.0 * l.sf) as i32 } else { line - (30.0 * l.sf) as i32 };
        for y in from..f.mask.h as i32 {
            for x in 0..f.mask.w as i32 {
                if f.mask.get(x, y) {
                    lo = lo.min(x);
                    hi = hi.max(x);
                }
            }
        }
        (lo <= hi).then_some((lo - cx, hi - cx))
    }

    /// Where the seat/feet may go along `r`'s top edge so that everything touching it is
    /// on the window, EDGE_MARGIN from both corners. None: the window is too narrow.
    fn perch_range(&self, r: &WinRect, sit: bool) -> Option<(i32, i32)> {
        let m = (EDGE_MARGIN * self.layout.sf).round() as i32;
        let (l, h) = self.contact_at(sit).unwrap_or((-m, m));
        let (lo, hi) = (m - l, r.w - m - h);
        (lo <= hi).then_some((lo, hi))
    }

    /// The seat/feet x on `r` (relative to its left edge): `want`, or PERCH_AT across by
    /// default, clamped into the safe range.
    fn perch_dx(&self, r: &WinRect, sit: bool, want: Option<i32>) -> Option<i32> {
        let (lo, hi) = self.perch_range(r, sit)?;
        Some(want.unwrap_or((r.w as f32 * PERCH_AT) as i32).clamp(lo, hi))
    }

    /// Whether a perch on `r` keeps the figure in its work area (under the docks) and
    /// `r` is not fullscreen.
    fn perch_fits(&self, r: &WinRect, o: (i32, i32), sit: bool) -> bool {
        let m = self.os.monitor_at(r.x + r.w / 2, r.y + 1);
        if r.x == m.x && r.y == m.y && r.w == m.w && r.h == m.h {
            return false; // fullscreen
        }
        let a = self.os.area_at(r.x + r.w / 2, r.y + 1);
        let base = if sit { self.perch_spec().map(|p| p.base.clone()) } else { None }.unwrap_or_else(|| self.pack.catalog.default_sprite.clone());
        let top = self.pack.index.get(&base).and_then(|&i| self.frames[i].as_ref()).map_or(0, |f| f.top);
        o.1 + self.layout.avatar_y + top >= a.y && r.y > a.y
    }

    fn edge_margin(&self) -> i32 {
        (EDGE_MARGIN * self.layout.sf).round() as i32
    }

    /// Contact extent for `sit` (relative to the seat or feet), or a margin-wide guess.
    fn contact_or_default(&self, sit: bool) -> (i32, i32) {
        let m = self.edge_margin();
        self.contact_at(sit).unwrap_or((-m, m))
    }

    /// The exposed parts of `r`'s top edge and the seat (or feet) x ranges on them, root px.
    /// `r` may be newer than the stack's copy of it (a window that just moved).
    fn exposed_seats(&self, r: &WinRect, sit: bool) -> (Ranges, Ranges) {
        let (mut stack, _): (Vec<WinRect>, Vec<bool>) = self.os.stack().into_iter().unzip();
        let i = match stack.iter().position(|w| w.id == r.id) {
            Some(i) => {
                stack[i] = *r;
                i
            }
            None => {
                stack.push(*r);
                stack.len() - 1
            }
        };
        (edges::exposed_spans(&stack, i), edges::seat_ranges(&stack, i, self.contact_or_default(sit), self.edge_margin()))
    }

    fn perch(&mut self, sit: bool, win: Option<u32>, now: Instant) -> anyhow::Result<WinRect> {
        let sit = sit && self.layout.seat_y.is_some();
        let id = match win {
            Some(w) => w,
            None => self.os.active_window().ok_or_else(|| anyhow::anyhow!("no focused window (_NET_ACTIVE_WINDOW)"))?,
        };
        let top = self.os.toplevel_of(id).ok_or_else(|| anyhow::anyhow!("window 0x{id:x} not found"))?;
        if top == self.os.body() {
            anyhow::bail!("that's me");
        }
        let r = self.os.toplevel_rect(top).ok_or_else(|| anyhow::anyhow!("window 0x{top:x} is not visible"))?;
        self.perch_dx(&r, sit, None).ok_or_else(|| anyhow::anyhow!("window 0x{top:x} is too narrow to sit on"))?;
        // PERCH_AT across, moved to the nearest seat on an exposed stretch of the edge.
        let want = r.x + (r.w as f32 * PERCH_AT) as i32;
        let (spans, seats) = self.exposed_seats(&r, sit);
        let x = nearest_in(&seats, want).ok_or_else(|| {
            anyhow::anyhow!("edge hidden: window 0x{top:x} has no exposed stretch wide enough (exposed {spans:?}, contact {:?})", self.contact_or_default(sit))
        })?;
        let dx = x - r.x;
        let o = self.perch_origin(&r, sit, dx);
        if !self.perch_fits(&r, o, sit) {
            anyhow::bail!("no room above window 0x{top:x} (or it is fullscreen)");
        }
        if self.placement == Placement::Ground {
            self.home = self.ground();
        }
        self.start_teleport(o, Placement::Perch { win: top, sit, dx }, now);
        Ok(r)
    }

    /// The perch window is gone, fullscreen or out of room: teleport back to the ground.
    /// Her perch went away or has no room left: she falls where she is, straight down on
    /// the same monitor (the ragdoll's drop, a surprised face), onto an exposed edge below or
    /// that monitor's floor. Never a teleport to `home` (it may be on another monitor).
    fn fall(&mut self, why: &'static str, now: Instant) {
        self.perch_gone = None;
        self.os.set_target(0);
        if self.teleport.is_some() || self.rag.is_some() {
            return;
        }
        elog!("synaps-avatar: falls in place (why={why}) at {} ms", self.t_start.elapsed().as_millis());
        if let Some(h) = &mut self.brain {
            let t = h.bnow(now);
            h.brain.note_external(t, why);
            h.write(serde_json::json!({ "t": t, "k": "fall", "why": why, "from": [self.origin.0, self.origin.1] }));
        }
        self.brain_cancel_move();
        if self.rag_drop(now) {
            return;
        }
        // Stiff: straight down to this monitor's floor.
        if let Some(h) = &mut self.brain {
            h.rest = None;
        }
        self.placement = Placement::Ground;
        let o = Self::clamp(&self.os, &self.layout, (self.origin.0, self.origin.1 + 100_000));
        self.move_to(o, true);
        self.home = self.ground();
        state::save_ground(self.ground());
        self.relayer(now);
    }

    /// The perch window's grace ran out (or it came back): fall, or stay.
    fn check_perch_gone(&mut self, now: Instant) -> bool {
        let Some(g) = self.perch_gone else { return false };
        let back = matches!(g.verdict(now, false), edges::GoneVerdict::Fall) && self.os.toplevel_rect(g.win).is_some();
        match g.verdict(now, back) {
            edges::GoneVerdict::Wait => false,
            edges::GoneVerdict::Stay => {
                self.perch_gone = None;
                elog!("synaps-avatar: perch 0x{:x} came back: stays", g.win);
                false
            }
            edges::GoneVerdict::Fall => {
                let still = matches!(self.placement, Placement::Perch { win, .. } if win == g.win);
                self.perch_gone = None;
                if still {
                    // Closed: another window's top (the brain decides, 55 %) or the fall;
                    // gone with the workspace he left: she follows him.
                    self.brain_perch_gone(g.win, now);
                }
                still
            }
        }
    }

    /// Alpha <-> shape mode changed: send both shapes again on the next paint (the bounding
    /// one is the mode: none in alpha mode, the figure's rects in shape mode), and show each
    /// effect layer where the mode puts it.
    pub(super) fn alpha_switched(&mut self) {
        *self.last_shape.borrow_mut() = (vec![(0, 0, 0, 0)], vec![(0, 0, 0, 0)]);
        self.os.fx_reroute();
    }

    fn watch(&mut self, ev: WatchEvent, now: Instant) {
        match ev {
            WatchEvent::Compositor(c) => {
                elog!(
                    "synaps-avatar: compositor {}: {} mode{}",
                    if c { "appeared" } else { "went away" },
                    if self.os.composited() { "alpha" } else { "shape" },
                    if self.os.forced_mode().is_some() { " (forced)" } else { "" }
                );
                self.alpha_switched();
            }
            WatchEvent::TargetMoved(r) => {
                let Placement::Perch { win, sit, dx } = self.placement else { return };
                if win != r.id || self.teleport.is_some() {
                    return;
                }
                self.brain_perch_moved(&r, now);
                if self.placement != (Placement::Perch { win, sit, dx }) {
                    // Startled off it.
                    return;
                }
                if self.perch_dx(&r, sit, Some(dx)).is_none() {
                    self.fall("perch_no_room", now);
                    return;
                }
                // Stay on an exposed stretch: clamp into it, but never slide across a
                // window that now covers her seat (more than a nudge: she falls).
                let x = r.x + dx;
                let (spans, ranges) = self.exposed_seats(&r, sit);
                let Some(nx) = nearest_in(&ranges, x) else {
                    self.fall("perch_covered", now);
                    return;
                };
                let hidden = x >= r.x && x < r.right() && !spans.iter().any(|&(a, b)| a <= x && x < b);
                if hidden && (nx - x).abs() > (LAND_SLIDE * self.layout.sf) as i32 {
                    self.fall("perch_covered", now);
                    return;
                }
                let dx = nx - r.x;
                let o = self.perch_origin(&r, sit, dx);
                if self.perch_fits(&r, o, sit) {
                    self.placement = Placement::Perch { win, sit, dx };
                    // A jump (not a stream of moves: a live drag) to a goal the compositor
                    // animates the window to: she rides along from where she shows now.
                    let shown = self.glide_offset(now);
                    let jump = (self.origin.0 + shown.0 - o.0, self.origin.1 + shown.1 - o.1);
                    let far = (jump.0 * jump.0 + jump.1 * jump.1) as f32 > (GLIDE_MIN * self.layout.sf).powi(2);
                    let stream = self.perch_moved.is_some_and(|t| now.duration_since(t) < GLIDE_STREAM);
                    self.perch_moved = Some(now);
                    // On the curve from when the move began (the poller's stamp, not when this
                    // runs: found late, or handled a frame later, she rides it from where the
                    // window is by now).
                    let since = self.os.target_moved_at().filter(|t| *t <= now && now.duration_since(*t) < Duration::from_secs(1)).unwrap_or(now);
                    self.glide = self.os.perch_glide().filter(|_| far && !stream).map(|a| (since, jump, a));
                    self.set_origin(o);
                } else {
                    self.fall("perch_no_room", now);
                }
            }
            WatchEvent::TargetGone(id) => {
                // Not at once: a workspace flicked back within the grace keeps her put.
                if matches!(self.placement, Placement::Perch { win, .. } if win == id) && self.perch_gone.is_none() {
                    elog!("synaps-avatar: perch 0x{id:x} unmapped at {} ms: falls in 300 ms unless it comes back", self.t_start.elapsed().as_millis());
                    self.perch_gone = Some(edges::PerchGone { win: id, since: now });
                }
            }
            WatchEvent::TargetBack(id) => {
                if self.perch_gone.is_some_and(|g| g.win == id) {
                    self.perch_gone = None;
                }
            }
            WatchEvent::Click(..) | WatchEvent::Escape => {}
            WatchEvent::Layout => {
                self.os.forget_layout();
                self.hosts_stale = true;
                if self.rag.is_some() || self.teleport.is_some() {
                    return;
                }
                let l = &self.layout;
                let c = (self.origin.0 + l.avatar_x + l.geo.width as i32 / 2, self.origin.1 + l.avatar_y + l.geo.height as i32 / 2);
                if !self.os.monitors().iter().any(|m| m.contains(c.0, c.1)) {
                    // Her monitor went away: onto the floor of the nearest one, quietly.
                    let o = Self::clamp(&self.os, &self.layout, (self.origin.0, self.origin.1 + 100_000));
                    elog!("synaps-avatar: her monitor went away: to {},{}", o.0, o.1);
                    self.start_teleport_q(o, Placement::Ground, now, true);
                } else if self.placement == Placement::Ground && Self::clamp(&self.os, &self.layout, self.origin) != self.origin {
                    // A panel took her floor.
                    self.fall("layout", now);
                }
            }
            WatchEvent::Focus => {
                // The keyboard changed hands: a press on her may need its host to keep the
                // pointer now (`Os::press_recheck`).
                self.os.press_recheck();
                self.brain_watch(ev, now);
            }
            WatchEvent::Desktop | WatchEvent::Pointer(_) | WatchEvent::Session(_) => self.brain_watch(ev, now),
        }
    }

    /// After a drag: an exposed stretch of a window's top edge near the seat or the feet
    /// (`edges::choose_snap`: a stretch hidden by a window above is never a seat).
    fn snap_target(&self) -> Option<(WinRect, i32)> {
        let l = &self.layout;
        let (gx, gy) = self.ground();
        let sy = l.seat_y.map_or(gy, |s| self.origin.1 + s);
        let tol = (36.0 * l.sf) as i32;
        let (stack, eligible): (Vec<WinRect>, Vec<bool>) = self.os.stack().into_iter().unzip();
        let fits = |i: usize, x: i32| {
            let r = &stack[i];
            self.perch_fits(r, self.perch_origin(r, true, x - r.x), true)
        };
        let (i, x) = edges::choose_snap(&stack, &eligible, (gx, sy), (gx, gy), tol, self.contact_or_default(true), self.edge_margin(), &fits)?;
        Some((stack[i], x - stack[i].x))
    }

    /// A drag ended where she is now: sit on an exposed edge near the seat or the feet,
    /// else stay there (the new home).
    fn drop_here(&mut self, now: Instant) {
        if let Some((r, dx)) = self.snap_target() {
            self.home = self.ground();
            let o = self.perch_origin(&r, true, dx);
            self.placement = Placement::Perch { win: r.id, sit: self.layout.seat_y.is_some(), dx };
            self.set_origin(o);
            self.os.set_target(r.id);
            self.relayer(now);
            self.glitch = Glitch::for_cut(Transition::Perch, now, self.rng.next());
        } else {
            self.home = self.ground();
            state::save_ground(self.ground());
        }
    }

    // ---- pointer --------------------------------------------------------------------

    fn local(&self, p: Point<Pixels>) -> (i32, i32) {
        let sf = self.layout.sf;
        ((f32::from(p.x) * sf) as i32 - self.layout.avatar_x, (f32::from(p.y) * sf) as i32 - self.layout.avatar_y)
    }

    fn hit(&self, p: Point<Pixels>) -> Option<bool> {
        // A teleport can be grabbed in its vanish and landing legs (not as the bolt).
        if self.hidden || self.quitting || self.teleport.as_ref().is_some_and(|t| matches!(t.leg, Leg::Bolt(_))) {
            return None;
        }
        let f = self.frame_or_default(self.shown_frame())?;
        let (x, y) = self.local(p);
        f.mask.get(x, y).then_some(y < f.head_line)
    }

    fn mouse_down(&mut self, ev: &MouseDownEvent, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            cx.notify();
            self.schedule(cx);
        }
        // A left press while one is held: the button came up in between, and that release never
        // reached her. On X11 another client's grab can take it (a binding, a screenshot tool,
        // mid-drag; `Os::press_lost` notices only after `PRESS_LOST`); on Windows any button's
        // release ends GPUI's capture, so a right click mid-drag leaves the left release to
        // whatever is under the pointer (and that backend can't say the button is up: no
        // `Desktop::primary_down`); on Hyprland the host it went down in may close mid-press
        // (its output removed), its release with it. The held press ends first, as a lost one
        // does; this one is then spent on it or goes on (`press_ends`).
        if ev.button == MouseButton::Left {
            let e = press_ends(self.press.as_ref(), Ender::Press);
            if e != Ends::Nothing {
                elog!("synaps-avatar: a press while one was held (its release never came): the old one ends");
                self.press_lost(Instant::now());
                cx.notify();
                self.schedule(cx);
            }
            if e == Ends::Press {
                return;
            }
        }
        let Some(head) = self.hit(ev.position) else { return };
        // A press alone never stops her talking: grabbing, dragging, flinging and catching her
        // mid-flight leave her speech alone. Only a plain tap on her body stops her (mouse_up).
        // Tests drive her with synthetic taps only: a real press in a recording means a person
        // touched her (the clip is thrown away).
        elog!("synaps-avatar: real pointer press ({:?}, {})", ev.button, if head { "head" } else { "body" });
        // A real press beats a scripted drag: the script is dropped, the press goes on.
        if self.rag.as_ref().is_some_and(|r| matches!(r.feed, ragview::Feed::Script { .. })) {
            self.rag_cancel(Instant::now());
        }
        match ev.button {
            MouseButton::Left => {
                let sf = self.layout.sf;
                let at = self.os.shown_at();
                let ev_root = (at.0 + (f32::from(ev.position.x) * sf) as i32, at.1 + (f32::from(ev.position.y) * sf) as i32);
                self.os.note_pointer(ev_root.0, ev_root.1);
                let root = self.os.pointer().unwrap_or(ev_root);
                // Caught mid-flight: held again at once.
                let now = Instant::now();
                let caught = self.rag_catch(self.local(ev.position), now);
                self.press = Some(Press { root, origin: self.origin, head, dragging: caught });
                // Every pointer event is hers until the release (the implicit grab): her input
                // region waits for it, so no drag move waits for a region (`Os::set_held`).
                self.os.set_held(true, false);
                if head {
                    self.dangle_want();
                }
                if !caught && self.rag.is_none() && self.teleport.is_none() {
                    // Felt at once: she gives under the press (it went unanswered until the
                    // release or 5 px of drag).
                    self.squash = Some(now);
                }
                cx.notify();
                self.schedule(cx);
            }
            MouseButton::Right => {
                self.brain_touch(crate::brain::Touch::Menu);
                self.menu = Some((ev.position, Instant::now() + Duration::from_secs(8)));
                cx.notify();
                self.schedule(cx);
            }
            _ => {}
        }
    }

    fn mouse_move(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        let sf = self.layout.sf;
        let at = self.os.shown_at();
        let root = (at.0 + (f32::from(ev.position.x) * sf) as i32, at.1 + (f32::from(ev.position.y) * sf) as i32);
        self.os.note_pointer(root.0, root.1);
        if ev.pressed_button.is_none() {
            self.hover_pointer(ev.position);
        }
        if ev.pressed_button != Some(MouseButton::Left) {
            return;
        }
        if ragview::follow_log() {
            elog!("motion {:.6} pressed {:?} press {}", ragview::mono_s(), ev.pressed_button, self.press.is_some());
        }
        let Some(p) = &mut self.press else { return };
        if p.dragging {
            // Held: the window follows the pointer in the next frame (`rag_follow`, in
            // render): any number of motion events, one move a frame.
            cx.notify();
            return;
        }
        // Before the drag starts the window hasn't moved since the press: the event's
        // position is exact, from where the window is (a move asked for may be held).
        let (dx, dy) = (root.0 - p.root.0, root.1 - p.root.1);
        if dx * dx + dy * dy < 25 {
            return;
        }
        p.dragging = true;
        // The press point on her, avatar-local (where the pointer went down).
        let local = (p.root.0 - p.origin.0 - self.layout.avatar_x, p.root.1 - p.origin.1 - self.layout.avatar_y);
        self.squash = None;
        self.rag_grab(local, ragview::Feed::Real, Instant::now());
        cx.notify();
        self.schedule(cx);
    }

    fn mouse_up(&mut self, ev: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if ev.button != MouseButton::Left {
            return;
        }
        let Some(p) = self.press.take() else { return };
        // The button is up: what the release does may take the keyboard (`Os::button_up`).
        self.os.button_up();
        let now = Instant::now();
        if p.dragging {
            self.os.set_held(false, self.rag_script_held());
            if self.rag.as_ref().is_some_and(|r| matches!(r.feed, ragview::Feed::Real)) {
                self.rag_release(now);
            }
            cx.notify();
            self.schedule(cx);
            return;
        }
        // A plain tap on her body (no drag) stops her talking: the explicit "hush" a click has
        // always been. A headpat doesn't: petting her while she talks isn't asking her to stop.
        if !p.head && self.voice_speaking() {
            self.voice_hush("click");
        }
        self.click_reaction(p.head, ev.position, now);
        // A tap on the body (not a headpat) opens the field to talk to the session; with no
        // brain, the Line on Settings ▸ Brain (the way to one).
        if !p.head && self.no_brain() {
            let r = self.show_line_page(crate::line::Page::Brain, cx);
            elog!("synaps-avatar: clicked with no brain: {r}");
        } else if !p.head && self.session.is_some() {
            self.open_input(None, window, cx);
        }
        // The press ends after the field took the keyboard: a host that asked for it on demand
        // while the press lasted (`Stage::keep_pointer`) goes straight to holding it then, never
        // letting it go in between (the field would close on that: `observe_window_activation`).
        self.os.set_held(false, self.rag_script_held());
        self.brain_touch(if p.head { crate::brain::Touch::Headpat } else { crate::brain::Touch::Click });
        cx.notify();
        self.schedule(cx);
    }

    /// A left release that came to one of her body hosts she isn't showing in
    /// (`crate::host::HostView`): the press went down in that host and she has crossed into
    /// another output's since (Hyprland sends the release where the press went down). It ends
    /// the press as `mouse_up` ends a drag: she's let go, with the drag's velocity. A press that
    /// wasn't a drag just ends (she isn't where it went down).
    pub fn release_elsewhere(&mut self, cx: &mut Context<Self>) {
        if press_ends(self.press.as_ref(), Ender::ReleaseElsewhere) == Ends::Nothing {
            return;
        }
        elog!("synaps-avatar: released on a host she left (the press went down there)");
        self.press_lost(Instant::now());
        cx.notify();
        self.schedule(cx);
    }

    /// The press ended without a release here (`Os::press_lost`, a release on a host she left,
    /// a new press, `drop`): a drag lets her go as a release would; a press that wasn't a drag
    /// does nothing (no click: nobody saw where it ended).
    fn press_lost(&mut self, now: Instant) {
        let Some(p) = self.press.take() else { return };
        self.os.set_held(false, self.rag_script_held());
        self.squash = None;
        if p.dragging && self.rag.as_ref().is_some_and(|r| matches!(r.feed, ragview::Feed::Real)) {
            self.rag_release(now);
        }
    }

    /// Where a synthetic tap lands (window logical px): the head, or the middle of the body.
    fn tap_point(&self, head: bool) -> Point<Pixels> {
        let sf = self.layout.sf;
        let (w, h, hl) = self.frame_or_default(self.anim.frame()).map_or((self.layout.geo.width as i32, self.layout.geo.height as i32, 100), |f| {
            (f.mask.w as i32, f.mask.h as i32, f.head_line)
        });
        let y = if head { hl / 2 } else { (hl + h) / 2 };
        point(px((self.layout.avatar_x + w / 2) as f32 / sf), px((self.layout.avatar_y + y) as f32 / sf))
    }

    /// A click on her (real or `tap`): the reaction clip, hearts on a headpat, body-region
    /// awareness (`Head`, `Arms`, `Torso`, `Legs`), and the squash.
    fn click_reaction(&mut self, head: bool, at: Point<Pixels>, now: Instant) {
        self.burst_start(at, now);
        let region = self.frame_or_default(self.anim.frame()).map_or(
            if head { crate::motion::BodyRegion::Head } else { crate::motion::BodyRegion::Torso },
            |f| {
                let sf = self.layout.sf;
                let w = (f.mask.w as f32).max(1.0);
                let h = (f.mask.h as f32).max(1.0);
                let rx = (f32::from(at.x) * sf - self.layout.avatar_x as f32) / w;
                let ry = (f32::from(at.y) * sf - self.layout.avatar_y as f32) / h;
                if head {
                    crate::motion::BodyRegion::Head
                } else {
                    crate::motion::classify_body_region(rx, ry, f.head_line as f32 / h)
                }
            },
        );
        let streak_step = if region == crate::motion::BodyRegion::Torso { 2 } else { 1 };
        self.streak = if now.duration_since(self.streak.1) < Duration::from_millis(self.pack.behaviour.click.streak_ms) {
            (self.streak.0 + streak_step, now)
        } else {
            (1, now)
        };
        if region == crate::motion::BodyRegion::Legs && self.standing() && !self.asleep() {
            // Ticklish/curious leg tap triggers a playful micro-hop squash.
            self.squash = Some(now);
        }
        let click = self.pack.behaviour.click.clone();
        let perch_click = self.perch_spec().filter(|_| self.sitting()).map(|p| if head && !p.headpat.is_empty() { p.headpat.clone() } else { p.click.clone() });
        // On a strip variant: one of its own blinks (the pack's reactions are another drawing).
        let art_click = if self.asleep() { None } else { self.art_click() };
        let steps = if art_click.is_some() {
            if head {
                self.hearts = Some((now, at));
            }
            Vec::new()
        } else if (!self.sitting() && !self.standing()) || self.asleep() {
            // Hanging, sitting on the floor or asleep (a pat doesn't wake her): no standing
            // clip, hearts on the head.
            if head {
                self.hearts = Some((now, at));
            }
            Vec::new()
        } else if let Some(steps) = perch_click {
            if head {
                self.hearts = Some((now, at));
            }
            steps
        } else if self.streak.0 >= click.annoyed_after && !click.annoyed.is_empty() {
            self.streak.0 = 0;
            click.annoyed
        } else if head && !click.head.is_empty() {
            self.hearts = Some((now, at));
            // Rarely the headpat ends in an air kiss.
            let ms: u64 = self.flat(&click.head).iter().map(|s| s.1 as u64).sum();
            let mut steps = click.head;
            if let Some(k) = self.maybe_kiss(ms, now) {
                steps.extend(k);
            }
            steps
        } else if !click.body.is_empty() {
            let i = self.rng.pick(click.body.len());
            if matches!(click.body[i].as_slice(), [crate::pack::Step::Clip(c)] if c == "laugh") {
                self.cutin_laugh(now);
            }
            click.body[i].clone()
        } else {
            Vec::new()
        };
        let seq = art_click.unwrap_or_else(|| self.flat(&steps));
        let len: u64 = seq.iter().map(|s| s.1 as u64).sum();
        if !seq.is_empty() {
            self.anim.play(seq, now);
        }
        // A press already started it (mouse_down): a click keeps that one going.
        if self.squash.is_none_or(|t| now.saturating_duration_since(t) > Duration::from_millis(400)) {
            self.squash = Some(now);
        }
        let hold = if self.hearts.is_some() { len.max(HEARTS_MS) } else { len.max(600) };
        self.reaction_until = Some(now + Duration::from_millis(hold));
        if self.next_activity.is_some() {
            self.next_activity = Some(now + self.autonomy_gap());
        }
        self.restless.engage(self.restless_secs(now));
    }

    /// The status tag: reopen what is behind the chip (a prompt put off, the last reply),
    /// else open the field.
    fn chip_click(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        // An unread reply (or a refused draft): the plate opens the Line, at that reply.
        if self.unread_shown().is_some() && self.session.is_some() {
            self.brain_touch(crate::brain::Touch::Chip);
            let r = self.open_line(cx);
            elog!("synaps-avatar: unread plate clicked: {r}");
            return;
        }
        self.ack_unread();
        self.brain_touch(crate::brain::Touch::Chip);
        if let Some(p) = self.prompt_ui.as_mut().filter(|p| p.dismissed) {
            p.reshow(now);
        } else if let Some(b) = self.bubble.as_mut().filter(|b| b.collapsed) {
            b.collapsed = false;
            if b.next_char.is_none() && !b.more {
                b.hide_at = Some(now + Duration::from_secs(10));
            }
        } else if self.no_brain() {
            // NO BRAIN YET on the tag: the way to one.
            self.show_line_page(crate::line::Page::Brain, cx);
        } else if self.session.is_some() {
            self.open_input(None, window, cx);
        }
        cx.notify();
        self.schedule(cx);
    }

    fn reset_position(&mut self, cx: &mut Context<Self>) {
        self.menu = None;
        let now = Instant::now();
        let o = Self::default_origin(&self.os, &self.layout);
        self.home = (o.0 + self.layout.ground_x, o.1 + self.layout.ground_y);
        if self.loaded {
            self.start_teleport(o, Placement::Ground, now);
        } else {
            self.move_to(o, true);
        }
        cx.notify();
        self.schedule(cx);
    }

    /// Squash pivot: the seat when sitting on an edge, else the feet (avatar-local).
    /// A quiet arrival: her width from a sliver back to full over `SLIVER` (the exit, reversed).
    fn sliver_sx(&self, at: Instant) -> Option<f32> {
        let t = at.saturating_duration_since(self.sliver?).as_secs_f32() / SLIVER.as_secs_f32();
        (t < 1.0).then_some(0.06 + 0.94 * (t * t * (3.0 - 2.0 * t)))
    }

    /// The squash begun at `t0`, now: a drawn perch's contact settle (to rest at its cut), else
    /// the landing squash.
    fn squash_at(&self, t0: Instant, now: Instant) -> Option<(f32, f32)> {
        match self.arrive.squash_end {
            // (One left from an earlier settle is before this squash: not this one's.)
            Some(end) if end > t0 => fx::settle(now.saturating_duration_since(t0), end.saturating_duration_since(t0)),
            _ => fx::squash(now.saturating_duration_since(t0)),
        }
    }

    fn pivot(&self) -> (f32, f32) {
        let l = &self.layout;
        let y = match (self.sitting(), l.seat_y) {
            (true, Some(s)) => s,
            _ => l.ground_y,
        };
        ((l.ground_x - l.avatar_x) as f32, (y - l.avatar_y) as f32)
    }

    /// The menu's last row: `SYNAPS 0.12.0 · SONNET 4.6` (as Settings' ABOUT says it), cut to
    /// fit the menu.
    fn menu_mark(&self, window: &Window) -> Option<String> {
        let mark = self.session.as_ref()?.link.mark()?.to_uppercase();
        let fits = |s: &str| self.tracked_width(s, MARK_PX, FontWeight::MEDIUM, 0.8, window) <= MENU_W - 20.0;
        if fits(&mark) {
            return Some(mark);
        }
        let mut c: Vec<char> = mark.chars().collect();
        while c.len() > 8 {
            c.pop();
            let s = format!("{}…", c.iter().collect::<String>().trim_end());
            if fits(&s) {
                return Some(s);
            }
        }
        None
    }

    /// The text field's note (its keys, or a hint), and whether it warns.
    fn input_note(&self, secret: bool, busy: bool) -> (String, bool) {
        let esc = self.input.as_ref().is_some_and(|i| i.esc_at.is_some());
        let note = match &self.hint {
            Some((h, _)) => h.clone(),
            None if secret => "ENTER ANSWER · ESC LATER".into(),
            None if esc => "ESC AGAIN · ABORT".into(),
            None if busy => "ENTER STEER · ESC ESC ABORT".into(),
            None => "ENTER SEND · ESC CLOSE".into(),
        };
        (note, self.hint.is_some() || esc)
    }

    /// Laid-out width of `tracked(s, spacing)` at `size`/`weight` (logical px).
    fn tracked_width(&self, s: &str, size: f32, weight: FontWeight, spacing: f32, window: &Window) -> f32 {
        tracked_w(&self.font, s, size, weight, spacing, window)
    }

    /// [`header_text_w`]'s glyphs here: `tracked_width`'s in the header's type, [`tabular`];
    /// each measured once into `memo` (one a frame).
    fn header_cw<'a>(&'a self, window: &'a Window, memo: &'a GlyphMemo) -> impl Fn(char, bool) -> f32 + 'a {
        tabular(move |c: char, status: bool| {
            let weight = if status { FontWeight::BOLD } else { FontWeight::SEMIBOLD };
            *memo.borrow_mut().entry((c, status)).or_insert_with(|| self.tracked_width(&c.to_string(), HEADER_FONT, weight, HEADER_TRACK, window))
        })
    }

    /// The span of her window the bubble may use (window-local logical px): on her monitor,
    /// inside her work area (a side panel included).
    fn panel_span(&self) -> (f32, f32) {
        let sf = self.layout.sf;
        let (mut l, mut r) = (self.vis.0 as f32 / sf, self.vis.1 as f32 / sf);
        if let Some(a) = self.her_area() {
            l = l.max((a.x - self.origin.0) as f32 / sf);
            r = r.min((a.x + a.w - self.origin.0) as f32 / sf);
        }
        (l, r.max(l + 2.0 * MARGIN + PANEL_MIN_W.min(PANEL_MAX_W)))
    }

    /// The highest the bubble's top goes (window-local logical px) with her window where it is
    /// this frame (a bob, a hop, a drop-in on it): under the top of her work area (the bar),
    /// never above her window.
    fn panel_top(&self) -> f32 {
        top_under(self.her_area().map(|a| a.y), self.applied.1, self.layout.sf)
    }

    /// The same with her window where it rests (no bob, hop or drop-in): the rows it holds
    /// count from here, so a float bob doesn't take a row away and give it back.
    fn panel_top_resting(&self) -> f32 {
        top_under(self.her_area().map(|a| a.y), self.origin.1, self.layout.sf)
    }

    /// The widest text the bubble takes where she is (logical px): its lines wrap to this.
    fn text_box_w(&self) -> f32 {
        text_box_for(self.panel_span())
    }

    /// `text` in lines no wider than `wrap_w` (logical px) in the weight it is drawn in. A
    /// paragraph that is one command stays one line: its chip fits itself (`chip_text`).
    fn wrap_text(&self, text: &[char], wrap_w: f32, weight: FontWeight, chips: bool, window: &Window, cx: &App) -> Wrapped {
        let f = Font { weight, ..font(self.font.clone()) };
        let mut wrapper = cx.text_system().line_wrapper(f.clone(), px(BODY_FONT));
        let breaks = |para: &str| -> Vec<usize> { wrapper.wrap_line(&[LineFragment::text(para)], px(wrap_w), IndentAdjustment::NoIndent).map(|b| b.ix).collect() };
        let width = |t: &str| {
            let run = TextRun { len: t.len(), font: f.clone(), color: black(), background_color: None, underline: None, strikethrough: None };
            f32::from(window.text_system().layout_line(t, px(BODY_FONT), &[run], None).width)
        };
        wrap_lines(text, wrap_w, chips.then_some(&|c: &str| self.chip_w(c, window)), breaks, width)
    }

    /// Width of `s` in the command chip's face (logical px).
    fn mono_w(&self, s: &str, size: f32, window: &Window) -> f32 {
        if s.is_empty() {
            return 0.0;
        }
        let run = TextRun { len: s.len(), font: font(MONO), color: black(), background_color: None, underline: None, strikethrough: None };
        f32::from(window.text_system().layout_line(s, px(size), &[run], None).width)
    }

    /// The command chip around its command: padding, `$`, the gaps, the copy key (as wide as
    /// "copied ✓", so a click never widens it).
    fn chip_frame_w(&self, window: &Window) -> f32 {
        let f = Font { weight: FontWeight::SEMIBOLD, ..font(self.font.clone()) };
        let t = "copied ✓";
        let run = TextRun { len: t.len(), font: f, color: black(), background_color: None, underline: None, strikethrough: None };
        let copy = f32::from(window.text_system().layout_line(t, px(12.5), &[run], None).width);
        20.0 + self.mono_w("$", BODY_FONT - 3.0, window) + 8.0 + 8.0 + 2.0 + 8.0 + 1.0 + copy + 2.0
    }

    /// A command's chip, whole.
    fn chip_w(&self, cmd: &str, window: &Window) -> f32 {
        self.chip_frame_w(window) + self.mono_w(cmd, BODY_FONT - 3.0, window)
    }

    /// The command as its chip shows it in `room` (logical px): whole if it fits, else its start
    /// and end around "…" (the copy key copies it whole).
    fn chip_text(&self, cmd: &str, room: f32, window: &Window) -> String {
        let avail = room - self.chip_frame_w(window);
        fit_middle(cmd, |s| self.mono_w(s, BODY_FONT - 3.0, window) <= avail)
    }
}

type Cell2 = Rc<Cell<Option<Bounds<Pixels>>>>;

/// Wraps `child` in a plain box whose laid-out bounds (= the child's border box) land
/// in `cell` during prepaint, for the X shape.
fn probed(child: impl IntoElement, cell: &Cell2) -> Div {
    let cell = cell.clone();
    div()
        .relative()
        .child(child)
        .child(canvas(move |b, _, _| cell.set(Some(b)), |_, _, _, _| {}).absolute().top_0().left_0().size_full())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PanelMode {
    Reply,
    Input { secret: bool },
    Prompt,
    Probe,
}

fn to_device(b: Bounds<Pixels>, sf: f32) -> ShapeRect {
    let x0 = (f32::from(b.origin.x) * sf).floor();
    let y0 = (f32::from(b.origin.y) * sf).floor();
    let x1 = (f32::from(b.origin.x + b.size.width) * sf).ceil();
    let y1 = (f32::from(b.origin.y + b.size.height) * sf).ceil();
    (x0 as i16, y0 as i16, (x1 - x0).max(1.0) as u16, (y1 - y0).max(1.0) as u16)
}

fn with_alpha(rgb: u32, a: f32) -> Rgba {
    rgba((rgb << 8) | (a.clamp(0.0, 1.0) * 255.0).round() as u32)
}

/// A bubble button's kind: DENY (bone, the focus ring), a go key (solid red), a plain one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    Deny,
    Go,
    Plain,
}

#[derive(Clone, Copy)]
enum Chevron {
    Down,
    Up,
}

/// A small stroked chevron (Capri's reply controls draw theirs as SVG strokes).
fn chevron(dir: Chevron, colour: Rgba) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |b, _, window, _| {
            let (x, y) = (f32::from(b.origin.x), f32::from(b.origin.y));
            let pts: [(f32, f32); 3] = match dir {
                Chevron::Down => [(1.5, 3.0), (5.0, 7.0), (8.5, 3.0)],
                Chevron::Up => [(1.5, 7.0), (5.0, 3.0), (8.5, 7.0)],
            };
            let mut p = PathBuilder::stroke(px(1.8));
            p.move_to(point(px(x + pts[0].0), px(y + pts[0].1)));
            p.line_to(point(px(x + pts[1].0), px(y + pts[1].1)));
            p.line_to(point(px(x + pts[2].0), px(y + pts[2].1)));
            if let Ok(path) = p.build() {
                window.paint_path(path, colour);
            }
        },
    )
    .w(px(10.0))
    .h(px(10.0))
}

#[derive(Clone, Debug, PartialEq)]
struct Status {
    label: String,
    tone: u32,
    invert: bool,
    glyph: String,
    /// The nameplate's silhouette.
    plate: Plate,
    /// Its tone key (moods.json): what kind of state it is.
    key: String,
}

/// What a tag is drawn from (derived from what it shows, this frame).
#[derive(Clone)]
struct TagArt {
    look: theme::Look,
    badge: Option<String>,
    text: String,
    /// WORKING: the label on the red block.
    name_part: Option<String>,
    rest: String,
    glyph_kind: String,
    collapsed: bool,
    sweep: Option<f32>,
    step: u64,
    shade: [u32; 3],
}

impl TagArt {
    fn h(&self) -> f32 {
        if self.badge.is_some() { 28.0 } else { 25.0 }
    }
}

/// A tag. `wide`: its plate drawn this wide, its content (laid out `nat` wide) centred in it and
/// kept inside it; None: as laid out. `split`: its border's RGB split, px. `part`: its shell
/// (plate, block, backdrops), its words (type, glyphs, marks, the chevron) or both.
fn tag_ring(pal: Pal, a: &TagArt, wide: Option<(f32, f32)>, split: f32, part: Part) -> Div {
    let TagArt { look, badge, text, name_part, rest, glyph_kind, collapsed, sweep, step, shade } = a.clone();
    let base = part == Part::All;
    // The content inside a plate drawn `wide`: centred in it as laid out, kept inside it.
    let clip = |plate: Div, row: Div| -> Div {
        match wide {
            Some((w, nat)) => plate
                .w(px(w))
                .flex_none()
                .child(div().absolute().top_0().left_0().size_full().overflow_hidden().child(row.absolute().top_0().left(px((w - nat) * 0.5)).h_full())),
            None => plate.child(row),
        }
    };
    let fringe = move |cut: Cut| {
        canvas(
            |_, _, _| (),
            move |b, _, window, _| {
                let (x0, y0, x1, y1) = (f32::from(b.left()), f32::from(b.top()), f32::from(b.right()), f32::from(b.bottom()));
                // Clear of its dark ring: the split shows at the border, nowhere else.
                let d = split + theme::RING;
                for (dx, c) in [(-d, fx::CYAN), (d, fx::PINK)] {
                    for p in theme::outline(cut, x0 + dx, y0, x1 + dx, y1) {
                        theme::fill_poly(window, &p, rgb(c));
                    }
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    };
    let backed = |cut: Cut, f: Fill| div().relative().flex().items_center().child(theme::backdrop(cut, f));
    let say = |d: Div| d.when(part == Part::Block, |d| d.invisible());
    let (block_on, fore) = (part != Part::Fore, part != Part::Block);
    if let Some(b) = badge.clone() {
        let plate = div()
            .relative()
            .flex()
            .items_center()
            .when(base && split > 0.0, |d| d.child(fringe(Cut::Unread)))
            .when(base, |d| d.child(theme::backdrop(Cut::Unread, Fill::framed(pal.panel, pal.accent, 2.0).ringed(pal.ring))))
            .h(px(28.0))
            .text_size(px(TAG_FONT))
            .line_height(px(TAG_FONT + 1.0))
            .font_weight(FontWeight::BOLD);
        let row = div()
            .flex()
            .items_center()
            .gap(px(9.0))
            .pr(px(22.0))
            .child(
                backed(Cut::Badge, Fill::solid(pal.text))
                    .h_full()
                    .gap(px(6.0))
                    .pl(px(11.0))
                    .pr(px(14.0))
                    .text_color(rgb(pal.ink))
                    .child(say(div().child(glyph("dot", pal.accent, pal.text))))
                    .child(say(tracked(&b, 1.0))),
            )
            .child(say(div().text_color(rgb(pal.text)).font_weight(FontWeight::SEMIBOLD).child(tracked(&text, 0.2))))
            // It opens: say so, inside the plate.
            .child(backed(Cut::Slant(6.0), Fill::solid(pal.accent)).h(px(18.0)).px(px(8.0)).text_color(rgb(pal.ink)).child(say(tracked("READ ▸", 1.2))));
        return clip(plate, row.h(px(28.0)));
    }
    let (pad_l, pad_r) = look.plate.pad();
    let fill = Fill::framed(look.fill, look.edge, 1.5).dashed(look.dash).ringed(pal.ring);
    let split_plate = look.plate == Plate::Split;
    // DONE's tick is drawn through the plate's corner, not as a glyph.
    let mark = match look.plate {
        Plate::Split if glyph_kind == "cross" => "shard".to_string(),
        Plate::Check => String::new(),
        _ => glyph_kind.clone(),
    };
    let (ring_c, block_c, sweep_c) = (pal.ring, pal.accent, theme::mix(pal.accent, pal.text, 0.45));
    let block = name_part.clone().map(|n| {
        div()
            .relative()
            .h_full()
            .ml(px(-pad_l))
            .pl(px(pad_l))
            .pr(px(13.0))
            .flex()
            .items_center()
            .gap(px(7.0))
            .text_color(rgb(pal.ink))
            .child(
                canvas(
                    |_, _, _| (),
                    move |b, _, window, _| {
                        if !block_on {
                            return;
                        }
                        let (x0, y0, x1, y1) = (f32::from(b.left()), f32::from(b.top()), f32::from(b.right()), f32::from(b.bottom()));
                        let (blk, sw) = theme::half_block(x0, y0, x1, y1, sweep);
                        theme::fill_poly(window, &blk, rgb(block_c));
                        if let Some(sw) = sw {
                            theme::fill_poly(window, &sw, rgb(sweep_c));
                        }
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .child(say(div().child(glyph(&mark, pal.ink, pal.accent))))
            .child(say(tracked(&n, 1.5)))
    });
    let half = block.is_some();
    let plate = div()
        .relative()
        .flex()
        .items_center()
        .h(px(25.0))
        .text_size(px(TAG_FONT))
        .line_height(px(TAG_FONT + 1.0))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(look.ink))
        .when(base && split > 0.0, |d| d.child(fringe(Cut::Tag(look.plate))))
        .child(
            canvas(
                |_, _, _| (),
                move |b, _, window, _| {
                    let (x0, y0, x1, y1) = (f32::from(b.left()), f32::from(b.top()), f32::from(b.right()), f32::from(b.bottom()));
                    if base {
                        tag_base_paint(window, &look, (x0, y0, x1, y1), fill, ring_c);
                    }
                    if !fore {
                        return;
                    }
                    if look.trail {
                        for (p, lvl) in theme::trail(x1, y0, y1, step) {
                            theme::fill_poly(window, &p, rgb(shade[lvl as usize]));
                        }
                    }
                    // Its marks (DONE's tick, the bracket ticks), over it.
                    for p in theme::tag_marks(look.plate, x0, y0, x1, y1) {
                        theme::fill_poly(window, &theme::offset(&p, theme::RING), rgb(ring_c));
                        theme::fill_poly(window, &p, rgb(look.mark));
                    }
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        );
    let row = div()
        .flex()
        .items_center()
        .gap(px(7.0))
        .pl(px(pad_l))
        .pr(px(pad_r))
        .children(block)
        // The ✕'s shard broken off with the plate's piece.
        .when(!half, |d| {
            d.child(say(match look.halo {
                // The disc: 15 px, the glyph centred in it.
                Some(h) => div()
                    .relative()
                    .size(px(15.0))
                    .mx(px(-2.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(div().absolute().top_0().left_0().child(theme::glyph_at("disc", h, h, 15.0)))
                    .child(glyph(&mark, look.mark, h)),
                None => div().when(split_plate, |d| d.relative().left(px(-3.0)).top(px(3.0))).child(glyph(&mark, look.mark, look.fill)),
            }))
        })
        // ERROR: the type starts inside the toothed piece, clear of the break.
        .child(say(theme::metered(&rest, 1.5, look.ink).when(split_plate, |d| d.ml(px(8.0)))))
        // A reply put away behind the plate: a small up-chevron inside it.
        .when(collapsed, |d| d.child(say(div().child(chevron(Chevron::Up, rgb(look.ink))))));
    clip(plate, row.h(px(25.0)))
}

/// A tag's base, as laid out: its outline's ring, edge and fill.
fn tag_base_paint(window: &mut Window, look: &theme::Look, (x0, y0, x1, y1): (f32, f32, f32, f32), fill: Fill, ring_c: u32) {
    let polys = theme::outline(Cut::Tag(look.plate), x0, y0, x1, y1);
    match theme::tag_inner(look.plate, x0, y0, x1, y1, 1.5) {
        Some(inner) => {
            theme::paint(window, &polys, Fill::solid(look.edge).ringed(ring_c));
            for p in inner {
                theme::fill_poly(window, &p, rgb(look.fill));
            }
        }
        None => theme::paint(window, &polys, fill),
    }
}

/// How a tag's base is drawn: its cut, fill, edge, edge width; None when it can't morph (the
/// split plate, a dashed edge).
fn base_of(pal: Pal, a: &TagArt) -> Option<(Cut, u32, u32, f32)> {
    match &a.badge {
        Some(_) => Some((Cut::Unread, pal.panel, pal.accent, 2.0)),
        None if a.look.plate == Plate::Split || a.look.dash.is_some() => None,
        None => Some((Cut::Tag(a.look.plate), a.look.fill, a.look.edge, 1.5)),
    }
}

/// A tag's base (opaque, never faded): `to`'s, or `from`'s outline and colours morphing into
/// `to`'s at `q` (0..1); `split`: its border's RGB split, px. It fills its box (bottom-aligned
/// by the caller).
fn tag_base(pal: Pal, from: Option<TagArt>, to: TagArt, q: f32, split: f32) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |b, _, window, _| {
            let (x0, y0, x1, y1) = (f32::from(b.left()), f32::from(b.top()), f32::from(b.right()), f32::from(b.bottom()));
            let one = |a: &TagArt| base_of(pal, a).map(|(cut, f, e, w)| (theme::outline(cut, x0, y0, x1, y1), f, e, w));
            let pair = from.as_ref().filter(|_| q < 1.0).map(|f| (one(f), one(&to)));
            let (polys, fill, edge, width) = match pair {
                // Both single outlines: one morphing into the other, colours mixing.
                Some((Some((pa, fa, ea, wa)), Some((pb, fb, eb, wb)))) if pa.len() == 1 && pb.len() == 1 => {
                    (vec![theme::morph(&pa[0], &pb[0], q)], theme::mix(fa, fb, q), theme::mix(ea, eb, q), wa + (wb - wa) * q)
                }
                // Else whichever is nearer, as laid out.
                _ => {
                    let a = match &from {
                        Some(f) if q < 0.5 => f,
                        _ => &to,
                    };
                    let Some((p, f, e, w)) = one(a) else {
                        if split > 0.0 {
                            fringe_paint(window, &theme::outline(Cut::Tag(a.look.plate), x0, y0, x1, y1), split);
                        }
                        let fill = Fill::framed(a.look.fill, a.look.edge, 1.5).dashed(a.look.dash).ringed(pal.ring);
                        tag_base_paint(window, &a.look, (x0, y0, x1, y1), fill, pal.ring);
                        return;
                    };
                    (p, f, e, w)
                }
            };
            if split > 0.0 {
                fringe_paint(window, &polys, split);
            }
            theme::paint(window, &polys, Fill::framed(fill, edge, width).ringed(pal.ring));
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// A glitch's RGB split behind an outline: cyan and pink copies `split` px either side, clear of
/// its dark ring.
fn fringe_paint(window: &mut Window, polys: &[Vec<theme::Pt>], split: f32) {
    // Only along its steep sides (a slant, a square end): cyan out to the left, pink to the
    // right, each a band from the side to its shifted copy, under the plate (which covers the
    // inward half). A chevron's point or a shallow edge gets none: a shifted copy of it reads
    // as a second outline.
    let d = split + theme::RING;
    for p in polys {
        for i in 0..p.len() {
            let (a, b) = (p[i], p[(i + 1) % p.len()]);
            if (b.1 - a.1).abs() < 2.0 * (b.0 - a.0).abs() || (b.1 - a.1).abs() < 3.0 {
                continue;
            }
            for (dx, c) in [(-d, fx::CYAN), (d, fx::PINK)] {
                theme::fill_poly(window, &[a, b, (b.0 + dx, b.1), (a.0 + dx, a.1)], rgb(c));
            }
        }
    }
}

/// Where she is, for the tag's pinned height: her window's origin, placement, sitting.
type TagPinKey = ((i32, i32), std::mem::Discriminant<Placement>, bool);

/// What of the tag to draw: all of it, or all but its base (for the HUD's motion, which draws
/// the base itself, opaque, and fades only what is on it).
#[derive(Clone, Copy, PartialEq)]
enum Part {
    All,
    /// All but its base (the outline's ring, edge and fill) and its block: its words, glyphs
    /// and marks, what crossfades over the opaque base.
    Fore,
    /// Only its block (WORKING's red name block), laid out as the whole: it fades on its own
    /// (`hud::plate_levels`), so the plate never looks empty while its words cross.
    Block,
}

/// What the tag shows, compared without its level meter (a voice level isn't a change).
#[derive(Clone, Debug)]
struct TagShow {
    st: Status,
    unread: Option<lineview::Unread>,
    collapsed: bool,
}

impl PartialEq for TagShow {
    fn eq(&self, o: &TagShow) -> bool {
        let bare = |s: &str| s.chars().filter(|c| !matches!(c, '▮' | '▯')).collect::<String>();
        let (a, b) = (&self.st, &o.st);
        bare(&a.label) == bare(&b.label)
            && (a.key.as_str(), a.plate, a.glyph.as_str(), a.invert) == (b.key.as_str(), b.plate, b.glyph.as_str(), b.invert)
            && self.unread == o.unread
            && self.collapsed == o.collapsed
    }
}

/// The tag's outline at `b` (its ring, and the thinking slivers at `trail`'s step) as X shape
/// rows, device px.
fn tag_rows(cut: Cut, trail: Option<u64>, b: Bounds<Pixels>, sf: f32) -> Vec<ShapeRect> {
    let (x0, y0, x1, y1) = (f32::from(b.left()), f32::from(b.top()), f32::from(b.right()), f32::from(b.bottom()));
    let dev = |pts: &[(f32, f32)]| pts.iter().map(|&(x, y)| (x * sf, y * sf)).collect::<Vec<_>>();
    let mut out = Vec::new();
    for p in theme::outline(cut, x0, y0, x1, y1) {
        shape::poly_rows(&dev(&theme::offset(&p, theme::RING)), &mut out);
    }
    for (p, _) in trail.map(|s| theme::trail(x1, y0, y1, s)).unwrap_or_default() {
        shape::poly_rows(&dev(&p), &mut out);
    }
    if let Cut::Tag(plate) = cut {
        for p in theme::tag_marks(plate, x0, y0, x1, y1) {
            shape::poly_rows(&dev(&theme::offset(&p, theme::RING)), &mut out);
        }
    }
    out
}

/// The rows both `a` and `b` cover (1 px tall rows, as `shape::poly_rows` makes them).
fn rows_and(a: &[ShapeRect], b: &[ShapeRect]) -> Vec<ShapeRect> {
    let mut by_y: std::collections::HashMap<i16, Vec<(i32, i32)>> = std::collections::HashMap::new();
    for r in b {
        by_y.entry(r.1).or_default().push((r.0 as i32, r.0 as i32 + r.2 as i32));
    }
    let mut out = Vec::new();
    for r in a {
        let (a0, a1) = (r.0 as i32, r.0 as i32 + r.2 as i32);
        for &(b0, b1) in by_y.get(&r.1).map_or(&[][..], |v| &v[..]) {
            let (x0, x1) = (a0.max(b0), a1.min(b1));
            if x1 > x0 {
                out.push((x0 as i16, r.1, (x1 - x0) as u16, r.3));
            }
        }
    }
    out
}

/// Bubble panel geometry, logical px in window coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PanelGeom {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    tail_x: f32,
    tip: (f32, f32),
}

impl PanelGeom {
    /// The outline: SHARD's cuts (18 top-left and bottom-right, 6 on the others) and the
    /// blade of a tail on the bottom edge, leaning out at her.
    fn poly(&self) -> Vec<(f32, f32)> {
        theme::bubble(self.x, self.y, self.x + self.w, self.y + self.h, self.tail_x, self.tip)
    }

    /// The mane slivers over its top edge, near the left end.
    fn slivers(&self) -> Vec<Vec<(f32, f32)>> {
        theme::slivers(self.x + 30.0, self.y - SLIVER_H, 36.0, SLIVER_H)
    }

    /// Everything it puts on screen: the panel with its dark ring, and the slivers.
    fn outline(&self) -> Vec<Vec<(f32, f32)>> {
        let mut v = vec![theme::offset(&self.poly(), theme::RING)];
        v.extend(self.slivers());
        v
    }
}

/// The bubble at `w` × `h`: its bottom at `bottom`, 45 % of it left of her head, inside `vis`
/// (logical px); its tail at her head where the cuts allow.
/// The panel `w`×`h` over her head (`head_l`), its bottom at `bottom`, kept inside `vis` and
/// under `top` (window-local logical px).
fn place_panel(w: f32, h: f32, head_l: f32, bottom: f32, top: f32, (vis_l, vis_r): (f32, f32)) -> PanelGeom {
    let x = (head_l - w * 0.45).clamp(vis_l + MARGIN, (vis_r - MARGIN - w).max(vis_l + MARGIN));
    let y = (bottom - h).max(top);
    // The blade's root: 28 px, offset toward the bubble's end it is nearer.
    let lo = x + CUT + 16.0;
    let hi = x + w - CUT - 26.0;
    let tail_x = head_l.clamp(lo, hi.max(lo));
    PanelGeom { x, y, w, h, tail_x, tip: (head_l.clamp(tail_x - 9.0, tail_x + 9.0), y + h + TAIL_H) }
}

/// The bubble's shell: the panel with its frame and dark ring, the mane slivers; `split`: its
/// border's RGB split, px (cyan and pink behind its outline, clear of the ring).
/// `colours`: panel, frame, frame width, ring, slivers.
fn panel_bg(g: PanelGeom, split: f32, (panel_c, frame_c, frame_w, ring_c, sliver_c): (u32, u32, f32, u32, u32)) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |_, _, window, _| {
            let poly = g.poly();
            if split > 0.0 {
                fringe_paint(window, std::slice::from_ref(&poly), split);
            }
            // The dark ring outside the outline (the X shape is the ringed outline), the 2 px
            // red edge inside it, then the mane slivers over the top edge.
            theme::paint(window, &[poly], Fill::framed(panel_c, frame_c, frame_w).ringed(ring_c));
            for p in g.slivers() {
                theme::fill_poly(window, &p, rgb(sliver_c));
            }
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// An opaque outline morphing from `a` into `b` at `q` (0..1), its fill, edge and edge width
/// mixing at `qc`; ringed.
fn morph_bg(a: Vec<theme::Pt>, (fa, ea, wa): (u32, u32, f32), b: Vec<theme::Pt>, (fb, eb, wb): (u32, u32, f32), (q, qc): (f32, f32), ring: u32, split: f32) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |_, _, window, _| {
            let p = theme::morph(&a, &b, q);
            if split > 0.0 {
                fringe_paint(window, std::slice::from_ref(&p), split);
            }
            theme::paint(window, &[p], Fill::framed(theme::mix(fa, fb, qc), theme::mix(ea, eb, qc), wa + (wb - wa) * qc).ringed(ring));
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// A reply's header label: whose turn it answers (his words, typed or said, or another
/// session's), else INCOMING TRANSMISSION; IN THE READER while the reader has it.
fn reply_label(echo: Option<&str>, reader: bool) -> String {
    match echo {
        _ if reader => "IN THE READER".into(),
        // A turn another session woke is theirs, not his.
        Some(e) => match crate::session::origin(e) {
            Some((who, _, text)) => format!("⇄ {who} › {}", crate::session::one_line(&text, 24)),
            None => match crate::voice::spoken(e) {
                Some(said) => format!("◉ YOU › {}", crate::session::one_line(said, 24)),
                None => format!("YOU › {}", crate::session::one_line(e, 26)),
            },
        },
        None => "INCOMING TRANSMISSION".into(),
    }
}

/// A header's label: its words (cut when they must be), a tail shown whole after them or not at
/// all (a prompt's place among more: ` · 1 OF 3`), and whether it outranks the status (a
/// prompt's title: the status steps down before it is cut).
#[derive(Clone, Debug, Default, PartialEq)]
struct HeaderLabel {
    text: String,
    tail: String,
    first: bool,
}

impl HeaderLabel {
    fn whole(&self) -> String {
        format!("{}{}", self.text, self.tail)
    }
}

impl From<String> for HeaderLabel {
    fn from(text: String) -> Self {
        HeaderLabel { text, ..Default::default() }
    }
}

impl From<&str> for HeaderLabel {
    fn from(text: &str) -> Self {
        text.to_string().into()
    }
}

/// A prompt's header label: its title, and its place when more wait (whole, or not at all).
fn prompt_label(title: &str, more: usize) -> HeaderLabel {
    let text = crate::session::one_line(&title.to_uppercase(), 28);
    let tail = if more > 1 { format!(" · 1 OF {more}") } else { String::new() };
    HeaderLabel { text, tail, first: true }
}

/// The header's type: 9.5 px, its letters `HEADER_TRACK` apart (the label semibold, the status
/// bold).
const HEADER_FONT: f32 = 9.5;
const HEADER_TRACK: f32 = 1.5;
/// Its row: the label, a spring, the status, `HEADER_ROW_GAP` apart; and the least air between
/// a label and the status.
const HEADER_ROW_GAP: f32 = 8.0;
const HEADER_GAPS: f32 = 2.0 * HEADER_ROW_GAP;
const HEADER_AIR: f32 = 8.0;
/// The status: its glyph `STATUS_GAP` from its words; on its plate (`STATUS_PLATE_H` tall),
/// `STATUS_PL` of plate before the glyph and `STATUS_PR` after the words.
const STATUS_GAP: f32 = 5.0;
const STATUS_PL: f32 = 6.0;
const STATUS_PR: f32 = 9.0;
const STATUS_PLATE_H: f32 = 14.0;
/// How far the row's clip reaches above and below it: GPUI's `overflow_x_hidden` clips y to its
/// box too, and the plate stands out of the row.
const HEADER_BLEED: f32 = 2.0;
const _: () = assert!(HEADER_H + 2.0 * HEADER_BLEED >= STATUS_PLATE_H);
/// A label cut to fewer chars than this goes instead ("INCO…" says nothing).
const HEADER_KEEP: usize = 6;

/// A level meter's bar.
fn is_bar(c: char) -> bool {
    c == '▮' || c == '▯'
}

/// `s` in the header's type: `cw(char, status)` a glyph's box and its letter spacing (the
/// status bold, the label semibold).
fn header_text_w(s: &str, status: bool, cw: &dyn Fn(char, bool) -> f32) -> f32 {
    s.chars().map(|c| cw(c, status)).sum()
}

/// A status's words and level meter as [`status_text`] draws them (the meter as bars).
fn status_text_w(s: &str, cw: &dyn Fn(char, bool) -> f32) -> f32 {
    theme::metered_runs(s)
        .iter()
        .map(|r| match r {
            theme::Metered::Words(w) => header_text_w(w, true, cw),
            theme::Metered::Meter(bars) => theme::meter_w(bars.len()),
        })
        .sum()
}

/// A status in the header as [`header_row`] draws it, the wider of its two dresses: on its
/// plate or calm (its glyph, then [`status_text`]).
fn header_status_w(s: &str, cw: &dyn Fn(char, bool) -> f32) -> f32 {
    let text = status_text_w(s, cw);
    let plate = STATUS_PL + theme::GLYPH_W + STATUS_GAP + text + STATUS_PR;
    let calm = theme::GLYPH_W + STATUS_GAP + text;
    plate.max(calm)
}

/// A status's words and its level meter, in either dress: the words in the header's bold type
/// (each digit `tab` px wide), the meter as bars, all in `ink`. One for both dresses: the plate
/// drew its meter as glyphs once, hollow boxes from a fallback face (spike's shots, 2026-11-19).
fn status_text(s: &str, tab: f32, ink: u32) -> Div {
    let tab = move |c: char| c.is_ascii_digit().then_some(tab);
    theme::metered_fixed(s, HEADER_TRACK, ink, &tab).text_size(px(HEADER_FONT)).font_weight(FontWeight::BOLD).text_color(rgb(ink))
}

/// A status, whole, then shorter: hands-free's `MIC LIVE · ` off, the level meter off, then its
/// `· …` parts from the end. Whole words and marks only, so a ticking status shortens the same way
/// every second. Hands-free never gives up its name or its clock (Shady, #143: never a form that
/// loses what is ending): `HANDS-FREE 1:12` at its shortest, `HANDS-FREE · ENDS IN 0:09` then
/// `HANDS-FREE 0:09`, never `ENDS IN 0:09` alone.
fn status_steps(s: &str) -> Vec<String> {
    let mut out = vec![s.to_string()];
    let mut push = |t: &str| {
        let t = t.trim();
        if !t.is_empty() && out.last().is_none_or(|l| l != t) {
            out.push(t.to_string());
        }
    };
    let s = s.strip_prefix("MIC LIVE · ").unwrap_or(s);
    push(s);
    let s = s.split(' ').filter(|w| w.is_empty() || !w.chars().all(is_bar)).collect::<Vec<_>>().join(" ");
    push(&s);
    let mut parts: Vec<&str> = s.split(" · ").collect();
    let ending = parts.len() > 1 && parts[0] == "HANDS-FREE" && parts[1].starts_with("ENDS IN ");
    while parts.len() > if ending { 2 } else { 1 } {
        parts.pop();
        push(&parts.join(" · "));
    }
    if ending {
        push(&format!("HANDS-FREE {}", parts[1].trim_start_matches("ENDS IN ")));
    }
    out
}

/// `s` whole if it `fits`, else cut, never mid-character (a grapheme: an emoji with its
/// modifiers, a letter with its marks): after a whole word (`words`; CJK and emoji at any
/// character) or any character, with "…", a separator left hanging dropped. A cut that eats the
/// speaker's `›` ends on the speaker, whole: no "…" (`⇄ SPIKE`). None when that keeps fewer
/// than `keep` characters.
fn cut_to(s: &str, keep: usize, words: bool, fits: impl Fn(&str) -> bool) -> Option<String> {
    if fits(s) {
        return Some(s.to_string());
    }
    cuts(s, keep, words).find(|t| fits(t))
}

/// [`cut_to`]'s cuts of `s`, longest first.
fn cuts(s: &str, keep: usize, words: bool) -> impl Iterator<Item = String> + '_ {
    use unicode_segmentation::UnicodeSegmentation as _;
    let g: Vec<&str> = s.graphemes(true).collect();
    let wide = |g: &str| g.chars().next().is_some_and(|c| c as u32 >= 0x2E80);
    let space = |g: &str| g.chars().all(char::is_whitespace);
    (keep.max(1)..g.len()).rev().filter_map(move |n| {
        if words && !(space(g[n]) || wide(g[n]) || wide(g[n - 1])) {
            return None;
        }
        let head = g[..n].concat();
        let kept = head.trim_end_matches(|c: char| c.is_whitespace() || "›·/".contains(c));
        if kept.graphemes(true).count() < keep {
            return None;
        }
        let speaker = !kept.contains('›') && (head[kept.len()..].contains('›') || g[n..].concat().trim_start().starts_with('›'));
        Some(if speaker { kept.to_string() } else { format!("{kept}…") })
    })
}

/// A status's last resort: cut after a whole word, else anywhere; else only its glyph shows.
fn cut_status(s: &str, fits: impl Fn(&str) -> bool) -> String {
    cut_to(s, 1, true, &fits).or_else(|| cut_to(s, 1, false, &fits)).unwrap_or_default()
}

/// `cw` with every digit as wide as the widest: a ticking timer measures the same each second
/// (the status draws them so, [`status_text`]; a level meter is bars of a fixed size). Boxes,
/// not the font's `tnum`: Exo 2 has it, but its tabular 4 is 618/1000 to the others' 620.
fn tabular(cw: impl Fn(char, bool) -> f32) -> impl Fn(char, bool) -> f32 {
    move |c, status| if c.is_ascii_digit() { ('0'..='9').map(|d| cw(d, status)).fold(0.0, f32::max) } else { cw(c, status) }
}

/// The header's label and status as they fit its row, `room` wide (`cw` as in
/// [`header_text_w`], [`tabular`]). A reply's: the status whole if it fits, the label in what
/// is left (cut, or gone); only with the label gone, the status shorter (`status_steps`), at
/// last cut. A prompt's (`first`): its label whole beside the longest step that leaves it room,
/// else its title cut beside the shortest step, else its title's shortest cut beside the status
/// cut (or its glyph alone), else as a reply's. A label's tail shows whole or not at all.
fn fit_header(room: f32, label: &HeaderLabel, status: &str, cw: &dyn Fn(char, bool) -> f32) -> (String, String) {
    let free = room - HEADER_GAPS;
    let steps = status_steps(status);
    let tail_w = header_text_w(&label.tail, false, cw);
    // The label beside status `s`: whole, or its words cut and its tail whole.
    let beside = |s: &str| {
        let left = free - header_status_w(s, cw) - HEADER_AIR;
        cut_to(&label.text, HEADER_KEEP, true, |t| header_text_w(t, false, cw) + tail_w <= left).map(|t| format!("{t}{}", label.tail))
    };
    if label.first && !label.text.is_empty() {
        let whole = label.whole();
        let whole_w = header_text_w(&whole, false, cw);
        if let Some(s) = steps.iter().find(|s| whole_w <= free - header_status_w(s, cw) - HEADER_AIR) {
            return (whole, s.clone());
        }
        let last = steps.last().map_or("", String::as_str);
        if let Some(l) = beside(last) {
            return (l, last.to_string());
        }
        let l = format!("{}{}", cuts(&label.text, HEADER_KEEP, true).last().unwrap_or_else(|| label.text.clone()), label.tail);
        let left = free - header_text_w(&l, false, cw) - HEADER_AIR;
        if header_status_w("", cw) <= left {
            return (l, cut_status(last, |t| header_status_w(t, cw) <= left));
        }
    }
    let short = match steps.iter().find(|s| header_status_w(s, cw) <= free) {
        Some(s) => s.clone(),
        None => cut_status(steps.last().map_or("", String::as_str), |t| header_status_w(t, cw) <= free),
    };
    let label = if short == status { beside(&short) } else { None };
    (label.unwrap_or_default(), short)
}

/// How a header's status is dressed: its glyph, its plate's silhouette and paint (`key`,
/// `tone`), on its plate (`invert`, or a summon's `pulse`: the bone swallowtail) or calm; a
/// prompt's label `bright`; the digits' box (`tabular`: as wide as they were measured).
#[derive(Clone, Debug, PartialEq)]
struct HeaderDress {
    glyph: String,
    plate: Plate,
    key: String,
    tone: u32,
    invert: bool,
    pulse: bool,
    bright: bool,
    tab: f32,
}

/// The header's glyph widths, (char, bold) → px.
type GlyphMemo = RefCell<std::collections::HashMap<(char, bool), f32>>;

/// GPUI's own widths of a header row as it laid it out: its label's (whole, before any clip),
/// the gaps, its status's.
type HeaderProbe = Rc<dyn Fn([f32; 3])>;

/// The header row, live or in a closing ghost (the same words, the same look): the label, a
/// spring, the status. Should the words ever be wider than [`fit_header`] measured, the label
/// shrinks and clips and the row clips at its ends (in x only); never past the frame.
fn header_row(label: &str, status: &str, d: &HeaderDress, pal: Pal, probe: Option<HeaderProbe>) -> Div {
    let label_c = if d.bright { pal.text } else { pal.dim };
    let natural = Rc::new(Cell::new(0.0f32));
    let mut label_box = div()
        .flex()
        .items_center()
        .h(px(HEADER_H + 2.0 * HEADER_BLEED))
        .flex_shrink(1.0)
        .min_w(px(0.0))
        .overflow_x_hidden()
        .child(tracked(label, HEADER_TRACK).text_size(px(HEADER_FONT)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(label_c)));
    if probe.is_some() {
        let n = natural.clone();
        label_box = label_box.on_children_prepainted(move |b, _, _| n.set(b.first().map_or(0.0, |b| f32::from(b.size.width))));
    }
    let status = if d.invert || d.pulse {
        // The nameplate's own paint, on its first beat (NEEDS YOU: the bone swallowtail;
        // ERROR: black, red type).
        let hl = pal.look(d.plate, &d.key, d.tone, true, false);
        let cut = if d.plate == Plate::Flag || d.pulse { Cut::Swallow(4.0) } else { Cut::Tab(4.0) };
        theme::plate(cut, Fill::framed(hl.fill, hl.edge, 1.5))
            .flex_none()
            .h(px(STATUS_PLATE_H))
            .pl(px(STATUS_PL))
            .pr(px(STATUS_PR))
            .gap(px(STATUS_GAP))
            .child(glyph(&d.glyph, hl.mark, hl.fill))
            .child(status_text(status, d.tab, hl.ink))
    } else {
        // Calm: a bone glyph, the state in text-dim (r21: a red dot read as "recording" or
        // "offline").
        let glyph_c = if d.tone == pal.accent { pal.text } else { d.tone };
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(STATUS_GAP))
            .child(glyph(&d.glyph, glyph_c, pal.panel))
            .child(status_text(status, d.tab, pal.dim))
    };
    let mut row = div()
        .absolute()
        .top(px(PAD_T - HEADER_BLEED))
        .left(px(PAD_L))
        .right(px(PAD_R))
        .h(px(HEADER_H + 2.0 * HEADER_BLEED))
        .flex()
        .items_center()
        .gap(px(HEADER_ROW_GAP))
        .line_height(px(HEADER_H))
        .overflow_x_hidden()
        .child(label_box)
        .child(div().flex_1())
        .child(status);
    if let Some(p) = probe {
        row = row.on_children_prepainted(move |b, _, _| {
            if let [l, spring, s] = &b[..] {
                let gaps = f32::from(spring.origin.x - (l.origin.x + l.size.width)) + f32::from(s.origin.x - (spring.origin.x + spring.size.width));
                p([natural.get(), gaps, f32::from(s.size.width)]);
            }
        });
    }
    row
}

/// What a closing bubble is drawn from: where it was, its words, its header's look.
#[derive(Clone, Debug)]
struct GhostSnap {
    g: PanelGeom,
    header_label: String,
    label: String,
    dress: HeaderDress,
    lines: Vec<String>,
    foot_zone: f32,
    frame_c: u32,
}

const HEARTS: [(f32, f32, f32, u32); 4] = [
    // dx, size, delay ms, colour
    (-14.0, 36.0, 0.0, 0xff3e83),
    (32.0, 28.0, 90.0, 0xff79b8),
    (-48.0, 23.0, 170.0, 0xff1f63),
    (12.0, 18.0, 250.0, 0xffb3d9),
];

impl Render for Avatar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Her work area: asked once a frame (the bubble's span and top, the menu, the probe).
        self.area_memo.set(Some(None));
        let e = self.frame(window, cx);
        self.area_memo.set(None);
        e
    }
}

impl Avatar {
    fn frame(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        self.renders += 1;
        let now = Instant::now();
        // Held: the window goes where the pointer was for this frame, and the next frame is
        // asked for while the pointer moves.
        self.rag_follow(now);
        if self.rag_following(now) {
            window.request_animation_frame();
        }
        // This frame draws the current pose: a pending step rode on it.
        self.pose_last = self.pose_at(now);
        self.pose_wait = None;
        let l = self.layout;
        let sf = l.sf;
        let pal = self.pack.palette();
        if let Some(Some((t0, true))) = self.timing
            && self.bubble.as_ref().is_some_and(|b| b.stream && b.shown > 0 && !b.collapsed)
        {
            elog!("timing: first word on screen {} ms after Enter", t0.elapsed().as_millis());
            self.timing = Some(None);
        }
        // Wrapped to the text box the bubble has where she is (narrower at a monitor's edge:
        // wrapped to the widest box, lines ran past it and were cut).
        let text_box = self.text_box_w();
        if let Some(b) = &self.bubble
            && !b.collapsed
            && b.wrap.as_ref().is_none_or(|w| w.at != text_box)
        {
            let w = self.wrap_text(&b.text, text_box, FontWeight::SEMIBOLD, true, window, cx);
            if let Some(b) = &mut self.bubble {
                b.wrap = Some(w);
            }
        }
        // Carried: the rag's committed frame and plan on top, its next one underneath.
        let rag_shown = self.rag.as_ref().map(|r| (r.cur.clone().or_else(|| r.next.clone()), r.next.clone()));
        self.rag_painted();
        self.log_drawn();
        let rag_flight = self.rag_json().get("phase").and_then(|p| p.as_str()).is_some_and(|p| p == "fling" || p == "drop");
        let shown_i = rag_shown.as_ref().and_then(|(c, _)| c.as_ref().map(|c| c.frame)).unwrap_or_else(|| self.anim.frame());
        if frame_log() && std::mem::replace(&mut self.frame_logged, shown_i) != shown_i {
            let id = self.pack.frames.get(shown_i).map_or("?", |f| f.id.as_str());
            elog!("frame {} {id}{}", self.t_start.elapsed().as_millis(), self.glitch.as_ref().map_or(String::new(), |g| format!(" glitch {:?}", g.kind)));
        }
        if self.arrive.unfold.is_some_and(|t0| now.saturating_duration_since(t0).as_millis() as u64 >= arriveview::UNFOLD_MS) {
            self.arrive.unfold = None;
        }
        let frame = self.frame_or_default(shown_i);
        // HUD placement follows the mood's resting frame, so loops don't make it jitter.
        let base = self.frame_or_default(self.anim.base()).or(frame);
        // …but a taller one-shot (an entry clip) pushes it up so it never sits on the hair.
        // The tag's column is the art's own (unmirrored) head: a turn never moves it (a moved
        // tag sits out of the shape for two frames: it blinked out mid-turn).
        let raw_base = self.raw_frame_or_default(self.anim.base());
        let raw_frame = self.raw_frame_or_default(shown_i);
        let head_x = raw_base.or(raw_frame).map_or(l.geo.width as i32 / 2, |f| f.head_x);
        let mut base_top = base.map_or(0, |f| f.top.min(frame.map_or(f.top, |c| c.top)));
        // While a bubble is up its height holds (per resting frame): a one-shot raising a hand
        // made it jump ~10 px and back.
        if self.panel_up() {
            match self.hud_top.get() {
                Some((b, t)) if b == self.anim.base() => base_top = t,
                _ => self.hud_top.set(Some((self.anim.base(), base_top))),
            }
        } else {
            self.hud_top.set(None);
        }
        let top_l = (l.avatar_y + base_top) as f32 / sf;
        let head_l = (l.avatar_x + head_x) as f32 / sf;
        // The tag's column, pinned while she stays put: a mood's resting pose (THINKING's head
        // a few px over) doesn't shift it; a real move of her head (24 px) does.
        let pin_key = (self.origin, std::mem::discriminant(&self.placement), self.sitting());
        let tag_x = match self.tag_pin.get() {
            Some((k, _, x)) if k == pin_key && (x - head_x).abs() < (24.0 * sf) as i32 => x,
            _ => head_x,
        };
        let tag_l = (l.avatar_x + tag_x) as f32 / sf;
        // The status tag sits just clear of the hair under the tag itself (this frame and
        // the resting one), not of the whole silhouette.
        let tag_hair = {
            // Sampled as wide as a usual label at least: the plate doesn't rise or sink with
            // its own text's width.
            let tw = self.tag_w.get().max(TAG_HAIR_W);
            let (c0, c1) = (((tag_l - tw / 2.0) * sf) as i32 - l.avatar_x - 4, ((tag_l + tw / 2.0) * sf) as i32 - l.avatar_x + 4);
            // Clear of the hair under it facing either way (the profile mirrors by reversal):
            // its height doesn't change on a turn either.
            let both = self.mirror_cfg.drag || self.mirror_cfg.own;
            let under = |f: Option<&Frame>| {
                f.and_then(|f| {
                    let n = f.profile.len() as i32;
                    let cols = c0.max(0)..c1.min(n);
                    let own = cols.clone().map(|x| f.profile[x as usize]).min();
                    let other = if both { cols.map(|x| f.profile[(n - 1 - x) as usize]).min() } else { None };
                    own.into_iter().chain(other).min()
                })
                .filter(|&v| v != i16::MAX)
                .map(i32::from)
            };
            // Pinned while she stays put: a mood's resting pose (THINKING's chin rest) never
            // lowers it; a moving frame (an arm up) may still lift it for a moment.
            let base = match (self.tag_pin.get(), under(raw_base)) {
                (Some((k, p, _)), b) if k == pin_key => Some(b.map_or(p, |b| b.min(p))),
                (_, b) => b,
            };
            if let Some(b) = base {
                self.tag_pin.set(Some((pin_key, b, tag_x)));
            }
            base.into_iter().chain(under(raw_frame)).min().unwrap_or(base_top)
        };
        let image = frame.map(|f| f.image.clone());
        // Where the image sits in the avatar rect (a strip's cell is its opaque box).
        let image_at = frame.map(|f| (f.at, f.image_size()));
        let rects = frame.map(|f| f.rects.clone()).unwrap_or_default();
        let hidden = self.hidden || frame.is_none();
        // Painted while still outside her shape (a drawn touchdown, the frame before it shows).
        let prepaint = hidden && frame.is_some() && self.arrive.prepaint && self.teleport.is_some();
        let unpainted = hidden && !prepaint;
        let has_frame = frame.is_some() && !hidden;
        // P6: while she's carried or flying, the bounding shape's rows merged within 1 px
        // (inward only): Xorg's per-move cost scales with the shape's rects (1,220 -> ~570).
        let motion_tol = shape_tol().or(self.rag.is_some().then_some(1));
        let (aw, ah) = (l.geo.width as i32, l.geo.height as i32);

        // Body plan: squash, glitch.
        let mut plan = BodyPlan::plain();
        plan.pivot = self.pivot();
        if let Some(t0) = self.squash
            && let Some((sx, sy)) = self.squash_at(t0, now)
            && self.rag.is_none()
        {
            plan.sx = sx;
            plan.sy = sy;
        }
        if let Some((Some(c), _)) = &rag_shown {
            plan = c.plan.clone();
        }
        // The sit's legs unfolding over the edge (a CapriCore perch arrival): rows below the
        // seat line come in top-down.
        let unfold_at = |at: Instant| {
            let (Some(t0), Some(f), Some(sy)) = (self.arrive.unfold, frame, l.seat_y) else { return None };
            if !self.sitting() || self.rag.is_some() || at < t0 {
                return None;
            }
            let ms = at.saturating_duration_since(t0).as_millis() as u64;
            let seat = sy - l.avatar_y;
            Some(arriveview::unfold_bands(f.top.min(seat), seat, f.bottom, arriveview::unfold_depth(ms), arriveview::UNFOLD_SEED))
        };
        let unfolding = unfold_at(now).is_some();
        if let Some(bands) = unfold_at(now) {
            plan.slices = Some(if plan.sx != 1.0 || plan.sy != 1.0 { fx::scale_bands(&bands, plan.pivot, plan.sx, plan.sy) } else { bands });
        }
        // Its next steps go underneath: the legs reach further down each frame, and where they
        // grow past this frame's, last frame's paint shows until this one lands (r34: a faint
        // dark copy of the lower legs). Every step up to two frames ahead, so there's no gap
        // between where they are and where they'll be.
        // All of the sit underneath while it does (and the frames before it starts: a present
        // lands up to two frames late), so every row that comes in shows her legs at once.
        let unfold_next = unfolding || self.arrive.unfold.is_some_and(|t0| t0 > now && t0 <= now + FRAME_FX * 2);
        let unfold_first = self.arrive.unfold.filter(|&t0| t0 > now && t0 <= now + FRAME_FX * 2).map(|t0| self.anim.frame_at(t0));
        // A drawn arrival's first frames: the plain red land silhouette (its window's old
        // pixels would show through the new shape for a frame).
        if self.arrive.red_until.is_some_and(|t| now < t) || prepaint {
            plan.tint = Some(fx::BOLT_RED);
        }
        let sliver_px = (l.ground_x - l.avatar_x) as f32;
        if let Some(sx) = self.sliver_sx(now) {
            plan.sx = sx;
            plan.pivot.0 = sliver_px;
        }
        // A turn: its shape now; its next one goes underneath (with the art it shows then),
        // not the unsquashed frame (that peeked out at her edges as shards on the rebound).
        let turning = self.rag.is_none() && self.turn.is_some();
        if let Some(((kx, ky), _)) = self.turn_at(now).filter(|_| turning) {
            plan.sx *= kx;
            plan.sy *= ky;
            plan.pivot = (sliver_px, plan.pivot.1);
        }
        // The next frame's plan, painted underneath this one. The bounding shape is set when
        // a frame paints, but its present lands up to a frame later, so wherever the next
        // shape grows, this frame's pixels show for a moment. Without an underlay they're
        // transparent (black slabs without a compositor); with it, they're what comes next.
        let mut next: Option<BodyPlan> = None;
        if let Some(sx) = self.glitch.and_then(|g| g.squeeze_sx(now)) {
            // A quiet exit: squeezed in one piece; the next width goes underneath.
            plan.sx = sx;
            plan.pivot.0 = sliver_px;
            let mut n = plan.clone();
            n.sx = self.glitch.and_then(|g| g.squeeze_sx(now + FRAME_FX)).unwrap_or(sx);
            next = Some(n);
        } else if let Some(g) = self.glitch {
            let (top, face, bx0, bx1) = frame.map_or((0, None, 0, aw), |f| {
                let (x0, x1) = f.profile.iter().enumerate().filter(|p| *p.1 != i16::MAX).fold((aw, 0), |a, (i, _)| (a.0.min(i as i32), a.1.max(i as i32)));
                (f.top, g.keeps_face().then_some(f.face), x0, x1.max(x0 + 1))
            });
            // Last frame's tag rows (avatar-local device px), so a cut tears the plate.
            let tag = self.tag_box.get().filter(|_| g.tears_tag).map(|b| {
                let y = f32::from(b.origin.y) * sf - l.avatar_y as f32;
                (y as i32, (y + f32::from(b.size.height) * sf) as i32)
            });
            let (step, laid_at) = match self.glitch_step.get() {
                (Some(t0), n) if t0 == g.t0 => (n, self.glitch_at.get()),
                _ => (0, None),
            };
            self.glitch_step.set((Some(g.t0), step + 1));
            let base = plan.clone();
            // Landing on a window top: the rows at the edge and below stay put (her legs never
            // tear across the edge line, the touchdown's dark parts never smear along it).
            // Touching down into a drawn pose (lachy's art): it lands clean on the cut frame (the
            // red silhouette before it is the touchdown's; tears after it frayed her hair).
            let drawn_land = g.kind == GlitchKind::Land && self.sitting() && self.pack.frames.get(shown_i).is_some_and(|f| f.cell.is_some());
            let still_legs = (matches!(g.kind, GlitchKind::Land | GlitchKind::Seam) && self.sitting())
                .then_some(l.seat_y)
                .flatten()
                .map(|s| s - l.avatar_y - (24.0 * sf).round() as i32);
            // Carried or landing, the next frame is the rag's next plan: the pattern goes
            // underneath on that (its squash and frame), not on this one.
            let rag_next = rag_shown.as_ref().and_then(|(_, n)| n.clone());
            let lay_on = |b: &BodyPlan, at: Instant, step: u64| {
                let mut p = b.clone();
                p.glitch(fx::GlitchStep {
                    strength: g.strength(at),
                    coverage: g.coverage(at),
                    seed: g.step_seed(step),
                    order: g.seed(),
                    y0: -l.avatar_y,
                    h: ah,
                    body: (bx0, top, bx1 - bx0, ah - top),
                    face,
                    solid: g.solid(at),
                    tag,
                    sf,
                    calm: g.kind == GlitchKind::Land,
                    still_from: still_legs,
                    light: g.kind == GlitchKind::Seam,
                });
                // The drawn pose lands as itself on the cut frame (no red silhouette of it).
                p.tint = if drawn_land { None } else { g.tint(at) };
                p
            };
            // Out of a still figure, the first frame stays still and lays the first pattern
            // underneath (one frame late, no black slabs on the onset).
            // A swap's frames before its cut: the same (its step goes on the cut frame).
            let pre_roll = (step == 0 && matches!(g.kind, GlitchKind::Burst | GlitchKind::Big | GlitchKind::Vanish | GlitchKind::Seam)) || now < g.t0;
            if drawn_land {
                // Clean from the cut on: this frame and the next as they are.
            } else if !pre_roll {
                // At the time it was laid underneath last frame (the frame came later or
                // sooner than planned: a pattern laid at `now` instead would grow the shape
                // where nothing was painted, a black slab without a compositor).
                plan = lay_on(&base, laid_at.unwrap_or(now), step);
            }
            let at = (now + FRAME_FX).max(g.t0);
            self.glitch_at.set(Some(at));
            let next_base = rag_next.as_ref().map_or(base, |n| n.plan.clone());
            next = Some(if g.done(at) || drawn_land { next_base.clone() } else { lay_on(&next_base, at, step + 1) });
        }
        if unfold_next && unfold_first.is_none() && next.is_none() {
            let mut n = plan.clone();
            n.slices = None;
            next = Some(n);
        }
        // The sliver widens next frame: that width goes underneath.
        if let Some(sx) = self.sliver_sx(now + FRAME_FX).or(self.sliver.map(|_| 1.0)) {
            let n = next.get_or_insert_with(|| {
                let mut p = BodyPlan::plain();
                p.pivot = plan.pivot;
                p
            });
            n.sx = sx;
            n.pivot.0 = sliver_px;
        }
        // The rag's next plan (and frame) goes underneath (§4: commit one frame ahead).
        let mut next_img: Option<(Arc<RenderImage>, ImageBox)> = None;
        if let Some((_, Some(n))) = &rag_shown {
            // Under a glitch, `next` is already the pattern laid on this plan.
            if self.glitch.is_none() {
                next = Some(n.plan.clone());
            }
            if n.frame != shown_i {
                next_img = self.frame_or_default(n.frame).map(|f| (f.image.clone(), (f.at, f.image_size())));
            }
        }
        // The frame changes before the next one (an arrival's cut, a blink): that frame goes
        // underneath, its silhouette in the tint when tinted (where it grows past this one, the
        // window showed what it hadn't drawn: a dark slab of her new legs at a perch cut).
        let mut next_rects: Option<Arc<Vec<ShapeRect>>> = None;
        if self.rag.is_none() && !hidden {
            let nf = unfold_first.unwrap_or_else(|| self.anim.frame_at(now + FRAME_FX));
            if nf != shown_i
                && let Some(f) = self.frame_or_default(nf)
            {
                next_img = Some((f.image.clone(), (f.at, f.image_size())));
                next_rects = Some(f.rects.clone());
                if next.is_none() || unfold_first.is_some() {
                    let mut n = next.take().unwrap_or_else(|| plan.clone());
                    n.slices = None;
                    next = Some(n);
                }
            }
        }
        // A drawing changed without warning (a snap turn, a walk setting off): the last one goes
        // underneath for this paint. The screen holds the last present until this one lands (a
        // frame late): clipped to the new outline at once, that was the old drawing cut to the
        // new one's shape (a shredded frame). One frame of the old outline around the new
        // drawing instead. A change laid underneath ahead (the look-ahead above) needs none; on
        // the cut frame this one wins over laying the next cell ahead (a strip's next cell is
        // about the same outline).
        let prev_drawn = self.drawn_last.take();
        if let Some(img) = &image {
            self.drawn_last = Some(DrawnLast {
                img: img.clone(),
                at: image_at.unwrap_or_default(),
                rects: rects.clone(),
                next: next_img.as_ref().map(|n| n.0.clone()),
            });
        }
        if self.rag.is_none()
            && !hidden
            && let (Some(p), Some(img)) = (prev_drawn, &image)
            && !Arc::ptr_eq(&p.img, img)
            && !p.next.as_ref().is_some_and(|n| Arc::ptr_eq(n, img))
        {
            // As it was (a seam's next pattern on it would only fray it).
            next_img = Some((p.img, p.at));
            next_rects = Some(p.rects);
            let mut n = plan.clone();
            n.slices = None;
            next = Some(n);
        }
        // Alpha mode (a compositor shows the window's own alpha): nothing is clipped by a
        // bounding shape, so everything painted shows, and there is no shape lag to cover.
        // Every underlay below (the next plan, the 8-way smear under posed bands, the
        // unsquashed frame, the tag's next strips) would show as stacked offset copies of her
        // edges: none of them in alpha mode.
        let alpha = self.os.composited();
        if alpha {
            next = None;
            next_img = None;
        }
        // Device px the art is also painted at underneath the posed bands (see the body).
        let mut under = 0.0f32;
        if plan.slices.is_none() && plan.sx == 1.0 && plan.sy == 1.0 && !hidden && self.rag.is_none() {
            let pose = self.pose_at(now);
            let fi = self.anim.frame();
            let swing = self.fr(fi).and_then(|f| self.swing_bands(fi, f, false));
            if (pose != fx::Pose::default() || swing.is_some())
                && let Some(f) = self.fr(fi)
            {
                let rows = self.pose_rows(fi, f);
                let bands = swing.unwrap_or_else(|| fx::pose_bands(pose, rows));
                // Mirrored, the pose's kicking leg is on the other side of the split.
                let mir = self.mirrored(fi);
                plan.leg = fx::pose_leg(pose, rows, &bands).map(|mut k| {
                    k.right ^= mir;
                    k
                });
                plan.slices = Some(bands);
                under = if alpha { 0.0 } else { (POSE_REACH * sf).ceil() };
                // The chain swing moves more per frame than the smear reaches: its next
                // bands go underneath (commit-ahead).
                if next.is_none()
                    && !alpha
                    && let Some(nb) = self.swing_bands(fi, f, true)
                {
                    let np = self.pose_at(now + Duration::from_millis(33));
                    let mut n = BodyPlan::plain();
                    n.leg = fx::pose_leg(np, rows, &nb).map(|mut k| {
                        k.right ^= mir;
                        k
                    });
                    n.slices = Some(nb);
                    next = Some(n);
                }
            }
        }
        // The glitch ends next frame: the plain or posed figure comes back.
        if !turning && next.as_ref().is_some_and(|n| n.slices.is_none()) {
            under = (POSE_REACH * sf).ceil();
        }
        let nrects: &[ShapeRect] = next_rects.as_deref().map_or(&rects[..], |v| &v[..]);
        let next_ghosts = next.as_ref().filter(|n| n.has_ghosts() && !hidden).map(|n| n.ghost_rects(nrects)).unwrap_or_default();
        let next_fill: Vec<(ShapeRect, u32)> = next
            .as_ref()
            .filter(|_| !hidden)
            .map(|n| match n.tint {
                Some(c) => n.body_rects(nrects).into_iter().map(|r| (r, c)).collect(),
                None => n.solid_rects(nrects),
            })
            .unwrap_or_default();

        let next = next.filter(|_| !hidden).map(Rc::new);
        let next_tag = next.clone();
        let plan = Rc::new(plan);
        let mut body_shape: Vec<ShapeRect> = if hidden {
            Vec::new()
        } else if plan.is_plain() {
            rects.to_vec()
        } else {
            plan.shape(&rects)
        };
        // Shape mode turn: the art as it is (it's on screen already), shown through a band
        // about her feet (`facing::turn_band`); only the shape moves, so nothing lands late.
        if turning && !alpha {
            if let Some((frac, _)) = crate::facing::turn_band(self.turn_frame)
                && !hidden
            {
                let p = sliver_px as i32;
                let x0 = body_shape.iter().map(|r| r.0 as i32).min().unwrap_or(p);
                let x1 = body_shape.iter().map(|r| r.0 as i32 + r.2 as i32).max().unwrap_or(p);
                let half = (((p - x0).max(x1 - p)) as f32 * frac).max(3.0) as i32;
                let (a, b) = (p - half, p + half);
                let clipped: Vec<ShapeRect> = body_shape
                    .iter()
                    .filter_map(|r| {
                        let (rx0, rx1) = ((r.0 as i32).max(a), (r.0 as i32 + r.2 as i32).min(b));
                        (rx1 > rx0).then(|| (rx0 as i16, r.1, (rx1 - rx0) as u16, r.3))
                    })
                    .collect();
                if !clipped.is_empty() {
                    body_shape = clipped;
                }
            }
            self.turn_frame += 1;
        }
        if !alpha {
            let red = self.arrive.red_until.is_some_and(|t| now < t) && !hidden && self.teleport.is_some();
            let shape = body_shape.clone();
            self.sync_cover(&shape, (aw, ah), red);
        }
        let ghost_rects = if !plan.has_ghosts() || hidden { Vec::new() } else { plan.ghost_rects(&rects) };
        let solid_rects = if plan.solid.iter().all(Option::is_none) || hidden { Vec::new() } else { plan.solid_rects(&rects) };
        let tint_rects = if plan.tint.is_some() && !unpainted { plan.body_rects(&rects) } else { Vec::new() };
        let bar_rects = if hidden || plan.tint.is_some() { Vec::new() } else { plan.bar_rects(&rects) };
        let entity = cx.entity();
        let warm: Vec<Arc<RenderImage>> = if self.loaded && !self.warmed {
            self.warmed = true;
            self.frames.iter().flatten().map(|f| f.image.clone()).collect()
        } else {
            Vec::new()
        };

        let menu_cell: Cell2 = Rc::new(Cell::new(None));
        // The menu laid out unseen this frame (to be measured), and its rows' signature.
        let (mut menu_unseen, mut menu_sig) = (false, 0u32);
        let tag_cell: Cell2 = Rc::new(Cell::new(None));
        let mut root = div().size_full().relative().font_family(self.font.clone()).text_color(rgb(pal.text));
        // Effect layers under her (the perch shadow), when her window paints them.
        if self.os.fx_in_scene() {
            let os = self.os.clone();
            root = root.child(canvas(|_, _, _| (), move |_, _, window, _| os.paint_fx(window, true, sf)).absolute().top_0().left_0().size_full());
        }

        // The body.
        let plan2 = plan.clone();
        root = root.child(
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    if !warm.is_empty() {
                        let off = ContentMask { bounds: Bounds::new(point(px(-8.0), px(-8.0)), size(px(1.0), px(1.0))) };
                        window.with_content_mask(Some(off), |window| {
                            for img in warm {
                                window.paint_image(bounds, bounds, Corners::default(), img, 0, false).ok();
                            }
                        });
                    }
                    let (ax, ay) = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
                    let lp = |v: f32| v / sf;
                    let rect = |x: f32, y: f32, w: f32, h: f32| Bounds::new(point(px(ax + lp(x)), px(ay + lp(y))), size(px(lp(w)), px(lp(h))));
                    // The image's bounds when the whole avatar rect is drawn at (x, y, w, h).
                    let cur_at = image_at.unwrap_or(((0, 0), (aw, ah)));
                    let put = |at: ((i32, i32), (i32, i32)), x: f32, y: f32, w: f32, h: f32| {
                        let (a, b, c, d) = crate::frames::place_in(at, (x, y, w, h), aw, ah);
                        rect(a, b, c, d)
                    };
                    if let (Some(img), false) = (image, unpainted) {
                        // Underlays first: invisible outside this frame's shape and covered
                        // inside it, they fill the strips the next shape grows into.
                        if under > 0.0 {
                            let (ix, iy, iw, ih) = plan2.image_rect(aw, ah);
                            for k in [1.0, 0.5] {
                                for (ox, oy) in [(-1.0, -1.0), (0.0, -1.0), (1.0, -1.0), (-1.0, 0.0), (1.0, 0.0), (-1.0, 1.0), (0.0, 1.0), (1.0, 1.0)] {
                                    let r = put(cur_at, ix + ox * under * k, iy + oy * under * k, iw, ih);
                                    window.paint_image(r, r, Corners::default(), img.clone(), 0, false).ok();
                                }
                            }
                        }
                        if let Some(n) = &next {
                            for &(r, c) in next_ghosts.iter().chain(&next_fill) {
                                window.paint_quad(fill(rect(r.0 as f32, r.1 as f32, r.2 as f32, r.3 as f32), rgb(c)));
                            }
                            let (nx, ny, nw, nh) = n.image_rect(aw, ah);
                            let (img, n_at) = next_img.clone().unwrap_or_else(|| (img.clone(), cur_at));
                            match (&n.slices, n.tint) {
                                (_, Some(_)) => {}
                                (None, None) => {
                                    let r = put(n_at, nx, ny, nw, nh);
                                    window.paint_image(r, r, Corners::default(), img.clone(), 0, false).ok();
                                }
                                (Some(bands), None) => {
                                    for (i, &(y0, y1, dx, dy)) in bands.iter().enumerate() {
                                        if n.solid.get(i).is_some_and(Option::is_some) {
                                            continue;
                                        }
                                        let shifted = put(n_at, nx + dx as f32, ny + dy as f32, nw, nh);
                                        let clip = rect(nx + dx as f32, (y0 + dy) as f32, nw, (y1 - y0) as f32);
                                        window.paint_image(clip, shifted, Corners::default(), img.clone(), 0, false).ok();
                                    }
                                }
                            }
                        }
                        for &(r, c) in &ghost_rects {
                            window.paint_quad(fill(rect(r.0 as f32, r.1 as f32, r.2 as f32, r.3 as f32), rgb(c)));
                        }
                        let (ix, iy, iw, ih) = plan2.image_rect(aw, ah);
                        let ib = rect(ix, iy, iw, ih);
                        match &plan2.slices {
                            _ if plan2.tint.is_some() => {
                                let c = rgb(plan2.tint.unwrap_or(fx::BOLT_RED));
                                for r in &tint_rects {
                                    window.paint_quad(fill(rect(r.0 as f32, r.1 as f32, r.2 as f32, r.3 as f32), c));
                                }
                            }
                            None => {
                                // Squashed: the unsquashed frame goes underneath. Outside the
                                // (squashed) bounding shape it's invisible, but it fills the
                                // window's backing pixels there, so the band the shape grows
                                // back into on the rebound shows hair, not stale black.
                                if (plan2.sy < 1.0 || plan2.sx < 1.0) && !alpha && !turning {
                                    let full = rect(0.0, 0.0, aw as f32, ah as f32);
                                    window.paint_image(full, put(cur_at, 0.0, 0.0, aw as f32, ah as f32), Corners::default(), img.clone(), 0, false).ok();
                                }
                                window.paint_image(ib, put(cur_at, ix, iy, iw, ih), Corners::default(), img, 0, false).ok();
                            }
                            Some(bands) => {
                                for (r, c) in &solid_rects {
                                    window.paint_quad(fill(rect(r.0 as f32, r.1 as f32, r.2 as f32, r.3 as f32), rgb(*c)));
                                }
                                for (i, &(y0, y1, dx, dy)) in bands.iter().enumerate() {
                                    if plan2.solid.get(i).is_some_and(Option::is_some) {
                                        continue;
                                    }
                                    let kick = plan2.leg.as_ref().and_then(|l| Some((l, *l.dx.get(i)?))).filter(|(_, d)| *d != 0);
                                    if let Some((l, e)) = kick {
                                        // The kicking leg's columns move on their own.
                                        let s = l.split as f32;
                                        let (still, moving) = if l.right { ((ix, s - ix), (s, ix + iw - s)) } else { ((s, ix + iw - s), (ix, s - ix)) };
                                        for ((x0, w), d) in [(still, dx), (moving, dx + e)] {
                                            let shifted = put(cur_at, ix + d as f32, iy + dy as f32, iw, ih);
                                            let clip = rect(x0 + d as f32, (y0 + dy) as f32, w, (y1 - y0) as f32);
                                            window.paint_image(clip, shifted, Corners::default(), img.clone(), 0, false).ok();
                                        }
                                        continue;
                                    }
                                    let shifted = put(cur_at, ix + dx as f32, iy + dy as f32, iw, ih);
                                    let clip = rect(ix + dx as f32, (y0 + dy) as f32, iw, (y1 - y0) as f32);
                                    window.paint_image(clip, shifted, Corners::default(), img.clone(), 0, false).ok();
                                }
                            }
                        }
                        if plan2.scan > 0.02 {
                            let (dark, light) = (with_alpha(0x02040a, plan2.scan), with_alpha(0x02040a, plan2.scan * 0.4));
                            let in_face = |y: i32| plan2.face.is_some_and(|(a, b)| y >= a && y < b);
                            let mut y = 0;
                            while y < ah {
                                let c = if in_face(y) { light } else { dark };
                                window.paint_quad(fill(rect(-120.0, y as f32, aw as f32 + 240.0, (1.0 * sf).max(1.0)), c));
                                y += (3.0 * sf).round() as i32;
                            }
                        }
                        for &(r, c) in &bar_rects {
                            window.paint_quad(fill(rect(r.0 as f32, r.1 as f32, r.2 as f32, r.3 as f32), rgb(c)));
                        }
                    }
                    let e = entity.clone();
                    window.on_mouse_event(move |ev: &MouseDownEvent, phase, _, cx| {
                        if phase == DispatchPhase::Bubble {
                            e.update(cx, |v, cx| v.mouse_down(ev, cx));
                        }
                    });
                    let e = entity.clone();
                    window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _, cx| {
                        if phase == DispatchPhase::Bubble {
                            e.update(cx, |v, cx| v.mouse_move(ev, cx));
                        }
                    });
                    let e = entity.clone();
                    window.on_mouse_event(move |ev: &MouseUpEvent, phase, window, cx| {
                        if phase == DispatchPhase::Bubble {
                            e.update(cx, |v, cx| v.mouse_up(ev, window, cx));
                        }
                    });
                },
            )
            .absolute()
            .left(l.lp(l.avatar_x))
            .top(l.lp(l.avatar_y))
            .w(l.lp(aw))
            .h(l.lp(ah)),
        );

        let hud = !hidden && self.teleport.is_none() && self.rag.is_none() && !self.quitting && self.hud_after.is_none_or(|t| t <= now);
        // A quiet (passive) teleport brings the tag back with the body as it reforms.
        let tag_hud = hud
            || (!hidden
                && !self.quitting
                && self.rag.is_none()
                && self.arrive.formed.is_none_or(|t| t <= now)
                && self.teleport.as_ref().is_some_and(|t| t.quiet && matches!(t.leg, Leg::Appear)));
        let Status { label, tone, invert, glyph: glyph_kind, plate: plate_kind, key: tone_key } = self.status();
        // A summon's NEEDS YOU pulses for a few seconds after she lands (the plate's bone half).
        let pulse = self.summon_pulse_on(now);
        let glow = self.summon_glow(now);
        // What the bubble shows: the text field, a pending prompt, the reply, or the probe.
        let mode = if !hud {
            None
        } else if let Some(i) = &self.input {
            Some(PanelMode::Input { secret: i.secret.is_some() })
        } else if self.line.is_some() {
            // The Line shows the words (one place for them).
            None
        } else if self.prompt_ui.as_ref().is_some_and(|p| !p.dismissed) {
            Some(PanelMode::Prompt)
        } else if self.focus_probe.is_some() {
            Some(PanelMode::Probe)
        } else if self.bubble.as_ref().is_some_and(|b| !b.collapsed) {
            Some(PanelMode::Reply)
        } else {
            None
        };
        let bubble_open = mode.is_some();
        // The chip: a collapsed reply or a prompt put off, one click away.
        let collapsed =
            !bubble_open && (self.bubble.as_ref().is_some_and(|b| b.collapsed) || self.prompt_ui.as_ref().is_some_and(|p| p.dismissed));

        // Status tag above the hair, unless the bubble carries the status or a reaction
        // needs the space.
        // Hanging from the bar or clinging to a window side, the tag would sit in the bar or
        // over his window: it comes back when she lands (a prompt or reply still shows it).
        let posed_quiet = self.posed() && self.prompt_ui.is_none() && !self.bubble.as_ref().is_some_and(|b| b.collapsed);
        // A swap in place's held frame: the tag sits it out, and comes back at its new place.
        let swap_hold = self.art.cut_hold.is_some_and(|t| now < t);
        let show_tag = tag_hud && self.frames.iter().any(Option::is_some) && !bubble_open && self.reaction_until.is_none() && !posed_quiet && !swap_hold;
        // In a glitch the tag tears with the body: strips of it, shifted by the same bands.
        let mut tag_strips: Vec<ShapeRect> = Vec::new();
        let torn = show_tag && !collapsed && self.glitch.is_some_and(|g| g.tears_tag);
        // The HUD's motion (alpha mode only: a shaped window's outline would lag it): the tag
        // glitches as it comes, goes and changes, and its width eases. It comes or goes quietly
        // when something else moves it (the bubble taking over, a teleport, a swap's hold, his
        // hand); after a closing bubble it waits until that is nearly gone.
        let hud_motion = alpha && self.hud_cfg.motion;
        let hud_glitch = alpha && self.hud_cfg.glitch && self.rag.is_none();
        let pill_before = self.pill_last.take();
        let pill_before_show = self.pill_last_show.take();
        // A bubble closing this frame (its ghost starts below) or still closing: the tag waits
        // for it, unseen (else it would come and go under the ghost).
        let closing = mode.is_none() && self.panel_last_snap.is_some() && hud && hud_motion && self.line.is_none();
        let ghost_wait = closing || self.ghost.as_ref().is_some_and(|g| !g.tag_ready(now));
        // Collapsing into the pill, it lands: the pill was drawn on the way, it shows at once.
        let pill_landing = self.ghost.as_ref().is_some_and(|g| g.to_pill && g.tag_ready(now));
        let status = Status { label: label.clone(), tone, invert, glyph: glyph_kind.clone(), plate: plate_kind, key: tone_key.clone() };
        let pending = show_tag.then(|| TagShow { st: status.clone(), unread: self.unread_shown().cloned(), collapsed });
        // The pill as it would show (the bubble opens out of it, or collapses into it).
        let pill_show = TagShow { st: status, unread: self.unread_shown().cloned(), collapsed: true };
        let tag_next = pending.clone().filter(|_| !ghost_wait);
        let tag_quiet = bubble_open || !tag_hud || swap_hold || self.rag.is_some() || !hud_motion || pill_landing || ghost_wait;
        self.tag_fx.observe(tag_next, now, hud_glitch && !torn, tag_quiet);
        let tag_shown = self.tag_fx.frame(now).cur.cloned();
        // What a tag shows, drawn: its look this frame (the beat: NEEDS YOU's bone plate turns
        // black and the rec dot dims on its second half (1 Hz; a summon's pulse holds it bone),
        // the thinking slivers step every 400 ms, WORKING's sweep crosses its red block every
        // 2.4 s).
        let ms = now.saturating_duration_since(self.t_start).as_millis() as u64;
        let night = self.band() == crate::life::Band::Low;
        let in_sweep = ms % SWEEP_EVERY_MS < SWEEP_STEPS * SWEEP_STEP_MS;
        let fit_chars = ((l.win_w as f32 / sf - 80.0) / (TAG_FONT * 0.62 + 1.5)) as usize;
        let art_of = |show: &TagShow| -> TagArt {
            let Status { label, tone, invert, glyph: glyph_kind, plate: plate_kind, key: tone_key } = &show.st;
            let unread = show.unread.as_ref();
            let mut look = pal.look(*plate_kind, tone_key, *tone, *invert, (ms / 500) % 2 == 1 && !pulse);
            // Her night (low energy): ONLINE dimmed, a screen turned down.
            if tone_key == "online" && night {
                let dim = |c: u32| theme::mix(c, pal.panel, NIGHT_TAG_DIM);
                (look.edge, look.ink, look.mark) = (dim(look.edge), dim(look.ink), dim(look.mark));
            }
            let sweep = (look.half && in_sweep).then(|| ((ms % SWEEP_EVERY_MS) / SWEEP_STEP_MS) as f32 / (SWEEP_STEPS - 1) as f32);
            let text = match unread {
                Some(u) if u.refused => u.text.clone(),
                Some(u) => {
                    // Inside her window: the plate is centred on her.
                    let head = format!("{} NEW  READ ▸  ", u.n);
                    crate::session::one_line(&u.text, fit_chars.saturating_sub(head.chars().count()).clamp(8, 44))
                }
                // Her state only, no name (Haseeb, 2026-11-16: "just online, sleeping etc").
                None => label.clone(),
            };
            // WORKING: the label on the red block (ink).
            let (name_part, rest) = if look.half && unread.is_none() { (Some(label.clone()), String::new()) } else { (None, text.clone()) };
            TagArt {
                look,
                badge: unread.filter(|u| !u.refused).map(|u| format!("{} NEW", u.n)),
                text,
                name_part,
                rest,
                glyph_kind: glyph_kind.clone(),
                collapsed: show.collapsed,
                sweep,
                step: ms / 400,
                shade: [pal.accent, theme::mix(pal.accent, pal.bg, 0.45), pal.accent_dim],
            }
        };
        // The tag's cut and its trailing slivers' step (for the shape), and the HUD's next
        // motion step.
        let mut tag_cut: Option<(Cut, Option<u64>)> = None;
        let mut motion: Option<Instant> = None;
        // Laid out: what it shows, or (collapsing into the pill) the pill it lands as, unseen,
        // so its box is measured before it gets there.
        let live = tag_shown.is_some();
        let laid = tag_shown.clone().or_else(|| pending.clone().filter(|_| ghost_wait));
        if let Some(show) = laid {
            let art = art_of(&show);
            let look = art.look;
            let collapsed = show.collapsed;
            // An unread reply is a notification, not a status: a red blade with a bone "N NEW"
            // badge, her name, the reply's first words and READ; the whole plate opens the
            // Line there. It nudges toward her every 2.2 s.
            let fresh = show.unread.as_ref().is_some_and(|u| !u.refused);
            let nudge = if fresh && ms % 2200 < 240 { 5.0 } else { 0.0 };
            let beats = show.st.invert && matches!(look.plate, Plate::Flag);
            let next_ms = [
                beats.then_some((ms / 500 + 1) * 500),
                look.trail.then_some((ms / 400 + 1) * 400),
                look.half.then_some(if in_sweep { (ms / SWEEP_STEP_MS + 1) * SWEEP_STEP_MS } else { ms - ms % SWEEP_EVERY_MS + SWEEP_EVERY_MS }),
                fresh.then_some(if ms % 2200 < 240 { ms - ms % 2200 + 240 } else { ms - ms % 2200 + 2200 }),
            ]
            .into_iter()
            .flatten()
            .min();
            if live {
                motion = next_ms.map(|m| self.t_start + Duration::from_millis(m));
                tag_cut = Some(if fresh { (Cut::Unread, None) } else { (Cut::Tag(look.plate), look.trail.then_some(art.step)) });
            }
            let make_ring = |wide: Option<(f32, f32)>, split: f32, part: Part| -> Div { tag_ring(pal, &art, wide, split, part) };
            if let (true, Some(b), Some(bands)) = (torn, self.tag_box.get(), plan.slices.as_ref()) {
                let (bx, by) = (f32::from(b.origin.x), f32::from(b.origin.y));
                let (bw, bh) = (f32::from(b.size.width), f32::from(b.size.height));
                // The strips reach past the box: the ring, a point or swallowtail, the slivers.
                let (ml, mr, mt, mb) = (4.0, 34.0, 9.0, 6.0);
                let t0 = (by - mt) * sf - l.avatar_y as f32;
                let th = bh + mt + mb;
                // Next frame's strips first (underneath, same reason as the body's underlay),
                // then this frame's on top. Only this frame's go into the shape.
                let under_bands: Vec<(i32, i32, i32, i32)> = if alpha {
                    Vec::new()
                } else {
                    next_tag.as_ref().and_then(|n| n.slices.clone()).unwrap_or_else(|| vec![(i32::MIN / 2, i32::MAX / 2, 0, 0)])
                };
                let strip = |s0: f32, s1: f32, dx: f32| {
                    div()
                        .absolute()
                        .left(px(bx + dx - ml))
                        .top(px(by - mt + s0))
                        .w(px(bw + ml + mr))
                        .h(px(s1 - s0))
                        .overflow_hidden()
                        .child(div().absolute().left(px(ml)).top(px(mt - s0)).w(px(bw)).h(px(bh)).child(make_ring(None, 0.0, Part::All)))
                };
                for &(y0, y1, dx, _) in &under_bands {
                    let (a, c) = ((y0 as f32).max(t0), (y1 as f32).min(t0 + th * sf));
                    if c <= a {
                        continue;
                    }
                    let (s0, s1, dx) = ((a - t0) / sf, (c - t0) / sf, dx as f32 / sf);
                    root = root.child(strip(s0, s1, dx));
                }
                let (cut, trail) = tag_cut.unwrap_or((Cut::Tag(Plate::Slant), None));
                for &(y0, y1, dx, _) in bands {
                    let (a, c) = ((y0 as f32).max(t0), (y1 as f32).min(t0 + th * sf));
                    if c <= a {
                        continue;
                    }
                    let (s0, s1, dxl) = ((a - t0) / sf, (c - t0) / sf, dx as f32 / sf);
                    let moved = Bounds::new(point(px(bx + dxl), px(by)), b.size);
                    let rows = tag_rows(cut, trail, moved, sf);
                    let (d0, d1) = (((by - mt + s0) * sf).round() as i16, ((by - mt + s1) * sf).round() as i16);
                    tag_strips.extend(rows.into_iter().filter(|r| r.1 >= d0 && r.1 < d1));
                    root = root.child(strip(s0, s1, dxl));
                }
            }
            // The HUD's motion, drawn at the laid-out box (the holder below lays the newest out
            // unseen; gone, where it was last): one opaque plate at its easing width, its outline
            // morphing from the old content's, and over it the old words crossing into the new,
            // centred and clean. Never an empty plate, never a faded one.
            let mut by_fx = live && !torn && self.tag_fx.busy(now);
            if live
                && !torn
                && let Some(b) = self.tag_box.get()
            {
                let (bx, by, bw, bh) = (f32::from(b.origin.x), f32::from(b.origin.y), f32::from(b.size.width), f32::from(b.size.height));
                let aw = if show_tag { self.tag_fx.width(bw, now, hud_motion) } else { self.tag_fx.width_now(now) };
                // The tag as drawn: a bubble opening next frame grows out of it.
                if show_tag {
                    self.pill_last = Some((bw, bh));
                    self.pill_last_show = tag_shown.clone();
                }
                let tf = self.tag_fx.frame(now);
                if by_fx || (aw - bw).abs() > 0.5 {
                    by_fx = true;
                    // On whole device pixels: a plate's long edges at a fractional y raster as a
                    // dashed line.
                    let px_ = |v: f32| (v * sf).round() / sf;
                    let aw = px_(aw);
                    let (x0, bottom) = (px_(bx + (bw - aw) * 0.5), px_(by + bh));
                    let layer = |a: &TagArt, nat: f32, level: f32, part: Part| -> Div {
                        let h = a.h();
                        div().absolute().left(px(x0)).top(px(bottom - h)).w(px(aw)).h(px(h)).opacity(level).child(tag_ring(pal, a, Some((aw, nat)), 0.0, part))
                    };
                    let fore = |a: &TagArt, nat: f32, level: f32| layer(a, nat, level, Part::Fore);
                    let blocked = |a: &TagArt| a.badge.is_none() && a.name_part.is_some();
                    let prev = tf.prev.map(|(p, w, words)| (art_of(p), w, words));
                    // The base: opaque, its outline and colours morphing from the old content's.
                    let q = tf.shape;
                    let bh_now = prev.as_ref().map_or(art.h(), |(pa, _, _)| pa.h() + (art.h() - pa.h()) * q);
                    // Not yet measured (coming): nothing, not an empty plate.
                    if tf.alpha > 0.0 {
                        root = root.child(
                            div().absolute().left(px(x0)).top(px(bottom - bh_now)).w(px(aw)).h(px(bh_now)).child(tag_base(pal, prev.as_ref().map(|p| p.0.clone()), art.clone(), q, tf.split)),
                        );
                    }
                    // On it, the plates' own blocks, each fading on its own (never under half
                    // where the words cross); over them, the old words crossing into the new
                    // (and, coming or going, at the tag's level).
                    if let Some((pa, pw, _)) = &prev
                        && blocked(pa)
                        && tf.blocks.0 > 0.0
                    {
                        root = root.child(layer(pa, *pw, tf.blocks.0 * tf.alpha, Part::Block));
                    }
                    if blocked(&art) && tf.blocks.1 * tf.alpha > 0.0 {
                        root = root.child(layer(&art, tf.nat, tf.blocks.1 * tf.alpha, Part::Block));
                    }
                    if let Some((pa, pw, pwords)) = &prev
                        && *pwords > 0.0
                    {
                        root = root.child(fore(pa, *pw, pwords * tf.alpha));
                    }
                    if tf.words * tf.alpha > 0.0 {
                        root = root.child(fore(&art, tf.nat, tf.words * tf.alpha));
                    }
                }
            }
            if show_tag {
                let ring = make_ring(None, 0.0, Part::All);
                let mut row = div().id("tag").flex().items_end().gap(px(3.0)).cursor_pointer();
                if collapsed || self.session.is_some() || self.unread_shown().is_some() {
                    row = row.on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.chip_click(window, cx);
                        }),
                    );
                }
                row = row.child(ring);
                let centre = tag_l + nudge;
                // Asleep, the plate sits a little lower. While she stays put a change of its
                // height (a mood's pose) eases there; when she moves it goes with her.
                let raw_bottom = (l.avatar_y + tag_hair) as f32 / sf - TAG_GAP + look.drop;
                let tag_bottom = match &mut self.tag_y {
                    Some((k, y)) if *k == pin_key && hud_motion => {
                        y.go(raw_bottom, now, crate::hud::SIZE_MS);
                        (y.at(now) * sf).round() / sf
                    }
                    _ => {
                        self.tag_y = Some((pin_key, crate::hud::Tween::still(raw_bottom)));
                        raw_bottom
                    }
                };
                let mut holder = div()
                    .absolute()
                    .left_0()
                    .w(l.lp(l.win_w))
                    .bottom(px(l.win_h as f32 / sf - tag_bottom))
                    .flex()
                    .justify_center()
                    .pl(px((2.0 * centre - l.win_w as f32 / sf).max(0.0)))
                    .pr(px((l.win_w as f32 / sf - 2.0 * centre).max(0.0)));
                // Torn (or drawn by the HUD's motion): the whole tag still lays out (invisibly) so
                // its box stays current.
                if torn || by_fx || !live {
                    holder = holder.invisible();
                }
                root = root.child(holder.child(probed(row, &tag_cell)));
            }
        }
        // A tag change waiting out its label's dwell: woken when it ends.
        let motion = [motion, self.tag_fx.wake_at()].into_iter().flatten().min();
        if motion != self.motion_at.get() {
            self.motion_at.set(motion);
            self.ticker.set(self.next_deadline());
        }

        // Speech bubble: the text field, a pending prompt, the reply (or the focus probe).
        let mut panel_geom: Option<PanelGeom> = None;
        self.buttons.borrow_mut().clear();
        // As shown: a turn in its quiet start (`session::QUIET_START`) offers no ABORT yet.
        let busy = self.session.as_ref().and_then(|sess| sess.shown.as_ref()).is_some_and(|b| b.busy);
        if mode.is_none() {
            self.panel_bottom = None;
            self.panel_rect.set(None);
            self.panel_old = None;
            // Its reply isn't drawn (behind the chip, in the Line): drawn again, its words' wait
            // starts afresh (`bubblefit::Grow::away`).
            if let Some(b) = self.bubble.as_mut() {
                b.away();
            }
            // Just closed: it goes into the tag (or the pill): its words, then the tag's label
            // as its box eases into the tag's; with no tag to show it closes in place (its
            // border glitches, it settles just inside its box and dims out). Not when it went
            // with her (a teleport, his hand) or into the Line.
            let snap = self.panel_last_snap.take();
            if self.panel_fx.closed()
                && hud
                && hud_motion
                && self.line.is_none()
                && let Some(snap) = snap
            {
                // The tag's box (the pill's, collapsed): where the tag sits (she hasn't moved),
                // measured as what it will show from the next frame on.
                let pill = pending
                    .is_some()
                    .then(|| {
                        self.tag_box.get().map(|b| {
                            let (bx, by, bw, bh) = (f32::from(b.origin.x), f32::from(b.origin.y), f32::from(b.size.width), f32::from(b.size.height));
                            let w = pill_before.map_or(bw, |p| p.0);
                            (bx + (bw - w) * 0.5, by, w, bh)
                        })
                    })
                    .flatten();
                let glitch = hud_glitch && !self.panel_fx.throttled(now);
                let g = snap.g;
                self.ghost = Some(crate::hud::Ghost::new(snap, (g.x, g.y, g.w, g.h), pill, now, glitch));
            }
            if self.ghost.as_ref().is_some_and(|g| g.done(now)) || !hud {
                self.ghost = None;
            }
            if let Some(gh) = &mut self.ghost
                && gh.to_pill
                && let Some(b) = self.tag_box.get()
            {
                gh.retarget((f32::from(b.origin.x), f32::from(b.origin.y), f32::from(b.size.width), f32::from(b.size.height)), now);
            }
            if let Some(gh) = &self.ghost {
                let sn = &gh.snap;
                let (x, y, w, h) = gh.rect(now);
                let k = gh.k(now);
                let g = if gh.to_pill {
                    // Into the pill: its tail draws in.
                    let c = x + w * 0.5;
                    let tail_x = sn.g.tail_x + (c - sn.g.tail_x) * k;
                    PanelGeom { x, y, w, h, tail_x, tip: (sn.g.tip.0 + (c - sn.g.tip.0) * k, y + h + TAIL_H * (1.0 - k)) }
                } else {
                    PanelGeom { x, y, w, h, ..sn.g }
                };
                let alpha = gh.alpha(now);
                let (own, pill_words, q) = if gh.to_pill { gh.pill(now) } else { (1.0, 0.0, 0.0) };
                // What it goes into: the tag as it will show (the pill, collapsed).
                let pa = art_of(pending.as_ref().unwrap_or(&pill_show));
                if gh.to_pill {
                    // Opaque, its outline morphing into the tag's as its box eases there; its
                    // slivers go with it.
                    let (cut, fb, eb, wb) = base_of(pal, &pa).unwrap_or((Cut::Tag(pa.look.plate), pa.look.fill, pa.look.edge, 1.5));
                    let to = theme::outline(cut, x, y, x + w, y + h).into_iter().next().unwrap_or_default();
                    root = root.child(morph_bg(g.poly(), (pal.panel, sn.frame_c, 2.0), to, (fb, eb, wb), (q, q), pal.ring, gh.split(now)));
                    if q < 1.0 {
                        let sl = g.slivers();
                        root = root.child(
                            canvas(|_, _, _| (), move |_, _, window, _| sl.iter().for_each(|p| theme::fill_poly(window, p, rgb(pal.accent))))
                                .absolute()
                                .top_0()
                                .left_0()
                                .size_full()
                                .opacity(1.0 - q),
                        );
                    }
                } else {
                    root = root.child(panel_bg(g, gh.split(now), (pal.panel, sn.frame_c, 2.0, pal.ring, pal.accent)));
                }
                // Its own words, where they were, inside its box as it goes.
                if own > 0.0 {
                    let header = header_row(&sn.header_label, &sn.label, &sn.dress, pal, None);
                    let body = div()
                        .absolute()
                        .top(px(PAD_T + HEADER_H + HEADER_GAP))
                        .left(px(PAD_L))
                        .right(px(PAD_R))
                        .bottom(px(sn.foot_zone))
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .text_size(px(BODY_FONT))
                        .line_height(px(LINE_H))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(pal.text))
                        .children(sn.lines.iter().map(|t| div().h(px(LINE_H)).flex().items_center().whitespace_nowrap().child(t.clone())));
                    let inner = div().absolute().left(px(sn.g.x - x)).top(px(sn.g.y - y)).w(px(sn.g.w)).h(px(sn.g.h)).child(header).child(body);
                    root = root.child(div().absolute().left(px(x)).top(px(y)).w(px(w)).h(px(h)).overflow_hidden().opacity(own * alpha).child(inner));
                }
                // The tag it becomes: its label (and its block) cut in at the box's centre.
                if gh.to_pill && pill_words > 0.0 {
                    let pw = gh.target().2;
                    let (pl, pt) = (x + (w - pw) * 0.5, y + (h - pa.h()) * 0.5);
                    for part in [Part::Block, Part::Fore] {
                        root = root.child(div().absolute().left(px(pl)).top(px(pt)).w(px(pw)).h(px(pa.h())).opacity(pill_words).child(tag_ring(pal, &pa, Some((pw, pw)), 0.0, part)));
                    }
                }
            }
        }
        if let Some(mode) = mode {
            // Its bottom (over her head) and the rows that fit under the top of her work area
            // (perched high, under the bar: its top lines were off screen). No room for one: it
            // comes down over her, its opening lines.
            let want = top_l - TIP_GAP - TAIL_H;
            let bottom = match self.panel_bottom {
                Some(b) if matches!(mode, PanelMode::Prompt | PanelMode::Input { .. }) => b,
                Some(b) => b.min(want),
                None => want,
            };
            self.panel_bottom = Some(bottom);
            // Placed under the bar where her window is this frame; its rows from where it
            // rests (a bob moved the room by a few px: a row went and came back each cycle).
            let top_lim = self.panel_top();
            let top_rest = self.panel_top_resting();
            let cap = rows_room(bottom, top_rest, true);
            if mode == PanelMode::Reply
                && let Some(b) = &mut self.bubble
            {
                b.cap = reply_cap(b, bottom, top_rest, busy);
            }
            // A prompt is never cut to a line or two under the bar: at least its opening lines,
            // down over her. Cut even so, it has no one-click ALLOW (REVIEW: the Line, whole).
            let prompt_cap = cap.max(OPENING_LINES);
            let mut prompt_cut = false;
            let line_strings = |chars: &[char], w: &Wrapped| -> Vec<String> {
                w.lines.iter().map(|&(a, b)| chars[a..b.min(chars.len())].iter().collect::<String>().trim_end().to_string()).collect()
            };
            // (lines, pages, text width, all lines, header label, placeholder)
            let mut placeholder: Option<String> = None;
            // A reply's lines that are command chips (as wrapped), and those whole (they copy).
            let mut chips: Vec<bool> = Vec::new();
            let mut chips_whole: Vec<bool> = Vec::new();
            let (lines, pages, text_w, total_lines, header_label): (Vec<String>, Option<(usize, usize)>, f32, usize, HeaderLabel) = match mode {
                PanelMode::Reply => {
                    let b = self.bubble.as_ref().expect("reply mode has a bubble");
                    // The reader open: the bubble is a stub (header + CLOSE READER), not a
                    // second copy of the text.
                    let lines = if self.reader.is_some() { Vec::new() } else { b.page_lines_marked() };
                    if self.reader.is_none() {
                        chips = b.page_chips();
                        chips_whole = b.page_chips_whole();
                    }
                    if lines.is_empty() && self.reader.is_none() {
                        placeholder = Some("…".into());
                    }
                    let label = reply_label(self.echo.as_deref(), self.reader.is_some());
                    (lines, Some(b.pages()), b.wrap.as_ref().map_or(0.0, |w| w.width), b.wrap.as_ref().map_or(1, |w| w.lines.len()), label.into())
                }
                PanelMode::Input { secret } => {
                    let i = self.input.as_ref().expect("input mode has a field");
                    let shown: Vec<char> = if secret { i.text.chars().map(|_| '•').collect() } else { i.text.chars().collect() };
                    let w = self.wrap_text(&shown, text_box, FontWeight::SEMIBOLD, false, window, cx);
                    let all = line_strings(&shown, &w);
                    let lines: Vec<String> = all[all.len().saturating_sub(cap)..].to_vec();
                    if i.text.is_empty() {
                        placeholder = Some(if secret { "type the answer (hidden)".into() } else { format!("say something to {}", self.name.to_lowercase()) });
                    }
                    let label = if secret { "SECRET ANSWER" } else { "TRANSMIT" };
                    let n = lines.len().max(1);
                    // As wide as its words and the caret, or its placeholder (after the caret).
                    let ph_w = placeholder.as_deref().map_or(0.0, |ph| 4.0 + self.tracked_width(ph, BODY_FONT, FontWeight::SEMIBOLD, 0.0, window));
                    (lines, None, w.width.max(ph_w) + 3.0, n, label.into())
                }
                PanelMode::Prompt => {
                    let u = self.prompt_ui.as_ref().expect("prompt mode has a prompt");
                    let chars: Vec<char> = u.view.text.chars().collect();
                    // Drawn bold: wrapped bold (wrapped semibold, its lines ran past the box).
                    let w = self.wrap_text(&chars, text_box, FontWeight::BOLD, false, window, cx);
                    let mut lines = line_strings(&chars, &w);
                    if lines.len() > prompt_cap {
                        lines.truncate(prompt_cap);
                        prompt_cut = true;
                        if let Some(l) = lines.last_mut() {
                            *l = goes_on(l);
                        }
                    }
                    let n = lines.len().max(1);
                    // More waiting: a count (all of them, whole, in the Line: $mod+c).
                    let more = self.session.as_ref().and_then(|s| s.shown.as_ref()).map_or(0, |b| b.prompts.len());
                    (lines, None, w.width, n, prompt_label(&u.view.title, more))
                }
                PanelMode::Probe => {
                    let text = self.focus_probe.clone().unwrap_or_default();
                    let body = if text.is_empty() { "click here, then type".to_string() } else { text };
                    (vec![body], None, 260.0, 1, "FOCUS PROBE // CLICK ME".into())
                }
            };
            // Its go button: cut once, REVIEW until answered; a change re-arms its buttons.
            let prompt_go = if mode == PanelMode::Prompt { self.prompt_ui.as_mut().map(|u| u.go(prompt_cut, now)) } else { None };
            let probe = mode == PanelMode::Probe;
            let (vis_l, vis_r) = self.panel_span();
            let max_w = (vis_r - vis_l - 2.0 * MARGIN).min(PANEL_MAX_W);
            let glyph_memo = GlyphMemo::default();
            let stub = mode == PanelMode::Reply && self.reader.is_some();
            // Its floor: its header (a reply's status at its shortest step; a label that doesn't
            // give way whole too) and every key its footer holds in this mode, whole (`bubblefit`).
            let head_need = {
                let cw = self.header_cw(window, &glyph_memo);
                header_need(&header_label, &label, mode == PanelMode::Reply && !stub, &cw)
            };
            // Its footer's words' widths (only its memo borrowed: the bubble's size is laid out
            // meanwhile).
            let (memo, family, sf_now) = (&self.foot_memo, self.font.clone(), self.layout.sf);
            let tw = |t: &str, k: FootType| foot_w(memo, &family, sf_now, t, k, window);
            // As wide as its widest line (wrapped at the full text box: its lines never reflow as
            // it grows), between that floor and `max_w`; its rows the lines it will hold once
            // typed out, never an empty band above the footer.
            // (width, rows, fit, floor, chip_last, a reply's footer)
            let (w, rows, fit_w, floor, chip_last, reply_foot_fit) = match mode {
                PanelMode::Reply => {
                    // Streaming: it grows in steps as the text comes, at most once per
                    // `bubblefit::STEP`, never shrinking until the turn ends (then it settles
                    // once); with no compositor at the most (`bubblefit::Ask::fixed`). The stub
                    // (reader open): as wide as its header and keys; the reply's size is kept for
                    // when the reader closes.
                    let fixed = !alpha;
                    let b = self.bubble.as_mut().expect("reply mode has a bubble");
                    let r = reply_size(b, head_need, stub, busy, fixed, max_w, now, &tw, &|t| body_width(&family, t, window));
                    (r.w, r.rows, r.fit_w, r.floor, r.chip_last, Some(r.foot))
                }
                PanelMode::Input { secret } => {
                    // The field grows in steps as he types, not a letter at a time, and doesn't
                    // flip at a step's edge or narrow for its note (`bubblefit::Field`); with no
                    // compositor at the most while it is open, as a stream.
                    let (note, _) = self.input_note(secret, busy);
                    let keys = if busy && !secret { vec![bubblefit::text_key(tw(ABORT, FootType::Key))] } else { Vec::new() };
                    let foot = bubblefit::Foot { inset: PAD_L, left: tw(&note, FootType::Note), keys, edge: PAD_R - 4.0 };
                    let (fit_w, floor) = bubble_w(text_w, head_need, &foot, max_w);
                    let w = self.input.as_mut().map_or(fit_w, |i| i.size.next(fit_w, floor, max_w, !alpha));
                    (w, total_lines.clamp(1, cap), fit_w, floor, false, None)
                }
                PanelMode::Prompt => {
                    let foot = prompt_foot(self.prompt_ui.as_ref().is_some_and(|u| u.view.secret), prompt_go, &tw);
                    let (fit_w, floor) = bubble_w(text_w, head_need, &foot, max_w);
                    (fit_w, total_lines.clamp(1, prompt_cap), fit_w, floor, false, None)
                }
                PanelMode::Probe => {
                    let (fit_w, floor) = bubble_w(text_w, head_need, &bubblefit::Foot::default(), max_w);
                    (fit_w, total_lines.clamp(1, cap), fit_w, floor, false, None)
                }
            };
            let footer = !probe && !chip_last;
            let mut h = PAD_T + HEADER_H + HEADER_GAP + rows as f32 * LINE_H + if footer { FOOTER_GAP + FOOTER_H } else { 0.0 } + PAD_B;
            if mode == PanelMode::Prompt
                && let Some(key) = self.prompt_ui.as_ref().map(|p| p.shown_at)
            {
                match self.prompt_h {
                    Some((k, held)) if k == key => h = h.max(held),
                    _ => {}
                }
                self.prompt_h = Some((key, h));
            }
            // Its size eases to the layout (one curve, `hud`); it opens from her at
            // OPEN_SCALE, or out of the pill. A new reply in it pulses; streaming text doesn't.
            let serial = match mode {
                PanelMode::Reply => self.bubble.as_ref().map_or(0, |b| b.serial),
                PanelMode::Prompt => u64::MAX - 1,
                PanelMode::Input { .. } => u64::MAX - 2,
                PanelMode::Probe => u64::MAX - 3,
            };
            let lay_w = w;
            let lay_fit = (fit_w, floor);
            let pf = self.panel_fx.open((w, h), serial, pill_before, now, hud_motion, hud_glitch);
            if pf.replaced {
                // A new reply: the old one's words cross out in the box as it is.
                self.panel_old = self.panel_last_snap.as_ref().map(|s| s.lines.clone());
            }
            if pf.old <= 0.0 {
                self.panel_old = None;
            }
            self.ghost = None;
            // Its shell, and the box its words are laid out in (the same, but while it opens:
            // the box it is going to, its words where they will be, shown only inside the shell).
            let g = place_panel(pf.shell.0, pf.shell.1, head_l, bottom, top_lim, (vis_l, vis_r));
            let gc = place_panel(pf.content.0, pf.content.1, head_l, bottom, top_lim, (vis_l, vis_r));
            let (x, y, w, h) = (gc.x, gc.y, gc.w, gc.h);
            self.panel_rect.set(Some((x, y, w, h + TAIL_H)));
            panel_geom = Some(g);
            let foot_zone = if footer { FOOTER_GAP + FOOTER_H + PAD_B } else { PAD_B };
            // The rows the body holds at this height: a new line shows once there is room for
            // it, never cut in half by a growing box. Easing toward fewer rows (going long), the
            // box its words are in holds the rows it goes to (`hud::PanelFx::open`).
            let fits = ((h - (PAD_T + HEADER_H + HEADER_GAP) - foot_zone) / LINE_H + 0.02).floor().max(0.0) as usize;
            // A reply's lines the box as drawn holds whole: a wider one waits a frame or two for it
            // to grow around it (all of a long reply at once, a caption), never cut, and the lines
            // under it with it. Its words wait for this box as they type (`Bubble::typed_to`);
            // READ and the pager for it as its lines do (`keys_wait`).
            let family = self.font.clone();
            let (shows, wait_keys): (Vec<bool>, bool) = match (mode, self.bubble.as_mut()) {
                (PanelMode::Reply, Some(b)) if !stub => {
                    b.fit.draw(w, fits, now);
                    let shows = b.page_shows(&b.page_widths(&|t| body_width(&family, t, window)), now);
                    (shows, reply_foot_fit.as_ref().is_some_and(|f| keys_wait(b, f, chip_last, now)))
                }
                // The stub, a prompt, the text field (or the probe) has the panel: its reply isn't
                // drawn, and its words' wait starts afresh when it is again.
                (_, Some(b)) => {
                    b.away();
                    (Vec::new(), false)
                }
                _ => (Vec::new(), false),
            };
            let hidden = |k: usize| k >= fits || shows.get(k) == Some(&false);
            // Settled after a summon: the border breathes toward bone; the pulse turns it bone.
            let frame_c = match glow {
                _ if pulse => pal.focus,
                Some(k) => theme::mix(pal.accent, pal.focus, k as f32 / 12.0),
                None => pal.accent,
            };
            let warm = pulse || glow.is_some();
            let bg = panel_bg(g, pf.split, (pal.panel, frame_c, if warm { 3.0 } else { 2.0 }, pal.ring, pal.accent));
            let prompt_mode = matches!(mode, PanelMode::Prompt);
            let header_label = if probe {
                if self.focus.is_focused(window) { "FOCUS PROBE // KEYS OK".into() } else { header_label }
            } else {
                header_label
            };
            // What of the header fits the box it is laid out in (while it resizes, the narrower
            // end: it fits once, not a word at a time on the way); the ghost keeps the same
            // words and look. The status's digits in boxes as wide as they measured.
            let room = w.min(pf.fit_w) - PAD_L - PAD_R;
            let (header_label, label, dress, header_probe) = {
                let cw = self.header_cw(window, &glyph_memo);
                let (l, s) = fit_header(room, &header_label, &label, &cw);
                let tab = cw('0', true) - HEADER_TRACK;
                let dress = HeaderDress { glyph: glyph_kind.clone(), plate: plate_kind, key: tone_key.clone(), tone, invert, pulse, bright: prompt_mode, tab };
                let probe = layout_probe().then(|| {
                    let sink = self.header_px.clone();
                    let (lw, sw, laid) = (header_text_w(&l, false, &cw), header_status_w(&s, &cw), w - PAD_L - PAD_R);
                    let (pl, ps) = (l.clone(), s.clone());
                    Rc::new(move |[gl, gg, gs]: [f32; 3]| {
                        *sink.borrow_mut() = serde_json::json!({
                            "label": pl, "status": ps, "room": laid, "need": gl + gg + gs,
                            "gpui": [gl, gg, gs], "model": [lw, HEADER_GAPS, sw],
                        });
                    }) as HeaderProbe
                });
                (l, s, dress, probe)
            };
            let header = header_row(&header_label, &label, &dress, pal, header_probe);
            let caret = matches!(mode, PanelMode::Input { .. });
            let body_weight = if prompt_mode { FontWeight::BOLD } else { FontWeight::SEMIBOLD };
            let n_lines = lines.len();
            if layout_probe() {
                let tw = w - PAD_L - PAD_R;
                let f = Font { weight: body_weight, ..font(self.font.clone()) };
                let rows: Vec<serde_json::Value> = lines
                    .iter()
                    .enumerate()
                    .map(|(k, t)| {
                        let chip = chips.get(k).copied().unwrap_or(false).then(|| crate::line::command(t)).flatten();
                        let lw = match chip {
                            Some(c) => self.chip_w(&self.chip_text(c, tw, window), window),
                            None if t.is_empty() => 0.0,
                            None => {
                                let run = TextRun { len: t.len(), font: f.clone(), color: black(), background_color: None, underline: None, strikethrough: None };
                                f32::from(window.text_system().layout_line(t, px(BODY_FONT), &[run], None).width)
                            }
                        };
                        serde_json::json!({ "text": t, "w": lw, "chip": chip.is_some(), "shown": !hidden(k) })
                    })
                    .collect();
                let (ox, oy) = (self.applied.0 as f32, self.applied.1 as f32);
                let dev = |v: f32| (v * sf).round();
                let area = self.her_area().map(|a| [a.x, a.y, a.w, a.h]);
                self.panel_probe = Some(serde_json::json!({
                    "mode": match mode { PanelMode::Reply => "reply", PanelMode::Prompt => "prompt", PanelMode::Input { .. } => "input", PanelMode::Probe => "probe" },
                    "panel": [ox + dev(x), oy + dev(y), dev(w), dev(h)],
                    "text_box": [ox + dev(x + PAD_L), oy + dev(y + PAD_T + HEADER_H + HEADER_GAP), dev(tw), dev(h - (PAD_T + HEADER_H + HEADER_GAP) - foot_zone)],
                    "text_w": tw, "line_h": LINE_H, "sf": sf, "fits": fits, "cap": cap, "rows": rows, "header": [&header_label, &label],
                    "read": self.bubble.as_ref().is_some_and(|b| b.long()) && mode == PanelMode::Reply,
                    "total": total_lines, "area": area, "settled": !self.panel_fx.busy(now),
                    "fit": { "w": lay_fit.0, "floor": lay_fit.1, "text": text_w, "max": max_w },
                }));
            }
            let caret_c = pal.focus;
            let mut body = div()
                .absolute()
                .top(px(PAD_T + HEADER_H + HEADER_GAP))
                .left(px(PAD_L))
                .right(px(PAD_R))
                .flex()
                .flex_col()
                .text_size(px(BODY_FONT))
                .line_height(px(LINE_H))
                .font_weight(body_weight)
                .text_color(rgb(pal.text));
            let caret_bar = move || div().ml(px(1.0)).w(px(2.0)).h(px(BODY_FONT)).bg(rgb(caret_c));
            let ghost_lines = if placeholder.is_some() { Vec::new() } else { lines.clone() };
            if let Some(ph) = &placeholder {
                let mut row = div().h(px(LINE_H)).flex().items_center();
                if caret {
                    row = row.child(caret_bar());
                }
                body = body.child(row.child(div().ml(px(4.0)).text_color(rgb(pal.dim)).whitespace_nowrap().child(ph.clone())));
            } else {
                for (k, t) in lines.into_iter().enumerate() {
                    // A line that is one command (`synaps login`, typed out or whole): a chip,
                    // copied on a click.
                    if mode == PanelMode::Reply
                        && chips.get(k) == Some(&true)
                        && let Some(c) = crate::line::command(&t)
                    {
                        // Her own words' SET ME UP (no brain): a solid red key to Settings ▸ Brain.
                        // Hers too where she has no brain and none was picked (`Trouble::NoPick`),
                        // and her SIGN IN AGAIN where her login ran out (`Trouble::LoggedOut`).
                        let trouble = self.session.as_ref().and_then(|s| s.link.trouble());
                        let first = self.bubble.as_ref().is_some_and(|b| b.turn == 0);
                        if (c == SET_ME_UP && (first || trouble == Some(&crate::session::Trouble::NoPick)))
                            || (c == crate::line::SIGN_IN_AGAIN && trouble == Some(&crate::session::Trouble::LoggedOut))
                        {
                            let label = c.to_string();
                            let whole = chips_whole.get(k) == Some(&true);
                            let probes = self.buttons.clone();
                            let go = theme::plate(Cut::Slant(6.0), Fill::solid(if whole { pal.accent } else { pal.dim }))
                                .child(canvas(move |b, _, _| probes.borrow_mut().push(("setup", b)), |_, _, _, _| {}).absolute().top_0().left_0().size_full())
                                .id("setup")
                                .h(px(LINE_H - 4.0))
                                .px(px(12.0))
                                .when(whole, |d| d.cursor_pointer())
                                .text_size(px(12.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(pal.ink))
                                .child(theme::tracked(&label, 1.4))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                                        cx.stop_propagation();
                                        if !whole {
                                            return;
                                        }
                                        let r = this.show_line_page(crate::line::Page::Brain, cx);
                                        elog!("synaps-avatar: her button to Settings > Brain clicked: {r}");
                                        cx.notify();
                                    }),
                                );
                            body = body.child(div().h(px(LINE_H)).flex().items_center().when(hidden(k), |d| d.invisible()).child(go));
                            continue;
                        }
                        let copied = self.cmd_copied.as_deref() == Some(c);
                        // Still typing or streaming: no copy yet (a part of a command is another).
                        let whole = chips_whole.get(k) == Some(&true);
                        // Too long for the box: its start and end around "…"; copied whole. On
                        // the last row with the collapse key: clear of it.
                        let room = if chip_last && k + 1 == n_lines { chip_last_room(w) } else { w - PAD_L - PAD_R };
                        let face = self.chip_text(c, room, window);
                        let c = c.to_string();
                        let cmd_probes = self.buttons.clone();
                        let chip = div()
                            .child(canvas(move |b, _, _| cmd_probes.borrow_mut().push(("cmd", b)), |_, _, _, _| {}).absolute().top_0().left_0().size_full())
                            .child(theme::backdrop(Cut::Corners(4.0), Fill::framed(pal.code, pal.accent, 1.0)))
                            .relative()
                            .id("cmd")
                            .h(px(LINE_H - 4.0))
                            .px(px(10.0))
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .when(whole, |d| d.cursor_pointer())
                            .font_family(MONO)
                            .text_size(px(BODY_FONT - 3.0))
                            .font_weight(FontWeight::NORMAL)
                            .child(div().text_color(rgb(pal.dim)).child("$"))
                            .child(div().text_color(rgb(pal.text)).whitespace_nowrap().child(face))
                            .child(
                                div()
                                    .ml(px(2.0))
                                    .pl(px(8.0))
                                    .border_l_1()
                                    .border_color(rgb(pal.rule))
                                    .text_size(px(12.5))
                                    .font_family(self.font.clone())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(if copied { pal.accent } else if whole { pal.text } else { pal.dim }))
                                    .child(if copied { "copied ✓" } else { "copy" }),
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    if !whole {
                                        return;
                                    }
                                    lineview::copy_text(c.clone(), cx);
                                    this.cmd_copied = Some(c.clone());
                                    cx.notify();
                                }),
                            );
                        body = body.child(div().h(px(LINE_H)).flex().items_center().when(hidden(k), |d| d.invisible()).child(chip));
                        continue;
                    }
                    // A chip's opening backtick, typed out before its first letter: not shown.
                    let t = if mode == PanelMode::Reply && t.trim() == "`" { String::new() } else { t };
                    let mut row = div().h(px(LINE_H)).flex().items_center().whitespace_nowrap().when(hidden(k), |d| d.invisible()).child(t);
                    if caret && k + 1 == n_lines {
                        row = row.child(caret_bar());
                    }
                    body = body.child(row);
                }
            }
            // The words stay inside the panel's inner box; a new reply's cross in over the old.
            body = body.bottom(px(foot_zone)).overflow_hidden().when(pf.words < 1.0, |d| d.opacity(pf.words));
            let old_body = self.panel_old.as_ref().filter(|_| pf.old > 0.0).map(|old| {
                div()
                    .absolute()
                    .top(px(PAD_T + HEADER_H + HEADER_GAP))
                    .left(px(PAD_L))
                    .right(px(PAD_R))
                    .bottom(px(foot_zone))
                    .overflow_hidden()
                    .opacity(pf.old)
                    .flex()
                    .flex_col()
                    .text_size(px(BODY_FONT))
                    .line_height(px(LINE_H))
                    .font_weight(body_weight)
                    .text_color(rgb(pal.text))
                    .children(old.iter().map(|t| div().h(px(LINE_H)).flex().items_center().whitespace_nowrap().child(t.clone())))
            });
            // The snapshot a closing bubble is drawn from (where its words are).
            self.panel_last_snap = Some(GhostSnap { g: gc, header_label: header_label.clone(), label: label.clone(), dress, lines: ghost_lines, foot_zone, frame_c });
            // Out of the pill: the bubble's own shell grows out of the pill's outline, the pill
            // itself (plate and words, as it was when it opened) at its centre, whole, until the
            // words cross. Never a pill-red box, never words on the wrong plate.
            if let (Some(level), Some((pw, _))) = (pf.pill, pill_before.or(self.pill_open_from)) {
                self.pill_open_from = Some((pw, 25.0));
                let shown = self.pill_open_show.get_or_insert_with(|| pill_before_show.clone().unwrap_or_else(|| pill_show.clone())).clone();
                let pa = art_of(&shown);
                let grown = ((g.w - pw) / (lay_w - pw).max(1.0)).clamp(0.0, 1.0);
                let q = crate::hud::blend(grown);
                let cut = base_of(pal, &pa).map_or(Cut::Tag(pa.look.plate), |b| b.0);
                let from = theme::outline(cut, g.x, g.y, g.x + g.w, g.y + g.h).into_iter().next().unwrap_or_default();
                let skin = (pal.panel, frame_c, 2.0);
                root = root.child(morph_bg(from, skin, g.poly(), skin, (q, q), pal.ring, 0.0));
                if q > 0.0 {
                    let sl = g.slivers();
                    root = root.child(
                        canvas(|_, _, _| (), move |_, _, window, _| sl.iter().for_each(|p| theme::fill_poly(window, p, rgb(pal.accent))))
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full()
                            .opacity(q),
                    );
                }
                let (pl, pt) = (g.x + (g.w - pw) * 0.5, g.y + (g.h - pa.h()) * 0.5);
                if level > 0.0 {
                    root = root.child(div().absolute().left(px(pl)).top(px(pt)).w(px(pw)).h(px(pa.h())).opacity(level).child(tag_ring(pal, &pa, Some((pw, pw)), 0.0, Part::All)));
                }
            } else {
                root = root.child(bg);
                if pf.pill.is_none() {
                    self.pill_open_from = None;
                    self.pill_open_show = None;
                }
            }
            // Its words (everything inside the shell): out of the pill, crossing in from its.
            let mut panel = div()
                .id("bubble")
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(w))
                .h(px(h))
                .overflow_hidden()
                .when(pf.inner < 1.0, |d| d.opacity(pf.inner))
                .child(header)
                .children(old_body)
                .child(body);
            // Slanted keys: a hollow red chevron key, DENY bone with the focus ring, the rest
            // (ALLOW, REVIEW, ANSWER) solid red with ink type. Unarmed, they sit back.
            // The footer's metrics are `bubblefit`'s and its type `FootType::face`: what the floor
            // was measured by is what is drawn.
            let probes = self.buttons.clone();
            let btn = |id: &'static str, dir: Chevron, on: bool| {
                let edge = if on { pal.accent } else { theme::mix(pal.accent, pal.panel, 0.7) };
                let probes = probes.clone();
                theme::plate(Cut::Slant(6.0), Fill::line(edge, 1.25))
                    .child(canvas(move |b, _, _| probes.borrow_mut().push((id, b)), |_, _, _, _| {}).absolute().top_0().left_0().size_full())
                    .id(id)
                    .w(px(bubblefit::CHEVRON_W))
                    .h(px(19.0))
                    .justify_center()
                    .child(chevron(dir, with_alpha(pal.text, if on { 0.95 } else { 0.3 })))
            };
            let key_face = FootType::Key.face();
            let tbtn = |id: &'static str, text: &str, kind: Key, on: bool| {
                let probes = probes.clone();
                let back = |c: u32| if on { c } else { theme::mix(c, pal.panel, 0.6) };
                let (fill, ink) = match kind {
                    Key::Deny => (Fill::line(back(pal.focus), 1.5), back(pal.focus)),
                    Key::Go => (Fill::solid(back(pal.accent)), pal.ink),
                    Key::Plain => (Fill::line(back(pal.accent), 1.5), back(pal.accent)),
                };
                let ring_c = pal.focus;
                div()
                    .child(canvas(move |b, _, _| probes.borrow_mut().push((id, b)), |_, _, _, _| {}).absolute().top_0().left_0().size_full())
                    .child(theme::backdrop(Cut::Slant(6.0), fill))
                    .when(kind == Key::Deny && on, |d| {
                        // The focus ring: DENY is where a stray Enter lands.
                        d.child(
                            canvas(
                                |_, _, _| (),
                                move |b, _, window, _| {
                                    for p in theme::outline(Cut::Slant(6.0), f32::from(b.left()), f32::from(b.top()), f32::from(b.right()), f32::from(b.bottom())) {
                                        theme::paint(window, &[theme::offset(&p, 3.0)], Fill::line(ring_c, 1.25));
                                    }
                                },
                            )
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full(),
                        )
                    })
                    .relative()
                    .id(id)
                    .h(px(19.0))
                    .px(px(bubblefit::KEY_PX))
                    .flex()
                    .items_center()
                    .text_size(px(key_face.0))
                    .font_weight(key_face.1)
                    .text_color(rgb(ink))
                    .child(tracked(text, key_face.2))
            };
            let abort_btn = |cx: &mut Context<Self>| {
                tbtn("abort", ABORT, Key::Plain, true).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.abort();
                        cx.notify();
                    }),
                )
            };
            let collapse_btn = |cx: &mut Context<Self>| {
                btn("collapse", Chevron::Down, true).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        if this.prompt_ui.as_ref().is_some_and(|p| !p.dismissed) && this.input.is_none() {
                            if let Some(p) = &mut this.prompt_ui {
                                p.dismissed = true;
                            }
                        } else if let Some(turn) = this.bubble.as_mut().and_then(Bubble::put_away) {
                            // He put it away whole: read, no strip when the next reply replaces it.
                            this.unseen.heard(turn);
                        }
                        cx.notify();
                        this.schedule(cx);
                    }),
                )
            };
            let spacer = || div().w(px(bubblefit::SPACER_W));
            let mut row = div().absolute().bottom(px(PAD_B)).right(px(PAD_R - 4.0)).h(px(FOOTER_H)).flex().items_center().gap(px(bubblefit::KEY_GAP));
            match mode {
                PanelMode::Reply => {
                    // More than a page: where it is (‹ 2/3 ›), bottom left; the arrows page.
                    // Where its keys need the pager's room, no pager (the wheel still pages); where
                    // they need more, READ without its count (`reply_foot`).
                    let (pager_fits, read_count) = reply_foot_fit.as_ref().map_or((true, true), |f| (f.pager, f.read_count));
                    let rows_shown = self.bubble.as_ref().map_or(1, |b| b.rows().max(1));
                    if let Some((top, total)) = pages.filter(|_| !stub && pager_fits && !wait_keys)
                        && total > rows_shown
                    {
                        let n = total.div_ceil(rows_shown);
                        let cur = if top + rows_shown >= total { n } else { top / rows_shown + 1 };
                        let count_face = FootType::Count.face();
                        let arrow = |id: &'static str, glyph_s: &'static str, live: bool, d: i32| {
                            let probes = probes.clone();
                            div()
                                .child(canvas(move |b, _, _| probes.borrow_mut().push((id, b)), |_, _, _, _| {}).absolute().top_0().left_0().size_full())
                                .relative()
                                .id(id)
                                .min_w(px(bubblefit::PAGER_ARROW_W))
                                .h(px(19.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(14.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(if live { rgb(pal.dim) } else { with_alpha(pal.dim, 0.3) })
                                .child(glyph_s)
                                .when(live, |e| {
                                    e.cursor_pointer().on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                                            cx.stop_propagation();
                                            this.page(d, Instant::now());
                                            cx.notify();
                                            this.schedule(cx);
                                        }),
                                    )
                                })
                        };
                        panel = panel.child(
                            div()
                                .absolute()
                                .bottom(px(PAD_B))
                                .left(px(PAD_L - 4.0))
                                .h(px(FOOTER_H))
                                .flex()
                                .items_center()
                                .gap(px(bubblefit::PAGER_GAP))
                                .child(arrow("page-up", "‹", cur > 1, -1))
                                .child(div().px(px(bubblefit::PAGER_PX)).text_size(px(count_face.0)).text_color(rgb(pal.dim)).child(format!("{cur}/{n}")))
                                .child(arrow("page-down", "›", cur < n, 1)),
                        );
                    }
                    if busy {
                        row = row.child(abort_btn(cx)).child(spacer());
                    }
                    let open = self.reader.is_some();
                    if let Some(b) = self.bubble.as_ref().filter(|b| b.long() && !wait_keys) {
                        // The bubble's one primary control: a bone slanted pill, ink type and a
                        // red arrow (17:1; r21: ink on red was too weak, and the red pager
                        // beside it read as a second way on; the pager is text-dim now). While
                        // the reader is open the bubble is just this, full width: the control
                        // for the panel beside her, no empty body.
                        let label = read_label(b, open, read_count);
                        let read_face = FootType::Read.face();
                        let read_probes = self.buttons.clone();
                        let (fill_c, ink_c, arrow_c) = (pal.text, pal.ink, pal.deep);
                        if open {
                            row = row.left(px(PAD_L));
                        }
                        let chip = div()
                            .when(open, |d| d.flex_1().justify_center())
                            .child(canvas(move |b, _, _| read_probes.borrow_mut().push(("read", b)), |_, _, _, _| {}).absolute().top_0().left_0().size_full())
                            .child(theme::backdrop(Cut::Slant(7.0), Fill::solid(fill_c)))
                            .relative()
                            .id("read")
                            .h(px(FOOTER_H))
                            .px(px(bubblefit::READ_PX))
                            .flex()
                            .items_center()
                            .gap(px(bubblefit::READ_GAP))
                            .text_size(px(read_face.0))
                            .font_weight(read_face.1)
                            .text_color(rgb(ink_c))
                            .child(glyph(if open { "back" } else { "play" }, arrow_c, fill_c))
                            .child(tracked(&label, read_face.2));
                        row = row
                            .child(chip.on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    if this.reader.is_some() {
                                        this.close_reader(true, cx);
                                    } else {
                                        this.open_reader(true, cx);
                                    }
                                    cx.notify();
                                    this.schedule(cx);
                                }),
                            ))
                            .when(!open, |d| d.child(spacer()));
                    }
                    if !open {
                        row = row.child(collapse_btn(cx));
                    }
                }
                PanelMode::Input { secret } => {
                    let (note, warn) = self.input_note(secret, busy);
                    panel = panel.child(
                        div()
                            .absolute()
                            .bottom(px(PAD_B))
                            .left(px(PAD_L))
                            .h(px(FOOTER_H))
                            .flex()
                            .items_center()
                            .child({
                                let (size, weight, track) = FootType::Note.face();
                                tracked(&note, track).text_size(px(size)).font_weight(weight).text_color(rgb(if warn { pal.accent } else { pal.dim }))
                            }),
                    );
                    if busy && !secret {
                        row = row.child(abort_btn(cx));
                    }
                }
                PanelMode::Prompt => {
                    let u = self.prompt_ui.as_ref().expect("prompt mode has a prompt");
                    let armed = u.armed(now);
                    let secret = u.view.secret;
                    // DENY first. A risky one (a tool activation, a tool that runs or changes
                    // things) has no one-click ALLOW here: REVIEW opens the Line, where it
                    // takes Shift+A or a held A.
                    if !secret {
                        row = row.child(tbtn("deny", "DENY", Key::Deny, armed).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                if this.prompt_ui.as_ref().is_some_and(|u| u.armed(Instant::now())) {
                                    this.answer(None);
                                    cx.notify();
                                    this.schedule(cx);
                                }
                            }),
                        ));
                    }
                    if secret {
                        row = row.child(tbtn("answer", "ANSWER", Key::Go, armed).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                let Some(u) = &this.prompt_ui else { return };
                                if u.armed(Instant::now()) {
                                    let id = u.view.id;
                                    let title = u.view.title.clone();
                                    let text = u.view.text.clone();
                                    if !this.open_secret_modal(id, title, text, cx) {
                                        this.open_input(Some(id), window, cx);
                                    }
                                }
                            }),
                        ));
                    } else if prompt_go == Some(Go::Review) {
                        row = row.child(tbtn("review", "REVIEW ▸", Key::Go, armed).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                if this.session.is_some() {
                                    let r = this.open_line(cx);
                                    elog!("synaps-avatar: REVIEW clicked: {r}");
                                }
                            }),
                        ));
                    } else {
                        row = row.child(tbtn("allow", "ALLOW", Key::Go, armed).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                if this.prompt_ui.as_ref().is_some_and(|u| u.allows(Instant::now())) {
                                    this.answer(Some("y".into()));
                                    cx.notify();
                                    this.schedule(cx);
                                }
                            }),
                        ));
                    }
                    if secret {
                        row = row.child(tbtn("deny", "DENY", Key::Deny, armed).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                if this.prompt_ui.as_ref().is_some_and(|u| u.armed(Instant::now())) {
                                    this.answer(None);
                                    cx.notify();
                                    this.schedule(cx);
                                }
                            }),
                        ));
                    }
                    row = row.child(spacer()).child(collapse_btn(cx));
                }
                PanelMode::Probe => {}
            }
            if footer {
                panel = panel.child(row);
            } else if chip_last {
                // The collapse key on the chip's row, at its right.
                panel = panel.child(div().absolute().bottom(px(PAD_B + 2.0)).right(px(PAD_R - 4.0)).h(px(LINE_H - 4.0)).flex().items_center().child(collapse_btn(cx)));
            }
            if mode == PanelMode::Reply {
                panel = panel
                    .on_scroll(cx.listener(|this, ev: &ScrollEvent, _, cx| {
                        let dy = f32::from(ev.delta.pixel_delta(px(LINE_H)).y);
                        let acc = this.wheel.get() - dy / LINE_H;
                        let n = acc.trunc() as i32;
                        this.wheel.set(acc - n as f32);
                        if n != 0 {
                            this.scroll_bubble(n, Instant::now());
                            cx.notify();
                            this.schedule(cx);
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            if this.skip_typing(Instant::now()) {
                                cx.notify();
                                this.schedule(cx);
                            }
                        }),
                    );
            }
            if matches!(mode, PanelMode::Input { .. } | PanelMode::Probe) {
                panel = panel
                    .track_focus(&self.focus)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            let r = this.os.grab_keyboard(this.os.body());
                            window.focus(&this.focus, cx);
                            if this.focus_probe.is_some() {
                                let fw = this.os.focused_window().unwrap_or(0);
                                elog!("focus-probe: SetInputFocus err={:?}; X focus now 0x{fw:x} (ours 0x{:x})", r.err(), this.os.body());
                            }
                            cx.notify();
                        }),
                    )
                    .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                        if this.input.is_some() {
                            this.input_key(ev, window, cx);
                            return;
                        }
                        elog!("focus-probe: key down `{}` char {:?}", ev.keystroke.key, ev.keystroke.key_char);
                        if let Some(t) = &mut this.focus_probe {
                            match ev.keystroke.key.as_str() {
                                "backspace" => {
                                    t.pop();
                                }
                                "enter" => t.push(' '),
                                _ => {
                                    if let Some(c) = &ev.keystroke.key_char {
                                        t.push_str(c);
                                    }
                                }
                            }
                        }
                        cx.notify();
                    }));
            }
            if (gc.w - g.w).abs() > 0.5 || (gc.h - g.h).abs() > 0.5 {
                // Opening: its words stay put and show as the shell grows over them, never
                // past its frame.
                let fw = 2.0;
                root = root.child(
                    div()
                        .absolute()
                        .left(px(g.x + fw))
                        .top(px(g.y + fw))
                        .w(px((g.w - 2.0 * fw).max(0.0)))
                        .h(px((g.h - 2.0 * fw).max(0.0)))
                        .overflow_hidden()
                        .child(panel.left(px(x - g.x - fw)).top(px(y - g.y - fw))),
                );
            } else {
                root = root.child(panel);
            }
        }
        // The HUD moves: a frame per present until it settles, and nothing after.
        let hud_busy = self.tag_fx.busy(now) || self.panel_fx.busy(now) || self.ghost.is_some() || self.tag_y.as_ref().is_some_and(|y| y.1.moving(now));
        self.hud_busy_paint = hud_busy && self.hud_prof.is_some();
        if hud_busy {
            window.request_animation_frame();
        }
        self.hud_prof_note(now, hud_busy);

        // Context menu.
        if self.menu.is_none() {
            self.menu_place = None;
            self.menu_why = None;
        }
        if let Some((at, _)) = self.menu.filter(|_| hud) {
            let mark = self.menu_mark(window);
            // Under the click if it fits in her window, else as far up as it must (a perched
            // her: a click low on her body cut the menu's bottom rows off). Before its first
            // paint, its height is estimated from its rows.
            // ATTENTION's second line (why its click didn't stick): kept as room till it closes.
            let mut kept = self.menu_why.filter(|k| k.0 == at).map(|k| k.1);
            let cant = self.attention_label().and_then(|_| self.menu_save.line(&mut kept));
            self.menu_why = kept.map(|t| (at, t));
            let rows = crate::menu::rows(&self.menu_state()).len() + 2 + usize::from(cant.is_some());
            // Her work area (under the bar, on her monitor), window-local logical px: the menu's
            // top left stays within it less the menu's size.
            let o = self.origin;
            let area = self.her_area().map(|a| ((a.x - o.0) as f32 / sf, (a.y - o.1) as f32 / sf, a.w as f32 / sf, a.h as f32 / sf));
            let span = (f32::from(l.lp(self.vis.0)), f32::from(l.lp(self.vis.1)));
            // Its picture only where it fits whole: without it the menu is MENU_HEADER_H
            // shorter (her window cut off by the top of the screen left too little of it).
            let (last_sig, last_h) = self.menu_h.get();
            // Nor where it would run into her tag with no room under it: decided at its opening.
            let tag = self.tag_box.get().map(|b| (f32::from(b.left()), f32::from(b.top()), f32::from(b.right()), f32::from(b.bottom())));
            let squeezed = match self.menu_place {
                Some(m) if m.at == at => m.squeezed,
                _ => {
                    let with_h = if last_sig & 1 == 1 || last_h <= 0.0 { last_h } else { last_h + MENU_HEADER_H };
                    let (xr_with, yr_with, _) = menu_ranges(span, f32::from(l.lp(l.win_h)), area, with_h);
                    let s = last_h > 0.0 && menu_tag_squeezed((f32::from(at.x), f32::from(at.y)), (MENU_W, with_h), xr_with, yr_with, tag);
                    // Never painted yet: decided once it has been (unseen, measured).
                    if last_h > 0.0 {
                        self.menu_place = Some(MenuPlace { at, squeezed: s, pos: None });
                    }
                    s
                }
            };
            let header_on = self.stills.as_ref().is_some_and(|s| s.capri.is_some()) && menu_header_fits(last_sig, last_h, menu_ranges(span, f32::from(l.lp(l.win_h)), area, 0.0).2) && !squeezed;
            // Its height as painted for this set of rows: placed once that is known (a menu
            // never painted with these rows is laid out unseen for a frame and measured).
            let sig = (rows as u32) << 2 | u32::from(mark.is_some()) << 1 | u32::from(header_on);
            let measured = last_sig == sig;
            let h = last_h;
            let (xr, yr, _) = menu_ranges(span, f32::from(l.lp(l.win_h)), area, h);
            // Her face as drawn now: the menu keeps off it.
            let face = self.frame_or_default(self.anim.frame()).and_then(|f| f.face_box).map(|(fx0, fy0, fx1, fy1)| {
                let (ax, ay) = (l.avatar_x as f32, l.avatar_y as f32);
                ((ax + fx0 as f32) / sf, (ay + fy0 as f32) / sf, (ax + fx1 as f32) / sf, (ay + fy1 as f32) / sf)
            });
            let placed = self.menu_place.filter(|m| m.at == at).and_then(|m| m.pos);
            let place = match placed {
                // Placed; a pose change that put her face under it moves it once, to the far side.
                // Kept inside her work area as it is now: she moved under it (a drop-in, a
                // landing) or it grew (its footer came) and its last rows went off (Quit).
                Some((x, y, moved)) => {
                    let (p, moved) = match menu_reflow((x, y), (MENU_W, h), xr, yr, face, tag).filter(|_| !moved) {
                        Some(p) => (p, true),
                        None => ((x, y), moved),
                    };
                    let p = if measured { menu_inside(p, xr, yr) } else { p };
                    self.menu_place = Some(MenuPlace { at, squeezed, pos: Some((p.0, p.1, moved)) });
                    Some(p)
                }
                // Clear of her face and of her tag (ONLINE ^) in one placement.
                None if measured => {
                    let p = menu_at((f32::from(at.x), f32::from(at.y)), (MENU_W, h), xr, yr, face, tag);
                    self.menu_place = Some(MenuPlace { at, squeezed, pos: Some((p.0, p.1, false)) });
                    Some(p)
                }
                None => None,
            };
            // lachy's capri.png over the items: who this menu is.
            let header = self.stills.as_ref().and_then(|s| s.capri.clone()).filter(|_| header_on).map(|i| {
                let s = i.size(0);
                let w = MENU_HEADER_PX * u32::from(s.width) as f32 / (u32::from(s.height) as f32).max(1.0);
                div().flex().justify_center().pt(px(6.0)).pb(px(2.0)).child(img(ImageSource::Render(i)).w(px(w)).h(px(MENU_HEADER_PX)))
            });
            let menu = div()
                .relative()
                .w(px(MENU_W))
                .flex()
                .flex_col()
                .py(px(4.0))
                .child(theme::backdrop(MENU_CUT, Fill::framed(pal.panel, pal.accent, 2.0).ringed(pal.ring)))
                .children(header)
                // Her menu's rows: its one model's, as her tray's (`menuview.rs`).
                .children(self.menu_rows(pal, cant, cx))
                // Her maker's mark: what runs her, for whoever wonders. Dim, small, not a button;
                // under a gap and a hairline, a footer.
                .when_some(mark, |m, mark| {
                    m.child(div().h(px(1.0)).mx(px(10.0)).mt(px(6.0)).bg(rgb(theme::mix(pal.rule, pal.panel, 0.4))))
                    .child(
                        div()
                            .px(px(10.0))
                            .pt(px(5.0))
                            .pb(px(3.0))
                            .text_size(px(MARK_PX))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(pal.dim))
                            .child(tracked(&mark, 0.8)),
                    )
                });
            let (menu_x, menu_y) = place.unwrap_or((f32::from(at.x), f32::from(at.y)));
            menu_unseen = place.is_none();
            menu_sig = sig;
            root = root.child(div().absolute().left(px(menu_x)).top(px(menu_y)).when(menu_unseen, |d| d.invisible()).child(probed(menu, &menu_cell)));
        }

        // Last: hearts, then the X input/bounding shape for exactly what this frame draws.
        let (ax, ay) = (l.avatar_x as i16, l.avatar_y as i16);
        let os = self.os.clone();
        let ticker = self.ticker.clone();
        let last = self.last_shape.clone();
        let hist = self.shape_hist.clone();
        let first = self.first_frame.clone();
        let t_start = self.t_start;
        let ground_px = (l.ground_x as i16, (l.ground_y - 1) as i16, 1u16, 1u16);
        let hearts = self.hearts.filter(|_| hud).map(|(t0, at)| (now.saturating_duration_since(t0).as_secs_f32() * 1000.0, at));
        let heart_sprite = self.heart_sprite.clone();
        // The hearts stay inside her work area (under the bar, on screen).
        if let Some((t0, _)) = self.hearts
            && self.hearts_area.0 != Some(t0)
        {
            self.hearts_area = (Some(t0), self.her_area().map(|a| a.y));
        }
        let hearts_ceiling = self.hearts_area.1.map(|y| (y - self.origin.1) as f32 / sf);
        let (panel_last, tag_last) = (self.panel_last.clone(), self.tag_last.clone());
        let worigin = self.origin;
        let applied = self.applied;
        // A press on her: the whole window takes the pointer until the release (`press_takes_window`).
        let held_all = self.press.is_some() && self.os.press_takes_window();
        let win_wh = (l.win_w, l.win_h);
        let tag_clickable = collapsed || self.session.is_some();
        let tag_w = self.tag_w.clone();
        let menu_h = self.menu_h.clone();
        let tag_box = self.tag_box.clone();
        let hud_paint = self.hud_busy_paint.then(|| self.hud_paint.clone());
        root.child(
            canvas(
                |_, _, _| (),
                move |_, _, window, _| {
                    let mut visible: Vec<ShapeRect> = body_shape.iter().map(|r| (r.0 + ax, r.1 + ay, r.2, r.3)).collect();
                    // In the air she can be caught where she is drawn.
                    let mut input: Vec<ShapeRect> = if hidden {
                        Vec::new()
                    } else if held_all {
                        vec![(0, 0, win_wh.0 as u16, win_wh.1 as u16)]
                    } else if rag_flight {
                        visible.clone()
                    } else {
                        rects.iter().map(|r| (r.0 + ax, r.1 + ay, r.2, r.3)).collect()
                    };
                    let dev = |pts: &[(f32, f32)]| pts.iter().map(|&(x, y)| (x * sf, y * sf)).collect::<Vec<_>>();
                    // What was on screen last frame is what shows inside this frame's shape
                    // (present lag): a panel goes into the shape only where it was painted.
                    let prev = panel_last.replace(panel_geom);
                    if let Some(g) = panel_geom {
                        input.push(to_device(Bounds::new(point(px(g.x), px(g.y)), size(px(g.w), px(g.h))), sf));
                        let same_column = |p: &PanelGeom| p.x == g.x && p.w == g.w && p.tail_x == g.tail_x && p.y + p.h == g.y + g.h;
                        let shown = match prev {
                            // Alpha mode: no shape to lag behind; the rects are only the record.
                            _ if alpha => Some(g),
                            Some(p) if p == g => Some(g),
                            // Grown or shrunk upward: the smaller of the two was painted both times.
                            Some(p) if same_column(&p) => Some(if p.h < g.h { p } else { g }),
                            _ => None,
                        };
                        match shown {
                            Some(s) => {
                                for p in s.outline() {
                                    shape::poly_rows(&dev(&p), &mut visible);
                                }
                            }
                            None => window.request_animation_frame(),
                        }
                        if shown != Some(g) {
                            window.request_animation_frame();
                        }
                    }
                    if let Some(b) = menu_cell.get() {
                        let h = (menu_sig, f32::from(b.size.height));
                        // A new height is placed again next frame.
                        if menu_h.replace(h) != h {
                            window.request_animation_frame();
                        }
                    }
                    if menu_unseen {
                        // Measured: placed and shown next frame.
                        window.request_animation_frame();
                    } else if let Some(b) = menu_cell.get() {
                        input.push(to_device(b, sf));
                        for p in theme::outline(MENU_CUT, f32::from(b.left()), f32::from(b.top()), f32::from(b.right()), f32::from(b.bottom())) {
                            shape::poly_rows(&dev(&theme::offset(&p, theme::RING)), &mut visible);
                        }
                    }
                    let (prev_tag, run) = tag_last.get();
                    let run = if prev_tag.is_some() && prev_tag == tag_cell.get() { run.saturating_add(1) } else { 0 };
                    tag_last.set((tag_cell.get(), run));
                    if let Some(b) = tag_cell.get() {
                        tag_w.set(f32::from(b.size.width));
                        tag_box.set(Some(b));
                        // New or moved: in the shape only once two frames have painted it (GPUI
                        // presents up to two frames late: one frame of lag left a black tag at
                        // a landing). Torn (a glitch) included.
                        if run < 2 && !alpha {
                            window.request_animation_frame();
                            // Moved a little (her bob steps it a pixel): where it was and is now
                            // both painted it, so that stays (the whole tag blinked out for two
                            // frames on every bob step).
                            // Only a step of a px or two: a swap's move (a lounge) left the old
                            // plate's pixels in the new rows, a doubled, torn tag (r36).
                            if !torn
                                && let Some(p) = prev_tag
                                && p.size == b.size
                                && (f32::from(p.origin.x) - f32::from(b.origin.x)).abs() <= 2.0
                                && (f32::from(p.origin.y) - f32::from(b.origin.y)).abs() <= 2.0
                                && let Some((cut, trail)) = tag_cut
                            {
                                let i = p.intersect(&b);
                                if f32::from(i.size.height) >= f32::from(b.size.height) * 0.5 && f32::from(i.size.width) > 0.0 {
                                    visible.extend(rows_and(&tag_rows(cut, trail, p, sf), &tag_rows(cut, trail, b, sf)));
                                }
                            }
                        } else if torn {
                            visible.extend(tag_strips.iter().copied());
                        } else if let Some((cut, trail)) = tag_cut {
                            // The plate's own outline (a slant, a point, a swallowtail), not its box.
                            visible.extend(tag_rows(cut, trail, b, sf));
                        }
                        if tag_clickable {
                            input.push(to_device(b, sf));
                        }
                    }
                    // Hearts are solid-colour shaped X windows, like the teleport bolt, not
                    // pixels in this window. This ARGB window is implicitly redirected (its
                    // depth differs from the root's), and presents only reach the backing
                    // pixmap inside the bounding shape. So wherever the shape grows, stale
                    // pixmap content shows (dark blobs on rising hearts) until the next present
                    // lands. The server paints a window's background together with its shape.
                    let heart_win = |layer: usize, over: Option<usize>, rgb: u32, pts: &[(f32, f32)]| {
                        let root: Vec<(f32, f32)> =
                            pts.iter().map(|&(x, y)| (x * sf + worigin.0 as f32, y * sf + worigin.1 as f32)).collect();
                        let x0 = root.iter().map(|p| p.0).fold(f32::MAX, f32::min).floor() as i32;
                        let y0 = root.iter().map(|p| p.1).fold(f32::MAX, f32::min).floor() as i32;
                        let x1 = root.iter().map(|p| p.0).fold(f32::MIN, f32::max).ceil() as i32;
                        let y1 = root.iter().map(|p| p.1).fold(f32::MIN, f32::max).ceil() as i32;
                        let local: Vec<(f32, f32)> = root.iter().map(|&(x, y)| (x - x0 as f32, y - y0 as f32)).collect();
                        let mut r = Vec::new();
                        shape::poly_rows(&local, &mut r);
                        match over {
                            Some(j) => os.fx_set_below(layer, j, rgb, (x0, y0), (x1 - x0, y1 - y0), &r).ok(),
                            None => os.fx_set(layer, rgb, (x0, y0), (x1 - x0, y1 - y0), &r).ok(),
                        };
                    };
                    // Rise from the click to clear air above the hair, never past the work area's
                    // top (the bar, the screen edge).
                    let target = (top_l - 22.0).max(16.0).max(hearts_ceiling.map_or(f32::MIN, |c| c + 3.0 * 16.0 + 26.0));
                    for (i, (dx, size, delay, colour)) in HEARTS.iter().enumerate() {
                        let (rim, fill) = (HEART_LAYER + 2 * i, HEART_LAYER + 2 * i + 1);
                        let geom = hearts.and_then(|(t, at)| {
                            let (ox, oy) = (f32::from(at.x), f32::from(at.y));
                            let p = ((t - delay) / 950.0).clamp(0.0, 1.0);
                            if p <= 0.0 || p >= 1.0 {
                                return None;
                            }
                            let ease = 1.0 - (1.0 - p).powi(3);
                            let x = ox + dx * ease;
                            let y = oy + (target - i as f32 * 16.0 - oy) * ease;
                            let scale = if p < 0.15 {
                                0.3 + 0.8 * p / 0.15
                            } else if p < 0.72 {
                                1.1 - 0.1 * (p - 0.15) / 0.57
                            } else {
                                1.0 - (p - 0.72) / 0.28
                            };
                            (scale >= 0.1).then_some((x, y, size * scale))
                        });
                        // The pack's heart sprite (`click.hearts`): its outline at the heart's width,
                        // in its colour over the same white rim; else the drawn heart.
                        let sprite_win = |layer: usize, over: Option<usize>, rgb: u32, m: &crate::frames::Mask, x: f32, y: f32, s: f32| {
                            let w = (s * sf).round() as i32;
                            let (h, r) = shape::mask_rows(m.w, m.h, |a, b| m.get(a, b), w);
                            let o = ((x * sf + worigin.0 as f32).round() as i32 - w / 2, (y * sf + worigin.1 as f32).round() as i32 - h / 2);
                            match over {
                                Some(j) => os.fx_set_below(layer, j, rgb, o, (w, h), &r).ok(),
                                None => os.fx_set(layer, rgb, o, (w, h), &r).ok(),
                            };
                        };
                        match (geom, &heart_sprite) {
                            (Some((x, y, s)), Some(hs)) => {
                                sprite_win(fill, None, hs.rgb, &hs.mask, x, y, s);
                                sprite_win(rim, Some(fill), 0xffffff, &hs.mask, x, y, s + 5.0);
                            }
                            (Some((x, y, s)), None) => {
                                heart_win(fill, None, *colour, &shape::heart(x, y, s));
                                heart_win(rim, Some(fill), 0xffffff, &shape::heart(x, y, s + 5.0));
                            }
                            (None, _) => {
                                os.fx_unmap(rim);
                                os.fx_unmap(fill);
                            }
                        }
                    }
                    os.flush();
                    if ragview::atomic_log() {
                        let b = shape::bbox(&visible).unwrap_or_default();
                        elog!("atomic paint {:.6} {},{} {},{},{},{}", ragview::mono_s(), applied.0, applied.1, b.0, b.1, b.2, b.3);
                    }
                    // When her window paints the effects: the ones over her, last.
                    os.paint_fx(window, false, sf);
                    // Never an empty bounding shape: X then reports the window fully obscured
                    // and GPUI stops drawing it for good.
                    if visible.is_empty() {
                        visible.push(ground_px);
                    }
                    // P6 sweep (measurement switches): one box, or rows merged within `tol` px
                    // (inward only: never more than what was painted).
                    if let Some(tol) = motion_tol {
                        visible = crate::shape::merge_tol(&visible, tol);
                    }
                    if shape_box() {
                        visible = crate::shape::bbox(&visible).into_iter().collect();
                    }
                    let mut last = last.borrow_mut();
                    let (di, dv) = (last.0 != input, last.1 != visible);
                    if di || dv {
                        os.set_shapes(di.then_some(&input[..]), dv.then_some(&visible[..])).ok();
                        // Held while she moves (`Os::settle`): a wake when it may go out.
                        if let Some(t) = os.settle_due() {
                            ticker.wake_by(t);
                        }
                        if dv {
                            let mut h = hist.borrow_mut();
                            h.swap(0, 1);
                            h[0] = std::mem::take(&mut last.1);
                        }
                        *last = (input, visible);
                    }
                    // SA_HUD_PROF: this frame's time on the main thread (render, layout, paint).
                    if let Some(v) = &hud_paint {
                        v.borrow_mut().push(now.elapsed().as_secs_f32() * 1000.0);
                    }
                    if has_frame && !first.get() {
                        first.set(true);
                        elog!("first-frame: painted {} ms after process start", t_start.elapsed().as_millis());
                    }
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        )
    }
}

/// The drawing a render painted, and the one it laid underneath ahead (see `drawn_last`).
struct DrawnLast {
    img: Arc<RenderImage>,
    at: ImageBox,
    rects: Arc<Vec<ShapeRect>>,
    next: Option<Arc<RenderImage>>,
}

/// Index of the pre-rotated note variant nearest `deg`.
fn frames_angle(deg: f32) -> usize {
    crate::frames::NOTE_ANGLES
        .iter()
        .enumerate()
        .min_by(|a, b| (a.1 - deg).abs().total_cmp(&(b.1 - deg).abs()))
        .map_or(3, |p| p.0)
}

/// `SA_SHAPE_TOL=n`: the bounding shape's rows merged within n px (P6 sweep).
fn shape_tol() -> Option<i32> {
    static T: std::sync::OnceLock<Option<i32>> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var("SA_SHAPE_TOL").ok().and_then(|v| v.parse().ok()).filter(|&t| t > 0))
}

/// `SA_SHAPE_BOX=1`: the bounding shape as one box (P6 sweep: numbers only, she shows a box).
fn shape_box() -> bool {
    static B: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *B.get_or_init(|| std::env::var("SA_SHAPE_BOX").is_ok_and(|v| v == "1"))
}

/// `a` → `b` by `k` (0..1), per channel.
fn mix_rgb(a: u32, b: u32, k: f32) -> u32 {
    let ch = |sh: u32| {
        let (x, y) = (((a >> sh) & 0xff) as f32, ((b >> sh) & 0xff) as f32);
        ((x + (y - x) * k).round() as u32 & 0xff) << sh
    };
    ch(16) | ch(8) | ch(0)
}

/// Pending once, so a frame can run between two event batches.
struct YieldNow(bool);

impl std::future::Future for YieldNow {
    type Output = ();
    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        if std::mem::replace(&mut self.0, true) {
            return std::task::Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    }
}

#[cfg(test)]
mod first_words_tests {
    use super::{FIRST_WORDS_CREDS, FIRST_WORDS_WITHIN, creds_waited};
    use std::time::{Duration, Instant};

    /// Her first words wait for a look at her login (a fresh install's are about her brain), but
    /// FIRST_WORDS_CREDS at most from their first try: then they go, read or not.
    #[test]
    fn first_words_wait_for_her_login_a_little() {
        let t0 = Instant::now();
        let deadline = t0 + FIRST_WORDS_WITHIN;
        assert!(!creds_waited(t0, deadline), "the first try waits");
        assert!(!creds_waited(t0 + FIRST_WORDS_CREDS - Duration::from_millis(1), deadline));
        assert!(creds_waited(t0 + FIRST_WORDS_CREDS, deadline), "then no longer");
        assert!(creds_waited(deadline, deadline));
        assert!(creds_waited(deadline + Duration::from_secs(1), deadline), "past the window");
    }
}

#[cfg(test)]
mod menu_tests {
    use super::{menu_at, menu_tag_squeezed};

    // A 500×695 window, her face at 190..240 × 300..340, a 210×300 menu.
    const FACE: Option<(f32, f32, f32, f32)> = Some((190.0, 300.0, 240.0, 340.0));
    const SIZE: (f32, f32) = (210.0, 300.0);
    const X: (f32, f32) = (0.0, 280.0);
    const Y: (f32, f32) = (0.0, 391.0);

    #[test]
    fn under_the_click_when_it_fits_and_misses_her_face() {
        assert_eq!(menu_at((60.0, 360.0), SIZE, X, (0.0, 500.0), FACE, None), (60.0, 360.0), "under her face: as clicked");
        assert_eq!(menu_at((100.0, 50.0), SIZE, X, Y, None, None), (100.0, 50.0));
        // Her tag: a menu that would touch it goes 12 px under it; one clear of it stays.
        let tag = Some((150.0, 20.0, 260.0, 44.0));
        assert_eq!(menu_at((100.0, 50.0), SIZE, X, (0.0, 500.0), None, tag), (100.0, 56.0));
        assert_eq!(menu_at((100.0, 60.0), SIZE, X, (0.0, 500.0), None, tag), (100.0, 60.0));
        assert_eq!(menu_at((270.0, 30.0), SIZE, (0.0, 300.0), (0.0, 500.0), None, tag), (270.0, 30.0), "beside it");
        assert_eq!(menu_at((100.0, 50.0), SIZE, X, (0.0, 52.0), None, tag), (100.0, 50.0), "no room under it");
        // Her feet on the screen's bottom (the menu pushed up into her tag): no picture.
        assert!(menu_tag_squeezed((100.0, 300.0), SIZE, X, (0.0, 52.0), tag));
        assert!(!menu_tag_squeezed((100.0, 300.0), SIZE, X, (0.0, 391.0), tag), "room under it: lower instead");
        assert!(!menu_tag_squeezed((100.0, 300.0), SIZE, X, (0.0, 52.0), None));
    }

    #[test]
    fn under_her_tag_and_off_her_face_in_one_placement() {
        // The click right of her tag: under it (12 px) would cover her face, so it goes beside
        // the face at once, still under the tag: never placed on the face to hop a frame later.
        let tag = Some((150.0, 200.0, 260.0, 224.0));
        let fb = (190.0, 240.0, 240.0, 280.0);
        let face = Some(fb);
        let (x, y) = menu_at((180.0, 210.0), SIZE, (0.0, 400.0), (0.0, 391.0), face, tag);
        assert_eq!((x, y), (248.0, 236.0));
        let over = |x: f32, y: f32, b: (f32, f32, f32, f32)| x < b.2 && x + SIZE.0 > b.0 && y < b.3 && y + SIZE.1 > b.1;
        assert!(!over(x, y, fb) && !over(x, y, (150.0, 200.0, 260.0, 236.0)));
        // No side clear of both: under her face, clear of the tag.
        assert_eq!(menu_at((180.0, 210.0), SIZE, (150.0, 200.0), (0.0, 391.0), face, tag), (180.0, 288.0));
    }

    #[test]
    fn moved_up_over_her_face_it_goes_beside_it() {
        // Clicked on her face's right half: at the click it would cover it.
        let (x, y) = menu_at((220.0, 200.0), SIZE, X, Y, FACE, None);
        assert_eq!((x, y), (248.0, 200.0), "right of her face, the click's side");
        // Clicked left of her face with no room left of it: the right side.
        assert_eq!(menu_at((150.0, 200.0), SIZE, X, Y, FACE, None), (248.0, 200.0));
        // Room on the left (a wide window): the click's side.
        assert_eq!(menu_at((150.0, 200.0), SIZE, (-100.0, 280.0), Y, FACE, None), (-28.0, 200.0));
    }

    #[test]
    fn no_room_beside_it_goes_under_then_above_then_over() {
        let narrow = (0.0, 150.0);
        assert_eq!(menu_at((140.0, 200.0), SIZE, narrow, (0.0, 600.0), FACE, None), (140.0, 348.0), "under her face");
        assert_eq!(menu_at((140.0, 700.0), (210.0, 200.0), narrow, (0.0, 300.0), FACE, None), (140.0, 92.0), "moved up over it, above it");
        assert_eq!(menu_at((140.0, 200.0), SIZE, narrow, (0.0, 300.0), FACE, None), (140.0, 200.0), "over it: nothing else fits");
    }

    #[test]
    fn a_face_that_moves_under_it_sends_it_to_the_far_side() {
        use super::menu_reflow;
        // Placed left of her face (at 30); her pose moves the face onto its right half.
        let moved = Some((200.0, 300.0, 230.0, 330.0));
        assert_eq!(menu_reflow((30.0, 200.0), SIZE, X, Y, moved, None), Some((238.0, 200.0)), "to the face's right, same height");
        // Onto its left half: across it is its left, if the work area has room; else its right.
        let left = Some((60.0, 300.0, 90.0, 330.0));
        assert_eq!(menu_reflow((40.0, 200.0), SIZE, (-200.0, 280.0), Y, left, None), Some((-158.0, 200.0)));
        assert_eq!(menu_reflow((40.0, 200.0), SIZE, X, Y, left, None), Some((98.0, 200.0)), "no room across: the near side");
        // No room either side: under it, as an opening would; nothing fits: it stays.
        assert_eq!(menu_reflow((40.0, 200.0), SIZE, (0.0, 50.0), Y, left, None), Some((40.0, 338.0)));
        assert_eq!(menu_reflow((40.0, 200.0), SIZE, (0.0, 50.0), (150.0, 250.0), left, None), None);
        // Not under it, or no face: it stays.
        assert_eq!(menu_reflow((250.0, 200.0), SIZE, X, Y, FACE, None), None);
        assert_eq!(menu_reflow((30.0, 200.0), SIZE, X, Y, None, None), None);
    }

    /// A pose change moves an open menu by the opening's own rules: off her face and clear of
    /// her tag, not onto the tag across the face.
    #[test]
    fn a_reflow_keeps_clear_of_her_tag_too() {
        use super::menu_reflow;
        // The face moves onto the menu's right half; across it (its right) is her tag.
        let moved = Some((200.0, 300.0, 230.0, 330.0));
        let tag = Some((238.0, 250.0, 400.0, 274.0));
        assert_eq!(menu_reflow((30.0, 200.0), SIZE, (-200.0, 280.0), Y, moved, None), Some((238.0, 200.0)), "no tag: across");
        // With the tag there: the near side.
        assert_eq!(menu_reflow((30.0, 200.0), SIZE, (-200.0, 280.0), Y, moved, tag), Some((-18.0, 200.0)));
        // Nothing beside it clear of the tag: under the face.
        assert_eq!(menu_reflow((30.0, 200.0), SIZE, (0.0, 280.0), (0.0, 391.0), moved, tag), Some((30.0, 338.0)));
    }

    #[test]
    fn it_stays_in_her_work_area() {
        // The window reaches off the screen's left edge and above the bar: the menu doesn't.
        let (x, y) = menu_at((5.0, 2.0), (210.0, 200.0), (40.0, 280.0), (76.0, 391.0), None, None);
        assert_eq!((x, y), (40.0, 76.0));
        // Beside her face only where the work area has room: left is off it, so right.
        assert_eq!(menu_at((200.0, 300.0), SIZE, (40.0, 280.0), Y, FACE, None), (248.0, 300.0));
        // Nothing beside, nothing under: above her face, not above the bar.
        assert_eq!(menu_at((140.0, 300.0), (210.0, 200.0), (0.0, 150.0), (120.0, 300.0), FACE, None), (140.0, 300.0), "above would cross the bar: over it");
    }
}

#[cfg(test)]
mod menu_edge_tests {
    use super::{MENU_HEADER_H, MENU_W, menu_at, menu_header_fits, menu_inside, menu_ranges};

    /// x, y, w, h (device px).
    type R = (i32, i32, i32, i32);
    /// A rect in float px.
    type F4 = (f32, f32, f32, f32);

    struct Desk {
        name: &'static str,
        monitors: Vec<R>,
        /// Each monitor less its panels.
        areas: Vec<R>,
    }

    fn desks() -> Vec<Desk> {
        vec![
            Desk { name: "one, bar on top", monitors: vec![(0, 0, 1600, 900)], areas: vec![(0, 28, 1600, 872)] },
            Desk { name: "two side by side", monitors: vec![(0, 0, 2560, 1600), (2560, 0, 2560, 1600)], areas: vec![(0, 28, 2560, 1572), (2560, 28, 2560, 1572)] },
            // Different heights, the shorter one lower, a bottom panel on it.
            Desk { name: "two heights, bottom panel", monitors: vec![(0, 160, 2560, 1440), (2560, 0, 2560, 1600)], areas: vec![(0, 188, 2560, 1372), (2560, 28, 2560, 1572)] },
            Desk { name: "stacked", monitors: vec![(0, 0, 1920, 1080), (0, 1080, 1920, 1080)], areas: vec![(0, 0, 1920, 1080), (0, 1108, 1920, 1052)] },
            Desk { name: "laptop 1366x768", monitors: vec![(0, 0, 1366, 768)], areas: vec![(0, 0, 1366, 740)] },
        ]
    }

    /// Her window (logical px, as `Layout` makes it at the default height) and her body in it.
    const WIN: (f32, f32) = (500.0, 696.0);
    const BODY: (f32, f32, f32, f32) = (68.0, 304.0, 364.0, 363.0);
    /// The menu as painted (header, eight rows, its mark).
    const MENU_H: f32 = 290.0;

    /// Window origins (device px) with her body at each edge of `area`: left, right, the top
    /// (perched high, hanging under the bar), the bottom (on the floor), and the middle.
    fn spots(area: R, sf: f32) -> Vec<(&'static str, (i32, i32))> {
        let d = |v: f32| (v * sf).round() as i32;
        let (ax, ay, aw, ah) = area;
        let (bx, by, bw, bh) = (d(BODY.0), d(BODY.1), d(BODY.2), d(BODY.3));
        let (xl, xr, xm) = (ax - bx, ax + aw - bx - bw, ax + aw / 2 - bx - bw / 2);
        let (yt, yb, ym) = (ay - by, ay + ah - 6 - by - bh, ay + ah / 2 - by - bh / 2);
        vec![("left", (xl, yb)), ("right", (xr, yb)), ("top", (xm, yt)), ("top-left", (xl, yt)), ("top-right", (xr, yt)), ("bottom", (xm, yb)), ("middle", (xm, ym))]
    }

    /// As `render` places it: the ranges on her monitor and work area, the picture dropped
    /// where it doesn't fit, under the click. The menu's rect, root device px.
    fn place(desk: &Desk, o: (i32, i32), sf: f32, click: (f32, f32)) -> (F4, R, (f32, f32), f32) {
        let (ww, wh) = ((WIN.0 * sf).round() as i32, (WIN.1 * sf).round() as i32);
        let c = (o.0 + ((BODY.0 + BODY.2 / 2.0) * sf) as i32, o.1 + ((BODY.1 + BODY.3 / 2.0) * sf) as i32);
        let i = desk.monitors.iter().position(|m| c.0 >= m.0 && c.0 < m.0 + m.2 && c.1 >= m.1 && c.1 < m.1 + m.3).unwrap_or(0);
        let (m, a) = (desk.monitors[i], desk.areas[i]);
        // `visible_range`, then window-local logical px.
        let vis = (((m.0 - o.0).max(0)) as f32 / sf, ((m.0 + m.2 - o.0).min(ww)) as f32 / sf);
        let area = Some(((a.0 - o.0) as f32 / sf, (a.1 - o.1) as f32 / sf, a.2 as f32 / sf, a.3 as f32 / sf));
        let room = menu_ranges(vis, wh as f32 / sf, area, 0.0).2;
        let h = if menu_header_fits(1, MENU_H, room) { MENU_H } else { MENU_H - MENU_HEADER_H };
        let (xr, yr, _) = menu_ranges(vis, wh as f32 / sf, area, h);
        let p = menu_at(click, (MENU_W, h), xr, yr, None, None);
        ((o.0 as f32 + p.0 * sf, o.1 as f32 + p.1 * sf, MENU_W * sf, h * sf), a, p, h)
    }

    fn inside(menu: F4, area: R, o: (i32, i32), sf: f32) -> bool {
        let (ww, wh) = (WIN.0 * sf, WIN.1 * sf);
        let (x0, y0) = ((area.0 as f32).max(o.0 as f32), (area.1 as f32).max(o.1 as f32));
        let (x1, y1) = (((area.0 + area.2) as f32).min(o.0 as f32 + ww), ((area.1 + area.3) as f32).min(o.1 as f32 + wh));
        menu.0 >= x0 - 0.5 && menu.1 >= y0 - 0.5 && menu.0 + menu.2 <= x1 + 0.5 && menu.1 + menu.3 <= y1 + 0.5
    }

    #[test]
    fn the_whole_menu_quit_included_is_inside_her_work_area_at_every_edge() {
        let mut n = 0;
        for desk in desks() {
            for sf in [1.0, 1.167, 1.5, 2.0] {
                for (k, &area) in desk.areas.iter().enumerate() {
                    for (spot, o) in spots(area, sf) {
                        for q in [0.15, 0.5, 0.85] {
                            let click = (BODY.0 + BODY.2 * 0.5, BODY.1 + BODY.3 * q);
                            let (menu, a, _, _) = place(&desk, o, sf, click);
                            assert_eq!(a, area, "{} monitor {k} {spot}: her work area", desk.name);
                            // Quit is its last row: the menu's bottom inside is Quit inside.
                            assert!(inside(menu, area, o, sf), "{} monitor {k} {spot} sf {sf} click {q}: menu {menu:?} outside {area:?} / window at {o:?}", desk.name);
                            n += 1;
                        }
                    }
                }
            }
        }
        assert!(n > 400);
    }

    #[test]
    fn she_moves_under_an_open_menu_or_it_grows_and_it_stays_inside() {
        // r57: opened on her hanging under the bar, then a drop-in took her (and her window,
        // the menu in it) to the floor: placed where it was, its bottom rows (Quit) went under
        // the screen's edge. Kept inside her work area as it is each frame, it doesn't.
        let desk = &desks()[1];
        let sf = 1.167;
        let area = desk.areas[1];
        let top = spots(area, sf).into_iter().find(|s| s.0 == "top").unwrap().1;
        let floor = spots(area, sf).into_iter().find(|s| s.0 == "right").unwrap().1;
        let click = (BODY.0 + BODY.2 * 0.5, BODY.1 + BODY.3 * 0.5);
        let (_, _, p, h) = place(desk, top, sf, click);
        // Where it was in her window, with her window on the floor now.
        let o = floor;
        let vis = (((desk.monitors[1].0 - o.0).max(0)) as f32 / sf, ((desk.monitors[1].0 + desk.monitors[1].2 - o.0).min((WIN.0 * sf) as i32)) as f32 / sf);
        let a = Some(((area.0 - o.0) as f32 / sf, (area.1 - o.1) as f32 / sf, area.2 as f32 / sf, area.3 as f32 / sf));
        let stale = (o.0 as f32 + p.0 * sf, o.1 as f32 + p.1 * sf, MENU_W * sf, h * sf);
        assert!(!inside(stale, area, o, sf), "the case: left where it was, it is cut");
        let (xr, yr, _) = menu_ranges(vis, WIN.1, a, h);
        let q = menu_inside(p, xr, yr);
        assert!(inside((o.0 as f32 + q.0 * sf, o.1 as f32 + q.1 * sf, MENU_W * sf, h * sf), area, o, sf), "kept inside: {q:?}");
        // Grown after it was placed (its mark row came with the session): the same.
        let o = (area.0 + 400, area.1 + area.3 - (WIN.1 * sf) as i32 + 20);
        let a = Some(((area.0 - o.0) as f32 / sf, (area.1 - o.1) as f32 / sf, area.2 as f32 / sf, area.3 as f32 / sf));
        let vis = (0.0, WIN.0);
        let (xr, yr, _) = menu_ranges(vis, WIN.1, a, 250.0);
        let p = menu_at((250.0, 640.0), (MENU_W, 250.0), xr, yr, None, None);
        let (xr, yr, _) = menu_ranges(vis, WIN.1, a, MENU_H);
        let q = menu_inside(p, xr, yr);
        assert!(inside((o.0 as f32 + q.0 * sf, o.1 as f32 + q.1 * sf, MENU_W * sf, MENU_H * sf), area, o, sf));
    }

    #[test]
    fn too_tall_for_its_room_its_bottom_quit_stays_in_view() {
        // Shady (#71): with no room for all of it, the top won and Quit went under the edge.
        let area = Some((0.0, 100.0, 1366.0, 200.0));
        let (xr, yr, _) = menu_ranges((0.0, 500.0), WIN.1, area, MENU_H);
        assert!(yr.1 < yr.0, "it can't fit");
        let bottom_in_view = |y: f32| (y + MENU_H - (100.0 + 200.0 - 4.0)).abs() < 0.01;
        for click in [(100.0, 50.0), (100.0, 150.0), (100.0, 600.0)] {
            assert!(bottom_in_view(menu_at(click, (MENU_W, MENU_H), xr, yr, None, None).1), "{click:?}");
            assert!(bottom_in_view(menu_inside(click, xr, yr).1), "{click:?}");
        }
    }

    #[test]
    fn its_picture_goes_where_the_menu_would_not_fit_with_it() {
        // Measured with the picture (sig bit 0) or without it: the same verdict.
        assert!(menu_header_fits(1, 290.0, 300.0));
        assert!(!menu_header_fits(1, 290.0, 280.0));
        assert!(!menu_header_fits(0, 290.0 - MENU_HEADER_H, 280.0));
        assert!(menu_header_fits(0, 290.0 - MENU_HEADER_H, 290.0));
        // Never measured: it has it (the first frame is laid out unseen and measured).
        assert!(menu_header_fits(0, 0.0, 100.0));
    }
}

#[cfg(test)]
mod bubble_layout_tests {
    use super::{
        Bubble, FOOTER_GAP, FOOTER_H, FootType, HEADER_GAP, HEADER_GAPS, HEADER_H, HeaderLabel, LINE_H, LINES_PER_PAGE, MARGIN, OPENING_LINES, PAD_B, PAD_L, PAD_R, PAD_T,
        PANEL_MAX_W, ReplyFoot, ReplySize, TYPE_MAX_CHARS, bubble_w, chip_last_room, ended_unseen, fit_header, fit_middle, header_need, header_status_w, place_panel,
        TEXT_PAD, keys_wait, reply_cap, reply_label, reply_size, rows_room, status_steps, text_box_for, then_space, top_under, wrap_lines,
    };
    use crate::bubblefit::{self, Grow};
    use crate::hud::PanelFx;
    use std::time::{Duration, Instant};

    /// A proportional face's widths (logical px at the bubble's 20 px): wide glyphs (CJK, emoji)
    /// twice a letter. Stands in for the real font: the wrap and the check use the same one.
    fn cw(c: char) -> f32 {
        match c {
            'i' | 'l' | 'j' | '.' | ',' | '\'' | '!' | '|' | ':' | ';' => 5.5,
            ' ' => 5.0,
            'm' | 'w' | 'M' | 'W' => 16.0,
            c if c.is_ascii_uppercase() => 13.0,
            c if c.is_ascii() => 11.0,
            c if (c as u32) >= 0x2E80 => 20.0,
            _ => 11.0,
        }
    }
    fn width(s: &str) -> f32 {
        s.chars().map(cw).sum()
    }
    /// The command chip: its frame and a monospace command.
    fn chip_w(cmd: &str) -> f32 {
        92.0 + 10.2 * cmd.chars().count() as f32
    }

    /// Greedy word wrap at `w` (GPUI's: a line keeps its trailing space, and it counts: a word
    /// whose space after it overflows goes down; a word wider than the line breaks between
    /// characters). Byte offsets where lines start.
    fn breaks(para: &str, w: f32) -> Vec<usize> {
        let mut out = Vec::new();
        let mut x = 0.0f32;
        let mut words: Vec<(usize, &str)> = Vec::new();
        let mut start = 0usize;
        let mut prev_space = false;
        for (i, c) in para.char_indices() {
            if !c.is_whitespace() && prev_space {
                words.push((start, &para[start..i]));
                start = i;
            }
            prev_space = c.is_whitespace();
        }
        words.push((start, &para[start..]));
        for (ix, word) in words {
            let ww = width(word.trim_end());
            if x > 0.0 && x + width(word) > w {
                out.push(ix);
                x = 0.0;
            }
            if ww > w {
                for (ci, ch) in word.char_indices() {
                    if x > 0.0 && x + cw(ch) > w && !ch.is_whitespace() {
                        out.push(ix + ci);
                        x = 0.0;
                    }
                    x += cw(ch);
                }
            } else {
                x += width(word);
            }
        }
        out.retain(|&b| b > 0 && b < para.len());
        out.dedup();
        out
    }

    fn samples() -> Vec<(String, String)> {
        let v: serde_json::Value = serde_json::from_str(include_str!("../tests/fixtures/bubble_replies.json")).unwrap();
        let mut out = Vec::new();
        for k in ["replies", "synthetic"] {
            for (i, r) in v[k].as_array().unwrap().iter().enumerate() {
                out.push((format!("{k}[{i}]"), r.as_str().unwrap().to_string()));
            }
        }
        out
    }

    /// A face's width of a line (logical px).
    type Measure<'a> = &'a dyn Fn(&str) -> f32;

    /// Lines shown, the panel's text width, its rect, rows, the bubble.
    type Laid = (Vec<String>, f32, (f32, f32, f32, f32), usize, Bubble);

    /// The header's type (9.5 px, `HEADER_TRACK` apart), its status bold a little wider.
    fn head_cw(c: char, status: bool) -> f32 {
        (if c == ' ' { 3.0 } else { 7.5 }) + if status { 0.5 } else { 0.0 } + 1.5
    }

    /// The footer's words in their type (`FootType::face`): a letter 72 % of its size, and its spacing.
    fn foot_tw(t: &str, k: FootType) -> f32 {
        let (size, _, track) = k.face();
        t.chars().map(|_| 0.72 * size + track).sum()
    }

    fn max_w_in(span: (f32, f32)) -> f32 {
        (span.1 - span.0 - 2.0 * MARGIN).min(PANEL_MAX_W)
    }

    /// Her status's header need in a reply (its label giving way).
    fn head_of(status: &str) -> f32 {
        header_need(&HeaderLabel::from(reply_label(None, false)), status, true, &head_cw)
    }

    /// Its width as `render` decides it (`reply_size`: its status ONLINE, the turn running or not,
    /// done streaming), its floor and its footer.
    fn width_of(b: &mut Bubble, max_w: f32, busy: bool) -> (f32, f32, ReplyFoot) {
        let r = reply_size(b, head_of("ONLINE"), false, busy, false, max_w, Instant::now(), &foot_tw, &width);
        (r.w, r.floor, r.foot)
    }

    fn bubble(raw: &str, text: Vec<char>, wrap: super::Wrapped) -> Bubble {
        Bubble {
            shown: text.len(),
            text,
            per_tick: 2,
            next_char: None,
            hide_at: None,
            wrap: Some(wrap),
            page: None,
            raw: raw.to_string(),
            collapsed: false,
            stream: true,
            more: false,
            fit: Grow::default(),
            chips_seen: Vec::new(),
            serial: 1,
            turn: 1,
            cap: LINES_PER_PAGE,
        }
    }

    /// The bubble laid out as `render` does for a reply.
    fn lay(raw: &str, span: (f32, f32), top: f32, bottom: f32) -> Laid {
        let text: Vec<char> = crate::session::clean(raw).chars().collect();
        let tb = text_box_for(span);
        let wrap = wrap_lines(&text, tb, Some(&chip_w), |p| breaks(p, tb), width);
        let mut b = bubble(raw, text, wrap);
        b.cap = reply_cap(&b, bottom, top, false);
        let (pw, _, _) = width_of(&mut b, max_w_in(span), false);
        let rows = b.rows().max(1);
        let h = PAD_T + HEADER_H + HEADER_GAP + rows as f32 * LINE_H + foot(&b) + PAD_B;
        let g = place_panel(pw, h, (span.0 + span.1) / 2.0, bottom, top, span);
        (b.page_lines_marked(), pw - PAD_L - PAD_R, (g.x, g.y, g.w, g.h), rows, b)
    }

    /// Its footer's height over PAD_B, as `render` lays it: none when it ends on a chip, whole.
    fn foot(b: &Bubble) -> f32 {
        if !b.long() && b.ends_on_chip() { 0.0 } else { FOOTER_GAP + FOOTER_H }
    }

    #[test]
    fn every_line_of_every_reply_is_inside_the_bubble_wherever_she_is() {
        // Her window's part on her monitor (window-local logical px): all of it, cut at the
        // right edge of the screen (her default spot: r57's clipped lines), at the left, narrow.
        let spans = [(0.0, 500.0), (0.0, 432.0), (68.0, 500.0), (40.0, 420.0)];
        // (top, bottom): room for eight rows; perched high (one row's room); right under the
        // bar (none: it comes down over her).
        let rooms = [(6.0, 300.0), (200.0, 300.0), (250.0, 300.0)];
        let mut n = 0;
        for (name, raw) in samples() {
            for span in spans {
                for (top, bottom) in rooms {
                    let (lines, text_w, (x, y, w, h), rows, b) = lay(&raw, span, top, bottom);
                    let at = format!("{name} span {span:?} room {top}..{bottom}");
                    for (l, chip) in lines.iter().zip(b.page_chips()) {
                        let lw = match chip.then(|| crate::line::command(l)).flatten() {
                            Some(c) => chip_w(&fit_middle(c, |s| chip_w(s) <= text_w)),
                            None => width(l),
                        };
                        assert!(lw <= text_w + 0.01, "{at}: line {l:?} is {lw} px in a {text_w} px box");
                    }
                    // The last line shown is inside the text box, above the footer.
                    assert!(lines.len() <= rows, "{at}");
                    let text_bottom = y + PAD_T + HEADER_H + HEADER_GAP + rows as f32 * LINE_H;
                    assert!(text_bottom <= y + h - (foot(&b) + PAD_B) + 0.01, "{at}");
                    // The bubble is inside its span and under the top of her work area.
                    assert!(x >= span.0 + MARGIN - 0.01 && x + w <= span.1 - MARGIN + 0.01, "{at}: x {x} w {w}");
                    assert!(y >= top - 0.01, "{at}: y {y} above {top}");
                    // Nothing cut silently: more lines than shown, the footer has READ (and its
                    // last line says so, "…", unless it is a command chip: kept whole).
                    let total = b.wrap.as_ref().unwrap().lines.len();
                    if total > rows {
                        let last = lines.last().unwrap();
                        assert!(last.ends_with('…') || b.page_chips().last() == Some(&true), "{at}: {total} lines, {rows} shown, no …: {lines:?}");
                        assert!(b.long(), "{at}");
                    }
                    n += 1;
                }
            }
        }
        assert!(n >= 63 * 12, "{n}");
    }

    /// The sizes the fixture holds (tests/fixtures/bubble_replies.json): very short, two or three
    /// lines, a list of short lines, one ending on a command chip, a long one.
    const OK: &str = "ok";
    const ON_IT: &str = "on it 👍";
    const MEDIUM: &str = "Pushed the fix and opened the PR. CI is running now, and I'll ping you when it's green.";
    /// MEDIUM with a last word on its first line that fits there only with no space after it
    /// (as "running" did in GPUI's widths, Shady #144), in the stand-in's widths at 500 px.
    const FIXED: &str = "Pushed the fix and opened the PR. CI is fixed now, and I'll ping you when it's green.";
    const LIST: &str = "Left for today:\n- tests\n- shots\n- the PR\n- a nap";
    const CHIP: &str = "Log in first:\n`synaps login`";
    /// A command longer than the room beside the collapse key: cut there, its ends kept (#71).
    const RUN: &str = "Run this to see it:\n`SYNAPS_DESKTOP_BIN=$HOME/.local/bin/synaps-desktop-hybrid.motion synaps-desktop --verbose`";
    const LONG: &str = "Spike pushed the reader fix eleven minutes ago, and CI went green right after. The Windows installer job took nineteen minutes and the voice bundle eleven, which is about what it took last week. The shots came back clean at both scales, the header fits at the narrowest width, and nothing in the bubble is cut at the screen's edge. Lynx still owes a rebase on the polish branch, and the release notes need a line about the reader. Want me to nudge lynx about the rebase now, or leave it for the morning when the queue is quieter?";
    /// Her window's part on her monitor: all of it, at the right edge, at the left, a narrow work
    /// area, the narrowest the bubble is placed in (`panel_span`).
    const SPANS: [(f32, f32); 5] = [(0.0, 500.0), (0.0, 432.0), (68.0, 500.0), (40.0, 420.0), (0.0, 2.0 * MARGIN + super::PANEL_MIN_W)];

    #[test]
    fn the_fixture_has_every_size() {
        let all = samples();
        for s in [OK, ON_IT, MEDIUM, LIST, CHIP, RUN, LONG] {
            assert!(all.iter().any(|(_, r)| r == s), "{s:?} is not in bubble_replies.json");
        }
    }

    #[test]
    fn a_short_reply_gets_a_small_bubble_a_longer_one_grows_and_the_longest_take_the_most_with_read() {
        for span in SPANS {
            let max_w = max_w_in(span);
            let at = |raw: &str| {
                let (lines, _, (_, _, w, _), rows, b) = lay(raw, span, 6.0, 300.0);
                (w, rows, b, lines)
            };
            let (ok_w, ok_rows, mut ok_b, _) = at(OK);
            let (_, floor, _) = width_of(&mut ok_b, max_w, false);
            let (on_w, on_rows, _, _) = at(ON_IT);
            assert_eq!((ok_rows, on_rows), (1, 1), "{span:?}: one line, one row");
            assert!(ok_w == floor && on_w == floor, "{span:?}: short replies at the floor ({floor}): {ok_w}, {on_w}");
            assert!(floor < 200.0, "{span:?}: the floor is {floor} px (it was 340)");
            let (med_w, med_rows, med_b, _) = at(MEDIUM);
            assert!((2..=3).contains(&med_rows) && !med_b.long(), "{span:?}: {med_rows} rows");
            assert!(med_w > on_w + 100.0, "{span:?}: {med_w} vs {on_w}");
            let (list_w, list_rows, _, lines) = at(LIST);
            assert_eq!(list_rows, 5, "{span:?}: {lines:?}");
            assert!(list_w < med_w && list_w >= floor, "{span:?}: a list of short lines is narrow: {list_w}");
            let (chip_w_, chip_rows, chip_b, _) = at(CHIP);
            assert!(chip_rows == 2 && chip_b.ends_on_chip() && chip_w_ < max_w, "{span:?}: {chip_w_}");
            let (long_w, long_rows, long_b, lines) = at(LONG);
            assert!(long_b.long() && long_rows == OPENING_LINES && lines.last().unwrap().ends_with('…'), "{span:?}: {lines:?}");
            assert!(long_w > max_w - 60.0 && long_w <= max_w, "{span:?}: long prose takes about the most: {long_w} of {max_w}");
            // Its rows hug its lines, up to a page.
            for (raw, rows) in [(OK, 1), (MEDIUM, med_rows), (LIST, 5)] {
                let (_, _, (_, _, _, h), _, _) = lay(raw, span, 6.0, 300.0);
                assert_eq!(h, PAD_T + HEADER_H + HEADER_GAP + rows as f32 * LINE_H + FOOTER_GAP + FOOTER_H + PAD_B, "{span:?} {raw:?}");
            }
        }
    }

    #[test]
    fn every_footer_key_and_her_status_fit_whole_wherever_she_is() {
        let rooms = [(6.0, 300.0), (200.0, 300.0), (250.0, 300.0)];
        let mut n = 0;
        for (name, raw) in samples() {
            for span in SPANS {
                for (top, bottom) in rooms {
                    for busy in [false, true] {
                        let (lines, _, _, _, mut b) = lay(&raw, span, top, bottom);
                        b.cap = reply_cap(&b, bottom, top, busy);
                        let max_w = max_w_in(span);
                        let (w, floor, rf) = width_of(&mut b, max_w, busy);
                        let at = format!("{name} span {span:?} room {top}..{bottom} busy {busy}");
                        let chip_last = !busy && !b.long() && b.ends_on_chip();
                        let head = head_of("ONLINE");
                        assert!(head <= w + 0.01 && floor <= w + 0.01 && w <= max_w + 0.01, "{at}: header {head}, floor {floor}, w {w}");
                        // Drawn at its size, every line of its page shows: a chip beside the
                        // collapse key too, cut to its room (Shady, #143: a long one went).
                        let now = Instant::now();
                        b.fit.draw(w, b.rows().max(1), now);
                        let shows = b.page_shows(&b.page_widths(&width), now);
                        assert!(shows.iter().all(|&s| s), "{at}: {shows:?} of {lines:?}");
                        if chip_last {
                            // The collapse key on the chip's row: the chip whole beside it wherever
                            // the bubble can be that wide, else cut to the room beside it.
                            let c = crate::line::command(lines.last().unwrap()).unwrap();
                            let face = fit_middle(c, |s| chip_w(s) <= chip_last_room(w));
                            assert!(chip_w(&face) <= chip_last_room(w) + 0.01, "{at}: {face}");
                            if rf.foot.need() <= max_w {
                                assert_eq!(face, c, "{at}");
                            }
                        } else {
                            // Every key whole, clear of the pager: nothing cut, all of it clickable.
                            assert!(rf.foot.need() <= w + 0.01, "{at}: its footer needs {} in {w}: {:?}", rf.foot.need(), rf.foot);
                            let keys = rf.foot.keys.len();
                            assert!(keys == 1 + 2 * (usize::from(busy) + usize::from(b.long())), "{at}: {:?}", rf.foot);
                            assert_eq!(rf.foot.keys.last(), Some(&bubblefit::CHEVRON_W), "{at}");
                        }
                        // The reader open: the stub, its ABORT (the turn running) and CLOSE
                        // READER whole (Shady, #143: ABORT drawn, not counted, CLOSE READER cut).
                        let stub_head = header_need(&HeaderLabel::from(reply_label(None, true)), "ONLINE", false, &head_cw);
                        let r = reply_size(&mut b, stub_head, true, busy, false, max_w, Instant::now(), &foot_tw, &width);
                        let keys = &r.foot.foot.keys;
                        assert!(r.foot.foot.need() <= r.w + 0.01 && r.w <= max_w + 0.01, "{at}: the stub's footer needs {} in {}", r.foot.foot.need(), r.w);
                        assert_eq!(keys.len(), 2 * usize::from(busy) + usize::from(b.long()), "{at}: the stub's keys {keys:?}");
                        if busy {
                            assert_eq!(keys[0], bubblefit::text_key(foot_tw(super::ABORT, FootType::Key)), "{at}: ABORT first");
                        }
                        assert!(!r.chip_last && r.rows == 0, "{at}");
                        n += 1;
                    }
                }
            }
        }
        assert!(n >= 68 * 5 * 3 * 2, "{n}");
    }

    /// Shady (#143): the chip beside the collapse key measured 202.35249 px with a room of
    /// 202.35248 (the floor's slack taken off again) and showed `$ synaps …gin`. Real widths are
    /// fractional: the layout rounds each up, and what is drawn (unrounded) fits.
    #[test]
    fn fractional_widths_never_cut_the_chip_or_a_key() {
        let span = (0.0, 500.0);
        let tb = text_box_for(span);
        let max_w = max_w_in(span);
        for i in 0..300 {
            let frac = 0.013 + i as f32 * 0.0731;
            let chip = |c: &str| chip_w(c) + frac;
            let text_w = |t: &str| width(t) * (1.0 + frac / 97.0);
            // The footer's words as GPUI measures them (fractional), and as the layout takes them.
            let real = |t: &str, k: FootType| foot_tw(t, k) + frac;
            let laid = |t: &str, k: FootType| real(t, k).ceil();
            let head_real = |c: char, status: bool| head_cw(c, status) + frac / 7.0;
            for raw in ["Log in first:\n`synaps login`", "ok", "Left for today:\n- tests\n- shots\n- the PR\n- a nap"] {
                let text: Vec<char> = crate::session::clean(raw).chars().collect();
                let wrap = wrap_lines(&text, tb, Some(&chip), |p| breaks(p, tb), text_w);
                let mut b = bubble(raw, text, wrap);
                for busy in [false, true] {
                    let head = header_need(&HeaderLabel::from(reply_label(None, false)), "ONLINE", true, &head_real);
                    let r = reply_size(&mut b, head, false, busy, false, max_w, Instant::now(), &laid, &text_w);
                    let at = format!("{raw:.12?} frac {frac} busy {busy}: w {}", r.w);
                    let wr = b.wrap.clone().unwrap();
                    if r.chip_last {
                        let c = wr.widths.last().copied().unwrap();
                        assert!(c <= chip_last_room(r.w), "{at}: a {c} px chip in {} px", chip_last_room(r.w));
                        let now = Instant::now();
                        b.fit.draw(r.w, r.rows, now);
                        assert_eq!(b.page_shows(&b.page_widths(&text_w), now).last(), Some(&true), "{at}");
                    }
                    for (k, &lw) in wr.widths.iter().enumerate() {
                        assert!(lw <= r.w - PAD_L - PAD_R, "{at}: line {k} is {lw} px");
                    }
                    // The keys as drawn: their real widths, apart, inside the bubble.
                    let mut keys = vec![bubblefit::CHEVRON_W];
                    if busy {
                        keys.extend([bubblefit::text_key(real(super::ABORT, FootType::Key)), bubblefit::SPACER_W]);
                    }
                    let drawn = PAD_L + keys.iter().sum::<f32>() + bubblefit::KEY_GAP * (keys.len() - 1) as f32 + (PAD_R - 4.0);
                    assert!(r.chip_last || drawn <= r.w, "{at}: its keys take {drawn}");
                    // Her status whole in the header at that width.
                    let (_, status) = fit_header(r.w - PAD_L - PAD_R, &HeaderLabel::from(reply_label(None, false)), "ONLINE", &head_real);
                    assert_eq!(status, "ONLINE", "{at}");
                }
            }
        }
        // The case itself: a chip of 202.35249 px on the collapse key's row.
        let c = 202.352_5_f32;
        let f = bubblefit::Foot { inset: PAD_L, left: c.ceil(), keys: vec![bubblefit::CHEVRON_W], edge: PAD_R - 4.0 };
        let (w, _) = bubble_w(c, 0.0, &f, max_w);
        assert!(c <= chip_last_room(w) - 1.0, "{w}: {}", chip_last_room(w));
    }

    /// Shady (#143): a spoken "ok" stayed ~304 px: its floor held hands-free's whole status. The
    /// header shortens it in steps (`status_steps`) before it cuts: the floor is its shortest.
    #[test]
    fn a_short_reply_in_hands_free_is_small_too() {
        let label = HeaderLabel::from(reply_label(None, false));
        let span = (0.0, 500.0);
        let max_w = max_w_in(span);
        let chrome = PAD_L + PAD_R + HEADER_GAPS;
        for (status, least) in [("MIC LIVE · HANDS-FREE 0:05 ▯▯▯▯▯", "HANDS-FREE 0:05"), ("SPEAKING ▮▮▮▯▯", "SPEAKING"), ("MIC LIVE · HANDS-FREE · ENDS IN 0:09", "HANDS-FREE 0:09")] {
            assert_eq!(status_steps(status).last().map(String::as_str), Some(least), "{status}");
            let mut b = lay(OK, span, 6.0, 300.0).4;
            let r = reply_size(&mut b, head_of(status), false, false, false, max_w, Instant::now(), &foot_tw, &width);
            let whole = chrome + header_status_w(status, &head_cw);
            assert!(r.w < whole, "{status}: {} px, its whole status {whole}", r.w);
            assert!(r.w <= (chrome + header_status_w(least, &head_cw) + bubblefit::SLACK).ceil().max(r.floor) + 0.01, "{status}: {}", r.w);
            // At that width the header shows its shortest step whole, never cut.
            let (_, shown) = fit_header(r.w - PAD_L - PAD_R, &label, status, &head_cw);
            assert!(status_steps(status).contains(&shown), "{status}: {shown:?} at {}", r.w);
        }
    }

    /// Shady (#143): "ok" went 117 → 129 px as DONE turned ONLINE under it. A settled reply keeps
    /// the widest its header has needed (SPEAKING while it came) until the next reply.
    #[test]
    fn a_status_changing_under_a_settled_reply_doesnt_resize_it() {
        let span = (0.0, 500.0);
        let max_w = max_w_in(span);
        let mut b = lay(OK, span, 6.0, 300.0).4;
        b.more = true;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let w0 = reply_size(&mut b, head_of("SPEAKING ▮▮▮▯▯"), false, true, false, max_w, at(0), &foot_tw, &width).w;
        b.more = false;
        let done = reply_size(&mut b, head_of("DONE"), false, false, false, max_w, at(400), &foot_tw, &width).w;
        let online = reply_size(&mut b, head_of("ONLINE"), false, false, false, max_w, at(3_000), &foot_tw, &width).w;
        assert_eq!(done, online, "settled at {done} (streaming {w0}), then {online}");
        assert!(done >= head_of("SPEAKING").ceil() && done >= head_of("ONLINE").ceil(), "{done}");
        // The next reply starts from its own.
        let mut next = lay(OK, span, 6.0, 300.0).4;
        let w = reply_size(&mut next, head_of("ONLINE"), false, false, false, max_w, at(4_000), &foot_tw, &width).w;
        assert!(w <= online, "{w}");
    }

    /// One frame of `render` for a reply.
    struct Frame {
        /// Laid out: its width and rows (`reply_size`).
        size: ReplySize,
        /// The box its words are drawn in this frame as it eases (`hud::PanelFx`): width, height.
        drawn: (f32, f32),
        /// Its shell this frame: the box its words are in, but while it opens (from just inside
        /// it) and as the ease's overshoot dips it under a narrowing's size (into its padding).
        shell: (f32, f32),
        /// Opening (`hud::PanelFx::opening`).
        opening: bool,
        /// The width its header is fit to, as `render`'s: its words' box, while it resizes no wider
        /// than its narrower end (`hud::PanelFrame::fit_w`).
        header: f32,
        /// Rows that box holds.
        fits: usize,
        /// The lines of its page that show in it (`Bubble::page_shows`).
        shows: Vec<bool>,
        /// READ and the pager wait for it (`keys_wait`).
        keys_wait: bool,
    }

    /// A frame as `render` lays it out: wrapped (when stale), its size, the box it is drawn in,
    /// what shows in it, and the box its words wait for (`Grow::draw`).
    fn frame(b: &mut Bubble, fx: &mut PanelFx, span: (f32, f32), room: (f32, f32), status: &str, busy: bool, now: Instant) -> Frame {
        frame_in(b, fx, span, room, status, busy, now, &width)
    }

    /// [`frame`], its lines measured by `shaped` (as GPUI lays them out) and wrapped by `breaks`
    /// (as its wrapper sums them).
    #[allow(clippy::too_many_arguments)]
    fn frame_in(b: &mut Bubble, fx: &mut PanelFx, span: (f32, f32), (top, bottom): (f32, f32), status: &str, busy: bool, now: Instant, shaped: &dyn Fn(&str) -> f32) -> Frame {
        let tb = text_box_for(span);
        if b.wrap.is_none() {
            b.wrap = Some(wrap_lines(&b.text, tb, Some(&chip_w), |p| breaks(p, tb), shaped));
        }
        b.cap = reply_cap(b, bottom, top, busy);
        let size = reply_size(b, head_of(status), false, busy, false, max_w_in(span), now, &foot_tw, shaped);
        let footer = !size.chip_last;
        let foot_zone = if footer { FOOTER_GAP + FOOTER_H + PAD_B } else { PAD_B };
        let h = PAD_T + HEADER_H + HEADER_GAP + size.rows as f32 * LINE_H + foot_zone;
        let pf = fx.open((size.w, h), b.serial, None, now, true, false);
        let drawn = pf.content;
        let fits = ((drawn.1 - (PAD_T + HEADER_H + HEADER_GAP) - foot_zone) / LINE_H + 0.02).floor().max(0.0) as usize;
        b.fit.draw(drawn.0, fits, now);
        let shows = b.page_shows(&b.page_widths(shaped), now);
        let keys_wait = keys_wait(b, &size.foot, size.chip_last, now);
        Frame { size, drawn, shell: pf.shell, opening: fx.opening(), header: drawn.0.min(pf.fit_w), fits, shows, keys_wait }
    }

    /// What a run of frames saw: no line drawn outside its box, ever, nor a chip cut that its box
    /// as laid out holds whole; the shell never dipping into its words; how long a line that had
    /// begun to show waited unseen for the box (ms, the longest); how long the footer's keys were
    /// outside the box as drawn (the longest), and whether they ever were outside it as laid out.
    #[derive(Default)]
    struct Seen {
        line_wait: u64,
        foot_wait: u64,
        hidden_since: Option<u64>,
        foot_since: Option<u64>,
        /// The page (its reply, its first line, gone long) and which of its lines have shown on it:
        /// one that showed never hides again until the page changes, the reply goes long or another
        /// takes its place (Shady, #143).
        page: Option<(u64, usize, bool)>,
        showed: Vec<bool>,
    }

    impl Seen {
        fn look(&mut self, b: &Bubble, f: &Frame, ms: u64, at: &str) {
            self.look_in(b, f, ms, at, &width, f32::INFINITY);
        }

        /// [`look`], its lines as `shaped` lays them out; one wider than the most a bubble may take
        /// where she is (`max_w`) shows once the box is that wide, cut by what it is over.
        fn look_in(&mut self, b: &Bubble, f: &Frame, ms: u64, at: &str, shaped: &dyn Fn(&str) -> f32, max_w: f32) {
            let room = f.drawn.0 - PAD_L - PAD_R;
            // Opened, its shell never under its words' box by more than the padding it dips into:
            // its right (a box against the screen's left edge narrows all on its right), its top
            // (it hangs from its tail), less its frame (Shady, #143 follow-up).
            if !f.opening {
                const FRAME: f32 = 3.0;
                let dip = (f.drawn.0 - f.shell.0, f.drawn.1 - f.shell.1);
                assert!(dip.0 <= PAD_R - FRAME && dip.1 <= PAD_T - FRAME, "{at}: the shell {:?} dips {dip:?} into its words' box {:?}", f.shell, f.drawn);
            }
            let mut waiting = false;
            let mut gap = None;
            let page = (b.serial, b.pages().0, b.long());
            if self.page != Some(page) {
                (self.page, self.showed) = (Some(page), Vec::new());
            }
            for (k, t) in b.page_lines().iter().enumerate() {
                let shown = k < f.fits && f.shows.get(k) != Some(&false);
                if !t.is_empty() {
                    if self.showed.len() <= k {
                        self.showed.resize(k + 1, false);
                    }
                    assert!(shown || !self.showed[k], "{at}: line {k} {t:?} showed, then hid (drawn {:?}, {} rows)", f.drawn, f.fits);
                    self.showed[k] |= shown;
                }
                let lw = match b.page_chips().get(k).copied().unwrap_or(false).then(|| crate::line::command(t)).flatten() {
                    Some(c) => {
                        let by_key = f.size.chip_last && k + 1 == b.page_lines().len();
                        let room_in = |w: f32| if by_key { chip_last_room(w) } else { w - PAD_L - PAD_R };
                        let face = fit_middle(c, |s| chip_w(s) <= room_in(f.drawn.0));
                        // Drawn, it is whole unless its box as laid out can't hold it whole either
                        // (too long for any box: its ends around "…", #71). A chip shown as its box
                        // grows around it was cut in the middle (Shady, #143 follow-up).
                        assert!(!shown || face == c || chip_w(c) > room_in(f.size.w) + 0.01, "{at}: chip {c:?} drawn cut, {face:?}, in {} px", room_in(f.drawn.0));
                        chip_w(&face).min(room_in(f.drawn.0))
                    }
                    None => shaped(t),
                };
                if shown {
                    let over = lw + TEXT_PAD > max_w + 0.01 && f.drawn.0 + 0.01 >= max_w;
                    assert!(lw <= room + 0.01 || over, "{at}: {t:?} ({lw} px) drawn in a {room} px box");
                    // No gap: a line shows only under lines that show (Shady, #143).
                    assert!(gap.is_none() || t.is_empty(), "{at}: line {k} shows under hidden line {gap:?}");
                } else {
                    gap = gap.or(Some(k));
                    waiting |= !t.is_empty();
                }
            }
            match (waiting, self.hidden_since) {
                (true, None) => self.hidden_since = Some(ms),
                (false, Some(s)) => {
                    self.line_wait = self.line_wait.max(ms - s);
                    self.hidden_since = None;
                }
                _ => {}
            }
            // Its keys: whole in the box as laid out, always; in the box as drawn once it eases there.
            if !f.size.chip_last {
                let need = f.size.foot.foot.need();
                assert!(need <= f.size.w + 0.01, "{at}: its footer needs {need} in a box laid out {}", f.size.w);
                // READ and the pager never drawn past the box as drawn: they wait for it (Shady, #143).
                let grown = b.long() || f.size.foot.pager;
                assert!(!grown || f.keys_wait || need <= f.drawn.0 + 0.01, "{at}: READ or the pager drawn in a {} px box (they need {need})", f.drawn.0);
                match (need > f.drawn.0 + 0.01, self.foot_since) {
                    (true, None) => self.foot_since = Some(ms),
                    (false, Some(s)) => {
                        self.foot_wait = self.foot_wait.max(ms - s);
                        self.foot_since = None;
                    }
                    _ => {}
                }
            }
        }
    }

    /// The longest a line or a key waits unseen for the box easing around it: its ease
    /// (`hud::SIZE_MS`) and a frame or two.
    const EASE_WAIT: u64 = 250;

    /// A reply streamed a word every 30 ms (as `stream_reply` takes it), typed out on her ticks
    /// (35 ms, as `tick`), laid out every frame (16 ms, as `render`) and drawn as it eases
    /// (`hud::PanelFx`): no word ever outside the box it is drawn in, and none waits for it longer
    /// than its ease; its keys whole in the box as laid out on every frame (Shady, #143: READ and
    /// the pager came 250 ms before their room); while the turn runs the box never shrinks and
    /// changes at most once per `STEP` but where it must at once; when it ends, it settles once.
    #[test]
    fn a_streaming_reply_grows_in_steps_and_never_cuts_a_word_or_a_key() {
        let last30 = samples().into_iter().map(|(_, r)| r).find(|r| r.starts_with("Line 1:")).unwrap();
        for span in [(0.0, 500.0), (40.0, 420.0)] {
            let tb = text_box_for(span);
            for raw in [ON_IT, MEDIUM, LIST, CHIP, RUN, LONG, last30.as_str()] {
                let words: Vec<&str> = raw.split(' ').collect();
                let t0 = Instant::now();
                let mut b = bubble("", Vec::new(), wrap_lines(&[], tb, Some(&chip_w), |p| breaks(p, tb), width));
                b.shown = 0;
                b.more = true;
                let mut fx = PanelFx::default();
                let mut seen = Seen::default();
                let end = words.len() as u64 * 30;
                let mut got = 0;
                let mut last: Option<(f32, usize)> = None;
                // (when, streaming, its width changed)
                let mut changed: Vec<(u64, bool, bool)> = Vec::new();
                let mut fit = (0.0, 0);
                for ms in 0..end + 4_000 {
                    let now = t0 + Duration::from_millis(ms);
                    if ms % 30 == 0 && got < words.len() {
                        got += 1;
                        let r = words[..got].join(" ");
                        let text: Vec<char> = crate::session::clean(&r).chars().collect();
                        let same = b.text.iter().zip(&text).take_while(|(a, c)| a == c).count();
                        b.shown = b.shown.min(same);
                        b.text = text;
                        b.raw = r;
                        b.wrap = None;
                        b.reveal_all_if_long();
                    }
                    if ms == end + 30 {
                        b.more = false;
                    }
                    if ms % 16 == 0 || b.wrap.is_none() {
                        let busy = b.more;
                        let f = frame(&mut b, &mut fx, span, (6.0, 300.0), "SPEAKING", busy, now);
                        let size = (f.size.w, f.size.rows);
                        fit = (f.size.fit_w, b.rows().max(1));
                        let at = format!("{span:?} {raw:.20?} at {ms} ms");
                        if let Some(l) = last
                            && l != size
                        {
                            changed.push((ms, b.more, (l.0 - size.0).abs() > 0.01));
                            if b.more {
                                assert!(size.0 >= l.0 && (size.1 >= l.1 || b.long()), "{at}: shrank mid-stream {l:?} → {size:?}");
                            }
                        }
                        last = Some(size);
                        seen.look(&b, &f, ms, &at);
                    }
                    // Her tick, after the frame that wrapped the new text (`stream_reply` notifies).
                    if ms % 35 == 0 && b.shown < b.text.len() {
                        let step = ((b.text.len() - b.shown) / 6).max(b.per_tick);
                        b.shown = b.typed_to((b.shown + step).min(b.text.len()), now);
                    }
                }
                let at = format!("{span:?} {raw:.20?}");
                assert_eq!(b.shown, b.text.len(), "{at}: typed out");
                assert_eq!(last, Some(fit), "{at}: settled to its fit");
                assert!(seen.line_wait <= EASE_WAIT && seen.hidden_since.is_none(), "{at}: a line waited {} ms", seen.line_wait);
                assert!(seen.foot_wait <= EASE_WAIT && seen.foot_since.is_none(), "{at}: its keys waited {} ms", seen.foot_wait);
                // Its width in steps, a step apart, but for the few that can't wait (a floor that
                // rose, text shown all at once); its rows as its lines come (a row at a time).
                let widths: Vec<u64> = changed.iter().filter(|c| c.1 && c.2).map(|c| c.0).collect();
                let quick = widths.windows(2).filter(|w| w[1] - w[0] < bubblefit::STEP.as_millis() as u64).count();
                assert!(quick <= 2, "{at}: {changed:?}");
                assert!(widths.len() as u64 <= 2 + end / bubblefit::STEP.as_millis() as u64, "{at}: {changed:?}");
                let lines = b.wrap.as_ref().map_or(1, |w| w.lines.len());
                assert!(changed.iter().filter(|c| c.1 && !c.2).count() <= lines + 1, "{at}: {changed:?}");
                assert!(changed.iter().filter(|c| !c.1).count() <= 1, "{at}: settles once: {changed:?}");
            }
        }
    }

    /// All of a long reply at once (`stream_reply`: `reveal_all_if_long` past `TYPE_MAX_CHARS`, on
    /// every delta), with no typing to wait for the box: it grows at once, and its lines show as
    /// the box eases around them, never past it (Shady, #143).
    #[test]
    fn a_long_reply_shown_at_once_grows_the_box_at_once_and_is_never_cut() {
        for span in [(0.0, 500.0), (40.0, 420.0), (0.0, 2.0 * MARGIN + super::PANEL_MIN_W)] {
            let tb = text_box_for(span);
            for raw in [LONG, MEDIUM] {
                let t0 = Instant::now();
                let mut b = bubble("", Vec::new(), wrap_lines(&[], tb, Some(&chip_w), |p| breaks(p, tb), width));
                b.shown = 0;
                b.more = true;
                let mut fx = PanelFx::default();
                let mut seen = Seen::default();
                let chunks: Vec<String> = {
                    let c: Vec<char> = raw.chars().collect();
                    c.chunks(90).map(|c| c.iter().collect()).collect()
                };
                let mut got = String::new();
                let mut revealed_at = None;
                for ms in 0..chunks.len() as u64 * 200 + 2_000 {
                    let now = t0 + Duration::from_millis(ms);
                    let at = format!("{span:?} {raw:.20?} at {ms} ms");
                    if ms % 200 == 0 && (ms / 200) < chunks.len() as u64 {
                        got.push_str(&chunks[(ms / 200) as usize]);
                        let text: Vec<char> = crate::session::clean(&got).chars().collect();
                        let same = b.text.iter().zip(&text).take_while(|(a, c)| a == c).count();
                        b.shown = b.shown.min(same);
                        b.text = text;
                        b.raw = got.clone();
                        b.wrap = None;
                        b.reveal_all_if_long();
                        if b.text.len() >= TYPE_MAX_CHARS && revealed_at.is_none() {
                            assert_eq!(b.shown, b.text.len(), "{at}");
                            revealed_at = Some(ms);
                        }
                    }
                    if ms == chunks.len() as u64 * 200 {
                        b.more = false;
                    }
                    if ms % 16 == 0 || b.wrap.is_none() {
                        let busy = b.more;
                        let f = frame(&mut b, &mut fx, span, (6.0, 300.0), "SPEAKING", busy, now);
                        if revealed_at == Some(ms) {
                            // Laid out around all of it on the frame it came.
                            let hold = b.hold(&b.page_widths(&width));
                            assert!(f.size.w + 0.01 >= hold.0.min(max_w_in(span)) && f.size.rows >= hold.1, "{at}: {:?} for {hold:?}", (f.size.w, f.size.rows));
                        }
                        seen.look(&b, &f, ms, &at);
                    }
                    if ms % 35 == 0 && b.shown < b.text.len() {
                        let step = ((b.text.len() - b.shown) / 6).max(b.per_tick);
                        b.shown = b.typed_to((b.shown + step).min(b.text.len()), now);
                    }
                }
                let at = format!("{span:?} {raw:.20?}");
                assert!(revealed_at.is_some() || raw.chars().count() < TYPE_MAX_CHARS, "{at}");
                assert!(seen.line_wait <= EASE_WAIT && seen.hidden_since.is_none(), "{at}: a line waited {} ms", seen.line_wait);
                assert!(seen.foot_wait <= EASE_WAIT && seen.foot_since.is_none(), "{at}: its keys waited {} ms", seen.foot_wait);
            }
        }
    }

    /// A spoken reply's caption (`voiceview`: `Bubble::caption`, all of it at once, a sentence
    /// more each time; then `caption_done`): the box grows around each at once, never cutting it.
    #[test]
    fn a_spoken_caption_grows_the_box_at_once_and_is_never_cut() {
        let sentences: Vec<&str> = LONG.split_inclusive(". ").collect();
        for span in [(0.0, 500.0), (40.0, 420.0)] {
            let tb = text_box_for(span);
            let t0 = Instant::now();
            let mut b = bubble("", Vec::new(), wrap_lines(&[], tb, Some(&chip_w), |p| breaks(p, tb), width));
            b.shown = 0;
            b.more = true;
            let mut fx = PanelFx::default();
            let mut seen = Seen::default();
            let end = sentences.len() as u64 * 700;
            let mut last: Option<(f32, usize)> = None;
            for ms in 0..end + 2_000 {
                let now = t0 + Duration::from_millis(ms);
                let at = format!("{span:?} at {ms} ms");
                if ms % 700 == 0 && ms < end {
                    let said: String = sentences[..(ms / 700) as usize + 1].concat();
                    b.caption(said.trim_end());
                    b.raw = said.trim_end().to_string();
                }
                if ms == end {
                    b.caption_done(LONG, now);
                    b.raw = LONG.to_string();
                }
                if ms % 16 == 0 || b.wrap.is_none() {
                    let f = frame(&mut b, &mut fx, span, (6.0, 300.0), "MIC LIVE · HANDS-FREE 0:05 ▯▯▯▯▯", false, now);
                    let size = (f.size.w, f.size.rows);
                    if b.more
                        && let Some(l) = last
                    {
                        assert!(size.0 >= l.0, "{at}: shrank mid-caption {l:?} → {size:?}");
                    }
                    last = Some(size);
                    seen.look(&b, &f, ms, &at);
                }
            }
            assert!(seen.line_wait <= EASE_WAIT && seen.hidden_since.is_none(), "{span:?}: a line waited {} ms", seen.line_wait);
            assert!(seen.foot_wait <= EASE_WAIT && seen.foot_since.is_none(), "{span:?}: its keys waited {} ms", seen.foot_wait);
            assert!(!b.more && b.shown == b.text.len(), "{span:?}");
        }
    }

    /// Shady (#144): mid-stream the box was 470 for a reply that fit 437. Its last word ("running")
    /// fit at the end of its line only with no space after it (GPUI counts that space), moved
    /// down as the next word came, and the box had grown around it in between, never to narrow
    /// while the turn ran. Each paragraph is wrapped as it will be once more comes: every reply's
    /// text, cut at the end of any word, wraps as all of it does, at every width.
    #[test]
    fn a_reply_cut_after_any_word_wraps_as_all_of_it_does() {
        for (name, raw) in samples().iter().map(|(n, r)| (n.as_str(), r.as_str())).chain([("fixed", FIXED)]) {
            let text: Vec<char> = crate::session::clean(raw).chars().collect();
            for span in [(0.0, 500.0), (40.0, 420.0), (0.0, 2.0 * MARGIN + 300.0), (0.0, 2.0 * MARGIN + 260.0)] {
                let tb = text_box_for(span);
                let starts = |t: &[char]| wrap_lines(t, tb, None, |p| breaks(p, tb), width).lines.iter().map(|l| l.0).collect::<Vec<_>>();
                let all = starts(&text);
                for i in (1..text.len()).filter(|&i| text[i].is_whitespace() && then_space(text[i - 1])) {
                    let want: Vec<usize> = all.iter().copied().filter(|&s| s < i).collect();
                    assert_eq!(starts(&text[..i]), want, "{name} {span:?}: cut at {i} ({:?})", text[..i].iter().collect::<String>());
                }
            }
        }
    }

    /// The space it is wrapped with is the one that will come: after a word, not after a space,
    /// nor in CJK (the next character comes straight after it: GPUI breaks between them).
    #[test]
    fn it_wraps_with_a_space_after_it_only_where_one_will_come() {
        for (text, then) in [("on it 👍", true), ("ok.", true), ("ok ", false), ("好的", false), ("了解しました。", false), ("ＯＫ", false), ("확인", true)] {
            let chars: Vec<char> = format!("{text}\nok").chars().collect();
            let mut asked = Vec::new();
            wrap_lines(&chars, 300.0, None, |p| {
                asked.push(p.to_string());
                Vec::new()
            }, width);
            assert_eq!(asked, vec![if then { format!("{text} ") } else { text.to_string() }, "ok ".to_string()], "{text:?}");
        }
    }

    /// ...and streamed, its box never wider than a step over what all of it needs, however long
    /// its last word ends a line ("fixed" fits there with no space after it, 600 ms).
    #[test]
    fn a_streams_last_word_never_widens_its_box_for_good() {
        let span = (0.0, 500.0);
        let tb = text_box_for(span);
        let max_w = max_w_in(span);
        let words: Vec<&str> = FIXED.split(' ').collect();
        let k = words.iter().position(|&w| w == "fixed").unwrap() + 1;
        // At the end of its first line, "fixed" fits only with no space after it.
        let line0 = words[..k].join(" ");
        assert!(width(&line0) <= tb && width(&line0) + width(" ") > tb, "{} in {tb}", width(&line0));
        let mut parts: Vec<String> = (1..=words.len()).map(|n| words[..n].join(" ")).collect();
        parts.splice(k..k, std::iter::repeat_n(line0.clone(), 20));
        let full = wrap_lines(&crate::session::clean(FIXED).chars().collect::<Vec<_>>(), tb, Some(&chip_w), |p| breaks(p, tb), width);
        stream_parts(&parts, span, 300, &width, &mut |_, f, ms, busy| {
            if busy {
                let fit = bubble_w(full.width, 0.0, &f.size.foot.foot, max_w).0.max(f.size.floor);
                let most = bubblefit::step_up(fit, f.size.floor, max_w);
                assert!(f.size.w <= most + 0.01, "at {ms} ms: {} wide, a step over all of it is {most}", f.size.w);
            }
        });
    }

    /// Shady (#144): a short hands-free reply taking the place of a wider one (its box narrowing to
    /// its floor, its status's at its shortest) fit its header to the ease's dip under where it
    /// went: its status cut ("HANDS-FREE…") for 200 ms. It fits to where it goes: the status whole
    /// on every frame.
    #[test]
    fn a_box_narrowing_to_its_status_keeps_it_whole() {
        const HF: &str = "MIC LIVE · HANDS-FREE 0:05 ▯▯▯▯▯";
        let head = head_of(HF);
        for span in [(0.0, 500.0), (40.0, 420.0), (0.0, 2.0 * MARGIN + 300.0)] {
            let tb = text_box_for(span);
            let laid = |raw: &str| {
                let text: Vec<char> = crate::session::clean(raw).chars().collect();
                let wrap = wrap_lines(&text, tb, Some(&chip_w), |p| breaks(p, tb), width);
                (text, wrap)
            };
            let (text, wrap) = laid(MEDIUM);
            let mut b = bubble(MEDIUM, text, wrap);
            let t0 = Instant::now();
            let mut fx = PanelFx::default();
            let (mut wide, mut last) = (0.0f32, 0.0f32);
            for ms in (0..1_400u64).step_by(8) {
                if ms == 600 {
                    // Hers in its place: "ok".
                    let (text, wrap) = laid("ok");
                    b = bubble("ok", text, wrap);
                    b.serial = 2;
                }
                let f = frame(&mut b, &mut fx, span, (6.0, 300.0), HF, false, t0 + Duration::from_millis(ms));
                if ms < 600 {
                    wide = f.size.w;
                } else {
                    assert!(f.header + 0.01 >= f.size.w, "{span:?} at {ms}: its header fit to {}, under the {} it goes to (shell {:?})", f.header, f.size.w, f.shell);
                    assert!(f.header + 0.01 >= head.min(max_w_in(span)), "{span:?} at {ms}: its header fit to {} ({head} needed)", f.header);
                }
                last = f.size.w;
            }
            assert!(wide > last + 60.0 && (last - head.ceil().min(max_w_in(span))).abs() < 0.01, "{span:?}: it narrowed from {wide} to its status's {head}, at {last}");
        }
    }

    /// Shady (#143): mid-reveal, a line waited for the box while a short one under it showed: a
    /// gap. A line that waits takes every line under it with it.
    #[test]
    fn a_line_waiting_for_the_box_hides_the_lines_under_it() {
        for span in [(0.0, 500.0), (40.0, 420.0)] {
            let raw = "ok\nPushed the fix and opened the PR. CI is running now.\nok";
            let mut b = lay(raw, span, 6.0, 300.0).4;
            b.more = true;
            let t0 = Instant::now();
            let r = reply_size(&mut b, head_of("ONLINE"), false, true, false, max_w_in(span), t0, &foot_tw, &width);
            // Drawn at its floor still, easing out to its size.
            b.fit.draw(r.floor, r.rows, t0);
            let shows = b.page_shows(&b.page_widths(&width), t0);
            assert!(shows.len() >= 3 && shows[0] && shows[1..].iter().all(|&s| !s), "{span:?}: {shows:?} of {:?}", b.page_lines());
            // Eased there: all of them.
            let then = t0 + Duration::from_millis(200);
            b.fit.draw(r.w, r.rows, then);
            assert!(b.page_shows(&b.page_widths(&width), then).iter().all(|&s| s), "{span:?}");
        }
    }

    /// `raw` streamed a word every 30 ms, its turn ending `tail` ms after its last, typed out on
    /// her ticks (35 ms), a frame every 16 ms drawn as it eases (`frame_in`, its lines as
    /// `shaped`), 2 s on, `Seen` looking at every frame (no line past the box, none hidden again
    /// once shown, none waiting long); each frame then to `each` (its ms, the turn still running).
    fn stream_in(raw: &str, span: (f32, f32), tail: u64, shaped: &dyn Fn(&str) -> f32, each: &mut dyn FnMut(&Bubble, &Frame, u64, bool)) -> Bubble {
        let words: Vec<&str> = raw.split(' ').collect();
        let parts: Vec<String> = (1..=words.len()).map(|n| words[..n].join(" ")).collect();
        stream_parts(&parts, span, tail, shaped, each)
    }

    /// [`stream_in`], its reply as it stands after each delta (`parts`, 30 ms apart).
    fn stream_parts(parts: &[String], span: (f32, f32), tail: u64, shaped: &dyn Fn(&str) -> f32, each: &mut dyn FnMut(&Bubble, &Frame, u64, bool)) -> Bubble {
        let tb = text_box_for(span);
        let raw = parts.last().map_or("", |p| p.as_str());
        let t0 = Instant::now();
        let mut b = bubble("", Vec::new(), wrap_lines(&[], tb, Some(&chip_w), |p| breaks(p, tb), shaped));
        b.shown = 0;
        b.more = true;
        let mut fx = PanelFx::default();
        let mut seen = Seen::default();
        let end = parts.len() as u64 * 30;
        let mut got = 0;
        for ms in 0..end + tail + 2_000 {
            let now = t0 + Duration::from_millis(ms);
            if ms % 30 == 0 && got < parts.len() {
                got += 1;
                let r = parts[got - 1].clone();
                let text: Vec<char> = crate::session::clean(&r).chars().collect();
                let same = b.retext(text);
                b.shown = b.shown.min(same);
                b.raw = r;
                b.wrap = None;
                b.reveal_all_if_long();
            }
            if ms == end + tail {
                b.more = false;
            }
            if ms % 16 == 0 || b.wrap.is_none() {
                let busy = b.more;
                let f = frame_in(&mut b, &mut fx, span, (6.0, 300.0), "SPEAKING", busy, now, shaped);
                seen.look_in(&b, &f, ms, &format!("{span:?} {raw:.20?} at {ms} ms"), shaped, f32::INFINITY);
                each(&b, &f, ms, busy);
            }
            if ms % 35 == 0 && b.shown < b.text.len() {
                let step = ((b.text.len() - b.shown) / 6).max(b.per_tick);
                b.shown = b.typed_to((b.shown + step).min(b.text.len()), now);
            }
        }
        assert_eq!(b.shown, b.text.len(), "{span:?} {raw:.20?}: typed out");
        assert!(seen.line_wait <= EASE_WAIT && seen.hidden_since.is_none(), "{span:?} {raw:.20?}: a line waited {} ms", seen.line_wait);
        b
    }

    /// Shady (#143, N3): MEDIUM streamed at 470 and settled to 459; its line 2 needed 458.94 (with
    /// `TEXT_PAD`'s air) and the ease's overshoot dipped the box to 458.78: line 2 and every line
    /// under it hid for four frames, at both scales. The box its words are in never dips under
    /// the size it narrows to (the shell does, into its padding), and a line shows by the room
    /// it is drawn in (`line_room`), not the air over it.
    #[test]
    fn a_box_narrowing_as_it_settles_never_hides_a_line_that_showed() {
        const L2: &str = "CI is running now, I'll ping you when green.";
        let raw = format!("Pushed the fix and opened the PR.\n{L2}\nMore when it lands.");
        let span = (0.0, 500.0);
        assert!(width(L2) <= text_box_for(span), "one line");
        // As shaped, line 2 is 421.94 px: it needs 458.94, the box settles to 459.
        let k = 421.94 / width(L2);
        let shaped = move |t: &str| width(t) * k;
        // Its turn ends a second after its last word, drawn at the most by then, typed out.
        let (mut streamed, mut low, mut shell, mut settled) = (0.0f32, f32::MAX, f32::MAX, None);
        stream_in(&raw, span, 1_000, &shaped, &mut |b, f, _, busy| {
            if busy {
                streamed = f.drawn.0;
                assert!(b.shown < b.text.len() || f.shows.iter().all(|&s| s), "typed out, all of it shown");
            } else {
                settled = Some(f.size.w);
                low = low.min(f.drawn.0);
                shell = shell.min(f.shell.0);
            }
        });
        assert_eq!((streamed, settled), (470.0, Some(459.0)), "drawn at the most as it ends, settled to its fit");
        assert!(shell < 458.94 && low == 459.0, "the shell's overshoot dipped under line 2's need ({shell}), its words' box not ({low})");
    }

    /// Shady (#143 follow-up): a link streams raw until its `)` comes (`session::clean` then shows
    /// its words only), so the box grows around the raw link and settles a long way narrower when
    /// the turn ends. The ease dips 2 % under a narrowing's size; past ~98 px that is more than
    /// the 2 px of air a line has, and its widest line was cut for ~60 ms. Streamed in 4-char
    /// tokens: its words' box holds its size through the dip (the shell dips into its padding),
    /// and no line is ever past it (`Seen`).
    #[test]
    fn a_link_streamed_token_by_token_settles_narrower_and_is_never_cut() {
        const LINK: &str = "CI is green: [the PR](https://github.com/HaseebKhalid1507/capri-syn/pull/143)";
        let chars: Vec<char> = LINK.chars().collect();
        let parts: Vec<String> = (1..=chars.len().div_ceil(4)).map(|n| chars[..(4 * n).min(chars.len())].iter().collect()).collect();
        for span in [(0.0, 500.0), (40.0, 420.0), (0.0, 2.0 * MARGIN + 340.0)] {
            let (mut widest, mut settled, mut shell, mut room) = (0.0f32, None, f32::MAX, 0.0f32);
            let b = stream_parts(&parts, span, 300, &width, &mut |b, f, _, busy| {
                if busy {
                    widest = widest.max(f.size.w);
                } else {
                    settled = Some(f.size.w);
                    shell = shell.min(f.shell.0);
                    room = b.wrap.as_ref().map_or(0.0, |w| w.width) + PAD_L + PAD_R;
                    assert!(f.drawn.0 >= f.size.w, "{span:?}: its words' box {:?} under its size {}", f.drawn, f.size.w);
                }
            });
            assert_eq!(b.text.iter().collect::<String>(), "CI is green: the PR", "{span:?}");
            let settled = settled.unwrap();
            assert!(widest - settled > 98.0, "{span:?}: it narrowed {widest} → {settled}");
            assert!(shell < room, "{span:?}: the shell dipped under the room its line is drawn in ({shell} < {room}), into its padding");
        }
    }

    /// Shady (#143 follow-up): a chip that comes whole (her own words, a long reply all at once)
    /// showed cut in the middle for ~100 ms as the box grew around it. It waits as a line does
    /// until it first shows, whole, then never hides; the collapse key's room is kept for it all
    /// along (`Seen`: a chip its box as laid out holds is never drawn cut). The caption case is
    /// SYNTHETIC: a real caption is what she says, its backticks gone (`voice`), so it never holds
    /// a chip; it stands in for text that comes whole into a box that has to grow for it.
    #[test]
    fn a_chip_that_comes_whole_waits_for_the_box_and_shows_whole() {
        const FIRST: &str = "Here's the fix.";
        const THEN: &str = "Here's the fix.\nLog in first:\n`synaps login --device-code`";
        // Hers takes the place of a reply as many rows high, narrower: the box only widens.
        const BEFORE: &str = "ok.\nok.\nok.";
        for span in [(0.0, 500.0), (40.0, 420.0), (0.0, 2.0 * MARGIN + 300.0)] {
            let tb = text_box_for(span);
            let laid = |raw: &str| {
                let text: Vec<char> = crate::session::clean(raw).chars().collect();
                let wrap = wrap_lines(&text, tb, Some(&chip_w), |p| breaks(p, tb), width);
                (text, wrap)
            };
            // A caption: the first sentence, then the chip with the next, all at once; then done.
            // Her own words: a short reply in the bubble, then hers in its place, typed out or (long)
            // all at once, the box widening from the reply's.
            for case in ["caption (synthetic)", "say typed", "say at once"] {
                let at = format!("{span:?} {case}");
                let t0 = Instant::now();
                let caption = case.starts_with("caption");
                let mut b = bubble("", Vec::new(), wrap_lines(&[], tb, Some(&chip_w), |p| breaks(p, tb), width));
                b.shown = 0;
                b.more = caption;
                let mut fx = PanelFx::default();
                let mut seen = Seen::default();
                let mut chip_showed = None;
                for ms in 0..3_000u64 {
                    let now = t0 + Duration::from_millis(ms);
                    match (caption, ms) {
                        (true, 0) => {
                            b.caption(&laid(FIRST).0.iter().collect::<String>());
                            b.raw = FIRST.to_string();
                        }
                        (_, 0) => {
                            b.text = laid(BEFORE).0;
                            b.shown = b.text.len();
                            b.wrap = None;
                            b.raw = BEFORE.to_string();
                        }
                        (true, 700) => {
                            b.caption(&laid(THEN).0.iter().collect::<String>());
                            b.raw = THEN.to_string();
                        }
                        (true, 1_400) => {
                            b.caption_done(&laid(THEN).0.iter().collect::<String>(), now);
                        }
                        (_, 700) => {
                            // Hers in its place: a new bubble's words in the box as it is.
                            let (text, wrap) = laid(THEN);
                            b = bubble(THEN, text, wrap);
                            b.serial = 2;
                            if case == "say typed" {
                                b.shown = 0;
                            }
                        }
                        _ => {}
                    }
                    if ms % 16 == 0 || b.wrap.is_none() {
                        let f = frame(&mut b, &mut fx, span, (6.0, 300.0), "ONLINE", false, now);
                        seen.look(&b, &f, ms, &format!("{at} at {ms} ms"));
                        if let Some(k) = b.page_chips().iter().rposition(|&c| c) {
                            let shown = k < f.fits && f.shows.get(k) != Some(&false) && b.page_lines()[k].len() > 1;
                            if shown && chip_showed.is_none() {
                                chip_showed = Some(ms);
                            }
                        }
                    }
                    if ms % 35 == 0 && b.shown < b.text.len() {
                        b.shown = b.typed_to((b.shown + b.per_tick).min(b.text.len()), now);
                    }
                }
                assert!(b.shown == b.text.len() && chip_showed.is_some(), "{at}: its chip never showed");
                assert!(seen.line_wait <= EASE_WAIT && seen.hidden_since.is_none(), "{at}: a line waited {} ms", seen.line_wait);
            }
        }
    }

    /// A chip that has shown never hides: its box kept short past `WAIT` (a fast stream), it shows
    /// (cut to the box as drawn); what the box grows to grows and the wait starts afresh, for the
    /// lines that haven't shown, not for it. Away (the stub) and back, it waits as they do.
    #[test]
    fn a_chip_that_showed_never_hides_until_it_is_away() {
        let span = (0.0, 500.0);
        let max_w = max_w_in(span);
        let mut b = lay("Run:\n`synaps login --device-code`", span, 6.0, 300.0).4;
        b.more = true;
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let r = reply_size(&mut b, head_of("ONLINE"), false, true, false, max_w, t0, &foot_tw, &width);
        let shows = |b: &mut Bubble, now: Instant| b.page_shows(&b.page_widths(&width), now);
        // Drawn at its floor, short of the chip: it waits, for `WAIT`.
        b.fit.draw(r.floor, r.rows, t0);
        assert_eq!(shows(&mut b, ms(4)), vec![true, false]);
        let late = 16 + bubblefit::WAIT.as_millis() as u64;
        b.fit.draw(r.floor, r.rows, ms(late));
        assert_eq!(shows(&mut b, ms(late)), vec![true, true], "waited long enough");
        // What it grows to grows: its wait afresh, but the chip has shown.
        let more = bubblefit::Ask { fit: (max_w, r.rows + 1), floor: r.floor, hold: (0.0, 0), long: false, more: true, fixed: false, max_w };
        b.fit.next(more, ms(late + 10));
        b.fit.draw(r.floor, r.rows, ms(late + 16));
        assert!(b.fit.waits(r.floor + 20.0, 0, ms(late + 20)), "a wait afresh");
        assert_eq!(shows(&mut b, ms(late + 20)), vec![true, true], "the chip that showed stays");
        // The reader opened (the stub) and closed: it waits again, as a line does.
        reply_size(&mut b, head_of("ONLINE"), true, true, false, max_w, ms(late + 40), &foot_tw, &width);
        reply_size(&mut b, head_of("ONLINE"), false, true, false, max_w, ms(late + 2_000), &foot_tw, &width);
        b.fit.draw(r.floor, r.rows, ms(late + 2_016));
        assert_eq!(shows(&mut b, ms(late + 2_020)), vec![true, false], "back from the stub");
    }

    /// Shady (#144): `chips_seen` kept the offsets of chips a rewrite had replaced. Its text
    /// rewritten (a stream's reply, a caption, the caption done): the chips that showed are kept
    /// only where it is unchanged; more of the same text keeps them all.
    #[test]
    fn a_rewrite_forgets_the_chips_that_showed_where_it_changed() {
        let span = (0.0, 500.0);
        let chars = |s: &str| s.chars().collect::<Vec<char>>();
        const RAW: &str = "Run:\n`synaps login`\nthen:\n`synaps status`";
        let mut b = lay(RAW, span, 6.0, 300.0).4;
        let starts: Vec<usize> = b.wrap.as_ref().unwrap().lines.iter().zip(&b.wrap.as_ref().unwrap().chips).filter(|&(_, &c)| c).map(|(l, _)| l.0).collect();
        assert_eq!(starts.len(), 2);
        let text: String = b.text.iter().collect();
        // More of it: both kept.
        b.chips_seen = starts.clone();
        assert_eq!(b.retext(chars(&format!("{text}\nok"))), text.chars().count());
        assert_eq!(b.chips_seen, starts);
        // Changed between them: the first kept, the second gone.
        let cut = starts[1] - 2;
        let mut other = chars(&text);
        other[cut] = 'X';
        assert_eq!(b.retext(other), cut);
        assert_eq!(b.chips_seen, starts[..1].to_vec());
        // A caption, then the caption done with other words: none.
        b.retext(chars(&text));
        b.chips_seen = starts.clone();
        b.caption(&text);
        assert_eq!(b.chips_seen, starts, "the caption so far, the same");
        b.caption("Something else entirely.");
        assert!(b.chips_seen.is_empty());
        b.caption(&text);
        b.chips_seen = starts.clone();
        b.caption_done("", Instant::now());
        assert_eq!(b.chips_seen, starts, "done, as said");
        b.caption_done("Run: that.", Instant::now());
        assert!(b.chips_seen.is_empty());
    }

    /// Shady (#143, N3): `synaps login` streamed in a 245 px box; its turn ended, the collapse key
    /// joined its row, it needed 269.35, and the chip hid for 80 ms while the box grew. Ending on
    /// a chip, the key's room is kept for it while it streams: the box never grows at its end, and
    /// a chip never waits (`chip_text` cuts it to the box as drawn).
    #[test]
    fn a_reply_ending_on_a_chip_keeps_the_collapse_keys_room_while_it_streams() {
        for span in [(0.0, 500.0), (40.0, 420.0), (0.0, 2.0 * MARGIN + 260.0)] {
            for raw in [CHIP, RUN] {
                // Its turn ends a second after its last word, its chip shown by then. The box once
                // its chip showed: it never grows after.
                let (mut since, mut busy_then): (Option<f32>, bool) = (None, false);
                let b = stream_in(raw, span, 1_000, &width, &mut |b, f, ms, busy| {
                    if let Some(w) = since {
                        assert!(f.size.w <= w + 0.01, "{span:?} {raw:.12?} at {ms} ms: it grew past its chip, {w} → {} (streaming: {busy})", f.size.w);
                    }
                    // Its chip shows whenever its row does.
                    if let Some(k) = b.page_chips().iter().rposition(|&c| c) {
                        let shown = k < f.fits && f.shows.get(k) != Some(&false);
                        assert!(shown || k >= f.fits, "{span:?} {raw:.12?} at {ms} ms: the chip hid");
                        if shown && since.is_none() {
                            (since, busy_then) = (Some(f.size.w), busy);
                        }
                    }
                    since = since.map(|w| w.min(f.size.w));
                });
                assert!(b.ends_on_chip() && since.is_some() && busy_then, "{span:?} {raw:.12?}: its chip shown while the turn ran");
            }
        }
    }

    /// Shady (#143, G3): the reader's stub was its exact floor, CLOSE READER · N LINES in
    /// proportional digits: it resized as N changed, and never settled to be shot. Its count is
    /// measured in its widest digit (it resizes only when it gains one) and it never narrows while
    /// the reader is open.
    #[test]
    fn the_stub_doesnt_resize_as_its_count_changes() {
        // Exo 2's digits: '1' narrow, '4' wide.
        let tw = |t: &str, k: FootType| -> f32 {
            let (size, _, track) = k.face();
            t.chars().map(|c| track + size * if c == '1' { 0.45 } else if c == '4' { 0.8 } else { 0.72 }).sum()
        };
        let span = (0.0, 500.0);
        let max_w = max_w_in(span);
        let stub_w = |b: &mut Bubble| reply_size(b, head_of("ONLINE"), true, true, false, max_w, Instant::now(), &tw, &width).w;
        let reply = |n: usize| (1..=n).map(|i| format!("Line {i}: the thing that happened.")).collect::<Vec<_>>().join("\n");
        let mut b = lay(&reply(10), span, 6.0, 300.0).4;
        assert!(b.long() && b.read_lines() == 10);
        let at10 = stub_w(&mut b);
        for n in 11..=19 {
            let mut fresh = lay(&reply(n), span, 6.0, 300.0).4;
            assert_eq!(stub_w(&mut fresh), at10, "{n} lines: the count's width, its widest digits");
        }
        let at99 = stub_w(&mut lay(&reply(99), span, 6.0, 300.0).4);
        let at100 = stub_w(&mut lay(&reply(100), span, 6.0, 300.0).4);
        assert!(at100 > at99 && at99 == at10, "a digit more: wider ({at10}, {at99}, {at100})");
        // Open: never narrower (a wider status, then a shorter one under it); closed and open
        // again: afresh.
        let wide = reply_size(&mut b, at10 + 30.0, true, true, false, max_w, Instant::now(), &tw, &width).w;
        assert_eq!(wide, at10 + 30.0);
        assert_eq!(stub_w(&mut b), wide, "open: it keeps its width");
        reply_size(&mut b, head_of("ONLINE"), false, true, false, max_w, Instant::now(), &tw, &width);
        assert_eq!(stub_w(&mut b), at10, "open again: its own floor");
    }

    /// Shady (#143): GPUI's shaped width over its wrapper's sum (kerning; an emoji with VS16,
    /// ⚠️ ✅️ ❤️) puts a line past the most the box may take: the box never grows to it. It never
    /// stops the typing nor stays hidden: typed out or streamed, it shows within `WAIT` (once the
    /// box is as wide as it gets, cut by what it is over), and the typing goes on.
    #[test]
    fn a_line_wider_than_the_most_as_shaped_still_shows_and_the_typing_goes_on() {
        const VS16: &str = "Done ✅️ tests ✅️ shots ✅️ the PR ✅️ the notes ✅️ the rebase ✅️ the installer ✅️ the voice bundle ✅️ and the nap ❤️ ⚠️ ❤️ ✅️";
        let wait = bubblefit::WAIT.as_millis() as u64;
        for span in [(0.0, 500.0), (40.0, 420.0)] {
            let tb = text_box_for(span);
            let max_w = max_w_in(span);
            let laid = |raw: &str, shaped: &dyn Fn(&str) -> f32| {
                let text: Vec<char> = crate::session::clean(raw).chars().collect();
                wrap_lines(&text, tb, Some(&chip_w), |p| breaks(p, tb), shaped)
            };
            // Kerning: every line wider as shaped, its widest max_w + 5 with its padding.
            let d = (tb + 5.0) / laid(MEDIUM, &width).width - 1.0;
            let kerned = move |t: &str| width(t) * (1.0 + d);
            let emoji = |t: &str| width(t) + 6.0 * t.matches('\u{FE0F}').count() as f32;
            let cases: [(&str, Measure); 2] = [(MEDIUM, &kerned), (VS16, &emoji)];
            for (raw, shaped) in cases {
                let over = laid(raw, shaped).widths.iter().filter(|&&w| w + TEXT_PAD > max_w + 0.01).count();
                assert!(over > 0, "{span:?} {raw:.20?}: no line past the most");
                for streamed in [false, true] {
                    let at = format!("{span:?} {raw:.20?} streamed {streamed}");
                    let words: Vec<&str> = raw.split(' ').collect();
                    let t0 = Instant::now();
                    let mut b = bubble("", Vec::new(), wrap_lines(&[], tb, Some(&chip_w), |p| breaks(p, tb), shaped));
                    b.shown = 0;
                    b.more = streamed;
                    if !streamed {
                        b.text = crate::session::clean(raw).chars().collect();
                        b.raw = raw.to_string();
                        b.wrap = None;
                    }
                    let mut fx = PanelFx::default();
                    let mut seen = Seen::default();
                    let end = if streamed { words.len() as u64 * 30 } else { 0 };
                    let (mut got, mut since, mut stall) = (0, 0u64, 0u64);
                    for ms in 0..end + 3_000 {
                        let now = t0 + Duration::from_millis(ms);
                        if streamed && ms % 30 == 0 && got < words.len() {
                            got += 1;
                            let r = words[..got].join(" ");
                            let text: Vec<char> = crate::session::clean(&r).chars().collect();
                            let same = b.text.iter().zip(&text).take_while(|(a, c)| a == c).count();
                            b.shown = b.shown.min(same);
                            b.text = text;
                            b.raw = r;
                            b.wrap = None;
                        }
                        if streamed && ms == end + 30 {
                            b.more = false;
                        }
                        if ms % 16 == 0 || b.wrap.is_none() {
                            let busy = b.more;
                            let f = frame_in(&mut b, &mut fx, span, (6.0, 300.0), "SPEAKING", busy, now, shaped);
                            seen.look_in(&b, &f, ms, &format!("{at} at {ms} ms"), shaped, max_w);
                        }
                        if ms % 35 == 0 {
                            if b.shown < b.text.len() {
                                let step = ((b.text.len() - b.shown) / 6).max(b.per_tick);
                                let was = b.shown;
                                b.shown = b.typed_to((b.shown + step).min(b.text.len()), now);
                                if b.shown > was {
                                    since = ms;
                                }
                                stall = stall.max(ms - since);
                            } else {
                                since = ms;
                            }
                        }
                    }
                    assert_eq!(b.shown, b.text.len(), "{at}: typed out");
                    assert!(stall <= wait, "{at}: the typing stood {stall} ms");
                    assert!(seen.line_wait <= wait && seen.hidden_since.is_none(), "{at}: a line waited {} ms", seen.line_wait);
                }
            }
        }
    }

    #[test]
    fn its_last_line_says_it_goes_on_and_keeps_a_short_word() {
        assert_eq!(super::goes_on("guess."), "guess…");
        assert_eq!(super::goes_on("---"), "…");
        assert_eq!(super::goes_on("  src/view.rs"), "  src/view…");
        assert_eq!(super::goes_on("bella and opened four Windows PRs. It"), "bella and opened four Windows PRs…");
        assert_eq!(super::goes_on("though none of it is live yet. Bella's still on the"), "though none of it is live yet. Bella's still on…");
        assert_eq!(super::goes_on("https://github.com/HaseebKhalid1507/capri-"), "https://github.com/HaseebKhalid1507/cap…");
    }

    #[test]
    fn the_room_over_her_head_caps_the_rows() {
        assert_eq!(rows_room(300.0, 6.0, true), LINES_PER_PAGE);
        assert_eq!(rows_room(300.0, 200.0, true), 1);
        // Not even one: it comes down over her with its opening lines.
        assert_eq!(rows_room(300.0, 250.0, true), OPENING_LINES);
        // Ten lines with room for four: its opening lines, "…", READ.
        let ten: String = (1..=10).map(|i| format!("Line {i}.")).collect::<Vec<_>>().join("\n");
        let (lines, _, _, rows, b) = lay(&ten, (0.0, 500.0), 120.0, 300.0);
        assert!(b.long() && rows == OPENING_LINES && lines.last().unwrap().ends_with('…'), "{lines:?}");
    }

    #[test]
    fn a_command_too_long_for_its_chip_keeps_its_ends_and_is_copied_whole() {
        let cmd = "SYNAPS_DESKTOP_BIN=$HOME/.local/bin/synaps-desktop-hybrid.motion synaps-desktop --verbose";
        let shown = fit_middle(cmd, |s| chip_w(s) <= 420.0);
        assert!(chip_w(&shown) <= 420.0 && shown.contains('…'), "{shown}");
        assert!(shown.starts_with("SYNAPS_DESKTOP_BIN") && shown.ends_with("--verbose"), "{shown}");
        assert_eq!(fit_middle("synaps login", |s| chip_w(s) <= 300.0), "synaps login");
        // A command paragraph is one line (its chip), never split into a chip and loose text.
        let raw = format!("Run this:\n`{cmd}`");
        let (lines, ..) = lay(&raw, (0.0, 432.0), 6.0, 300.0);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(crate::line::command(&lines[1]), Some(cmd));
    }

    #[test]
    fn a_chip_on_the_last_row_shown_is_copied_whole() {
        // Shady (#71): the last row of a cut page got its "…" even as a chip, and `command`
        // took "…synaps-desktop…" without --verbose, so that is what copy copied.
        let cmd = "SYNAPS_DESKTOP_BIN=$HOME/.local/bin/synaps-desktop synaps-desktop --verbose";
        let two = "cargo run --release -- --pack capri";
        let raw = format!("One.\nTwo.\n`{cmd}`\nFour.\nFive.\n`{two}`\nSeven.\nEight.\nNine.\nTen.");
        // Long: its opening lines, the chip the last of them.
        let (lines, _, _, rows, mut b) = lay(&raw, (0.0, 500.0), 6.0, 300.0);
        assert!(b.long() && rows == OPENING_LINES, "{lines:?}");
        assert_eq!(crate::line::command(lines.last().unwrap()), Some(cmd), "{lines:?}");
        // Paged on: the chip the last row of the page.
        b.page = Some(3);
        let lines = b.page_lines_marked();
        assert_eq!(lines.len(), OPENING_LINES);
        assert_eq!(crate::line::command(lines.last().unwrap()), Some(two), "{lines:?}");
        // A text line there still says it goes on.
        b.page = Some(1);
        assert!(b.page_lines_marked().last().unwrap().ends_with('…'));
    }

    #[test]
    fn a_long_code_span_that_wraps_is_no_chip() {
        // Shady (#71): a paragraph opening with a long code span wrapped into a first line that
        // read as one command ("`SYNAPS_DESKTOP_BIN=…" with no backtick after): a chip that
        // copied a fragment. Chips are the wrap's: a paragraph that is one command, only.
        let raw = "`SYNAPS_DESKTOP_BIN=$HOME/.local/bin/synaps-desktop-hybrid.motion synaps-desktop --verbose` starts it with its log on, then `synaps login` signs it in.";
        let (lines, ..) = lay(raw, (0.0, 432.0), 6.0, 300.0);
        assert!(lines.len() >= 2 && crate::line::command(&lines[0]).is_some(), "the case: its first line reads as a command: {lines:?}");
        let (_, _, _, _, b) = lay(raw, (0.0, 432.0), 6.0, 300.0);
        assert!(b.page_chips().iter().all(|c| !c), "{lines:?}");
        assert!(!b.ends_on_chip());
        // Cut there, that line takes its "…" like any text.
        let ten = format!("{raw}\n2\n3\n4\n5\n6\n7\n8\n9\n10");
        let (_, _, _, rows, b) = lay(&ten, (0.0, 432.0), 6.0, 300.0);
        assert!(b.long() && rows == OPENING_LINES);
        assert!(b.page_chips().iter().all(|c| !c));
        // A paragraph that is one command is still a chip.
        let (lines, _, _, _, b) = lay("Then:\n`synaps login`", (0.0, 432.0), 6.0, 300.0);
        assert_eq!(b.page_chips(), vec![false, true], "{lines:?}");
        assert!(b.ends_on_chip());
    }

    #[test]
    fn a_chip_copies_only_once_whole() {
        // Shady (#74): a chip copied what had come so far: `rm -rf ~/build` before `/tmp` streamed
        // in. It copies once the turn is over and it is typed out to its end.
        let raw = "Clean it out:\n`rm -rf ~/build/tmp`";
        let (_, _, _, _, mut b) = lay(raw, (0.0, 500.0), 6.0, 300.0);
        assert_eq!(b.page_chips(), vec![false, true]);
        assert_eq!(b.page_chips_whole(), vec![false, true], "whole, the turn over: it copies");
        // Streaming: the part that has come is a chip, and copies nothing.
        let (lines, _, _, _, mut part) = lay("Clean it out:\n`rm -rf ~/build", (0.0, 500.0), 6.0, 300.0);
        part.more = true;
        assert_eq!(crate::line::command(&lines[1]), Some("rm -rf ~/build"), "the case: {lines:?}");
        assert_eq!(part.page_chips(), vec![false, true]);
        assert_eq!(part.page_chips_whole(), vec![false, false], "more may come: no copy");
        // All of it in, the turn still running: no copy yet either.
        b.more = true;
        assert_eq!(b.page_chips_whole(), vec![false, false]);
        // The turn over, still typing it out: no copy until its last letter shows.
        b.more = false;
        let end = b.text.len();
        b.shown = end - 4;
        assert_eq!(b.page_chips(), vec![false, true], "{:?}", b.page_lines());
        assert_eq!(b.page_chips_whole(), vec![false, false]);
        b.shown = end;
        assert_eq!(b.page_chips_whole(), vec![false, true]);
        // A chip whole before the text goes on copies while the rest types out.
        let (_, _, _, _, mut c) = lay("Run:\n`synaps login`\nthen pick Claude.", (0.0, 500.0), 6.0, 300.0);
        c.shown = c.text.len() - 5;
        assert_eq!(c.page_chips_whole(), vec![false, true, false]);
    }

    #[test]
    fn put_away_mid_stream_its_end_is_unseen_put_away_whole_it_is_read() {
        // Shady (#71): the chevron marked a reply heard while it still streamed, so its final
        // answer landed behind the chip with no strip.
        let (_, _, _, _, mut b) = lay("First half of the answer,", (0.0, 500.0), 6.0, 300.0);
        b.more = true;
        assert_eq!(b.put_away(), None, "streaming: not read yet");
        assert!(b.collapsed);
        // The turn ends behind the chip: its end leaves the strip.
        let was_more = std::mem::replace(&mut b.more, false);
        assert!(ended_unseen(was_more, &b));
        // Typed out only in part: not read either.
        let (_, _, _, _, mut b) = lay("Still typing this one.", (0.0, 500.0), 6.0, 300.0);
        b.shown = 5;
        assert_eq!(b.put_away(), None);
        // Whole and finished: read, and nothing ends unseen later.
        let (_, _, _, _, mut b) = lay("All of it.", (0.0, 500.0), 6.0, 300.0);
        assert_eq!(b.put_away(), Some(1));
        assert!(!ended_unseen(false, &b));
        // Open when it ended (he saw it end): no strip from here (its hold does that).
        let (_, _, _, _, b) = lay("Seen.", (0.0, 500.0), 6.0, 300.0);
        assert!(!ended_unseen(true, &b));
    }

    #[test]
    fn a_reply_ending_on_its_chip_gets_the_footers_row() {
        // Room for three rows with the footer, four without: four lines ending on a chip have
        // no footer (the collapse key is on the chip's row), so all four show, nothing cut.
        let chrome = PAD_T + HEADER_H + HEADER_GAP + PAD_B;
        let bottom = 300.0;
        let top = bottom - chrome - 4.0 * LINE_H - 1.0;
        assert_eq!(rows_room(bottom, top, true), 3);
        assert_eq!(rows_room(bottom, top, false), 4);
        let raw = "One.\nTwo.\nThree:\n`synaps login`";
        let (lines, _, (_, y, _, h), rows, b) = lay(raw, (0.0, 500.0), top, bottom);
        assert!(!b.long() && rows == 4 && lines.len() == 4, "{lines:?}");
        assert!(y >= top - 0.01 && y + h <= bottom + 0.01, "{y} {h}");
        // Busy (the abort key in the footer), or text after the chip: the footer's room counts.
        assert_eq!(reply_cap(&b, bottom, top, true), 3);
        let (_, _, _, rows, b) = lay("One.\nTwo.\nThree.\nFour.", (0.0, 500.0), top, bottom);
        assert!(b.long() && rows == OPENING_LINES, "{rows}");
    }

    #[test]
    fn a_float_bob_does_not_take_a_row_and_give_it_back() {
        // Perched high, the room right at a row's edge: her window bobs (float_bob, 2.5 px
        // a side). Counted where her window is each frame, the rows flickered; counted where it
        // rests, they hold, and the bubble placed where it is stays under the bar.
        let sf = 1.167f32;
        let (area_y, bottom) = (28, 300.0f32);
        let caps = |win_y: i32| rows_room(bottom, top_under(Some(area_y), win_y, sf), true);
        // A resting spot with four rows, three a few px higher.
        let rest = (-400..0).find(|&y| caps(y) == 4 && caps(y - 3) == 3).expect("a spot on the edge");
        let mut seen_now = std::collections::BTreeSet::new();
        let mut seen_rest = std::collections::BTreeSet::new();
        for k in 0..80 {
            let t = k as f32 * 0.04;
            let bob = -(2.5 * sf * (t * std::f32::consts::TAU / 3.2).sin()).round() as i32;
            let win_y = rest + bob;
            seen_now.insert(caps(win_y));
            seen_rest.insert(caps(rest));
            // Placed: its top under the bar on screen with her window where it is.
            let top = top_under(Some(area_y), win_y, sf);
            assert!(win_y as f32 + top * sf >= area_y as f32 - 0.01);
        }
        assert!(seen_now.len() > 1, "the case: counted on the bobbing window, the rows change");
        assert_eq!(seen_rest.len(), 1);
    }
}

#[cfg(test)]
mod prompt_button_tests {
    use super::{Go, PROMPT_ARM, PromptUi};
    use crate::session::PromptView;
    use std::time::{Duration, Instant};

    fn read_prompt() -> PromptView {
        PromptView { id: 7, title: "Confirm tool call".into(), text: "read: README.md (lines 1-40)".into(), secret: false }
    }

    #[test]
    fn cut_once_it_stays_review_and_a_changed_button_rearms() {
        // Shady (#71): `prompt_cut` was per frame. She moved, the prompt fit again, and REVIEW
        // turned back into a one-click ALLOW under his cursor, armed since the prompt showed.
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut u = PromptUi::new(read_prompt(), t0, false);
        assert_eq!(u.go(false, ms(0)), Go::Allow);
        assert!(!u.armed(ms(100)) && u.armed(ms(400)));
        // Cut at 1 s (she moved up): REVIEW, and its buttons take no click for PROMPT_ARM.
        assert_eq!(u.go(true, ms(1000)), Go::Review);
        assert!(!u.armed(ms(1000)) && !u.armed(ms(1000) + PROMPT_ARM - Duration::from_millis(1)));
        assert!(u.armed(ms(1000) + PROMPT_ARM));
        // It fits again a frame later: still REVIEW (until answered), still not armed.
        assert_eq!(u.go(false, ms(1016)), Go::Review);
        assert!(!u.armed(ms(1100)));
        for k in 0..100 {
            assert_eq!(u.go(k % 2 == 0, ms(1500 + 16 * k)), Go::Review);
        }
        assert!(u.armed(ms(3200)), "no change since: armed");
        // Risky or secret: as ever.
        let mut r = PromptUi::new(PromptView { text: "bash wants to run: rm -rf ./build".into(), ..read_prompt() }, t0, false);
        assert_eq!(r.go(false, ms(0)), Go::Review);
        let mut s = PromptUi::new(PromptView { secret: true, ..read_prompt() }, t0, false);
        assert_eq!(s.go(true, ms(0)), Go::Answer);
        // Shown again from behind the chip: armed again from then.
        u.reshow(ms(5000));
        assert!(!u.armed(ms(5100)) && u.go(false, ms(5100)) == Go::Review);
    }

    #[test]
    fn a_prompt_back_from_a_carry_takes_no_click_at_once() {
        // Shady (#74): the landing showed the prompt again with its old arm time, so ALLOW, armed
        // since long before he picked her up, took a stray click right after the drop.
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut u = PromptUi::new(read_prompt(), t0, false);
        assert_eq!(u.go(false, ms(0)), Go::Allow);
        assert!(u.allows(ms(1000)), "the case: armed before she is picked up");
        // Carried at 2 s (rag_begin): put down.
        assert!(u.carry(), "it showed: it comes back");
        assert!(u.dismissed);
        // Dropped at 5 s (rag_restore_with): shown again, ALLOW clicked at once and within
        // PROMPT_ARM: nothing answers.
        let drop = ms(5000);
        u.land(true, drop);
        assert!(!u.dismissed);
        assert_eq!(u.go(false, drop), Go::Allow);
        assert!(!u.allows(drop), "a click on ALLOW at the drop approves nothing");
        assert!(!u.allows(drop + PROMPT_ARM - Duration::from_millis(1)));
        assert!(u.allows(drop + PROMPT_ARM), "armed again PROMPT_ARM after the drop");
        // Behind the chip when he picked her up: it stays there.
        let mut v = PromptUi::new(read_prompt(), t0, false);
        v.dismissed = true;
        let showed = v.carry();
        assert!(!showed);
        v.land(showed, drop);
        assert!(v.dismissed);
    }

    #[test]
    fn new_words_for_the_same_prompt_rearm_it() {
        // Shady (#74): a prompt that kept its id with new text kept its old arm time: a click
        // meant for the old words answered the new ones.
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut u = PromptUi::new(read_prompt(), t0, false);
        assert_eq!(u.go(false, ms(0)), Go::Allow);
        assert!(u.allows(ms(2000)));
        // The same news again: nothing changes.
        u.update(&read_prompt(), ms(2000));
        assert!(u.allows(ms(2000)));
        // New words, same id, still ALLOW: not armed for PROMPT_ARM.
        let new = PromptView { text: "read: Cargo.toml (lines 1-80)".into(), ..read_prompt() };
        u.update(&new, ms(3000));
        assert_eq!(u.view, new);
        assert_eq!(u.go(false, ms(3000)), Go::Allow, "the same button: only the words changed");
        assert!(!u.allows(ms(3000)) && !u.allows(ms(3000) + PROMPT_ARM - Duration::from_millis(1)));
        assert!(u.allows(ms(3000) + PROMPT_ARM));
        // A new title re-arms too.
        let titled = PromptView { title: "Confirm tool call (again)".into(), ..new };
        u.update(&titled, ms(4000));
        assert!(!u.allows(ms(4000)) && u.allows(ms(4000) + PROMPT_ARM));
    }
}

#[cfg(test)]
mod restless_still_tests {
    use super::{StillSeen, still_of};
    use crate::life::{Quiet, quiet};

    /// The view's states, as `Avatar::restless_quiet` sees them, to what her idle beats do.
    #[test]
    fn what_the_view_sees_keeps_her_still_as_documented() {
        let calm = StillSeen { busy: &[], own_words: false, asleep: false, voice: false, following: false, hidden: false };
        let q = |s: StillSeen| quiet(still_of(&s));
        let busy = |b: &'static [&'static str]| StillSeen { busy: b, ..calm };
        assert_eq!(q(busy(&[])), Quiet::No, "calm, nothing up");
        let cases: [(&str, StillSeen, Quiet); 17] = [
            ("the Line", busy(&["line"]), Quiet::Busy),
            ("the menu", busy(&["menu"]), Quiet::Busy),
            ("a prompt", busy(&["prompt"]), Quiet::Busy),
            ("the field", busy(&["field"]), Quiet::Busy),
            ("a drag", busy(&["drag"]), Quiet::Busy),
            ("his reply in a bubble", busy(&["bubble"]), Quiet::Busy),
            ("her session works", busy(&["session"]), Quiet::Busy),
            ("the voice", StillSeen { voice: true, ..calm }, Quiet::Busy),
            ("following the pointer", StillSeen { following: true, ..calm }, Quiet::Busy),
            ("her own words in a bubble", StillSeen { busy: &["bubble"], own_words: true, ..calm }, Quiet::Off),
            ("her own words, the Line up too", StillSeen { busy: &["bubble", "line"], own_words: true, ..calm }, Quiet::Busy),
            ("sleepy or napping", StillSeen { asleep: true, ..calm }, Quiet::Asleep),
            ("asleep, with a turn and the Line", StillSeen { busy: &["session", "line"], asleep: true, voice: true, ..calm }, Quiet::Asleep),
            ("the fullscreen hide or the menu's HIDE", StillSeen { hidden: true, ..calm }, Quiet::Off),
            ("parked", busy(&["hidden"]), Quiet::Off),
            ("a teleport", busy(&["teleport"]), Quiet::Off),
            ("music, the intro, a reaction", busy(&["music", "intro", "reaction"]), Quiet::Off),
        ];
        for (what, s, want) in cases {
            assert_eq!(q(s), want, "{what}");
        }
    }

    /// `Avatar::still_now` for the restless idle (all of `brain_busy`, DND aside) and the held
    /// rotation (music is its state, DND keeps her loop).
    #[test]
    fn the_held_rotation_sees_music_as_its_state_and_dnd_as_hidden() {
        use super::still_kept;
        use crate::life::shift_quiet;
        let calm = StillSeen { busy: &[], own_words: false, asleep: false, voice: false, following: false, hidden: false };
        // `restless_quiet`: every name, DND not asked.
        let restless = |b: &[&'static str]| quiet(still_kept(StillSeen { ..calm }, b, |_| true, false));
        let held = |b: &[&'static str], dnd: bool| shift_quiet(still_kept(StillSeen { ..calm }, b, |n| n != "music", dnd));
        assert_eq!(restless(&["music"]), Quiet::Off, "music: no idle beats");
        assert_eq!(held(&["music"], false), Quiet::No, "music: the rotation turns among its loops");
        assert_eq!(held(&["music", "line"], false), Quiet::Busy, "a holder still holds it");
        assert_eq!(restless(&[]), Quiet::No, "DND or not: her beats as before");
        assert_eq!(held(&[], true), Quiet::Off, "DND: she keeps her loop");
        assert_eq!(held(&[], false), Quiet::No);
        assert_eq!(held(&["session"], false), Quiet::Busy, "hyperfocus");
    }
}

#[cfg(test)]
mod header_fit_tests {
    use super::voiceview::{hf_label, level_bars, mic_label};
    use super::{
        HEADER_AIR, HEADER_KEEP, HeaderLabel, PAD_L, PAD_R, PANEL_MAX_W, PANEL_MIN_W, STATUS_GAP, STATUS_PL, STATUS_PR, cut_to, fit_header, header_status_w, header_text_w,
        prompt_label, reply_label, status_steps, tabular,
    };
    use crate::theme;
    use unicode_segmentation::UnicodeSegmentation as _;
    use crate::session::Trouble;

    /// Exo 2 at the header's 9.5 px as `tracked_width` measures it (each glyph rounded up, 1.5
    /// px of tracking), never narrower than there: its digits proportional ('1' narrow, '4'
    /// wide), DejaVu Sans for the marks Exo 2 lacks, a CJK face for the wide ones.
    fn exo2(c: char, _status: bool) -> f32 {
        let w = match c {
            '1' => 5.0,
            '4' => 7.0,
            '0'..='9' => 6.0,
            'I' | 'J' | 'i' | 'j' | 'l' | 'f' | 't' | ' ' | '·' | ':' | '.' | ',' | '\'' | '!' | '›' | '(' | ')' => 4.0,
            'M' | 'W' | 'm' | 'w' | '%' => 10.0,
            '&' | '…' => 9.0,
            '▮' | '▯' => 6.0,
            c if c.is_ascii() => 7.0,
            c if (c as u32) >= 0x1F000 => 13.0,
            c if (c as u32) >= 0x2E80 => 10.0,
            _ => 9.0,
        };
        w + 1.5
    }

    /// Every status her tag can carry into the bubble: the pack's (moods, music, sulking), the
    /// session's, the voice's (its timers at every length, the meter dark and full), with the
    /// Line's "· … TO TYPE"; and words no one wrote yet (a sidecar's reason, a long tool name).
    fn statuses() -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        let pack: serde_json::Value = serde_json::from_str(include_str!("../packs/capri/moods.json")).unwrap();
        fn walk(j: &serde_json::Value, out: &mut Vec<String>) {
            match j {
                serde_json::Value::Object(m) => m.iter().for_each(|(k, x)| match x {
                    serde_json::Value::String(s) if k == "status" => out.push(s.clone()),
                    _ => walk(x, out),
                }),
                serde_json::Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
                _ => {}
            }
        }
        walk(&pack, &mut v);
        assert!(v.len() >= 10 && v.iter().any(|s| s == "ONLINE"), "the pack's statuses: {v:?}");
        let troubles = [
            Trouble::NoBrain { on: None },
            Trouble::LoggedOut,
            Trouble::Limited,
            Trouble::NotOnPlan,
            Trouble::Swamped,
            Trouble::Offline,
            Trouble::LocalDown { kind: crate::provider::LocalKind::Ollama },
            Trouble::LocalDown { kind: crate::provider::LocalKind::Basalt },
            Trouble::LocalDown { kind: crate::provider::LocalKind::Other },
            Trouble::ModelMissing { model: "qwen3".into() },
            Trouble::WrongModel,
            Trouble::ContextFull,
        ];
        v.extend(troubles.iter().map(|t| t.tag().to_string()));
        v.push("COMPACTING".into());
        for tool in ["bash", "mcp__github__create_pull_request", &"W".repeat(40)] {
            v.push(format!("WORKING · {}", crate::session::tool_label(tool)));
        }
        for secs in [0, 9, 59, 61, 599, 600, 3599, 36_000] {
            for level in [0.0, 0.5, 1.0] {
                v.push(hf_label(None, secs, level));
                v.push(mic_label(secs, level, false));
                v.push(mic_label(secs, level, true));
            }
        }
        v.extend((0..=10).map(|left| hf_label(Some(left), 0, 0.0)));
        v.extend([0.0, 1.0].map(|l| format!("SPEAKING {}", level_bars(l))));
        v.extend(["MIC …", "HEARD · …", "WAKE PAUSED · IN A CALL", "WAKE PAUSED · SCREEN LOCKED", "WAKE PAUSED · TOO MANY FALSE STARTS", "WAKE OFF · MIC LOST"].map(String::from));
        v.extend(["WAKE PAUSED · MIC LOST", "WAKE PAUSED · ITS SOURCE IS GONE", "WAKE PAUSED · CAPTURE FAILED"].map(String::from));
        v.extend(["WAKE PAUSED · A SECRET IS ON SCREEN", "WAKE PAUSED · SHE IS HIDDEN", "WAKE OFF · NO MODEL (capri-voice-setup)", "TEST SIDECAR · NOTHING HEARD FOR A WHILE NOW"].map(String::from));
        v.push("W".repeat(80));
        v.push("WWWWWWWWWWWW · WWWWWWWWWWWWWWWWWW · WWWWWWWWWWWWWWWW".into());
        let typed: Vec<String> = v.iter().map(|s| format!("{s} · WIN+ALT+C TO TYPE")).collect();
        v.extend(typed);
        v
    }

    /// Every header label: a reply's (his words typed or said, another session's, none, the
    /// reader's), the field's, a prompt's (its place among more), the probe's; at their longest.
    fn labels() -> Vec<HeaderLabel> {
        let mut v: Vec<HeaderLabel> = vec![String::new().into(), reply_label(None, false).into(), reply_label(Some("hi"), true).into()];
        let texts = [
            "what's the weather like in toronto tomorrow morning, and the day after",
            "confirm edit",
            &"W".repeat(60),
            &"漢".repeat(60),
            &"🎉".repeat(40),
            &"👍🏽".repeat(30),
            &"❤️ ".repeat(30),
            &"👨‍👩‍👧".repeat(20),
            &"🇨🇦".repeat(30),
        ];
        for t in texts {
            v.push(reply_label(Some(t), false).into());
            v.push(reply_label(Some(&format!("[voice] {t}")), false).into());
            v.push(reply_label(Some(&format!("[comms] #12 ask from spike: {t}")), false).into());
            v.push(reply_label(Some(&format!("[comms] #7 tell from {}: {t}", "W".repeat(30))), false).into());
            v.extend([1, 3, 12].map(|more| prompt_label(t, more)));
        }
        v.extend(["TRANSMIT", "SECRET ANSWER", "FOCUS PROBE // CLICK ME", "FOCUS PROBE // KEYS OK"].map(HeaderLabel::from));
        v
    }

    /// `k` a fair cut of `text`: on a character's edge, keeping some; after a whole word (or at a
    /// CJK or emoji character) with "…", or the speaker whole before its `›`.
    fn is_cut(text: &str, k: &str) -> bool {
        let edge = |i: usize| text.grapheme_indices(true).any(|(j, _)| j == i);
        let wide = |c: Option<char>| c.is_some_and(|c| c as u32 >= 0x2E80);
        match k.strip_suffix('…') {
            Some(base) => {
                let rest = text.strip_prefix(base).unwrap_or("");
                text.starts_with(base)
                    && edge(base.len())
                    && base.graphemes(true).count() >= HEADER_KEEP
                    && (rest.starts_with(|c: char| c.is_whitespace() || "›·/".contains(c)) || wide(base.chars().last()) || wide(rest.chars().next()))
            }
            None => text.starts_with(k) && k.graphemes(true).count() >= HEADER_KEEP && !k.contains('›') && text[k.len()..].trim_start().starts_with('›'),
        }
    }

    /// The row as `panel_header` and the live header build it, counted here on its own: three
    /// children (label, spring, status), `.gap(8)` between them.
    const ROW_GAPS: f32 = 2.0 * 8.0;

    /// The row as laid out: label, status, their gaps, and the air when the label shows.
    fn row_w(label: &str, status: &str, cw: &dyn Fn(char, bool) -> f32) -> f32 {
        ROW_GAPS + header_text_w(label, false, cw) + header_status_w(status, cw) + if label.is_empty() { 0.0 } else { HEADER_AIR }
    }

    /// Every label beside every status, at every bubble width (each 5 px): never past the row;
    /// a reply's label gives way before its status shortens; a prompt's status steps down before
    /// its title is cut, and its place (` · 1 OF 3`) shows whole or not at all.
    #[test]
    fn every_header_fits_its_bubble() {
        let cw = tabular(exo2);
        let (statuses, labels) = (statuses(), labels());
        let mut n = 0;
        for w in (PANEL_MIN_W as usize..=PANEL_MAX_W as usize).step_by(5).map(|w| w as f32) {
            let room = w - PAD_L - PAD_R;
            for status in &statuses {
                let steps = status_steps(status);
                let last = steps.last().unwrap();
                // Its longest step that fits on its own.
                let best = steps.iter().position(|s| row_w("", s, &cw) <= room);
                let cut_of_last = |s: &str| s.is_empty() || (s.ends_with('…') && last.starts_with(s.trim_end_matches('…').trim_end()));
                for label in &labels {
                    let (l, s) = fit_header(room, label, status, &cw);
                    let used = row_w(&l, &s, &cw);
                    assert!(used <= room, "{w}: {label:?} + {status:?} shown as {l:?} + {s:?}: {used} px in {room}");
                    let step = steps.iter().position(|t| *t == s);
                    let whole = label.whole();
                    // The label: whole, its words cut and its place whole, or gone.
                    let words = l.strip_suffix(label.tail.as_str()).filter(|_| !l.is_empty());
                    assert!(l.is_empty() || l == whole || words.is_some_and(|k| is_cut(&label.text, k)), "{w}: {whole:?} shown as {l:?}");
                    if label.first && !label.text.is_empty() {
                        match steps.iter().position(|t| row_w(&whole, t, &cw) <= room) {
                            Some(k) => assert_eq!((l.as_str(), step), (whole.as_str(), Some(k)), "{w}: {whole:?} beside {status:?}"),
                            None if l.is_empty() => assert!(step == best || best.is_none() && cut_of_last(&s), "{w}: {status:?} shown as {s:?}"),
                            None => assert!(s == *last || cut_of_last(&s), "{w}: {whole:?} cut to {l:?} while {status:?} shows as {s:?}"),
                        }
                    } else {
                        assert!(step == best || best.is_none() && cut_of_last(&s), "{w}: {status:?} isn't its longest step that fits: {s:?}");
                        if s != *status {
                            assert!(l.is_empty(), "{w}: {status:?} shortened to {s:?} while {l:?} still shows");
                        }
                    }
                    n += 1;
                }
            }
        }
        assert!(n > 100_000, "{n} headers");
    }

    /// The bug (Haseeb's shot, 2026-11-18): hands-free over a reply ran off the bubble. With no
    /// name plate (Haseeb, 23:18: "i dont want to see CAPRI") the status shows whole down to the
    /// narrowest bubble and INCOMING TRANSMISSION gives way (cut, then gone); in a narrower box
    /// (a bubble easing open) the status loses MIC LIVE, then its meter.
    #[test]
    fn hands_free_over_a_reply() {
        let cw = tabular(exo2);
        let status = hf_label(None, 12, 0.4);
        let label = reply_label(None, false);
        let fit = |w: f32, label: &str, status: &str| fit_header(w - PAD_L - PAD_R, &label.into(), status, &cw);
        assert_eq!(fit(PANEL_MAX_W, &label, &status), ("INCOMING…".into(), status.clone()));
        assert_eq!(fit(PANEL_MIN_W, &label, &status), (String::new(), status.clone()));
        assert_eq!(fit(300.0, &label, &status), (String::new(), "HANDS-FREE 0:12 ▮▮▯▯▯".into()));
        assert_eq!(fit(230.0, &label, &status), (String::new(), "HANDS-FREE 0:12".into()));
        // A short status leaves the label room: whole, or cut after a whole word.
        assert_eq!(fit(PANEL_MIN_W, &label, "ONLINE").0, "INCOMING TRANSMISSION");
        assert_eq!(fit(PANEL_MIN_W, &label, "LOCAL MODEL OFF").0, "INCOMING…");
        let echo = reply_label(Some("what's the weather like in toronto tomorrow morning"), false);
        let (l, s) = fit(PANEL_MIN_W, &echo, "LISTENING");
        assert!(l.starts_with("YOU › what") && l.ends_with('…') && s == "LISTENING", "{l:?} {s:?}");
    }

    /// Hands-free's level meter on its red plate (spike's shots, 2026-11-19: `MIC LIVE ·
    /// HANDS-FREE 0:06 ▯▯▯▯▯` drawn as hollow glyph boxes): bars, as the calm status draws it. The
    /// plate measures its words and five bars, never five glyphs, at every level and timer.
    #[test]
    fn the_plate_measures_its_meter_as_bars() {
        let cw = tabular(exo2);
        // Five glyphs measure otherwise: the test tells the two apart.
        assert_ne!(5.0 * cw('▮', true), theme::meter_w(5));
        for level in [0.0, 0.2, 0.4, 0.6, 0.8, 1.0] {
            for secs in [6, 12, 71] {
                for status in [hf_label(None, secs, level), mic_label(secs, level, false), mic_label(secs, level, true)] {
                    let runs = theme::metered_runs(&status);
                    let words: f32 = runs.iter().filter_map(|r| if let theme::Metered::Words(w) = r { Some(header_text_w(w, true, &cw)) } else { None }).sum();
                    assert!(runs.contains(&theme::Metered::Meter(level_bars(level).chars().map(|c| c == '▮').collect())), "{status:?}: {runs:?}");
                    let plate = STATUS_PL + theme::GLYPH_W + STATUS_GAP + words + theme::meter_w(5) + STATUS_PR;
                    assert_eq!(header_status_w(&status, &cw), plate, "{status:?}");
                }
            }
        }
    }

    /// A ticking timer or level never moves the header: the status measures the same each
    /// second (its digits tabular), so at any width the same words show, digits for digits.
    #[test]
    fn a_ticking_status_keeps_its_header() {
        let cw = tabular(exo2);
        let norm = |s: &str| s.chars().map(|c| if c.is_ascii_digit() { '0' } else if super::is_bar(c) { '▮' } else { c }).collect::<String>();
        let ticks: Vec<u64> = [0u64, 1, 4, 9].iter().flat_map(|m| [0u64, 11, 14, 41, 44, 59].map(|s| m * 60 + s)).collect();
        let long: Vec<u64> = [10u64, 11, 44].iter().flat_map(|m| [0u64, 11, 44].map(|s| m * 60 + s)).collect();
        let levels = [0.0, 0.2, 0.5, 0.8, 1.0];
        type Label = Box<dyn Fn(u64, f32) -> String>;
        let makers: [Label; 4] = [
            Box::new(|t, l| hf_label(None, t, l)),
            Box::new(|t, _| hf_label(Some(t % 11), 0, 0.0)),
            Box::new(|t, l| mic_label(t, l, false)),
            Box::new(|t, l| mic_label(t, l, true)),
        ];
        for make in &makers {
            for group in [&ticks, &long] {
                let first = make(group[0], 0.0);
                let w0 = header_status_w(&first, &cw);
                for &t in group.iter() {
                    for l in levels {
                        assert_eq!(header_status_w(&make(t, l), &cw), w0, "{:?} measures apart from {first:?}", make(t, l));
                    }
                }
                for label in ["", "INCOMING TRANSMISSION"].map(HeaderLabel::from).iter().chain([&prompt_label("allow bash", 3)]) {
                    for w in (PANEL_MIN_W as i32 - 60..=PANEL_MAX_W as i32).step_by(3).map(|w| w as f32) {
                        let room = w - PAD_L - PAD_R;
                        let (l0, s0) = fit_header(room, label, &first, &cw);
                        for &t in group.iter() {
                            for l in levels {
                                let (l1, s1) = fit_header(room, label, &make(t, l), &cw);
                                assert_eq!((l1.as_str(), norm(&s1)), (l0.as_str(), norm(&s0)), "{w}: {:?} reflows the header", make(t, l));
                            }
                        }
                    }
                }
            }
        }
    }

    /// A prompt's title and its place outrank the status (Shady on #78: at 470 beside hands-free
    /// `CONFIRM EDIT · 1 OF 3` came out as `CONFIRM EDIT · 1…`).
    #[test]
    fn a_prompt_keeps_its_title_and_place() {
        let cw = tabular(exo2);
        let hf = hf_label(None, 12, 0.4);
        let fit = |w: f32, label: &HeaderLabel, status: &str| fit_header(w - PAD_L - PAD_R, label, status, &cw);
        let edit = prompt_label("confirm edit", 3);
        assert_eq!(fit(PANEL_MAX_W, &edit, &hf), ("CONFIRM EDIT · 1 OF 3".into(), "HANDS-FREE 0:12 ▮▮▯▯▯".into()));
        assert_eq!(fit(PANEL_MAX_W, &edit, "ONLINE"), ("CONFIRM EDIT · 1 OF 3".into(), "ONLINE".into()));
        // A long title: cut after a whole word beside the status's shortest step, its place whole.
        let (l, s) = fit(PANEL_MAX_W, &prompt_label("allow bash to run cargo build in the worktree", 12), &hf);
        assert!(l.starts_with("ALLOW BASH") && l.ends_with("… · 1 OF 12") && s == "HANDS-FREE 0:12", "{l:?} {s:?}");
        // Narrower still: its shortest cut, its place whole; the status cut after a word (never
        // inside its timer), or only its glyph.
        let (l, s) = fit(PANEL_MIN_W, &edit, &hf);
        assert!(l == "CONFIRM… · 1 OF 3" && (s == "HANDS-FREE…" || s.is_empty()), "{l:?} {s:?}");
    }

    /// A cut never splits a character (an emoji with its skin tone or its variation selector, a
    /// flag, a family), and one that eats the speaker's `›` shows the speaker whole, no "…".
    #[test]
    fn a_cut_never_splits_a_character_and_keeps_a_speaker_whole() {
        let cw = tabular(exo2);
        let w = |t: &str| header_text_w(t, false, &cw);
        let spike = reply_label(Some("[comms] #12 ask from spike: what's the weather like"), false);
        assert_eq!(cut_to(&spike, HEADER_KEEP, true, |t| w(t) <= w("⇄ SPIKE › wh")), Some("⇄ SPIKE".into()));
        assert_eq!(cut_to(&spike, HEADER_KEEP, true, |t| w(t) <= w("⇄ SPIKE › what's the")), Some("⇄ SPIKE › what's…".into()));
        for unit in ["👍🏽", "❤️", "👨‍👩‍👧", "🇨🇦", "漢"] {
            let s = format!("YOU › {}", unit.repeat(20));
            let mut cut = 0;
            for room in (60..400).step_by(3) {
                for words in [true, false] {
                    if let Some(t) = cut_to(&s, HEADER_KEEP, words, |t| w(t) <= room as f32) {
                        let body = t.trim_end_matches('…').trim_start_matches("YOU › ");
                        assert!(body.len() % unit.len() == 0 && body.graphemes(true).all(|g| g == unit), "{unit:?} at {room}: {t:?}");
                        cut += usize::from(t.ends_with('…'));
                    }
                }
            }
            assert!(cut > 20, "{unit:?}: only {cut} cuts");
        }
    }

    #[test]
    fn status_steps_drop_whole_parts() {
        assert_eq!(
            status_steps(&hf_label(None, 72, 0.4)),
            ["MIC LIVE · HANDS-FREE 1:12 ▮▮▯▯▯", "HANDS-FREE 1:12 ▮▮▯▯▯", "HANDS-FREE 1:12"].map(String::from)
        );
        assert_eq!(status_steps(&hf_label(Some(7), 0, 0.0)), ["MIC LIVE · HANDS-FREE · ENDS IN 0:07", "HANDS-FREE · ENDS IN 0:07", "HANDS-FREE 0:07"].map(String::from));
        assert_eq!(
            status_steps(&format!("{} · WIN+ALT+C TO TYPE", hf_label(None, 9, 0.0))).last().map(String::as_str),
            Some("HANDS-FREE 0:09"),
            "the Line's words go, its name and clock stay"
        );
        // Never a form that loses what is ending: its name and its clock in every step.
        for st in [hf_label(Some(9), 0, 0.0), hf_label(None, 9, 0.6)].into_iter().flat_map(|s| [format!("{s} · WIN+ALT+C TO TYPE"), s]) {
            assert!(status_steps(&st).iter().all(|t| t.contains("HANDS-FREE") && t.contains("0:09")), "{st}: {:?}", status_steps(&st));
        }
        assert_eq!(status_steps(&mic_label(5, 1.0, true)), ["MIC 0:05 ▮▮▮▮▮ · AUTO", "MIC 0:05 · AUTO", "MIC 0:05"].map(String::from));
        assert_eq!(status_steps("WAKE PAUSED · TOO MANY FALSE STARTS"), ["WAKE PAUSED · TOO MANY FALSE STARTS", "WAKE PAUSED"].map(String::from));
        assert_eq!(status_steps("ONLINE"), ["ONLINE"].map(String::from));
    }
}

#[cfg(test)]
mod music_carry_tests {
    use super::{MUSIC_GRACE, MusicOn};
    use crate::media::Playback;
    use std::time::{Duration, Instant};

    fn music(now: Instant, until: Option<Instant>, auto: bool) -> MusicOn {
        MusicOn { t0: now, until, bpm: auto.then_some(128.0), auto, dance_until: None, dance_rolled: false }
    }

    fn playing(bpm: Option<f32>) -> Playback {
        Playback { playing: true, bpm, video: false }
    }

    /// The view's music state through a carry, by the same decisions it makes: the grab's take,
    /// the tick's rebuild and stop, `playback`'s quiet, the landing.
    struct Sim {
        music: Option<MusicOn>,
        stop_at: Option<Instant>,
        carried: Option<Option<MusicOn>>,
        player: Playback,
    }

    impl Sim {
        fn grab(&mut self) {
            self.carried = Some(self.music.take());
        }
        fn tick(&mut self, now: Instant) {
            if self.stop_at.is_some_and(|t| now >= t) {
                (self.music, self.stop_at) = (None, None);
            }
            if MusicOn::player_due(self.player.playing, self.music.as_ref(), true, self.carried.is_some()) {
                let mut m = music(now, None, true);
                m.bpm = self.player.bpm;
                self.music = Some(m);
            }
        }
        fn quiet(&mut self, now: Instant) {
            self.player = Playback::default();
            if let Some(t) = MusicOn::quiet_stop(self.music.as_ref(), now) {
                self.stop_at = Some(t);
            }
        }
        fn land(&mut self, now: Instant) {
            let carried = self.carried.take().expect("carried");
            let (back, stop) = MusicOn::land(carried, now, self.player, self.stop_at, true);
            self.stop_at = stop;
            if back.is_some() {
                self.music = back;
            }
        }
    }

    #[test]
    fn grab_tick_quiet_land_through_the_views_steps_lands_her_out_of_music() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut s = Sim { music: Some(music(t0, None, true)), stop_at: None, carried: None, player: playing(Some(128.0)) };
        s.grab();
        // The player still plays mid-drag: no rebuild under his hand.
        s.tick(at(100));
        assert!(s.music.is_none(), "rebuilt mid-drag");
        // mpris quiet while carried: no music to schedule a stop on.
        s.quiet(at(200));
        assert_eq!(s.stop_at, None);
        s.tick(at(300));
        s.land(at(2_000));
        assert!(s.music.is_none(), "she lands out of music (before: back as hand music, forever)");
        s.tick(at(2_100));
        assert!(s.music.is_none() && s.stop_at.is_none());
    }

    #[test]
    fn grab_land_quiet_through_the_views_steps_stops_after_the_grace() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut s = Sim { music: Some(music(t0, None, true)), stop_at: None, carried: None, player: playing(Some(128.0)) };
        s.grab();
        s.tick(at(100));
        // A new track mid-drag: the landing takes its tempo.
        s.player = playing(Some(90.0));
        s.land(at(1_000));
        let m = s.music.as_ref().expect("still playing: back on");
        assert!(m.auto && m.bpm == Some(90.0));
        s.quiet(at(5_000));
        assert_eq!(s.stop_at, Some(at(5_000) + MUSIC_GRACE));
        s.tick(at(5_000) + MUSIC_GRACE);
        assert!(s.music.is_none(), "off after the grace");
    }

    #[test]
    fn a_stop_left_from_before_the_carry_spares_what_comes_back() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        // Quiet, then the grab in the grace, then the player plays again mid-drag.
        let mut s = Sim { music: Some(music(t0, None, true)), stop_at: None, carried: None, player: playing(None) };
        s.quiet(at(0));
        s.grab();
        s.player = playing(None);
        s.land(at(1_000));
        assert!(s.music.is_some() && s.stop_at.is_none(), "playing again: the old stop goes");
        s.tick(at(10_000));
        assert!(s.music.is_some());
        // Hand music with a player's stop pending at the landing: the stop goes.
        let (back, stop) = MusicOn::land(Some(music(t0, None, false)), at(1_000), Playback::default(), Some(at(3_000)), true);
        assert!(back.is_some() && stop.is_none());
        // A session mood began mid-drag: nothing back.
        let (back, _) = MusicOn::land(Some(music(t0, None, false)), at(1_000), Playback::default(), None, false);
        assert!(back.is_none());
    }

    #[test]
    fn a_players_music_carried_and_landed_still_stops_with_the_player() {
        let t0 = Instant::now();
        let land = t0 + Duration::from_secs(2);
        let back = music(t0, None, true).after_carry(land, true, false).expect("still playing: back on");
        assert!(back.auto && back.until.is_none() && back.bpm == Some(128.0), "still a player's (auto, bpm)");
        // The later quiet stops it after the grace (before: rebuilt as `music on` by hand, forever).
        let quiet = land + Duration::from_secs(10);
        assert_eq!(MusicOn::quiet_stop(Some(&back), quiet), Some(quiet + MUSIC_GRACE));
    }

    #[test]
    fn a_players_music_in_its_grace_at_the_landing_comes_back_to_stop_on_time() {
        let t0 = Instant::now();
        let stop_at = MusicOn::quiet_stop(Some(&music(t0, None, true)), t0).unwrap();
        let land = t0 + Duration::from_secs(1);
        assert!(music(t0, None, true).after_carry(land, false, stop_at > land).is_some());
        let late = t0 + MUSIC_GRACE + Duration::from_secs(1);
        assert!(music(t0, None, true).after_carry(late, false, stop_at > late).is_none(), "the grace ran out mid-carry");
    }

    #[test]
    fn music_on_by_hand_survives_a_drag_and_a_quiet() {
        let t0 = Instant::now();
        let land = t0 + Duration::from_secs(30);
        let back = music(t0, None, false).after_carry(land, false, false).expect("by hand: back on");
        assert!(!back.auto && back.until.is_none());
        assert_eq!(MusicOn::quiet_stop(Some(&back), land), None, "a player's quiet leaves it alone");
    }

    #[test]
    fn timed_music_survives_a_drag_only_within_its_end() {
        let t0 = Instant::now();
        let until = t0 + Duration::from_secs(10);
        let back = music(t0, Some(until), false).after_carry(t0 + Duration::from_secs(5), false, false);
        assert_eq!(back.map(|m| m.until), Some(Some(until)));
        assert!(music(t0, Some(until), false).after_carry(until, false, false).is_none());
        assert!(music(t0, Some(until), false).after_carry(t0 + Duration::from_secs(11), false, false).is_none());
    }

    #[test]
    fn keystroke_insert_text_accepts_cyrillic_and_single_char_fallback() {
        use crate::view::keystroke_insert_text;
        assert_eq!(keystroke_insert_text("a", Some("ф"), false, false), Some("ф"));
        assert_eq!(keystroke_insert_text("п", None, false, false), Some("п"));
        assert_eq!(keystroke_insert_text("a", None, false, false), Some("a"));
        assert_eq!(keystroke_insert_text("enter", None, false, false), None);
        assert_eq!(keystroke_insert_text("v", Some("v"), true, false), None);
        assert_eq!(keystroke_insert_text("x", Some("x"), false, true), None);
        assert_eq!(keystroke_insert_text("a", Some("\x1b"), false, false), None);
    }
}
