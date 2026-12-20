//! PiShot — capture d'écran Wayland (wlroots/labwc), sélection rectangulaire par défaut.
//!
//! Capture native via wlr-screencopy, écran figé pendant la sélection (overlay layer-shell),
//! puis PNG enregistré + copié dans le presse-papiers (image et chemin du fichier).

mod annot;
mod clip;
mod font;

use std::{
    env,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_dispatch2, delegate_registry,
    dispatch2::Dispatch2,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        pointer::{CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{
        slot::{Buffer, SlotPool},
        Shm, ShmHandler,
    },
};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
    Connection, EventQueue, Proxy, QueueHandle, WEnum, backend::WaylandError,
};
use annot::{Button, Toolbar};
use rustix::{
    event::{poll, PollFd, PollFlags, Timespec},
    io::Errno,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::{self, ZwlrScreencopyManagerV1},
};

/// Bleu des icônes du panneau (#00A7FF).
const ACCENT: u32 = 0xFF00A7FF;
const LABEL_BG: u32 = 0xFF1B1B1B;
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
// Codes evdev (indépendants de la disposition clavier).
const KEY_ESC: u32 = 1;
const KEY_ENTER: u32 = 28;
const KEY_KPENTER: u32 = 96;
const KEY_SPACE: u32 = 57;
const KEY_UP: u32 = 103;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;
const KEY_DOWN: u32 = 108;
const KEY_LSHIFT: u32 = 42;
const KEY_RSHIFT: u32 = 54;
const KEY_LCTRL: u32 = 29;
const KEY_RCTRL: u32 = 97;
const KEY_BACKSPACE: u32 = 14;
/// Touche P (même place en AZERTY et en QWERTY).
const KEY_P: u32 = 25;
/// Touche Z en AZERTY, puis en QWERTY (Ctrl+Z = annuler la dernière zone).
const KEY_Z_AZERTY: u32 = 17;
const KEY_Z_QWERTY: u32 = 44;
/// Délai maximal entre les deux clics d'un double-clic.
const DOUBLE_CLICK_MS: u32 = 400;
/// Marge de saisie des bords de la sélection, en pixels logiques.
const HANDLE_TOL: f64 = 8.0;
/// Dossier par défaut si PISHOT_DIR n'est pas défini (relatif à $HOME).
const DEFAULT_DIR: &str = "Partage/Captures";

// ───────────────────────────── options ─────────────────────────────

struct Options {
    full: bool,
    output: Option<String>,
    delay: u64,
    clipboard: bool,
    save: bool,
    notify: bool,
    /// Capturer dès le relâchement du bouton, sans étape d'ajustement.
    quick: bool,
}

const USAGE: &str = "\
pishot — capture d'écran (sélection par défaut)

Usage : pishot [options]

  -f, --full          écran(s) entier(s), sans sélection
  -q, --quick         capturer dès le relâchement (pas d'ajustement)
  -o, --output FICH   enregistrer dans FICH (« - » = sortie standard)
  -d, --delay N       attendre N secondes avant la capture
      --no-clip       ne pas copier dans le presse-papiers
      --no-save       ne pas enregistrer de fichier (presse-papiers seul)
      --no-notify     pas de notification
  -h, --help          cette aide

Sélection : glisser à la souris (Espace maintenue = déplacer le tracé)
            puis ajuster : bords/coins = redimensionner, intérieur = déplacer,
            flèches = déplacer (Maj : 10 px), Ctrl + flèches = redimensionner
            Entrée ou double-clic dans la sélection = capturer
Barre     : sous la sélection — ajuster, pixelliser (P), annuler la
            dernière zone (Retour arrière ou Ctrl+Z), capturer
            en mode pixellisation : glisser = masquer une zone,
            Échap ou clic droit = revenir à l'ajustement
            sans sélection : clic simple ou Entrée = écran entier
            Échap ou clic droit = annuler la sélection, puis quitter
Dossier   : $PISHOT_DIR, sinon ~/Partage/Captures";

fn parse_args() -> Result<Options, String> {
    let mut o = Options { full: false, output: None, delay: 0, clipboard: true, save: true, notify: true, quick: false };
    let mut args = env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-f" | "--full" => o.full = true,
            "-o" | "--output" => o.output = Some(args.next().ok_or("-o attend un fichier")?),
            "-d" | "--delay" => {
                o.delay = args.next().and_then(|v| v.parse().ok()).ok_or("-d attend un nombre de secondes")?
            }
            "--no-clip" => o.clipboard = false,
            "--no-save" => o.save = false,
            "--no-notify" => o.notify = false,
            "-q" | "--quick" => o.quick = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            _ => return Err(format!("option inconnue : {a}\n\n{USAGE}")),
        }
    }
    Ok(o)
}

// ───────────────────────────── état ─────────────────────────────

#[derive(PartialEq)]
enum CapState {
    Pending,
    Done,
    Failed,
}

struct Capture {
    output: wl_output::WlOutput,
    name: String,
    lpos: (i32, i32),
    width: u32,
    height: u32,
    stride: u32,
    format: Option<wl_shm::Format>,
    y_invert: bool,
    /// Rotation / miroir de l'écran : la capture arrive dans le sens physique de la dalle.
    transform: wl_output::Transform,
    buffer: Option<Buffer>,
    /// Pixels 0xAARRGGBB, ligne par ligne.
    pixels: Vec<u32>,
    state: CapState,
}

struct Overlay {
    layer: LayerSurface,
    cap: usize,
    /// Pixels de capture par unité logique.
    scale: f64,
    configured: bool,
    dirty: bool,
    frame_pending: bool,
    dimmed: Vec<u32>,
}

/// Sélection en pixels de capture, toujours normalisée (l ≤ r, t ≤ b) et dans l'écran.
#[derive(Clone, Copy)]
struct Sel {
    ov: usize,
    l: f64,
    t: f64,
    r: f64,
    b: f64,
}

// Bords saisis lors d'un redimensionnement (0 = intérieur, donc déplacement).
const EDGE_L: u8 = 1;
const EDGE_R: u8 = 2;
const EDGE_T: u8 = 4;
const EDGE_B: u8 = 8;

impl Sel {
    fn at(ov: usize, p: (f64, f64)) -> Self {
        Sel { ov, l: p.0, t: p.1, r: p.0, b: p.1 }
    }

    fn span(ov: usize, a: (f64, f64), b: (f64, f64)) -> Self {
        Sel { ov, l: a.0.min(b.0), t: a.1.min(b.1), r: a.0.max(b.0), b: a.1.max(b.1) }
    }

    /// Translate sans sortir de l'écran (cw × ch) ; renvoie le déplacement appliqué.
    fn translate(&mut self, dx: f64, dy: f64, cw: f64, ch: f64) -> (f64, f64) {
        let dx = dx.clamp(-self.l, (cw - self.r).max(-self.l));
        let dy = dy.clamp(-self.t, (ch - self.b).max(-self.t));
        self.l += dx;
        self.r += dx;
        self.t += dy;
        self.b += dy;
        (dx, dy)
    }

