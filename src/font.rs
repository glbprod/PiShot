//! Police bitmap 5×7 minimale pour afficher la taille de la sélection.

const GLYPHS: &[(char, [u8; 7])] = &[
    ('0', [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E]),
    ('1', [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E]),
    ('2', [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F]),
    ('3', [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E]),
    ('4', [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02]),
    ('5', [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E]),
    ('6', [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E]),
    ('7', [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08]),
    ('8', [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E]),
    ('9', [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C]),
    ('x', [0x00, 0x00, 0x11, 0x0A, 0x04, 0x0A, 0x11]),
    (' ', [0x00; 7]),
];

pub const W: i32 = 5;
pub const H: i32 = 7;
pub const ADVANCE: i32 = 6;

fn glyph(c: char) -> &'static [u8; 7] {
    GLYPHS.iter().find(|(g, _)| *g == c).map(|(_, b)| b).unwrap_or(&GLYPHS[11].1)
}

/// Largeur en pixels d'un texte à l'échelle `scale`.
pub fn text_width(text: &str, scale: i32) -> i32 {
    let n = text.chars().count() as i32;
    if n == 0 { 0 } else { (n * ADVANCE - 1) * scale }
}

/// Dessine `text` dans `buf` (ARGB, largeur `bw`, hauteur `bh`) en (x, y).
pub fn draw_text(buf: &mut [u32], bw: i32, bh: i32, x: i32, y: i32, text: &str, scale: i32, color: u32) {
    for (i, c) in text.chars().enumerate() {
        let gx = x + i as i32 * ADVANCE * scale;
        for (row, bits) in glyph(c).iter().enumerate() {
            for col in 0..W {
                if bits & (0x10 >> col) == 0 {
                    continue;
                }
                for dy in 0..scale {
                    for dx in 0..scale {
                        let px = gx + col * scale + dx;
                        let py = y + row as i32 * scale + dy;
                        if px >= 0 && py >= 0 && px < bw && py < bh {
                            buf[(py * bw + px) as usize] = color;
                        }
                    }
                }
            }
        }
    }
}
