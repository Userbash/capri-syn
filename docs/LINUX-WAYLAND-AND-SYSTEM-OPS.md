# Native Wayland Support, Bilingual Russian/English Voice, and Safe Linux System Operations

This document summarizes the architectural additions and security hardening introduced on the `feat/linux-system-ops` branch of `capri-syn`.

## 1. Universal Native Wayland Backend (`src/platform/wayland/mod.rs`)

- **Protocol & Compositor Coverage:** Implements `Desktop` and `Stage` for `zwlr_layer_shell_v1` compositors beyond Hyprland, including **KDE Plasma (KWin Wayland)**, Sway, River, Niri, Wayfire, LabWC, and COSMIC.
- **Proven Dependencies Only:** Reuses the workspace-locked `gpui_linux::layer_ctl` (`vendor/gpui-pre-linux` patches PL-1..PL-4) and `wayland-client` (`wl_output`), with KDE `kscreen-doctor -j` preferred when available for fractional scaling (`1.25`, `1.5`, etc.).
- **Upstream-Matched Logical Coordinates:** `WlMon::monitor()` converts physical output dimensions to logical pixels (`width / scale`, `height / scale`), matching upstream `HMon::monitor()` so floor placement, taskbar clearance (`work_area`), and animations align 1:1 with the display.
- **Exact Input Regions & Mouse Dragging:**
  - `WaylandStage::adopt()` uses `window.scale_factor()` for `layer_ctl::set_input_region`, ensuring click-through and left/right-click hit testing match `Avatar::layout.sf`.
  - `Desktop::note_pointer` / `Os::note_pointer` feeds live pointer coordinates from GPUI mouse events into `WaylandDesktop::pointer()` and `pointer_reader()`, enabling smooth dragging, ragdoll physics, flinging, headpats, and reactions on any Wayland compositor.
- **Native Keyboard Input:** `grab_keyboard()` / `release_keyboard()` toggle `layer_ctl::KeyboardInteractivity::Exclusive` / `None`, giving native Wayland keyboard focus (Cyrillic/Latin layouts, `fcitx5` IME, `Ctrl+V`, `Backspace`, `Enter`).
- **XWayland Hardening (`src/platform/x11/mod.rs`, `src/view.rs`):** Adds `XGrabKeyboard` / `ungrab_keyboard` and a single-character fallback in `keystroke_insert_text()` for environments running under X11/XWayland.

## 2. Native OS Modal Password Prompts (`src/view.rs`)

- Secret / `sudo` prompts (`PromptView { secret: true }`) no longer require typing passwords into the chat bubble on Linux.
- `Avatar::open_secret_modal()` invokes the native desktop password dialog (`kdialog --password`, falling back to `zenity --password`) on a background thread and passes the result directly to `Avatar::answer()`, keeping passwords out of chat UI.

## 3. Safe Linux Diagnostics & Desktop Control CLI (`tools/capri-pc`)

Built strictly via TDD (`tools/test_capri_pc.py`) using Python 3 stdlib and standard Linux utilities, with **zero `shell=True`, `eval`, `exec`, `os.system`, or `os.popen` calls** (enforced by a static AST security test):

- **Diagnostics & Log Analysis:**
  - `capri-pc status` — GPU, RAM, disk, volume, and MPRIS media summary.
  - `capri-pc doctor` — non-destructive health audit (failed user/system systemd units, recent journal errors, writable disk space ignoring immutable `composefs` roots, GPU thermals, PipeWire audio, DNS).
  - `capri-pc logs <unit> [--system] [--lines N] [--errors]` — unit log inspection with strict unit-name validation.
  - `capri-pc diagnose <unit> [--system]` — unit state, log tail, and automated Linux error pattern classification (port conflict, disk full, permission denied, OOM, connection refused, missing dependency).
  - `capri-pc script check <path>` — syntax and static security audit for Bash (`bash -n` + destructive pattern scan) and Python (`ast.parse` + dangerous call scan) scripts before execution.
  - `capri-pc top [cpu|mem] [--limit N]`, `capri-pc net [status|ports|dns]`, `capri-pc containers` — process, network/port/DNS, and Podman/Docker container inspection.
- **Safe Remediation (Dry-Run by Default):**
  - `capri-pc services [failed|status <unit>|restart <unit> [--apply]]` — blocks critical system/Capri units (`basalt`, `dbus`, `systemd-logind`, `sddm`, `kwin`, `plasmashell`).
  - `capri-pc fix [list|<recipe> [--apply]]` — allowlisted reversible fixes (`restart-pipewire`, `reset-failed-units`, `restart-capri-voice`, `restart-capri-bridge`, `clean-thumbnails`, `flatpak-repair`).
  - `capri-pc elevate <allowed_cmd> [args...] [--apply]` — allowlisted administrative execution via desktop notification (`notify-send`) + **Polkit GUI (`pkexec`)** or `sudo -A` (`ksshaskpass`), blocking shells (`bash`, `sh`) and destructive binaries (`rm`, `dd`, `mkfs`).
  - `capri-pc files [find|large|backup]` — safe home-scoped config backup before edits.