    /// Déplace les bords saisis vers `p` ; si un bord passe de l'autre côté, on inverse.
    fn resize(&mut self, edges: &mut u8, p: (f64, f64)) {
        if *edges & EDGE_L != 0 {
            self.l = p.0;
        }
        if *edges & EDGE_R != 0 {
            self.r = p.0;
        }
        if *edges & EDGE_T != 0 {
            self.t = p.1;
        }
        if *edges & EDGE_B != 0 {
            self.b = p.1;
        }
        if self.l > self.r {
            std::mem::swap(&mut self.l, &mut self.r);
            if *edges & (EDGE_L | EDGE_R) != 0 {
                *edges ^= EDGE_L | EDGE_R;
            }
        }
        if self.t > self.b {
            std::mem::swap(&mut self.t, &mut self.b);
            if *edges & (EDGE_T | EDGE_B) != 0 {
                *edges ^= EDGE_T | EDGE_B;
            }
        }
    }

    /// Partie de la sélection sous `p` : None = dehors, Some(0) = intérieur, sinon bords.
    fn hit(&self, p: (f64, f64), tol: f64) -> Option<u8> {
        if p.0 < self.l - tol || p.0 > self.r + tol || p.1 < self.t - tol || p.1 > self.b + tol {
            return None;
        }
        // Sur une petite sélection, on garde de quoi saisir l'intérieur.
        let tx = tol.min((self.r - self.l) / 3.0);
        let ty = tol.min((self.b - self.t) / 3.0);
        let mut e = 0;
        if p.0 < self.l + tx {
            e |= EDGE_L;
        } else if p.0 > self.r - tx {
            e |= EDGE_R;
        }
        if p.1 < self.t + ty {
            e |= EDGE_T;
        } else if p.1 > self.b - ty {
            e |= EDGE_B;
        }
        Some(e)
    }

    /// Cale la sélection sur des pixels entiers (ceux qui seront capturés).
    fn snap(&mut self) {
        self.l = self.l.floor();
        self.t = self.t.floor();
        self.r = self.r.ceil();
        self.b = self.b.ceil();
    }
}

fn edge_cursor(edges: u8) -> CursorIcon {
    match edges {
        0 => CursorIcon::Move,
        e if e == EDGE_L | EDGE_T => CursorIcon::NwResize,
        e if e == EDGE_R | EDGE_T => CursorIcon::NeResize,
        e if e == EDGE_L | EDGE_B => CursorIcon::SwResize,
        e if e == EDGE_R | EDGE_B => CursorIcon::SeResize,
        EDGE_L => CursorIcon::WResize,
        EDGE_R => CursorIcon::EResize,
        EDGE_T => CursorIcon::NResize,
        _ => CursorIcon::SResize,
    }
}

enum GrabKind {
    /// Nouveau tracé depuis `anchor` ; `had_sel` : une sélection existait avant le clic.
    New { anchor: (f64, f64), had_sel: bool },
    Move,
    Resize(u8),
}

/// Bouton gauche enfoncé.
struct Grab {
    kind: GrabKind,
    press: (f64, f64),
    moved: bool,
}

enum Outcome {
    Cancel,
    Region { cap: usize, x: u32, y: u32, w: u32, h: u32 },
}

struct App {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    compositor: CompositorState,
    shm: Shm,
    cap_pool: SlotPool,
    ov_pool: Option<SlotPool>,
    caps: Vec<Capture>,
    overlays: Vec<Overlay>,
    pointer: Option<ThemedPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    hover: Option<(usize, f64, f64)>,
    sel: Option<Sel>,
    grab: Option<Grab>,
    /// Espace maintenue : le tracé en cours se déplace au lieu de s'agrandir.
    space_held: bool,
    shift_held: bool,
    ctrl_held: bool,
    /// Instant (ms, horloge du compositeur) d'un clic simple dans la sélection, pour le double-clic.
    last_tap: Option<u32>,
    /// Curseur affiché (None = à redéfinir, p. ex. après une entrée du pointeur).
    cursor: Option<CursorIcon>,
    /// Répétition clavier (wl_keyboard.repeat_info) : délai et intervalle.
    repeat_delay: Duration,
    repeat_interval: Option<Duration>,
    /// Touche fléchée maintenue et prochaine répétition.
    repeat: Option<(u32, Instant)>,
    /// --quick : le tracé est capturé dès le relâchement.
    quick: bool,
    /// Outil courant : Adjust (ajuster la sélection) ou Pixelate.
    tool: Button,
    /// Zones pixellisées, en pixels de capture de leur écran.
    masks: Vec<Sel>,
    /// Zone en cours de tracé et son point de départ.
    mask_drag: Option<(Sel, (f64, f64))>,
    outcome: Option<Outcome>,
}

struct Ignore;
struct FrameData(usize);

impl Dispatch2<ZwlrScreencopyManagerV1, App> for Ignore {
    fn event(&self, _: &mut App, _: &ZwlrScreencopyManagerV1, _: zwlr_screencopy_manager_v1::Event, _: &Connection, _: &QueueHandle<App>) {}
}

fn supported(f: wl_shm::Format) -> bool {
    use wl_shm::Format::*;
    matches!(f, Argb8888 | Xrgb8888 | Abgr8888 | Xbgr8888)
}

impl Dispatch2<ZwlrScreencopyFrameV1, App> for FrameData {
    fn event(
        &self,
        app: &mut App,
        frame: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        use zwlr_screencopy_frame_v1::Event as E;
        let i = self.0;
        match event {
            E::Buffer { format, width, height, stride } => {
                let cap = &mut app.caps[i];
                if let WEnum::Value(f) = format {
                    if cap.format.is_none() && supported(f) {
                        cap.format = Some(f);
                        cap.width = width;
                        cap.height = height;
                        cap.stride = stride;
                    }
                }
                if frame.version() < 3 {
                    app.start_copy(i, frame);
                }
            }
            E::BufferDone => app.start_copy(i, frame),
            E::Flags { flags } => {
                if let WEnum::Value(fl) = flags {
                    app.caps[i].y_invert = fl.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
                }
            }
            E::Ready { .. } => {
                app.finish_copy(i);
                frame.destroy();
            }
            E::Failed => {
                app.caps[i].state = CapState::Failed;
                frame.destroy();
            }
            _ => {}
        }
    }
}

impl App {
    fn start_copy(&mut self, i: usize, frame: &ZwlrScreencopyFrameV1) {
        let cap = &mut self.caps[i];
        if cap.buffer.is_some() || cap.state != CapState::Pending {
            return;
        }
        let Some(format) = cap.format else {
            eprintln!("pishot : aucun format de pixels pris en charge pour {}", cap.name);
            cap.state = CapState::Failed;
            frame.destroy();
            return;
        };
        match self.cap_pool.create_buffer(cap.width as i32, cap.height as i32, cap.stride as i32, format) {
            Ok((buffer, _)) => {
                frame.copy(buffer.wl_buffer());
                cap.buffer = Some(buffer);
            }
            Err(e) => {
                eprintln!("pishot : tampon de capture impossible : {e}");
                cap.state = CapState::Failed;
                frame.destroy();
            }
        }
    }

