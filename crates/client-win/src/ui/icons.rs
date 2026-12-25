//! Tray icon rendering.
use windows::core::BOOL;
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    Connected,
    Muted,
    Deafened,
    Disconnected,
}

/// What stands in front of a member's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberIcon {
    None,
    Speaking,
    Muted,
    Deafened,
}

impl MemberIcon {
    pub const ALL: [MemberIcon; 4] =
        [MemberIcon::None, MemberIcon::Speaking, MemberIcon::Muted, MemberIcon::Deafened];
}

const GREEN: u32 = 0x27_A844;
const GREY: u32 = 0x8E_8E8E;
const RED: u32 = 0xE5_3935;

/// Distance from `p` to the segment `a`-`b`.
fn to_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
}

/// The colour of `icon` at a point of its 16x16 drawing. The colours show on both the light
/// and the dark background.
fn member_color(icon: MemberIcon, (x, y): (f32, f32)) -> Option<u32> {
    let p = (x, y);
    let microphone = || {
        let ring = (x - 8.0).hypot(y - 7.5);
        to_segment(p, (8.0, 3.6), (8.0, 7.4)) <= 2.5
            || (y >= 7.5 && (3.8..=5.1).contains(&ring))
            || to_segment(p, (8.0, 12.0), (8.0, 14.0)) <= 0.7
            || to_segment(p, (5.6, 14.4), (10.4, 14.4)) <= 0.7
    };
    let headphones = || {
        let ring = (x - 8.0).hypot(y - 8.5);
        (y <= 9.5 && (5.0..=6.4).contains(&ring))
            || to_segment(p, (3.2, 10.2), (3.2, 12.4)) <= 1.9
            || to_segment(p, (12.8, 10.2), (12.8, 12.4)) <= 1.9
    };
    // Crossed out, with a gap so the line stands off the drawing.
    let slash = to_segment(p, (2.2, 2.2), (13.8, 13.8));
    let crossed = |shape: bool| match slash {
        s if s <= 1.0 => Some(RED),
        s if s <= 1.8 => None,
        _ => shape.then_some(GREY),
    };
    match icon {
        MemberIcon::None => None,
        MemberIcon::Speaking => microphone().then_some(GREEN),
        MemberIcon::Muted => crossed(microphone()),
        MemberIcon::Deafened => crossed(headphones()),
    }
}

/// Pixels as in `tray_pixels`, with smooth edges.
pub fn member_pixels(icon: MemberIcon, size: u32) -> Vec<u32> {
    const SUB: u32 = 4;
    let step = 16.0 / (size * SUB) as f32;
    let pixel = |px: u32, py: u32| {
        let samples = (0..SUB * SUB).filter_map(|i| {
            let (sx, sy) = (px * SUB + i % SUB, py * SUB + i / SUB);
            member_color(icon, ((sx as f32 + 0.5) * step, (sy as f32 + 0.5) * step))
        });
        // The most frequent colour, as opaque as the part of the pixel that is covered.
        let (mut covered, mut red, mut other) = (0u32, 0u32, None);
        for c in samples {
            covered += 1;
            if c == RED {
                red += 1;
            } else {
                other = Some(c);
            }
        }
        let rgb = other.filter(|_| red * 2 < covered).unwrap_or(RED);
        if covered == 0 { 0 } else { (covered * 255 / (SUB * SUB)) << 24 | rgb }
    };
    (0..size * size).map(|i| pixel(i % size, i / size)).collect()
}

/// Fills a disc of radius `r` around (`cx`, `cy`), sampled at pixel centres.
fn disc(px: &mut [u32], size: u32, cx: f32, cy: f32, r: f32, argb: u32) {
    for y in 0..size {
        for x in 0..size {
            let (dx, dy) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
            if dx * dx + dy * dy <= r * r {
                px[(y * size + x) as usize] = argb;
            }
        }
    }
}