- **Desktop Controls:** `volume` (PipeWire `wpctl`, clamped `0..150%`), `media` (MPRIS via `busctl`), `open`, `screenshot` (`spectacle`), `clipboard` (`wl-copy`/`wl-paste`), `notify`, `display` (`kscreen-doctor`), `lock`, `kill` (protected process guard).

## 4. Bilingual Russian/English Voice & Local LLM Bridge

- **Local Neural Russian TTS + Clean English Code-Switching (`tools/capri-voice`):**
  - Primary Russian voice: local **Silero v5 RU** (`xenia`, 48 kHz -> 24 kHz via `soxr`, ~100 ms warm latency on CPU, natural stress/accents, `num2words` number verbalization, robotic `clean_fx`/`glitch` bypassed by default) with lazy-loaded offline fallback to **Piper** (`ru_RU-irina-medium.onnx`, loaded only on fallback or Piper-only mode to reduce startup latency and RSS).
  - Mixed Russian/English utterances are split into language segments (`_split_ru_en_segments`): Russian is spoken by Silero v5 RU and untranslated English names/terms are spoken cleanly by **Kokoro EN** (with a 128-entry LRU segment cache for near-zero latency on repeated names like Discord/GitHub/Linux) with RMS level matching and gentle crossfades.
  - `CAPRI_VOICE_IGNORE_CALL_APPS` allows running voice apps (e.g., Discord on a separate EasyEffects source) alongside Capri without pausing wake-word or ducking call audio.
- **KV-Cache-Friendly Local LLM Bridge (`tools/capri-basalt-bridge`):**
  - Enforces a 16 MiB request body cap (`Content-Length` and `Transfer-Encoding: chunked`) with `HTTP 413`/`400` responses.
  - Separates MCP `tools` schema token cost from conversation history budget (`MODEL_MAX_CONTEXT - ANSWER_HEADROOM` hard cap) and trims in blocks with a stable prefix anchor (`_TRIM_ANCHOR`) so large MCP tool catalogs do not crush recent dialogue history to a single turn while preserving KV-cache reuse.
  - Caches per-message `tiktoken` counts by SHA-256 hash (`_TOKEN_CACHE`, bounded 4096 entries) to avoid re-tokenizing the entire history on every turn.
  - Supports `CAPRI_BASALT_FORCE_REASONING=none` for low-latency voice turns and fixes reactive `400 context overflow` single-retry budget trimming.
- **Architecture & Wayland Window Tracking (`src/platform/wayland/kwin.rs`, `src/motion.rs`, `src/settings.rs`):**
  - **KDE Plasma 6 KWin Wayland window-geometry bridge (`src/platform/wayland/kwin.rs`):** Registers a session D-Bus receiver (`org.synaps.CapriKwin.p<pid>`) and loads a minimal KWin 6 script (`0600` in `$XDG_RUNTIME_DIR`, cleanly unloaded on drop) that pushes `workspace.stackingOrder` window rects, active window, and fullscreen state into `WaylandDesktop` — enabling native window-edge perching (`sit_edge`), side clinging (`dock_left`/`dock_right`), ceiling hanging, and fullscreen auto-hide on KDE Plasma Wayland without XWayland.
  - **Animation & Tactile Upgrades:** Stepped 12 fps secondary sway (`perch_sway_px`) while perched/hanging, normalized body-region click classification (`Head`, `Arms`, `Torso`, `Legs`), perched listening/speaking voice frames (`perch_voice_frame`), guaranteed rest-state lip-sync return (`shapes()`), on-demand PipeWire monitor BPM beat detection (`estimate_bpm` + `bpm-probe` -> `music-bpm`, 0% CPU when idle), `gallery` control command, `MonitorPolicy::Pointer`, `[brain] quiet_hours`, and optional synthesized `teleport_sound` cue.
- **Session Context Rollover & Architecture Cleanup (`src/creds.rs`, `src/session.rs`, `src/settings.rs`):**
  - Breaks the `session <-> creds` circular import by moving `Creds` into `src/creds.rs` with a non-breaking re-export in `src/session.rs`.
  - Adds opt-in `[session] rollover_local = true` (`default = false`) so large-context local models behind a trimming bridge can use Synaps `/context auto` rollover and avoid hitting Synaps's 2 MiB broker request body limit without affecting small local models.