    fn finish_copy(&mut self, i: usize) {
        let cap = &mut self.caps[i];
        let Some(buffer) = cap.buffer.take() else { return };
        let Some(data) = buffer.canvas(&mut self.cap_pool) else {
            cap.state = CapState::Failed;
            return;
        };
        let (w, h, stride) = (cap.width as usize, cap.height as usize, cap.stride as usize);
        let bgr = matches!(cap.format, Some(wl_shm::Format::Abgr8888 | wl_shm::Format::Xbgr8888));
        let mut px = Vec::with_capacity(w * h);
        for y in 0..h {
            let sy = if cap.y_invert { h - 1 - y } else { y };
            let row = &data[sy * stride..sy * stride + w * 4];
            for c in row.chunks_exact(4) {
                let v = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                let v = if bgr { (v & 0x0000FF00) | ((v & 0xFF) << 16) | ((v >> 16) & 0xFF) } else { v };
                // Fond opaque (formats X… et compositeurs qui laissent l'alpha à 0).
                px.push(v | 0xFF000000);
            }
        }
        let (px, w, h) = to_logical(&px, w, h, cap.transform);
        cap.pixels = px;
        cap.width = w as u32;
        cap.height = h as u32;
        cap.state = CapState::Done;
    }

    fn overlay_of(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.overlays.iter().position(|o| o.layer.wl_surface() == surface)
    }

    fn request_redraw(&mut self, i: usize, qh: &QueueHandle<Self>) {
        let Some(ov) = self.overlays.get_mut(i) else { return };
        ov.dirty = true;
        if ov.configured && !ov.frame_pending {
            self.draw(i, qh);
        }
    }

    /// Dimensions (en pixels de capture) de l'écran de l'overlay `ov`.
    fn screen_size(&self, ov: usize) -> (f64, f64) {
        let cap = &self.caps[self.overlays[ov].cap];
        (cap.width as f64, cap.height as f64)
    }

    fn sel_rect(&self, s: &Sel) -> (u32, u32, u32, u32) {
        let (cw, ch) = self.screen_size(s.ov);
        let x0 = s.l.clamp(0.0, cw).floor() as u32;
        let y0 = s.t.clamp(0.0, ch).floor() as u32;
        let x1 = s.r.clamp(0.0, cw).ceil() as u32;
        let y1 = s.b.clamp(0.0, ch).ceil() as u32;
        (x0, y0, x1 - x0, y1 - y0)
    }

    /// Valide la sélection courante.
    fn confirm(&mut self) {
        if let Some(s) = self.sel {
            let (x, y, w, h) = self.sel_rect(&s);
            if w > 0 && h > 0 {
                self.outcome = Some(Outcome::Region { cap: self.overlays[s.ov].cap, x, y, w, h });
            }
        }
    }

    /// Abandonne la sélection (et le tracé en cours) ; renvoie false s'il n'y avait rien.
    fn clear_selection(&mut self, qh: &QueueHandle<Self>) -> bool {
        self.grab = None;
        self.last_tap = None;
        self.masks.clear();
        self.mask_drag = None;
        self.tool = Button::Adjust;
        match self.sel.take() {
            Some(s) => {
                self.request_redraw(s.ov, qh);
                true
            }
            None => false,
        }
    }

    /// Barre d'outils de l'écran `i`, affichée quand une sélection est posée et qu'on ne
    /// tire rien (ni en --quick).
    fn toolbar(&self, i: usize) -> Option<Toolbar> {
        if self.quick || self.grab.is_some() || self.mask_drag.is_some() || self.outcome.is_some() {
            return None;
        }
        let s = self.sel.filter(|s| s.ov == i)?;
        let ov = self.overlays.get(i)?;
        let cap = &self.caps[ov.cap];
        let (w, h) = (cap.width as i32, cap.height as i32);
        let (rx, ry, rw, rh) = self.sel_rect(&s);
        let rect = (rx as i32, ry as i32, rw as i32, rh as i32);
        let (_, lx, _, lw, _) = label_geom(rect, w, h);
        Some(Toolbar::place(rect, (w, h), lx + lw, ov.scale))
    }

    fn set_tool(&mut self, tool: Button, qh: &QueueHandle<Self>) {
        self.tool = tool;
        self.mask_drag = None;
        self.grab = None;
        self.last_tap = None;
        if let Some(s) = self.sel {
            self.request_redraw(s.ov, qh);
        }
    }

    /// Retire la dernière zone pixellisée.
    fn undo(&mut self, qh: &QueueHandle<Self>) {
        if let Some(m) = self.masks.pop() {
            self.request_redraw(m.ov, qh);
        }
    }

    fn press_button(&mut self, b: Button, qh: &QueueHandle<Self>) {
        match b {
            Button::Adjust | Button::Pixelate => self.set_tool(b, qh),
            Button::Undo => self.undo(qh),
            Button::Confirm => self.confirm(),
        }
    }

    fn wanted_cursor(&self) -> CursorIcon {
        if self.mask_drag.is_some() {
            return CursorIcon::Crosshair;
        }
        if let Some((i, x, y)) = self.hover {
            if self.grab.is_none() && self.toolbar(i).is_some_and(|tb| tb.contains((x, y))) {
                return CursorIcon::Default;
            }
            if self.tool == Button::Pixelate {
                let inside = self.sel.is_some_and(|s| s.ov == i && s.hit((x, y), 0.0).is_some());
                return if inside { CursorIcon::Crosshair } else { CursorIcon::NotAllowed };
            }
        }
        if let Some(g) = &self.grab {
            return match g.kind {
                _ if self.space_held => CursorIcon::Move,
                GrabKind::Move => CursorIcon::Move,
                GrabKind::Resize(e) => edge_cursor(e),
                GrabKind::New { .. } => CursorIcon::Crosshair,
            };
        }
        if let (Some((i, x, y)), Some(s)) = (self.hover, self.sel)
            && s.ov == i
            && let Some(ov) = self.overlays.get(i)
            && let Some(e) = s.hit((x, y), HANDLE_TOL * ov.scale)
        {
            return edge_cursor(e);
        }
        CursorIcon::Crosshair
    }

    fn update_cursor(&mut self, conn: &Connection) {
        // Sélection terminée : les overlays sont retirés, il n'y a plus rien à afficher.
        if self.outcome.is_some() {
            return;
        }
        let icon = self.wanted_cursor();
        if self.cursor != Some(icon)
            && let Some(p) = &self.pointer
            && p.set_cursor(conn, icon).is_ok()
        {
            self.cursor = Some(icon);
        }
    }

    /// Flèche : déplace la sélection (Maj : par 10 px) ; avec Ctrl, la redimensionne.
    fn nudge(&mut self, key: u32, qh: &QueueHandle<Self>) {
        let Some(mut s) = self.sel.filter(|_| self.grab.is_none()) else { return };
        let step = if self.shift_held { 10.0 } else { 1.0 };
        let (dx, dy) = match key {
            KEY_LEFT => (-step, 0.0),
            KEY_RIGHT => (step, 0.0),
            KEY_UP => (0.0, -step),
            KEY_DOWN => (0.0, step),
            _ => return,
        };
        let (cw, ch) = self.screen_size(s.ov);
        if self.ctrl_held {
            s.r = (s.r + dx).clamp(s.l + 1.0, cw);
            s.b = (s.b + dy).clamp(s.t + 1.0, ch);
        } else {
            s.translate(dx, dy, cw, ch);
        }
        self.sel = Some(s);
        self.request_redraw(s.ov, qh);
    }