/// BGRA pixels (0xAARRGGBB): a status disc (green connected, red muted, dark red deafened,
/// grey disconnected), optionally with an orange unread-chat dot top-right; transparent elsewhere.
pub fn tray_pixels(state: TrayState, badge: bool, size: u32) -> Vec<u32> {
    let mut px = vec![0u32; (size * size) as usize];
    let colour = match state {
        TrayState::Connected => 0xFF2E_CC40,
        TrayState::Muted => 0xFFE5_3935,
        TrayState::Deafened => 0xFF8B_0000,
        TrayState::Disconnected => 0xFF80_8080,
    };
    let s = size as f32;
    disc(&mut px, size, s / 2.0, s / 2.0, s / 2.0 - 1.0, colour);
    if badge {
        let r = s / 5.0;
        disc(&mut px, size, s - r - 0.5, r + 0.5, r, 0xFFFF_9800);
    }
    px
}

/// 1 bit per pixel, set where it is transparent; rows are padded to 16 bits. Windows goes by
/// it only when no pixel has any alpha: an empty icon would otherwise be a black square.
fn transparency_mask(pixels: &[u32], size: u32) -> Vec<u8> {
    let row = (size as usize).div_ceil(16) * 2;
    let mut mask = vec![0u8; row * size as usize];
    for (i, _) in pixels.iter().enumerate().filter(|(_, p)| **p >> 24 == 0) {
        let (x, y) = (i % size as usize, i / size as usize);
        mask[y * row + x / 8] |= 0x80 >> (x % 8);
    }
    mask
}

/// Builds an HICON from `tray_pixels` output (caller owns it, DestroyIcon when done).
/// Returns a null icon if Windows refuses.
pub fn make_icon(pixels: &[u32], size: u32) -> HICON {
    assert_eq!(pixels.len(), (size * size) as usize);
    unsafe {
        let color = CreateBitmap(size as i32, size as i32, 1, 32, Some(pixels.as_ptr().cast()));
        let mask_bits = transparency_mask(pixels, size);
        let mask = CreateBitmap(size as i32, size as i32, 1, 1, Some(mask_bits.as_ptr().cast()));
        let info = ICONINFO {
            fIcon: BOOL(1),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        };
        let icon = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_icons_are_told_apart_at_the_smallest_size() {
        let s = 16;
        let has = |icon, rgb: u32| member_pixels(icon, s).iter().filter(|&&p| p >> 24 > 0x80 && p & 0xFF_FFFF == rgb).count();
        assert!(member_pixels(MemberIcon::None, s).iter().all(|&p| p == 0));
        // Speaking is green and not crossed out; the other two are, in red.
        assert!(has(MemberIcon::Speaking, GREEN) > 20 && has(MemberIcon::Speaking, RED) == 0);
        for icon in [MemberIcon::Muted, MemberIcon::Deafened] {
            assert!(has(icon, RED) > 10 && has(icon, GREY) > 15 && has(icon, GREEN) == 0, "{icon:?}");
        }
        assert_ne!(member_pixels(MemberIcon::Muted, s), member_pixels(MemberIcon::Deafened, s));
    }

    #[test]
    fn transparent_pixels_are_masked_out() {
        assert_eq!(transparency_mask(&[0; 4], 2), [0xC0, 0, 0xC0, 0]);
        assert_eq!(transparency_mask(&[0xFF00_0000, 0, 0, 0x0100_0000], 2), [0x40, 0, 0x80, 0]);
    }

    #[test]
    fn tray_pixels_states_differ_and_badge_is_drawn() {
        let s = 16u32;
        let states = [
            TrayState::Connected,
            TrayState::Muted,
            TrayState::Deafened,
            TrayState::Disconnected,
        ];
        let px: Vec<_> = states.iter().map(|&st| tray_pixels(st, false, s)).collect();
        for p in &px {
            assert_eq!(p.len(), 256);
            assert_eq!(p[0] >> 24, 0, "corner must be transparent");
            assert_eq!(p[(8 * s + 8) as usize] >> 24, 0xFF, "centre must be opaque");
        }
        for i in 0..4 {
            for j in i + 1..4 {
                assert_ne!(px[i], px[j]);
            }
        }
        let with = tray_pixels(TrayState::Connected, true, s);
        assert_ne!(with, px[0]);
        // Badge sits top-right: that region changes, the bottom-left does not.
        let idx = |x: u32, y: u32| (y * s + x) as usize;
        assert_ne!(with[idx(13, 2)], px[0][idx(13, 2)]);
        assert_eq!(with[idx(2, 13)], px[0][idx(2, 13)]);
    }
}