## Verification Summary

- `cargo clippy --locked --workspace --all-targets -- -D warnings`: **PASS (0 warnings)**
- `cargo test --locked --workspace`: **835+ passed, 0 failed, 3 ignored**
- `cargo build --release --locked`: **PASS**
- Python test suites: **165/165 OK** (`test_capri_pc.py` 15/15, `test_capri_basalt_bridge.py` 9/9, `test_capri_voice.py` 53/53, `test_parity.py` 26/26, `test_capri_watch.py` 62/62)
- Static AST security audit across all Python tools: **0 dangerous calls** (`shell=True`, `eval`, `exec`, `os.system`, `os.popen`)

## 6. Desktop Vision Sidecar & Multimodal Bridge (`capri-vision`)

When the primary local LLM is text-only, `tools/capri-vision` adds non-interactive desktop vision without bloating the local model's context window:

- **Wayland/X11 capture**: Prefers direct in-memory KDE Plasma 6 `org.kde.KWin.ScreenShot2` D-Bus capture via pure-Python `jeepney` (`~20–35 ms`, zero disk writes), with automatic fallback to `spectacle -b -n` (KDE), `grim` (wlroots), or `scrot` (X11).
- **Pillow preprocessing**: Proportional LANCZOS downscale (`max_dim=1280` default) + RGB JPEG optimization (~60–150 KB per frame) + fast 160×90 grayscale Mean Absolute Difference (MAD) frame differencing for multi-frame bursts and live watching.
- **Dual OpenAI wire API**: Supports both `/v1/chat/completions` (`image_url`) and `/v1/responses` (`input_image`), configured strictly through environment variables or a private `0600` file (`~/.config/synaps-avatar/vision.env`): `CAPRI_VISION_BASE_URL`, `CAPRI_VISION_API_KEY` (or `CAPRI_VISION_API_KEY_ENV` + `CAPRI_VISION_KEY_FILE`), `CAPRI_VISION_MODEL`, `CAPRI_VISION_WIRE_API`.
- **3-tier fast cascade (`fast` / `smart`)**:
  - **Tier 0 (AT-SPI2)** and **Wayland capture** execute in parallel on a bounded `ThreadPoolExecutor`: rich active-window accessibility trees exit immediately with 0 OCR/API cost.
  - **Tier 1 (Local CPU ONNX RapidOCR)**: PP-OCRv4 mobile detector (`limit_side_len=736`) + PP-OCRv5 ESLAV (Russian + English) mobile recognizer, lazy warm singleton pre-warmed asynchronously in MCP mode, with SHA-256 frame caching (0 VRAM, 0 API tokens).
  - **Tier 2 (Vision API escalation)**: Invoked only when the prompt requests visual/graphical comprehension (images, video, colors, charts, games, layouts) or local text is empty, reusing the already-captured frame.
- **Interfaces**:
  - CLI: `capri-vision status|fast|smart|see|burst|watch|file` and `capri-pc see [fast|smart|full|active|burst|file <path>] [prompt]`
  - Stdio MCP server: `capri-vision mcp` (`vision_status`, `vision_read_fast`, `vision_smart`, `vision_see_screen`, `vision_watch_burst`, `vision_analyze_file`)
  - Bridge middleware: `tools/capri-basalt-bridge` automatically resolves any incoming `image_url`/`input_image` parts via the configured vision backend (with SHA-256 LRU caching) *before* acquiring Basalt's `INFERENCE_LOCK`.

## 7. Dynamic Skill, Agent & MCP Registry (`capri-registry`)

`tools/capri-registry` replaces static hardcoded lists of skills, agents, and MCP servers with live filesystem discovery indexed into a local SQLite FTS5 (`unicode61`) + BM25 database (`~/.cache/synaps-avatar/registry.db`, mode `0600`):

- **Zero hardcoded names**: Dynamically scans configured skill roots (`SKILL.md`), agent configs (`*.toml` / `*.md`), MCP configs (`mcp.json`, `config.toml`), and cached MCP tool descriptors.
- **Secret exclusion**: Never reads or stores `env` values, tokens, or API keys.
- **Auto-refresh & verification**: Rebuilds the FTS5 index automatically when directory/config mtimes change, verifies MCP binary executability without executing untrusted binaries, and provides path-confined `SKILL.md` reading.
- **Interfaces**: CLI (`capri-registry refresh|search|list|verify|skill-read|mcp-register`) and stdio MCP server (`capri-registry mcp`: `registry_search`, `registry_list`, `registry_refresh`, `registry_verify`, `registry_read_skill`).