    /// Prochaine échéance de répétition clavier, pour borner l'attente d'événements.
    fn repeat_timeout(&self) -> Option<Duration> {
        self.repeat.map(|(_, next)| next.saturating_duration_since(Instant::now()))
    }

    fn tick_repeat(&mut self, qh: &QueueHandle<Self>) {
        let (Some((key, next)), Some(interval)) = (self.repeat, self.repeat_interval) else { return };
        let now = Instant::now();
        if now >= next {
            self.nudge(key, qh);
            self.repeat = Some((key, now + interval));
        }
    }

    fn draw(&mut self, i: usize, qh: &QueueHandle<Self>) {
        let rect = self.sel.filter(|s| s.ov == i).map(|s| self.sel_rect(&s));
        let editing = self.grab.is_none() && self.mask_drag.is_none();
        let toolbar = self.toolbar(i);
        let tb_hover = toolbar.as_ref().zip(self.hover.filter(|h| h.0 == i)).and_then(|(tb, h)| tb.button_at((h.1, h.2)));
        let masks: Vec<Sel> = self.masks.iter().chain(self.mask_drag.iter().map(|m| &m.0)).filter(|m| m.ov == i).copied().collect();
        let (tool, can_undo, dragging_mask) = (self.tool, !self.masks.is_empty(), self.mask_drag.is_some());
        let hover = self.hover.filter(|h| h.0 == i && self.sel.is_none());
        let ov = &self.overlays[i];
        let ui_scale = ov.scale;
        let cap = &self.caps[ov.cap];
        let (w, h) = (cap.width as i32, cap.height as i32);
        let pool = self.ov_pool.as_mut().unwrap();
        let (buffer, canvas) = match pool.create_buffer(w, h, w * 4, wl_shm::Format::Argb8888) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("pishot : tampon d'affichage impossible : {e}");
                return;
            }
        };
        // SAFETY: mmap aligné sur une page, slots alignés ; u32 n'a pas de valeur invalide.
        let (pre, px, _) = unsafe { canvas.align_to_mut::<u32>() };
        assert!(pre.is_empty());
        let px = &mut px[..(w * h) as usize];
        px.copy_from_slice(&ov.dimmed);

        if let Some((rx, ry, rw, rh)) = rect {
            let (rx, ry, rw, rh) = (rx as i32, ry as i32, rw as i32, rh as i32);
            for y in ry..ry + rh {
                let s = (y * w + rx) as usize;
                px[s..s + rw as usize].copy_from_slice(&cap.pixels[s..s + rw as usize]);
            }
            // Zones pixellisées, limitées à la sélection comme dans le fichier final.
            let sel_u = (rx as u32, ry as u32, rw as u32, rh as u32);
            let block = (annot::BLOCK * ui_scale).round() as usize;
            for m in &masks {
                if let Some(r) = clip_mask(m, sel_u) {
                    annot::pixelate(px, w as usize, r, block);
                }
            }
            if dragging_mask && let Some((x0, y0, x1, y1)) = masks.last().and_then(|m| clip_mask(m, sel_u)) {
                let (x0, y0, x1, y1) = (x0 as i32, y0 as i32, x1 as i32, y1 as i32);
                annot::fill_rect(px, w, h, x0, y0, x1, y0 + 1, ACCENT);
                annot::fill_rect(px, w, h, x0, y1 - 1, x1, y1, ACCENT);
                annot::fill_rect(px, w, h, x0, y0, x0 + 1, y1, ACCENT);
                annot::fill_rect(px, w, h, x1 - 1, y0, x1, y1, ACCENT);
            }
            // Cadre de 2 px autour de la sélection.
            let mut fill = |x0: i32, y0: i32, x1: i32, y1: i32, c: u32| {
                for y in y0.max(0)..y1.min(h) {
                    for x in x0.max(0)..x1.min(w) {
                        px[(y * w + x) as usize] = c;
                    }
                }
            };
            fill(rx - 2, ry - 2, rx + rw + 2, ry, ACCENT);
            fill(rx - 2, ry + rh, rx + rw + 2, ry + rh + 2, ACCENT);
            fill(rx - 2, ry, rx, ry + rh, ACCENT);
            fill(rx + rw, ry, rx + rw + 2, ry + rh, ACCENT);
            // Poignées aux coins et au milieu des bords, une fois le tracé terminé.
            if editing && tool == Button::Adjust {
                let hs = (3.0 * ui_scale).round() as i32;
                let (l, t, r, b) = (rx - 1, ry - 1, rx + rw, ry + rh);
                let (mx, my) = (rx + rw / 2, ry + rh / 2);
                for (cx, cy) in [(l, t), (mx, t), (r, t), (l, my), (r, my), (l, b), (mx, b), (r, b)] {
                    fill(cx - hs - 1, cy - hs - 1, cx + hs + 2, cy + hs + 2, LABEL_BG);
                    fill(cx - hs, cy - hs, cx + hs + 1, cy + hs + 1, ACCENT);
                }
            }
            // Étiquette « L x H » sous la sélection (au-dessus si pas la place).
            let (text, bx, by, bw, bh) = label_geom((rx, ry, rw, rh), w, h);
            fill(bx, by, bx + bw, by + bh, LABEL_BG);
            font::draw_text(px, w, h, bx + 6, by + 5, &text, 2, ACCENT);
            if let Some(tb) = &toolbar {
                tb.draw(px, w, h, tool, tb_hover, can_undo, ACCENT, LABEL_BG);
            }
        } else if let Some((_, hx, hy)) = hover {
            // Repères en croix pour viser.
            let (hx, hy) = (hx as i32, hy as i32);
            if (0..h).contains(&hy) {
                for x in 0..w {
                    px[(hy * w + x) as usize] = ACCENT;
                }
            }
            if (0..w).contains(&hx) {
                for y in 0..h {
                    px[(y * w + hx) as usize] = ACCENT;
                }
            }
        }

        let ov = &mut self.overlays[i];
        let surface = ov.layer.wl_surface();
        surface.damage_buffer(0, 0, w, h);
        surface.frame(qh, FrameCallbackData(surface.clone()));
        if buffer.attach_to(surface).is_ok() {
            ov.layer.commit();
        }
        ov.frame_pending = true;
        ov.dirty = false;
    }

    fn finish_full_output(&mut self, ov: usize) {
        let cap = self.overlays[ov].cap;
        let c = &self.caps[cap];
        self.outcome = Some(Outcome::Region { cap, x: 0, y: 0, w: c.width, h: c.height });
    }
}

/// Étiquette « L x H » de la sélection : texte et boîte (x, y, largeur, hauteur),
/// sous la sélection, ou au-dessus s'il n'y a pas la place.
fn label_geom((rx, ry, rw, rh): (i32, i32, i32, i32), w: i32, h: i32) -> (String, i32, i32, i32, i32) {
    let text = format!("{rw} x {rh}");
    let (bw, bh) = (font::text_width(&text, 2) + 12, font::H * 2 + 10);
    let bx = rx.clamp(0, (w - bw).max(0));
    let by = if ry + rh + 6 + bh <= h { ry + rh + 6 } else { (ry - 6 - bh).max(0) };
    (text, bx, by, bw, bh)
}

