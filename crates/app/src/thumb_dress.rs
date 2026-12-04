//! Thumbnails dressed the way File Explorer dresses them in its grid ([`ThumbnailTreatment`]):
//! film-strip edges on videos, and the type's icon in the corner of anything that isn't a
//! picture, so a video or a Clip Studio file can be told from a photo next to it. Drawn into the
//! fitted picture on a loader thread, so it stays pixel-exact.

use arke_core::thumbs::Thumbnail;

use crate::shell::ThumbnailTreatment;

/// Film strip colour and its holes' colour.
const STRIP: [u8; 3] = [18, 18, 18];
const HOLE: [u8; 3] = [222, 222, 222];

/// `thumb`, fitted to a `tile` px grid cell, with `treatment` drawn in: film-strip edges, and
/// `icon` (the type's icon) in the bottom-right corner.
pub(crate) fn dress(
    mut thumb: Thumbnail,
    tile: u32,
    treatment: ThumbnailTreatment,
    icon: Option<&Thumbnail>,
) -> Thumbnail {
    if treatment.film {
        film_strip(&mut thumb, tile);
    }
    if treatment.type_overlay
        && let Some(icon) = icon
    {
        overlay(&mut thumb, tile, icon);
    }
    thumb
}

/// Width of each film strip: a thirteenth of the grid cell, so tall and wide videos get the
/// same strips.
fn strip_width(tile: u32) -> u32 {
    (tile / 13).max(3)
}

/// Dark strips down the left and right edges with a column of holes, like a frame of film.
fn film_strip(thumb: &mut Thumbnail, tile: u32) {
    let (w, h) = (thumb.width, thumb.height);
    let strip = strip_width(tile);
    if strip * 4 > w || h < 8 {
        return;
    }
    let hole_w = (strip / 2).max(1);
    let hole_h = (strip * 2 / 5).max(1);
    let pitch = (strip * 9 / 10).max(hole_h + 1);
    let holes = h / pitch;
    // Centred: the same margin at the top and bottom.
    let first = (h - holes * pitch + pitch - hole_h) / 2;
    let hole_x = (strip - hole_w) / 2;
    let round = hole_w >= 3 && hole_h >= 3;
    for x0 in [0, w - strip] {
        fill(thumb, x0, 0, strip, h, STRIP);
        for i in 0..holes {
            let y0 = first + i * pitch;
            for y in 0..hole_h {
                for x in 0..hole_w {
                    let corner = (x == 0 || x == hole_w - 1) && (y == 0 || y == hole_h - 1);
                    if !(round && corner) {
                        set(thumb, x0 + hole_x + x, y0 + y, HOLE);
                    }
                }
            }
        }
    }
}

fn fill(thumb: &mut Thumbnail, x0: u32, y0: u32, w: u32, h: u32, rgb: [u8; 3]) {
    for y in y0..y0 + h {
        for x in x0..x0 + w {
            set(thumb, x, y, rgb);
        }
    }
}

fn set(thumb: &mut Thumbnail, x: u32, y: u32, [r, g, b]: [u8; 3]) {
    if x < thumb.width && y < thumb.height {
        let i = ((y * thumb.width + x) * 4) as usize;
        thumb.rgba[i..i + 4].copy_from_slice(&[r, g, b, u8::MAX]);
    }
}

/// Side of the corner icon: a quarter of the cell, as in File Explorer, but never more than
/// two thirds of the picture's shorter side (a wide video's frame).
fn overlay_side(tile: u32, width: u32, height: u32) -> u32 {
    (tile / 4).min(width.min(height) * 2 / 3)
}

/// `icon` scaled to [`overlay_side`] and laid over the bottom-right corner.
fn overlay(thumb: &mut Thumbnail, tile: u32, icon: &Thumbnail) {
    let side = overlay_side(tile, thumb.width, thumb.height);
    if side < 8 || icon.width == 0 || icon.height == 0 {
        return;
    }
    let Some(small) = scaled(icon, side) else {
        return;
    };
    let inset = (tile / 40).max(1);
    let Some(x0) = thumb.width.checked_sub(small.width + inset) else {
        return;
    };
    let Some(y0) = thumb.height.checked_sub(small.height + inset) else {
        return;
    };
    for y in 0..small.height {
        for x in 0..small.width {
            let s = ((y * small.width + x) * 4) as usize;
            let d = (((y0 + y) * thumb.width + x0 + x) * 4) as usize;
            let src = &small.rgba[s..s + 4];
            let dst = &mut thumb.rgba[d..d + 4];
            blend(dst, src);
        }
    }
}

/// `src` (premultiplied) over `dst` (straight alpha), into `dst`.
fn blend(dst: &mut [u8], src: &[u8]) {
    let sa = u32::from(src[3]);
    if sa == 0 {
        return;
    }
    let da = u32::from(dst[3]);
    // Alphas out of 255; `out` is premultiplied until divided by the result's alpha.
    let out_a = sa + da * (255 - sa) / 255;
    for c in 0..3 {
        let out = u32::from(src[c]) * 255 + u32::from(dst[c]) * da * (255 - sa) / 255;
        dst[c] = (out / out_a.max(1)).min(255) as u8;
    }
    dst[3] = out_a.min(255) as u8;
}

