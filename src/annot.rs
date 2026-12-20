//! Annotations : pixellisation de zones et barre d'outils de l'overlay.
//!
//! Tout se fait sur des tampons 0xAARRGGBB (largeur `w`, hauteur `h`), en pixels de capture.

/// Taille des blocs de pixellisation, en pixels logiques.
pub const BLOCK: f64 = 14.0;

/// Pixellise le rectangle [x0, x1[ × [y0, y1[ : chaque bloc prend la couleur moyenne de ses
/// pixels. Les blocs suivent une grille fixe (multiples de `block` depuis le coin de
/// l'écran) : deux zones qui se chevauchent donnent le même résultat qu'une seule, et
/// l'aperçu est identique au fichier. Irréversible : l'original n'est pas conservé.
pub fn pixelate(px: &mut [u32], w: usize, (x0, y0, x1, y1): (usize, usize, usize, usize), block: usize) {
    let block = block.max(2);
    let mut by = y0 - y0 % block;
    while by < y1 {
        let (ya, yb) = (by.max(y0), (by + block).min(y1));
        let mut bx = x0 - x0 % block;
        while bx < x1 {
            let (xa, xb) = (bx.max(x0), (bx + block).min(x1));
            let (mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64);
            for y in ya..yb {
                for &p in &px[y * w + xa..y * w + xb] {
                    r += ((p >> 16) & 0xFF) as u64;
                    g += ((p >> 8) & 0xFF) as u64;
                    b += (p & 0xFF) as u64;
                    n += 1;
                }
            }
            if n > 0 {
                let c = 0xFF000000 | ((r / n) as u32) << 16 | ((g / n) as u32) << 8 | (b / n) as u32;
                for y in ya..yb {
                    px[y * w + xa..y * w + xb].fill(c);
                }
            }
            bx += block;
        }
        by += block;
    }
}

pub fn fill_rect(px: &mut [u32], w: i32, h: i32, x0: i32, y0: i32, x1: i32, y1: i32, c: u32) {
    for y in y0.max(0)..y1.min(h) {
        for x in x0.max(0)..x1.min(w) {
            px[(y * w + x) as usize] = c;
        }
    }
}