/// Intersection d'une zone pixellisée avec la sélection (x0, y0, x1, y1), si elle n'est pas vide.
fn clip_mask(m: &Sel, (rx, ry, rw, rh): (u32, u32, u32, u32)) -> Option<(usize, usize, usize, usize)> {
    let x0 = (m.l.floor().max(0.0) as u32).max(rx);
    let y0 = (m.t.floor().max(0.0) as u32).max(ry);
    let x1 = (m.r.ceil().max(0.0) as u32).min(rx + rw);
    let y1 = (m.b.ceil().max(0.0) as u32).min(ry + rh);
    (x0 < x1 && y0 < y1).then_some((x0 as usize, y0 as usize, x1 as usize, y1 as usize))
}

/// Remet une capture (sens physique de la dalle) dans le sens affiché à l'écran.
///
/// Le compositeur dessine le bureau dans la dalle en lui appliquant la transformation de
/// la sortie (90 = un quart de tour dans le sens antihoraire, « flipped » = miroir
/// horizontal appliqué d'abord) ; on applique l'inverse.
fn to_logical(px: &[u32], bw: usize, bh: usize, t: wl_output::Transform) -> (Vec<u32>, usize, usize) {
    use wl_output::Transform as T;
    let (quarter, flipped) = match t {
        T::Normal => return (px.to_vec(), bw, bh),
        T::_90 => (1, false),
        T::_180 => (2, false),
        T::_270 => (3, false),
        T::Flipped => (0, true),
        T::Flipped90 => (1, true),
        T::Flipped180 => (2, true),
        T::Flipped270 => (3, true),
        _ => return (px.to_vec(), bw, bh),
    };
    let (lw, lh) = if quarter % 2 == 1 { (bh, bw) } else { (bw, bh) };
    let mut out = Vec::with_capacity(lw * lh);
    for y in 0..lh {
        for x in 0..lw {
            let x = if flipped { lw - 1 - x } else { x };
            let (sx, sy) = match quarter {
                0 => (x, y),
                1 => (y, bh - 1 - x),
                2 => (bw - 1 - x, bh - 1 - y),
                _ => (bw - 1 - y, x),
            };
            out.push(px[sy * bw + sx]);
        }
    }
    (out, lw, lh)
}

// ───────────────────────────── handlers SCTK ─────────────────────────────

impl CompositorHandler for App {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: i32) {}
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, qh: &QueueHandle<Self>, surface: &wl_surface::WlSurface, _: u32) {
        if let Some(i) = self.overlay_of(surface) {
            self.overlays[i].frame_pending = false;
            if self.overlays[i].dirty {
                self.draw(i, qh);
            }
        }
    }
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.outcome = Some(Outcome::Cancel);
    }

    fn configure(&mut self, _: &Connection, qh: &QueueHandle<Self>, layer: &LayerSurface, cfg: LayerSurfaceConfigure, _: u32) {
        let Some(i) = self.overlay_of(layer.wl_surface()) else { return };
        let cap_w = self.caps[self.overlays[i].cap].width;
        let lw = if cfg.new_size.0 > 0 { cfg.new_size.0 } else { cap_w };
        let ov = &mut self.overlays[i];
        // Écran HiDPI à facteur entier : le tampon reste à la résolution native.
        let factor = (cap_w / lw).max(1);
        if factor > 1 && cap_w % lw == 0 {
            ov.layer.wl_surface().set_buffer_scale(factor as i32);
        }
        ov.scale = cap_w as f64 / lw as f64;
        ov.configured = true;
        self.request_redraw(i, qh);
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, capability: Capability) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = Some(seat.get_keyboard(qh, KbData));
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            let surface = self.compositor.create_surface(qh);
            self.pointer = self
                .seat_state
                .get_pointer_with_theme::<_, ()>(qh, &seat, self.shm.wl_shm(), surface, ThemeSpec::default())
                .ok();
        }
    }
    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, _: Capability) {}
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

struct KbData;

impl Dispatch2<wl_keyboard::WlKeyboard, App> for KbData {
    fn event(&self, app: &mut App, _: &wl_keyboard::WlKeyboard, event: wl_keyboard::Event, conn: &Connection, qh: &QueueHandle<App>) {
        let (key, state) = match event {
            wl_keyboard::Event::Key { key, state: WEnum::Value(state), .. } => (key, state),
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                app.repeat_delay = Duration::from_millis(delay.max(0) as u64);
                app.repeat_interval = (rate > 0).then(|| Duration::from_millis(1000 / rate as u64));
                return;
            }
            wl_keyboard::Event::Leave { .. } => {
                app.repeat = None;
                app.space_held = false;
                app.shift_held = false;
                app.ctrl_held = false;
                return;
            }
            _ => return,
        };
        // Sélection terminée (overlays retirés) : on ignore les touches encore en file.
        if app.outcome.is_some() {
            return;
        }
        let pressed = state == wl_keyboard::KeyState::Pressed;
        match key {
            KEY_SPACE => app.space_held = pressed,
            KEY_LSHIFT | KEY_RSHIFT => app.shift_held = pressed,
            KEY_LCTRL | KEY_RCTRL => app.ctrl_held = pressed,
            KEY_LEFT | KEY_RIGHT | KEY_UP | KEY_DOWN => {
                if pressed {
                    app.nudge(key, qh);
                    app.repeat = Some((key, Instant::now() + app.repeat_delay));
                } else if app.repeat.is_some_and(|(k, _)| k == key) {
                    app.repeat = None;
                }
            }
            KEY_ESC if pressed && app.tool == Button::Pixelate => app.set_tool(Button::Adjust, qh),
            KEY_ESC if pressed => {
                if !app.clear_selection(qh) {
                    app.outcome = Some(Outcome::Cancel);
                }
            }
            KEY_P if pressed && app.sel.is_some() && !app.quick => {
                let t = if app.tool == Button::Pixelate { Button::Adjust } else { Button::Pixelate };
                app.set_tool(t, qh);
            }
            KEY_BACKSPACE if pressed => app.undo(qh),
            KEY_Z_AZERTY | KEY_Z_QWERTY if pressed && app.ctrl_held => app.undo(qh),
            KEY_ENTER | KEY_KPENTER if pressed => {
                if app.sel.is_some() {
                    app.confirm();
                } else {
                    let ov = app.hover.map(|h| h.0).unwrap_or(0);
                    app.finish_full_output(ov);
                }
            }
            _ => {}
        }
        app.update_cursor(conn);
    }
}

