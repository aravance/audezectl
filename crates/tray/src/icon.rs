//! The tray icon, drawn in code: a headset with a battery bar underneath.
//!
//! Everything is white, to sit with a monochrome panel theme; only a low battery shows colour.
//!
//! Shapes are signed distance functions in a unit square, rendered with one pixel of
//! anti-aliasing at each size the tray may ask for.

/// What the icon shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Look {
    /// `None` hides the battery bar (headset off, no dongle).
    pub battery: Option<u8>,
    pub mic_muted: bool,
    /// Dimmed when the headset cannot be reached.
    pub dimmed: bool,
}

const SIZES: [u32; 3] = [22, 32, 48];

type Rgba = [f32; 4];

const WHITE: Rgba = [1.0, 1.0, 1.0, 1.0];
const WHITE_DIM: Rgba = [1.0, 1.0, 1.0, 0.45];
const TRACK: Rgba = [1.0, 1.0, 1.0, 0.30];
const AMBER: Rgba = [1.0, 0.70, 0.0, 1.0];
const RED: Rgba = [0.96, 0.26, 0.21, 1.0];
/// At or below this the battery bar turns amber.
const LOW_BATTERY: u8 = 40;
/// At or below this it turns red.
const CRITICAL_BATTERY: u8 = 20;

fn ring_top(x: f32, y: f32) -> f32 {
    let (cx, cy, r, half) = (0.5, 0.54, 0.33, 0.055);
    let d = ((x - cx).hypot(y - cy) - r).abs() - half;
    d.max(y - cy) // upper half only; the earcups cover the ends
}

fn rounded_rect(x: f32, y: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let qx = (x - cx).abs() - (hw - r);
    let qy = (y - cy).abs() - (hh - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

fn circle(x: f32, y: f32, cx: f32, cy: f32, r: f32) -> f32 {
    (x - cx).hypot(y - cy) - r
}

fn over(dst: &mut Rgba, src: Rgba, coverage: f32) {
    let a = src[3] * coverage;
    let out_a = a + dst[3] * (1.0 - a);
    if out_a <= 0.0 {
        return;
    }
    for i in 0..3 {
        dst[i] = (src[i] * a + dst[i] * dst[3] * (1.0 - a)) / out_a;
    }
    dst[3] = out_a;
}

fn battery_colour(level: u8) -> Rgba {
    if level <= CRITICAL_BATTERY {
        RED
    } else if level <= LOW_BATTERY {
        AMBER
    } else {
        WHITE
    }
}

/// One square image, ARGB32 in network byte order (what StatusNotifierItem expects).
pub fn render(look: Look, size: u32) -> Vec<u8> {
    let s = size as f32;
    let glyph = if look.dimmed { WHITE_DIM } else { WHITE };
    let bar = (0.10, 0.90, 0.85, 0.95); // x0, x1, y0, y1
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for py in 0..size {
        for px in 0..size {
            let (x, y) = ((px as f32 + 0.5) / s, (py as f32 + 0.5) / s);
            let cover = |d: f32| (0.5 - d * s).clamp(0.0, 1.0);
            let mut c: Rgba = [0.0; 4];
            let band = ring_top(x, y);
            let cups =
                rounded_rect(x, y, 0.19, 0.62, 0.10, 0.16, 0.05).min(rounded_rect(x, y, 0.81, 0.62, 0.10, 0.16, 0.05));
            over(&mut c, glyph, cover(band.min(cups)));
            if let Some(level) = look.battery {
                let (x0, x1, y0, y1) = bar;
                let track =
                    rounded_rect(x, y, (x0 + x1) / 2.0, (y0 + y1) / 2.0, (x1 - x0) / 2.0, (y1 - y0) / 2.0, 0.02);
                over(&mut c, TRACK, cover(track));
                let fill_x1 = x0 + (x1 - x0) * f32::from(level.min(100)) / 100.0;
                let fill = track.max(x - fill_x1);
                over(&mut c, battery_colour(level), cover(fill));
            }
            if look.mic_muted {
                over(&mut c, WHITE, cover(circle(x, y, 0.5, 0.40, 0.12)));
            }
            let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
            out.extend_from_slice(&[byte(c[3]), byte(c[0]), byte(c[1]), byte(c[2])]);
        }
    }
    out
}

pub fn pixmaps(look: Look) -> Vec<ksni::Icon> {
    SIZES.iter().map(|&size| ksni::Icon { width: size as i32, height: size as i32, data: render(look, size) }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(data: &[u8], size: u32, x: f32, y: f32) -> [u8; 4] {
        let (px, py) = ((x * size as f32) as u32, (y * size as f32) as u32);
        let i = ((py * size + px) * 4) as usize;
        [data[i], data[i + 1], data[i + 2], data[i + 3]]
    }

    #[test]
    fn sizes_and_format() {
        let icons = pixmaps(Look { battery: Some(80), mic_muted: false, dimmed: false });
        for (icon, size) in icons.iter().zip(SIZES) {
            assert_eq!((icon.width, icon.height), (size as i32, size as i32));
            assert_eq!(icon.data.len(), (size * size * 4) as usize);
        }
    }

    #[test]
    fn draws_what_it_should() {
        let size = 48;
        let full = render(Look { battery: Some(100), mic_muted: false, dimmed: false }, size);
        // Corners are transparent; the left earcup is opaque white.
        assert_eq!(pixel(&full, size, 0.01, 0.01)[0], 0);
        assert_eq!(pixel(&full, size, 0.19, 0.62), [255, 255, 255, 255]);
        // A full battery bar is white at its right end; an empty one is only the faint track.
        assert_eq!(pixel(&full, size, 0.85, 0.90), [255, 255, 255, 255]);
        let half = render(Look { battery: Some(LOW_BATTERY + 1), mic_muted: false, dimmed: false }, size);
        assert_eq!(pixel(&half, size, 0.15, 0.90), [255, 255, 255, 255]);
        // A low one is amber, a critical one red.
        let low = render(Look { battery: Some(LOW_BATTERY), mic_muted: false, dimmed: false }, size);
        assert_eq!(pixel(&low, size, 0.12, 0.90), [255, 255, 179, 0]);
        let critical = render(Look { battery: Some(CRITICAL_BATTERY), mic_muted: false, dimmed: false }, size);
        let p = pixel(&critical, size, 0.12, 0.90);
        assert!(p[1] > 200 && p[2] < 100 && p[3] < 100, "{p:?}");
        let empty = render(Look { battery: Some(0), mic_muted: false, dimmed: false }, size);
        assert!(pixel(&empty, size, 0.85, 0.90)[0] < 100);
        // No bar at all when the battery is unknown.
        let off = render(Look { battery: None, mic_muted: false, dimmed: true }, size);
        assert_eq!(pixel(&off, size, 0.5, 0.90)[0], 0);
        // The mute dot is white too.
        let muted = render(Look { battery: Some(50), mic_muted: true, dimmed: false }, size);
        assert_eq!(pixel(&muted, size, 0.5, 0.40), [255, 255, 255, 255]);
    }
}