/// Segment épais (carrés de côté `t` posés le long du tracé).
fn line(px: &mut [u32], w: i32, h: i32, a: (f64, f64), b: (f64, f64), t: i32, c: u32) {
    let steps = (b.0 - a.0).abs().max((b.1 - a.1).abs()).ceil().max(1.0) as i32;
    for k in 0..=steps {
        let f = k as f64 / steps as f64;
        let x = (a.0 + (b.0 - a.0) * f).round() as i32 - t / 2;
        let y = (a.1 + (b.1 - a.1) * f).round() as i32 - t / 2;
        fill_rect(px, w, h, x, y, x + t, y + t, c);
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Button {
    Adjust,
    Pixelate,
    Undo,
    Confirm,
}

pub const BUTTONS: [Button; 4] = [Button::Adjust, Button::Pixelate, Button::Undo, Button::Confirm];

/// Géométrie de la barre : panneau et boutons, en pixels de capture.
pub struct Toolbar {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub size: i32,
    pub buttons: [(Button, i32, i32); 4],
}

impl Toolbar {
    /// Place la barre sous la sélection (au-dessus si pas la place, sinon dedans, en bas),
    /// alignée à droite et sans recouvrir l'étiquette de taille, qui finit en `label_right`.
    pub fn place(sel: (i32, i32, i32, i32), screen: (i32, i32), label_right: i32, scale: f64) -> Self {
        let (rx, ry, rw, rh) = sel;
        let (sw, sh) = screen;
        let s = |v: f64| (v * scale).round() as i32;
        let (size, gap, sep, pad) = (s(30.0), s(4.0), s(14.0), s(4.0));
        let w = 2 * pad + 4 * size + 2 * gap + sep;
        let h = 2 * pad + size;
        let y = if ry + rh + 6 + h <= sh {
            ry + rh + 6
        } else if ry - 6 - h >= 0 {
            ry - 6 - h
        } else {
            (ry + rh - h - 8).max(0)
        };
        let x = (rx + rw - w).max(label_right + 8).min(sw - w).max(0);
        let mut bx = x + pad;
        let mut buttons = [(Button::Adjust, 0, 0); 4];
        for (k, b) in BUTTONS.iter().enumerate() {
            buttons[k] = (*b, bx, y + pad);
            bx += size + if k == 1 { sep } else { gap };
        }
        Toolbar { x, y, w, h, size, buttons }
    }

    pub fn contains(&self, p: (f64, f64)) -> bool {
        p.0 >= self.x as f64 && p.0 < (self.x + self.w) as f64 && p.1 >= self.y as f64 && p.1 < (self.y + self.h) as f64
    }

    pub fn button_at(&self, p: (f64, f64)) -> Option<Button> {
        self.buttons.iter().find_map(|&(b, x, y)| {
            let inside = p.0 >= x as f64 && p.0 < (x + self.size) as f64 && p.1 >= y as f64 && p.1 < (y + self.size) as f64;
            inside.then_some(b)
        })
    }

    /// `active` : outil en cours ; `hover` : bouton survolé ; `can_undo` : il y a une zone.
    pub fn draw(&self, px: &mut [u32], w: i32, h: i32, active: Button, hover: Option<Button>, can_undo: bool, accent: u32, bg: u32) {
        fill_rect(px, w, h, self.x, self.y, self.x + self.w, self.y + self.h, bg);
        let n = self.size;
        // Séparateur entre les outils et les actions.
        let (_, sx, sy) = self.buttons[2];
        let mid = sx - (self.buttons[2].1 - self.buttons[1].1 - n) / 2 - 1;
        fill_rect(px, w, h, mid, sy + n / 5, mid + 1, sy + n - n / 5, 0xFF444444);
        for &(b, x, y) in &self.buttons {
            let enabled = b != Button::Undo || can_undo;
            let (back, fore) = if b == active {
                (accent, bg)
            } else if hover == Some(b) && enabled {
                (0xFF333333, accent)
            } else {
                (bg, if enabled { accent } else { 0xFF4A4A4A })
            };
            fill_rect(px, w, h, x, y, x + n, y + n, back);
            let f = |v: f64| v * n as f64;
            let (xf, yf) = (x as f64, y as f64);
            let t = (n / 10).max(2);
            match b {
                Button::Adjust => {
                    // Cadre et ses poignées.
                    let (l, tp, r, bt) = (x + n / 4, y + n / 4, x + n - n / 4, y + n - n / 4);
                    fill_rect(px, w, h, l, tp, r, tp + t / 2 + 1, fore);
                    fill_rect(px, w, h, l, bt - t / 2 - 1, r, bt, fore);
                    fill_rect(px, w, h, l, tp, l + t / 2 + 1, bt, fore);
                    fill_rect(px, w, h, r - t / 2 - 1, tp, r, bt, fore);
                    let k = t + 1;
                    for (cx, cy) in [(l, tp), (r, tp), (l, bt), (r, bt)] {
                        fill_rect(px, w, h, cx - k, cy - k, cx + k, cy + k, fore);
                    }
                }
                Button::Pixelate => {
                    // Damier 3 × 3.
                    let cell = (n - n / 2) / 3;
                    let (ox, oy) = (x + (n - 3 * cell) / 2, y + (n - 3 * cell) / 2);
                    for j in 0..3 {
                        for i in 0..3 {
                            if (i + j) % 2 == 0 {
                                fill_rect(px, w, h, ox + i * cell, oy + j * cell, ox + (i + 1) * cell, oy + (j + 1) * cell, fore);
                            }
                        }
                    }
                }
                Button::Undo => {
                    // Flèche vers la gauche.
                    let my = yf + f(0.5);
                    line(px, w, h, (xf + f(0.27), my), (xf + f(0.75), my), t, fore);
                    line(px, w, h, (xf + f(0.27), my), (xf + f(0.45), my - f(0.18)), t, fore);
                    line(px, w, h, (xf + f(0.27), my), (xf + f(0.45), my + f(0.18)), t, fore);
                }
                Button::Confirm => {
                    // Coche.
                    line(px, w, h, (xf + f(0.25), yf + f(0.52)), (xf + f(0.43), yf + f(0.70)), t, fore);
                    line(px, w, h, (xf + f(0.43), yf + f(0.70)), (xf + f(0.76), yf + f(0.30)), t, fore);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixelate_averages_on_fixed_grid() {
        // Écran 4 × 2, blocs de 2 : colonnes 0-1 et 2-3.
        let mut px = vec![0xFF000000, 0xFF0000FF, 0xFF000010, 0xFF000010, 0xFF0000FF, 0xFF000000, 0xFF000010, 0xFF000010];
        pixelate(&mut px, 4, (0, 0, 4, 2), 2);
        assert_eq!(px[0], 0xFF00007F);
        assert_eq!(px[1], 0xFF00007F);
        assert_eq!(px[5], 0xFF00007F);
        assert_eq!(px[2], 0xFF000010);
    }

    #[test]
    fn pixelate_stays_inside_rect() {
        let mut px: Vec<u32> = (0..16).map(|v| 0xFF000000 | v).collect();
        pixelate(&mut px, 4, (1, 1, 3, 3), 4);
        // Hors du rectangle : inchangé.
        assert_eq!(px[0], 0xFF000000);
        assert_eq!(px[3], 0xFF000003);
        assert_eq!(px[15], 0xFF00000F);
        // Dedans : moyenne de 5, 6, 9, 10.
        assert!([5, 6, 9, 10].iter().all(|&i| px[i] == 0xFF000007));
    }

    #[test]
    fn toolbar_below_then_above_then_inside() {
        let below = Toolbar::place((100, 100, 400, 200), (1920, 1080), 200, 1.0);
        assert_eq!(below.y, 306);
        assert_eq!(below.x + below.w, 500);
        let above = Toolbar::place((100, 1000, 400, 70), (1920, 1080), 200, 1.0);
        assert!(above.y + above.h <= 1000);
        let inside = Toolbar::place((0, 0, 1920, 1080), (1920, 1080), 100, 1.0);
        assert!(inside.y + inside.h <= 1080 && inside.y > 0);
        let (b, x, y) = below.buttons[3];
        assert_eq!(below.button_at(((x + 1) as f64, (y + 1) as f64)), Some(b));
        assert_eq!(b, Button::Confirm);
    }
}

#[cfg(test)]
mod preview {
    use super::*;

    /// `PISHOT_PREVIEW=fichier.png cargo test preview` : rendu de la barre pour vérification.
    #[test]
    fn render_preview() {
        let Some(out) = std::env::var_os("PISHOT_PREVIEW") else { return };
        let (w, h) = (360i32, 200i32);
        let mut px: Vec<u32> = (0..w * h).map(|i| {
            let (x, y) = (i % w, i / w);
            0xFF000000 | (((x * 255 / w) as u32) << 16) | (((y * 255 / h) as u32) << 8) | 0x60
        }).collect();
        pixelate(&mut px, w as usize, (20, 20, 160, 90), 14);
        let tb = Toolbar::place((10, 10, 340, 120), (w, h), 120, 1.0);
        tb.draw(&mut px, w, h, Button::Pixelate, Some(Button::Confirm), true, 0xFF00A7FF, 0xFF1B1B1B);
        let mut rgba = Vec::new();
        for p in &px {
            rgba.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, *p as u8, 255]);
        }
        let f = std::fs::File::create(out).unwrap();
        let mut e = png::Encoder::new(f, w as u32, h as u32);
        e.set_color(png::ColorType::Rgba);
        e.write_header().unwrap().write_image_data(&rgba).unwrap();
    }
}