impl PointerHandler for App {
    fn pointer_frame(&mut self, conn: &Connection, qh: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        use PointerEventKind::*;
        for ev in events {
            let Some(i) = self.overlay_of(&ev.surface) else { continue };
            let scale = self.overlays[i].scale;
            let (cw, ch) = self.screen_size(i);
            // Pendant un glisser (grab implicite), le pointeur peut sortir de la surface :
            // on ramène la position dans l'écran.
            let pos = ((ev.position.0 * scale).clamp(0.0, cw), (ev.position.1 * scale).clamp(0.0, ch));
            match ev.kind {
                Enter { .. } => {
                    self.cursor = None;
                    self.hover = Some((i, pos.0, pos.1));
                    self.request_redraw(i, qh);
                }
                Leave { .. } => {
                    self.hover = None;
                    self.request_redraw(i, qh);
                }
                Motion { .. } => {
                    let prev = self.hover.filter(|h| h.0 == i).map(|h| (h.1, h.2));
                    self.hover = Some((i, pos.0, pos.1));
                    if let (Some((m, anchor)), Some(s)) = (self.mask_drag.as_mut(), self.sel.filter(|s| s.ov == i))
                        && m.ov == i
                    {
                        // La zone reste dans la sélection.
                        let p = (pos.0.clamp(s.l, s.r), pos.1.clamp(s.t, s.b));
                        *m = Sel::span(i, *anchor, p);
                    }
                    if let (Some(g), Some(s)) = (self.grab.as_mut(), self.sel.as_mut().filter(|s| s.ov == i)) {
                        let (dx, dy) = prev.map_or((0.0, 0.0), |p| (pos.0 - p.0, pos.1 - p.1));
                        if (pos.0 - g.press.0).hypot(pos.1 - g.press.1) > 3.0 * scale {
                            g.moved = true;
                        }
                        match &mut g.kind {
                            // Espace maintenue : on translate le rectangle sans sortir de l'écran.
                            GrabKind::New { anchor, .. } if self.space_held => {
                                let (dx, dy) = s.translate(dx, dy, cw, ch);
                                *anchor = (anchor.0 + dx, anchor.1 + dy);
                            }
                            GrabKind::Resize(_) if self.space_held => {
                                s.translate(dx, dy, cw, ch);
                            }
                            GrabKind::Move => {
                                s.translate(dx, dy, cw, ch);
                            }
                            GrabKind::New { anchor, .. } => *s = Sel::span(i, *anchor, pos),
                            GrabKind::Resize(edges) => s.resize(edges, pos),
                        }
                    }
                    self.request_redraw(i, qh);
                }
                Press { button: BTN_LEFT, time, .. } => {
                    if let Some(tb) = self.toolbar(i).filter(|tb| tb.contains(pos)) {
                        if let Some(b) = tb.button_at(pos) {
                            self.press_button(b, qh);
                        }
                        continue;
                    }
                    if self.tool == Button::Pixelate {
                        if self.sel.is_some_and(|s| s.ov == i && s.hit(pos, 0.0).is_some()) {
                            self.mask_drag = Some((Sel::at(i, pos), pos));
                            self.request_redraw(i, qh);
                        }
                        continue;
                    }
                    let hit = self.sel.filter(|s| s.ov == i).and_then(|s| s.hit(pos, HANDLE_TOL * scale));
                    let double = hit == Some(0) && self.last_tap.is_some_and(|t| time.wrapping_sub(t) <= DOUBLE_CLICK_MS);
                    self.last_tap = None;
                    let kind = match hit {
                        _ if double => {
                            self.confirm();
                            continue;
                        }
                        Some(0) => GrabKind::Move,
                        Some(e) => GrabKind::Resize(e),
                        None => {
                            let old = self.sel.replace(Sel::at(i, pos));
                            if let Some(o) = old.filter(|o| o.ov != i) {
                                self.request_redraw(o.ov, qh);
                            }
                            GrabKind::New { anchor: pos, had_sel: old.is_some() }
                        }
                    };
                    self.grab = Some(Grab { kind, press: pos, moved: false });
                    self.request_redraw(i, qh);
                }
                Press { button: BTN_RIGHT, .. } if self.tool == Button::Pixelate => self.set_tool(Button::Adjust, qh),
                Press { button: BTN_RIGHT, .. } => {
                    if !self.clear_selection(qh) {
                        self.outcome = Some(Outcome::Cancel);
                    }
                }
                Release { button: BTN_LEFT, .. } if self.mask_drag.is_some() => {
                    let (mut m, _) = self.mask_drag.take().unwrap();
                    m.snap();
                    let (_, _, mw, mh) = self.sel_rect(&m);
                    if mw >= 2 && mh >= 2 {
                        self.masks.push(m);
                    }
                    self.request_redraw(i, qh);
                }
                Release { button: BTN_LEFT, time, .. } => {
                    let Some(g) = self.grab.take() else { continue };
                    let Some(mut s) = self.sel else { continue };
                    s.snap();
                    self.sel = Some(s);
                    let (_, _, w, h) = self.sel_rect(&s);
                    match g.kind {
                        GrabKind::New { had_sel, .. } if w < 3 || h < 3 => {
                            self.sel = None;
                            // Simple clic : écran entier sous le pointeur
                            // (ou simple abandon s'il y avait déjà une sélection).
                            if !had_sel {
                                self.finish_full_output(s.ov);
                            }
                        }
                        GrabKind::New { .. } if self.quick => self.confirm(),
                        GrabKind::Move if !g.moved => self.last_tap = Some(time),
                        _ => {}
                    }
                    self.request_redraw(s.ov, qh);
                }
                _ => {}
            }
        }
        self.update_cursor(conn);
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(App);
delegate_dispatch2!(App);

// ───────────────────────────── image & sorties ─────────────────────────────

struct Image {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

fn crop(cap: &Capture, x: u32, y: u32, w: u32, h: u32) -> Image {
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for row in y..y + h {
        let s = (row * cap.width + x) as usize;
        for &p in &cap.pixels[s..s + w as usize] {
            rgba.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8, 0xFF]);
        }
    }
    Image { width: w, height: h, rgba }
}

/// Assemble toutes les sorties selon leur position logique (facteur d'échelle 1 supposé).
fn compose(caps: &[Capture]) -> Option<Image> {
    let done: Vec<&Capture> = caps.iter().filter(|c| c.state == CapState::Done).collect();
    if done.len() == 1 {
        return Some(crop(done[0], 0, 0, done[0].width, done[0].height));
    }
    let x0 = done.iter().map(|c| c.lpos.0).min()?;
    let y0 = done.iter().map(|c| c.lpos.1).min()?;
    let x1 = done.iter().map(|c| c.lpos.0 + c.width as i32).max()?;
    let y1 = done.iter().map(|c| c.lpos.1 + c.height as i32).max()?;
    let (w, h) = ((x1 - x0) as u32, (y1 - y0) as u32);
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for c in done {
        let (ox, oy) = ((c.lpos.0 - x0) as u32, (c.lpos.1 - y0) as u32);
        let part = crop(c, 0, 0, c.width, c.height);
        for row in 0..c.height {
            let d = (((oy + row) * w + ox) * 4) as usize;
            let s = (row * c.width * 4) as usize;
            rgba[d..d + (c.width * 4) as usize].copy_from_slice(&part.rgba[s..s + (c.width * 4) as usize]);
        }
    }
    Some(Image { width: w, height: h, rgba })
}

fn encode_png(img: &Image) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, img.width, img.height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut w = enc.write_header().map_err(|e| e.to_string())?;
        w.write_image_data(&img.rgba).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

fn capture_dir() -> PathBuf {
    if let Some(d) = env::var_os("PISHOT_DIR") {
        return PathBuf::from(d);
    }
    Path::new(&env::var_os("HOME").unwrap_or_default()).join(DEFAULT_DIR)
}

fn default_path() -> PathBuf {
    let stamp = Command::new("date")
        .arg("+%Y-%m-%d_%H-%M-%S")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "capture".into());
    let dir = capture_dir();
    let mut path = dir.join(format!("capture_{stamp}.png"));
    let mut n = 1;
    while path.exists() {
        path = dir.join(format!("capture_{stamp}-{n}.png"));
        n += 1;
    }
    path
}

