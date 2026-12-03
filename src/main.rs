//! PiShot — capture d'écran Wayland (wlroots/labwc), sélection rectangulaire par défaut.
//!
//! Capture native via wlr-screencopy, écran figé pendant la sélection (overlay layer-shell),
//! puis PNG enregistré + copié dans le presse-papiers (wl-copy).

mod font;

use std::{
    env,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::Duration,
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
    Connection, Proxy, QueueHandle, WEnum,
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
}

const USAGE: &str = "\
pishot — capture d'écran (sélection par défaut)

Usage : pishot [options]

  -f, --full          écran(s) entier(s), sans sélection
  -o, --output FICH   enregistrer dans FICH (« - » = sortie standard)
  -d, --delay N       attendre N secondes avant la capture
      --no-clip       ne pas copier dans le presse-papiers
      --no-save       ne pas enregistrer de fichier (presse-papiers seul)
      --no-notify     pas de notification
  -h, --help          cette aide

Sélection : glisser à la souris · clic simple ou Entrée = écran entier
            Échap ou clic droit = annuler
Dossier   : $PISHOT_DIR, sinon ~/Partage/Captures";

fn parse_args() -> Result<Options, String> {
    let mut o = Options { full: false, output: None, delay: 0, clipboard: true, save: true, notify: true };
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

struct Drag {
    ov: usize,
    start: (f64, f64),
    cur: (f64, f64),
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
    drag: Option<Drag>,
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
        cap.pixels = px;
        cap.state = CapState::Done;
    }

    fn overlay_of(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.overlays.iter().position(|o| o.layer.wl_surface() == surface)
    }

    fn request_redraw(&mut self, i: usize, qh: &QueueHandle<Self>) {
        let ov = &mut self.overlays[i];
        ov.dirty = true;
        if ov.configured && !ov.frame_pending {
            self.draw(i, qh);
        }
    }

    fn drag_rect(&self, d: &Drag) -> (u32, u32, u32, u32) {
        let cap = &self.caps[self.overlays[d.ov].cap];
        let clamp = |v: f64, max: u32| v.max(0.0).min(max as f64);
        let x0 = clamp(d.start.0.min(d.cur.0), cap.width).floor() as u32;
        let y0 = clamp(d.start.1.min(d.cur.1), cap.height).floor() as u32;
        let x1 = clamp(d.start.0.max(d.cur.0), cap.width).ceil() as u32;
        let y1 = clamp(d.start.1.max(d.cur.1), cap.height).ceil() as u32;
        (x0, y0, x1 - x0, y1 - y0)
    }

    fn draw(&mut self, i: usize, qh: &QueueHandle<Self>) {
        let rect = self.drag.as_ref().filter(|d| d.ov == i).map(|d| self.drag_rect(d));
        let hover = self.hover.filter(|h| h.0 == i && self.drag.is_none());
        let ov = &self.overlays[i];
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
            // Étiquette « L x H » sous la sélection (au-dessus si pas la place).
            let text = format!("{rw} x {rh}");
            let sc = 2;
            let (tw, th) = (font::text_width(&text, sc), font::H * sc);
            let (bw, bh) = (tw + 12, th + 10);
            let bx = rx.clamp(0, (w - bw).max(0));
            let by = if ry + rh + 6 + bh <= h { ry + rh + 6 } else { (ry - 6 - bh).max(0) };
            fill(bx, by, bx + bw, by + bh, LABEL_BG);
            font::draw_text(px, w, h, bx + 6, by + 5, &text, sc, ACCENT);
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
    fn event(&self, app: &mut App, _: &wl_keyboard::WlKeyboard, event: wl_keyboard::Event, _: &Connection, qh: &QueueHandle<App>) {
        let wl_keyboard::Event::Key { key, state: WEnum::Value(wl_keyboard::KeyState::Pressed), .. } = event else {
            return;
        };
        match key {
            KEY_ESC => {
                if let Some(d) = app.drag.take() {
                    app.request_redraw(d.ov, qh);
                } else {
                    app.outcome = Some(Outcome::Cancel);
                }
            }
            KEY_ENTER | KEY_KPENTER => {
                let ov = app.hover.map(|h| h.0).unwrap_or(0);
                app.finish_full_output(ov);
            }
            _ => {}
        }
    }
}

impl PointerHandler for App {
    fn pointer_frame(&mut self, conn: &Connection, qh: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        use PointerEventKind::*;
        for ev in events {
            let Some(i) = self.overlay_of(&ev.surface) else { continue };
            let s = self.overlays[i].scale;
            let pos = (ev.position.0 * s, ev.position.1 * s);
            match ev.kind {
                Enter { .. } => {
                    if let Some(p) = &self.pointer {
                        let _ = p.set_cursor(conn, CursorIcon::Crosshair);
                    }
                    self.hover = Some((i, pos.0, pos.1));
                    self.request_redraw(i, qh);
                }
                Leave { .. } => {
                    self.hover = None;
                    self.request_redraw(i, qh);
                }
                Motion { .. } => {
                    self.hover = Some((i, pos.0, pos.1));
                    if let Some(d) = self.drag.as_mut().filter(|d| d.ov == i) {
                        d.cur = pos;
                    }
                    self.request_redraw(i, qh);
                }
                Press { button: BTN_LEFT, .. } => {
                    self.drag = Some(Drag { ov: i, start: pos, cur: pos });
                    self.request_redraw(i, qh);
                }
                Press { button: BTN_RIGHT, .. } => {
                    if let Some(d) = self.drag.take() {
                        self.request_redraw(d.ov, qh);
                    } else {
                        self.outcome = Some(Outcome::Cancel);
                    }
                }
                Release { button: BTN_LEFT, .. } => {
                    if let Some(d) = self.drag.take() {
                        let (x, y, w, h) = self.drag_rect(&d);
                        if w >= 3 && h >= 3 {
                            self.outcome = Some(Outcome::Region { cap: self.overlays[d.ov].cap, x, y, w, h });
                        } else {
                            // Simple clic : écran entier sous le pointeur.
                            self.finish_full_output(d.ov);
                        }
                    }
                }
                _ => {}
            }
        }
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

fn copy_to_clipboard(png: &[u8]) -> Result<(), String> {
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

// ───────────────────────────── main ─────────────────────────────

fn run(opts: &Options) -> Result<bool, String> {
    if opts.delay > 0 {
        thread::sleep(Duration::from_secs(opts.delay));
    }

    let conn = Connection::connect_to_env().map_err(|e| format!("pas de session Wayland : {e}"))?;
    let (globals, mut queue) = registry_queue_init::<App>(&conn).map_err(|e| e.to_string())?;
    let qh = queue.handle();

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
        drag: None,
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
            queue.blocking_dispatch(&mut app).map_err(|e| e.to_string())?;
        }
        // Retire l'overlay avant d'écrire / notifier.
        app.overlays.clear();
        let _ = queue.roundtrip(&mut app);
        match app.outcome.take().unwrap() {
            Outcome::Cancel => return Ok(false),
            Outcome::Region { cap, x, y, w, h } => crop(&app.caps[cap], x, y, w, h),
        }
    };

    // 3. Sorties.
    let png = encode_png(&image)?;
    let mut saved: Option<PathBuf> = None;
    match opts.output.as_deref() {
        Some("-") => std::io::stdout().write_all(&png).map_err(|e| e.to_string())?,
        Some(p) => {
            std::fs::write(p, &png).map_err(|e| format!("{p} : {e}"))?;
            saved = Some(PathBuf::from(p));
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
    let clipped = opts.clipboard && opts.output.as_deref() != Some("-") && match copy_to_clipboard(&png) {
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
            (Some(p), true) => format!("{size} — {}\ncopiée dans le presse-papiers", p.file_name().unwrap().to_string_lossy()),
            (Some(p), false) => format!("{size} — {}", p.file_name().unwrap().to_string_lossy()),
            (None, true) => format!("{size} — copiée dans le presse-papiers"),
            (None, false) => size,
        };
        notify("Capture d'écran", &body, saved.as_deref());
    }
    Ok(true)
}

fn main() {
    let opts = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    match run(&opts) {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("pishot : {e}");
            std::process::exit(2);
        }
    }
}