/// `icon` with its longest side `side`, premultiplied (so edges don't darken).
fn scaled(icon: &Thumbnail, side: u32) -> Option<Thumbnail> {
    let mut rgba = icon.rgba.clone();
    for p in rgba.as_chunks_mut::<4>().0 {
        let a = u32::from(p[3]);
        for c in &mut p[..3] {
            *c = (u32::from(*c) * a / 255) as u8;
        }
    }
    let source = image::RgbaImage::from_raw(icon.width, icon.height, rgba)?;
    let scale = f64::from(side) / f64::from(icon.width.max(icon.height));
    let dim = |n: u32| ((f64::from(n) * scale).round() as u32).max(1);
    let (w, h) = (dim(icon.width), dim(icon.height));
    let small = image::imageops::resize(&source, w, h, image::imageops::FilterType::Lanczos3);
    Some(Thumbnail {
        width: w,
        height: h,
        rgba: small.into_raw(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: u32, height: u32, rgba: [u8; 4]) -> Thumbnail {
        Thumbnail {
            width,
            height,
            rgba: rgba.repeat((width * height) as usize),
        }
    }

    fn px(t: &Thumbnail, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * t.width + x) * 4) as usize;
        [t.rgba[i], t.rgba[i + 1], t.rgba[i + 2], t.rgba[i + 3]]
    }

    const FILM: ThumbnailTreatment = ThumbnailTreatment {
        type_overlay: false,
        film: true,
    };
    const BADGE: ThumbnailTreatment = ThumbnailTreatment {
        type_overlay: true,
        film: false,
    };

    #[test]
    fn pictures_stay_as_they_are() {
        let photo = solid(96, 64, [10, 200, 30, 255]);
        let icon = solid(64, 64, [255, 0, 0, 255]);
        let dressed = dress(
            photo.clone(),
            96,
            ThumbnailTreatment::default(),
            Some(&icon),
        );
        assert_eq!(dressed, photo);
    }

    #[test]
    fn videos_get_film_strips_with_holes_down_both_sides() {
        let frame = solid(104, 58, [200, 100, 50, 255]);
        let dressed = dress(frame, 104, FILM, None);
        let strip = strip_width(104);
        let edge = |x: u32| (0..58).map(|y| px(&dressed, x, y)).collect::<Vec<_>>();
        for x in [0, 103] {
            let column = edge(x);
            assert!(
                column.iter().all(|p| p[..3] == STRIP),
                "outer edge is strip"
            );
        }
        let middle = strip / 2;
        for x in [middle, 103 - middle] {
            assert!(edge(x).iter().any(|p| p[..3] == HOLE), "a column of holes");
        }
        assert_eq!(
            px(&dressed, 52, 29),
            [200, 100, 50, 255],
            "the frame shows between"
        );
    }

    #[test]
    fn tall_and_wide_videos_get_strips_of_the_same_width() {
        let strip_of = |w: u32, h: u32| {
            let dressed = dress(solid(w, h, [200, 100, 50, 255]), 104, FILM, None);
            (0..w)
                .take_while(|&x| (0..h).any(|y| px(&dressed, x, y)[..3] != [200, 100, 50]))
                .count()
        };
        let wide = strip_of(104, 58);
        assert_eq!(wide, strip_width(104) as usize);
        assert_eq!(strip_of(58, 104), wide);
        assert_eq!(strip_of(44, 104), wide);
    }

    #[test]
    fn the_type_icon_sits_in_the_bottom_right_corner() {
        let picture = solid(96, 96, [0, 0, 255, 255]);
        let icon = solid(64, 64, [255, 0, 0, 255]);
        let dressed = dress(picture, 96, BADGE, Some(&icon));
        let inset = 96 / 40;
        let side = overlay_side(96, 96, 96);
        assert_eq!(side, 24);
        let (x, y) = (96 - inset - side / 2, 96 - inset - side / 2);
        assert_eq!(px(&dressed, x, y), [255, 0, 0, 255]);
        assert_eq!(
            px(&dressed, 95, 95),
            [0, 0, 255, 255],
            "inset from the edge"
        );
        assert_eq!(px(&dressed, 10, 10), [0, 0, 255, 255]);
        assert_eq!(px(&dressed, 96 - inset - side - 1, y), [0, 0, 255, 255]);
    }

    #[test]
    fn transparent_icon_pixels_leave_the_picture_showing() {
        let picture = solid(96, 96, [0, 0, 255, 255]);
        let icon = solid(64, 64, [255, 0, 0, 0]);
        let dressed = dress(picture.clone(), 96, BADGE, Some(&icon));
        assert_eq!(dressed, picture);
    }

    #[test]
    fn half_transparent_icon_pixels_mix() {
        let mut dst = [0, 0, 200, 255];
        // Red at half alpha, premultiplied.
        blend(&mut dst, &[128, 0, 0, 128]);
        assert_eq!(dst[3], 255);
        assert!((127..=129).contains(&dst[0]), "{dst:?}");
        assert!((98..=101).contains(&dst[2]), "{dst:?}");
    }

    #[test]
    fn tiny_pictures_are_not_covered() {
        let sliver = solid(100, 9, [1, 2, 3, 255]);
        let icon = solid(64, 64, [255, 0, 0, 255]);
        let dressed = dress(
            sliver,
            100,
            ThumbnailTreatment {
                type_overlay: true,
                film: true,
            },
            Some(&icon),
        );
        assert!(
            dressed
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[..3] != [255, 0, 0])
        );
    }
}