/// Copie l'image et, s'il y a un fichier, son chemin. Sans wlr-data-control,
/// repli sur wl-copy (chemin seul s'il y a un fichier, sinon l'image).
fn copy_to_clipboard(png: &[u8], path: Option<&Path>, data_control: bool) -> Result<(), String> {
    if data_control {
        return clip::spawn(png, path);
    }
    if let Some(p) = path {
        let mut child = Command::new("wl-copy").stdin(Stdio::piped()).spawn().map_err(|e| format!("wl-copy : {e}"))?;
        child.stdin.take().unwrap().write_all(p.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
        child.wait().map_err(|e| e.to_string())?;
        return Ok(());
    }
    let mut child = Command::new("wl-copy")
        .args(["--type", "image/png"])
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("wl-copy : {e}"))?;
    child.stdin.take().unwrap().write_all(png).map_err(|e| e.to_string())?;
    child.wait().map_err(|e| e.to_string())?;
    Ok(())
}

fn notify(summary: &str, body: &str, icon: Option<&Path>) {
    let mut cmd = Command::new("notify-send");
    cmd.args(["-a", "PiShot", "-t", "4000"]);
    if let Some(p) = icon {
        cmd.arg("-i").arg(p);
    }
    // Lancée sans attendre : notify-send peut bloquer s'il n'y a pas de démon.
    let _ = cmd.arg(summary).arg(body).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
}

/// Signale un échec à l'écran : lancé depuis un raccourci, pishot n'a pas de terminal.
fn notify_error(body: &str) {
    let _ = Command::new("notify-send")
        .args(["-a", "PiShot", "-u", "critical", "-i", "dialog-error", "Capture d'écran impossible", body])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

// ───────────────────────────── main ─────────────────────────────

/// Comme `blocking_dispatch`, mais rend la main au bout de `timeout` (None = sans limite).
fn dispatch_timeout(conn: &Connection, queue: &mut EventQueue<App>, app: &mut App, timeout: Option<Duration>) -> Result<(), String> {
    let err = |e: &dyn std::fmt::Display| e.to_string();
    if queue.dispatch_pending(app).map_err(|e| err(&e))? > 0 {
        return Ok(());
    }
    conn.flush().map_err(|e| err(&e))?;
    if let Some(guard) = queue.prepare_read() {
        let fd = guard.connection_fd();
        let mut fds = [PollFd::new(&fd, PollFlags::IN | PollFlags::ERR)];
        let ts = timeout.map(|d| Timespec { tv_sec: d.as_secs() as _, tv_nsec: d.subsec_nanos() as _ });
        let ready = match poll(&mut fds, ts.as_ref()) {
            Ok(n) => n,
            Err(Errno::INTR) => 0,
            Err(e) => return Err(e.to_string()),
        };
        if ready > 0 {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.to_string()),
            }
        }
    }
    queue.dispatch_pending(app).map_err(|e| err(&e))?;
    Ok(())
}

fn run(opts: &Options) -> Result<bool, String> {
    if opts.delay > 0 {
        thread::sleep(Duration::from_secs(opts.delay));
    }

    let conn = Connection::connect_to_env().map_err(|e| format!("pas de session Wayland : {e}"))?;
    let (globals, mut queue) = registry_queue_init::<App>(&conn).map_err(|e| e.to_string())?;
    let qh = queue.handle();
    let data_control = globals.contents().with_list(|l| l.iter().any(|g| g.interface == clip::MANAGER));

    let compositor = CompositorState::bind(&globals, &qh).map_err(|_| "wl_compositor absent")?;
    let shm = Shm::bind(&globals, &qh).map_err(|_| "wl_shm absent")?;
    let screencopy: ZwlrScreencopyManagerV1 = globals
        .bind(&qh, 1..=3, Ignore)
        .map_err(|_| "le compositeur ne propose pas wlr-screencopy")?;
    let cap_pool = SlotPool::new(1 << 20, &shm).map_err(|e| e.to_string())?;

    let mut app = App {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        compositor,
        shm,
        cap_pool,
        ov_pool: None,
        caps: Vec::new(),
        overlays: Vec::new(),
        pointer: None,
        keyboard: None,
        hover: None,
        sel: None,
        grab: None,
        space_held: false,
        shift_held: false,
        ctrl_held: false,
        last_tap: None,
        cursor: None,
        repeat_delay: Duration::from_millis(600),
        repeat_interval: Some(Duration::from_millis(40)),
        repeat: None,
        quick: opts.quick,
        tool: Button::Adjust,
        masks: Vec::new(),
        mask_drag: None,
        outcome: None,
    };
    queue.roundtrip(&mut app).map_err(|e| e.to_string())?;
    queue.roundtrip(&mut app).map_err(|e| e.to_string())?;

    // 1. Capture de chaque sortie (écran figé).
    let outputs: Vec<_> = app.output_state.outputs().collect();
    if outputs.is_empty() {
        return Err("aucun écran détecté".into());
    }
    for output in outputs {
        let info = app.output_state.info(&output);
        let i = app.caps.len();
        app.caps.push(Capture {
            name: info.as_ref().and_then(|i| i.name.clone()).unwrap_or_else(|| "?".into()),
            lpos: info.as_ref().and_then(|i| i.logical_position).unwrap_or((0, 0)),
            output: output.clone(),
            width: 0,
            height: 0,
            stride: 0,
            format: None,
            y_invert: false,
            transform: info.as_ref().map(|i| i.transform).unwrap_or(wl_output::Transform::Normal),
            buffer: None,
            pixels: Vec::new(),
            state: CapState::Pending,
        });
        screencopy.capture_output(0, &output, &qh, FrameData(i));
    }
    while app.caps.iter().any(|c| c.state == CapState::Pending) {
        queue.blocking_dispatch(&mut app).map_err(|e| e.to_string())?;
    }
    if !app.caps.iter().any(|c| c.state == CapState::Done) {
        return Err("la capture a échoué".into());
    }

    // 2. Sélection (sauf --full).
    let image = if opts.full {
        compose(&app.caps).ok_or("rien à assembler")?
    } else {
        let layer_shell = LayerShell::bind(&globals, &qh).map_err(|_| "wlr-layer-shell absent")?;
        let biggest = app.caps.iter().map(|c| c.width as usize * c.height as usize * 4).max().unwrap_or(0);
        app.ov_pool = Some(SlotPool::new(biggest * 2, &app.shm).map_err(|e| e.to_string())?);
        for (ci, cap) in app.caps.iter().enumerate().filter(|(_, c)| c.state == CapState::Done) {
            let surface = app.compositor.create_surface(&qh);
            let layer = layer_shell.create_layer_surface(&qh, surface, Layer::Overlay, Some("pishot"), Some(&cap.output));
            layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
            layer.commit();
            let dimmed = cap.pixels.iter().map(|p| ((p >> 1) & 0x007F7F7F) | 0xFF000000).collect();
            app.overlays.push(Overlay { layer, cap: ci, scale: 1.0, configured: false, dirty: true, frame_pending: false, dimmed });
        }
        while app.outcome.is_none() {
            let timeout = app.repeat_timeout();
            dispatch_timeout(&conn, &mut queue, &mut app, timeout)?;
            app.tick_repeat(&qh);
        }
        // Zones pixellisées : (capture, zone, échelle) — les overlays vont disparaître.
        let masks: Vec<(usize, Sel, f64)> = app.masks.iter().map(|m| (app.overlays[m.ov].cap, *m, app.overlays[m.ov].scale)).collect();
        // Retire l'overlay avant d'écrire / notifier.
        app.overlays.clear();
        let _ = queue.roundtrip(&mut app);
        match app.outcome.take().unwrap() {
            Outcome::Cancel => return Ok(false),
            Outcome::Region { cap, x, y, w, h } => {
                // Même calcul que l'aperçu : zones limitées à la sélection, même grille.
                let c = &mut app.caps[cap];
                let width = c.width as usize;
                for (_, m, scale) in masks.iter().filter(|(mc, ..)| *mc == cap) {
                    if let Some(r) = clip_mask(m, (x, y, w, h)) {
                        annot::pixelate(&mut c.pixels, width, r, (annot::BLOCK * scale).round() as usize);
                    }
                }
                crop(c, x, y, w, h)
            }
        }
    };

    // 3. Sorties.
    let png = encode_png(&image)?;
    let mut saved: Option<PathBuf> = None;
    match opts.output.as_deref() {
        Some("-") => std::io::stdout().write_all(&png).map_err(|e| e.to_string())?,
        Some(p) => {
            std::fs::write(p, &png).map_err(|e| format!("{p} : {e}"))?;
            saved = Some(std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p)));
        }
        None if opts.save => {
            let path = default_path();
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| format!("{} : {e}", dir.display()))?;
            }
            std::fs::write(&path, &png).map_err(|e| format!("{} : {e}", path.display()))?;
            saved = Some(path);
        }
        None => {}
    }
    let clipped = opts.clipboard && opts.output.as_deref() != Some("-") && match copy_to_clipboard(&png, saved.as_deref(), data_control) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("pishot : presse-papiers indisponible ({e})");
            false
        }
    };
    if let Some(p) = &saved {
        eprintln!("{}", p.display());
    }
    if opts.notify && opts.output.as_deref() != Some("-") {
        let size = format!("{} × {}", image.width, image.height);
        let body = match (&saved, clipped) {
            (Some(p), true) => format!(
                "{size} — {}\n{} dans le presse-papiers",
                p.file_name().unwrap().to_string_lossy(),
                if data_control { "chemin et image copiés" } else { "chemin copié" }
            ),
            (Some(p), false) => format!("{size} — {}", p.file_name().unwrap().to_string_lossy()),
            (None, true) => format!("{size} — copiée dans le presse-papiers"),
            (None, false) => size,
        };
        notify("Capture d'écran", &body, saved.as_deref());
    }
    Ok(true)
}

fn main() {
    let mut argv = env::args().skip(1);
    if argv.next().as_deref() == Some("--serve-clip") {
        if let Err(e) = clip::serve(argv.next()) {
            eprintln!("pishot --serve-clip : {e}");
            std::process::exit(2);
        }
        return;
    }
    let opts = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    if opts.notify {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            default_hook(info);
            let msg = info
                .payload()
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
                .unwrap_or("erreur inconnue");
            let at = info.location().map(|l| format!(" ({}:{})", l.file(), l.line())).unwrap_or_default();
            notify_error(&format!("pishot a planté : {msg}{at}\nDétails : journalctl -t pishot"));
        }));
    }
    match run(&opts) {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("pishot : {e}");
            if opts.notify {
                notify_error(&e);
            }
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sel(l: f64, t: f64, r: f64, b: f64) -> Sel {
        Sel { ov: 0, l, t, r, b }
    }

    #[test]
    fn translate_stays_on_screen() {
        let mut s = sel(10.0, 10.0, 110.0, 60.0);
        assert_eq!(s.translate(-50.0, 5.0, 200.0, 100.0), (-10.0, 5.0));
        assert_eq!((s.l, s.r, s.t, s.b), (0.0, 100.0, 15.0, 65.0));
        assert_eq!(s.translate(500.0, 500.0, 200.0, 100.0), (100.0, 35.0));
        assert_eq!((s.r, s.b), (200.0, 100.0));
    }

    #[test]
    fn translate_full_screen_selection_does_not_panic() {
        let mut s = sel(0.0, 0.0, 200.0, 100.0);
        assert_eq!(s.translate(7.0, -7.0, 200.0, 100.0), (0.0, 0.0));
    }

    #[test]
    fn resize_flips_edge_when_crossing() {
        let mut s = sel(10.0, 10.0, 50.0, 50.0);
        let mut e = EDGE_R | EDGE_B;
        s.resize(&mut e, (5.0, 30.0));
        assert_eq!((s.l, s.t, s.r, s.b), (5.0, 10.0, 10.0, 30.0));
        assert_eq!(e, EDGE_L | EDGE_B);
        // On continue de tirer le même bord (devenu gauche).
        s.resize(&mut e, (2.0, 30.0));
        assert_eq!((s.l, s.r), (2.0, 10.0));
    }

    #[test]
    fn to_logical_orientations() {
        use wl_output::Transform as T;
        // Dalle 3 × 2 :  a b c
        //                d e f
        let px: Vec<u32> = (0..6).collect();
        let (n, w, h) = to_logical(&px, 3, 2, T::Normal);
        assert_eq!((n, w, h), (px.clone(), 3, 2));
        // Un quart de tour dans un sens, puis dans l'autre.
        assert_eq!(to_logical(&px, 3, 2, T::_90), (vec![3, 0, 4, 1, 5, 2], 2, 3));
        assert_eq!(to_logical(&px, 3, 2, T::_270), (vec![2, 5, 1, 4, 0, 3], 2, 3));
        assert_eq!(to_logical(&px, 3, 2, T::_180), (vec![5, 4, 3, 2, 1, 0], 3, 2));
        assert_eq!(to_logical(&px, 3, 2, T::Flipped), (vec![2, 1, 0, 5, 4, 3], 3, 2));
        assert_eq!(to_logical(&px, 3, 2, T::Flipped90), (vec![0, 3, 1, 4, 2, 5], 2, 3));
    }

    #[test]
    fn hit_zones() {
        let s = sel(100.0, 100.0, 300.0, 200.0);
        assert_eq!(s.hit((50.0, 150.0), 8.0), None);
        assert_eq!(s.hit((200.0, 150.0), 8.0), Some(0));
        assert_eq!(s.hit((95.0, 97.0), 8.0), Some(EDGE_L | EDGE_T));
        assert_eq!(s.hit((304.0, 150.0), 8.0), Some(EDGE_R));
        assert_eq!(s.hit((200.0, 205.0), 8.0), Some(EDGE_B));
        // Petite sélection : l'intérieur reste saisissable.
        let small = sel(100.0, 100.0, 109.0, 109.0);
        assert_eq!(small.hit((104.5, 104.5), 8.0), Some(0));
    }
}
