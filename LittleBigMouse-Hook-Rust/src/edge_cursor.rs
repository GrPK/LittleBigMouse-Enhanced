//! Edge cursor: keep the pointer whole while its tip is near an edge shared with another screen.
//!
//! Windows draws the pointer image from its hotspot in desktop coordinates. When the tip sits
//! within one pointer length of an edge shared with a screen of another size or position, the
//! part of the image past the edge is drawn on the neighbour at the same desktop coordinates,
//! which is the wrong physical place: the pointer looks broken in two. Moving the hotspot, which
//! is all LBM does, cannot change that.
//!
//! This module is the platform-neutral half of the fix:
//! - [`plan`] says which part of the pointer stays on the tip's screen (the system pointer is
//!   cropped to it) and where the cut part belongs on the neighbour if both screens were one
//!   surface (the "ghost"), through the same zone links that move the hotspot;
//! - [`parts`] and [`physical_scale`] lay out a pointer drawn in place of the system one:
//!   one piece per screen it covers, all at the physical size of the screen it came from;
//! - [`Image`], [`render_ghost`], [`render_part`] and [`compose`] do the pixel work (crop,
//!   scale, premultiply, join the pieces into one bitmap).
//!
//! Everything here is pure and unit tested; the Win32 side is `hook::windows::edge_cursor`.

use crate::geometry::{Point, Rect};
use crate::zones::zone_link::at_pixel_index;
use crate::zones::{ZoneId, ZonesLayout};

/// A zone edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Edge {
    Left,
    Top,
    Right,
    Bottom,
}

impl Edge {
    pub const ALL: [Edge; 4] = [Edge::Left, Edge::Top, Edge::Right, Edge::Bottom];

    pub fn index(self) -> usize {
        self as usize
    }
}

/// Opaque extent of a pointer image relative to its hotspot, in display pixels (half-open).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ink {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// The cut part of the pointer, drawn on the neighbour where it physically belongs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ghost {
    pub edge: Edge,
    pub target: ZoneId,
    /// Where the hotspot would be on the target if both screens were one surface (desktop
    /// pixels; normally just outside the target).
    pub hotspot: (f64, f64),
    /// Target pixels per source pixel across this edge, from the link that moves the hotspot.
    pub scale: f64,
    /// Bounds of the target: the ghost is the scaled pointer clipped to them.
    pub clip: Rect<i32>,
}

/// What to do for one pointer position.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub zone: ZoneId,
    /// Bounds of the tip's zone: the system pointer keeps only what falls inside.
    pub keep: Rect<i32>,
    pub ghosts: Vec<Ghost>,
}

/// `None` when the pointer image lies inside the tip's zone, or spills only where there is no
/// other screen (Windows draws nothing there, so there is nothing to fix).
pub fn plan(layout: &ZonesLayout, tip: Point<i32>, ink: Ink) -> Option<Plan> {
    let zone_id = layout.containing_pixel(tip)?;
    let b = layout.arena[zone_id].pixels_bounds();
    let (l, t) = (tip.x() + ink.left, tip.y() + ink.top);
    let (r, btm) = (tip.x() + ink.right, tip.y() + ink.bottom);

    let mut spilled = false;
    let mut ghosts = Vec::new();
    for edge in Edge::ALL {
        let past = match edge {
            Edge::Left => (l < b.left()).then_some((l, t, b.left(), btm)),
            Edge::Top => (t < b.top()).then_some((l, t, r, b.top())),
            Edge::Right => (r > b.right()).then_some((b.right(), t, r, btm)),
            Edge::Bottom => (btm > b.bottom()).then_some((l, b.bottom(), r, btm)),
        };
        let Some(past) = past else { continue };
        if !lands_on_other_zone(layout, zone_id, past) {
            continue;
        }
        spilled = true;
        if let Some(g) = ghost(layout, zone_id, edge, tip) {
            ghosts.push(g);
        }
    }
    spilled.then_some(Plan {
        zone: zone_id,
        keep: b,
        ghosts,
    })
}

/// Does the half-open box `(left, top, right, bottom)` touch any other screen?
fn lands_on_other_zone(layout: &ZonesLayout, zone: ZoneId, (l, t, r, b): (i32, i32, i32, i32)) -> bool {
    layout.main_zones.iter().any(|&z| {
        if z == zone {
            return false;
        }
        let zb = layout.arena[z].pixels_bounds();
        zb.left() < r && l < zb.right() && zb.top() < b && t < zb.bottom()
    })
}

/// Where the part past `edge` belongs on the zone the link at the tip leads to.
///
/// Along the edge this is LBM's own link mapping (unrounded); across it, the distance from the
/// tip to the edge is scaled the same way, so the ghost continues the visible part with one
/// physical size, as if the bezel were not there (LBM's crossing ignores it too).
fn ghost(layout: &ZonesLayout, zone_id: ZoneId, edge: Edge, tip: Point<i32>) -> Option<Ghost> {
    let zone = &layout.arena[zone_id];
    let b = zone.pixels_bounds();
    let (links, along) = match edge {
        Edge::Left => (&zone.left, tip.y()),
        Edge::Right => (&zone.right, tip.y()),
        Edge::Top => (&zone.top, tip.x()),
        Edge::Bottom => (&zone.bottom, tip.x()),
    };
    let link = &links[at_pixel_index(links, along)?];
    let target = link.target?;
    if target == zone_id {
        return None;
    }
    let tb = layout.arena.get(target)?.pixels_bounds();
    let s_len = link.source_to_px as f64 - link.source_from_px as f64;
    let t_len = link.target_to_px as f64 - link.target_from_px as f64;
    if s_len <= 0.0 || t_len <= 0.0 {
        return None;
    }
    let scale = t_len / s_len;
    let mapped = link.target_from_px as f64 + (along as f64 - link.source_from_px as f64) * scale;
    let (x, y) = (tip.x() as f64, tip.y() as f64);
    let hotspot = match edge {
        Edge::Right => (tb.left() as f64 - (b.right() as f64 - x) * scale, mapped),
        Edge::Left => (tb.right() as f64 - (b.left() as f64 - x) * scale, mapped),
        Edge::Bottom => (mapped, tb.top() as f64 - (b.bottom() as f64 - y) * scale),
        Edge::Top => (mapped, tb.bottom() as f64 - (b.top() as f64 - y) * scale),
    };
    Some(Ghost {
        edge,
        target,
        hotspot,
        scale,
        clip: tb,
    })
}

/// A pointer image: straight (not premultiplied) alpha, row-major, top-down, `0xAARRGGBB`.
#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub width: i32,
    pub height: i32,
    pub hotspot: (i32, i32),
    pub px: Vec<u32>,
}

impl Image {
    fn alpha(&self, x: i32, y: i32) -> u32 {
        self.px[(y * self.width + x) as usize] >> 24
    }

    /// Opaque extent relative to the hotspot; `None` for a fully transparent image.
    pub fn ink(&self) -> Option<Ink> {
        let (mut l, mut t, mut r, mut b) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for y in 0..self.height {
            for x in 0..self.width {
                if self.alpha(x, y) != 0 {
                    l = l.min(x);
                    t = t.min(y);
                    r = r.max(x + 1);
                    b = b.max(y + 1);
                }
            }
        }
        (l <= r).then(|| Ink {
            left: l - self.hotspot.0,
            top: t - self.hotspot.1,
            right: r - self.hotspot.0,
            bottom: b - self.hotspot.1,
        })
    }

    /// The part of the image that stays inside `keep` with the hotspot at `tip`, as a box in
    /// image coordinates `(left, top, right, bottom)`, clamped to the image. Equal boxes give
    /// equal crops, so this doubles as a cache key.
    pub fn crop_box(&self, tip: Point<i32>, keep: Rect<i32>) -> (i32, i32, i32, i32) {
        let ox = tip.x() - self.hotspot.0;
        let oy = tip.y() - self.hotspot.1;
        let l = (keep.left() - ox).clamp(0, self.width);
        let t = (keep.top() - oy).clamp(0, self.height);
        let r = (keep.right() - ox).clamp(l, self.width);
        let b = (keep.bottom() - oy).clamp(t, self.height);
        (l, t, r, b)
    }

    /// Copy with everything outside `crop` (from [`Image::crop_box`]) made fully transparent.
    pub fn cropped(&self, (l, t, r, b): (i32, i32, i32, i32)) -> Image {
        let mut out = self.clone();
        for y in 0..self.height {
            for x in 0..self.width {
                if x < l || x >= r || y < t || y >= b {
                    out.px[(y * self.width + x) as usize] = 0;
                }
            }
        }
        out
    }

    /// Premultiplied channels `[a, r, g, b]` of one pixel; transparent outside the image.
    fn premultiplied(&self, x: i32, y: i32) -> [f64; 4] {
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            return [0.0; 4];
        }
        let p = self.px[(y * self.width + x) as usize];
        let a = (p >> 24) as f64;
        let k = a / 255.0;
        [
            a,
            ((p >> 16) & 0xff) as f64 * k,
            ((p >> 8) & 0xff) as f64 * k,
            (p & 0xff) as f64 * k,
        ]
    }
}

/// A rendered ghost: premultiplied `0xAARRGGBB` pixels for a layered window at `rect`.
#[derive(Clone, Debug, PartialEq)]
pub struct GhostBitmap {
    pub rect: Rect<i32>,
    pub px: Vec<u32>,
}

/// Draw `img` scaled by `ghost.scale` with its hotspot at `ghost.hotspot`, clipped to
/// `ghost.clip`. Bilinear on premultiplied channels. `None` when nothing visible is left.
pub fn render_ghost(img: &Image, ghost: &Ghost) -> Option<GhostBitmap> {
    render(img, ghost.hotspot, ghost.scale, ghost.clip)
}

impl Ink {
    /// The ink of the image drawn `k` times larger, rounded outwards.
    pub fn scaled(self, k: f64) -> Ink {
        Ink {
            left: (self.left as f64 * k).floor() as i32,
            top: (self.top as f64 * k).floor() as i32,
            right: (self.right as f64 * k).ceil() as i32,
            bottom: (self.bottom as f64 * k).ceil() as i32,
        }
    }

    /// `m` more pixels on every side.
    pub fn grown(self, m: i32) -> Ink {
        Ink {
            left: self.left - m,
            top: self.top - m,
            right: self.right + m,
            bottom: self.bottom + m,
        }
    }
}

/// Pixels of `zone` per pixel of `origin` for the same physical length: how much larger an
/// image made for `origin` is drawn on `zone` to keep its physical size. Across an edge linked
/// at `tip` this is the link's own ratio, so the pieces on both sides join exactly; otherwise
/// the ratio of the two screens' DPI.
pub fn physical_scale(layout: &ZonesLayout, tip: Point<i32>, zone: ZoneId, origin: ZoneId) -> f64 {
    if zone == origin {
        return 1.0;
    }
    for edge in Edge::ALL {
        if let Some(g) = ghost(layout, zone, edge, tip) {
            if g.target == origin {
                return 1.0 / g.scale;
            }
        }
    }
    match (layout.arena.get(zone), layout.arena.get(origin)) {
        (Some(z), Some(o)) if z.dpi > 0.0 && o.dpi > 0.0 && (z.dpi / o.dpi).is_finite() => z.dpi / o.dpi,
        _ => 1.0,
    }
}

/// One piece of a pointer drawn by the worker: the image scaled by `scale`, its hotspot at
/// `hotspot`, clipped to `clip` (the bounds of `zone`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Part {
    pub zone: ZoneId,
    pub hotspot: (f64, f64),
    pub scale: f64,
    pub clip: Rect<i32>,
}

/// The pieces of a pointer drawn in place of the system one near an edge: the tip's screen
/// gets the image at `scale` (its pixels per image pixel) with the hotspot on the tip, and
/// every linked neighbour the `ink` (tip-screen pixels, same scale) reaches gets its piece
/// where it physically belongs, so the pieces join as one pointer of one physical size.
/// `None` when the ink stays inside the tip's screen.
pub fn parts(layout: &ZonesLayout, tip: Point<i32>, ink: Ink, scale: f64) -> Option<Vec<Part>> {
    let p = plan(layout, tip, ink)?;
    let mut out = vec![Part {
        zone: p.zone,
        hotspot: (tip.x() as f64, tip.y() as f64),
        scale,
        clip: p.keep,
    }];
    out.extend(p.ghosts.iter().map(|g| Part {
        zone: g.target,
        hotspot: g.hotspot,
        scale: scale * g.scale,
        clip: g.clip,
    }));
    Some(out)
}

/// Draw `img` for one [`Part`].
pub fn render_part(img: &Image, part: &Part) -> Option<GhostBitmap> {
    render(img, part.hotspot, part.scale, part.clip)
}

/// One bitmap holding all `bitmaps` at their places (premultiplied "over"), so a single
/// layered window shows every piece in the same frame. `None` for no bitmaps.
pub fn compose(bitmaps: &[GhostBitmap]) -> Option<GhostBitmap> {
    let first = bitmaps.first()?;
    let (mut l, mut t, mut r, mut b) = (
        first.rect.left(),
        first.rect.top(),
        first.rect.right(),
        first.rect.bottom(),
    );
    for bm in &bitmaps[1..] {
        l = l.min(bm.rect.left());
        t = t.min(bm.rect.top());
        r = r.max(bm.rect.right());
        b = b.max(bm.rect.bottom());
    }
    let (w, h) = (r - l, b - t);
    let mut px = vec![0u32; (w * h) as usize];
    for bm in bitmaps {
        let (bw, bh) = (bm.rect.width(), bm.rect.height());
        let (ox, oy) = (bm.rect.left() - l, bm.rect.top() - t);
        for y in 0..bh {
            for x in 0..bw {
                let i = ((oy + y) * w + ox + x) as usize;
                px[i] = over(bm.px[(y * bw + x) as usize], px[i]);
            }
        }
    }
    Some(GhostBitmap {
        rect: Rect::new(l, t, w, h),
        px,
    })
}

/// Premultiplied `src` over `dst`.
fn over(src: u32, dst: u32) -> u32 {
    let sa = src >> 24;
    if sa == 255 || dst == 0 {
        return src;
    }
    if sa == 0 {
        return dst;
    }
    let inv = 255 - sa;
    let ch = |shift: u32| {
        let s = (src >> shift) & 0xff;
        let d = (dst >> shift) & 0xff;
        (s + (d * inv + 127) / 255).min(255)
    };
    (ch(24) << 24) | (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// Draw `img` scaled by `s` with its hotspot at `hotspot`, clipped to `clip`. Bilinear on
/// premultiplied channels. `None` when nothing visible is left.
fn render(img: &Image, hotspot: (f64, f64), s: f64, clip: Rect<i32>) -> Option<GhostBitmap> {
    if !(s.is_finite() && s > 0.0) {
        return None;
    }
    let x0 = hotspot.0 - img.hotspot.0 as f64 * s;
    let y0 = hotspot.1 - img.hotspot.1 as f64 * s;
    let x1 = x0 + img.width as f64 * s;
    let y1 = y0 + img.height as f64 * s;
    let c = clip;
    let left = (x0.floor() as i32).max(c.left());
    let top = (y0.floor() as i32).max(c.top());
    let right = (x1.ceil() as i32).min(c.right());
    let bottom = (y1.ceil() as i32).min(c.bottom());
    if right <= left || bottom <= top {
        return None;
    }

    let (w, h) = (right - left, bottom - top);
    let mut px = Vec::with_capacity((w * h) as usize);
    let mut any = false;
    for y in top..bottom {
        let v = (y as f64 + 0.5 - y0) / s - 0.5;
        let (iy, fy) = (v.floor() as i32, v - v.floor());
        for x in left..right {
            let u = (x as f64 + 0.5 - x0) / s - 0.5;
            let (ix, fx) = (u.floor() as i32, u - u.floor());
            let p00 = img.premultiplied(ix, iy);
            let p10 = img.premultiplied(ix + 1, iy);
            let p01 = img.premultiplied(ix, iy + 1);
            let p11 = img.premultiplied(ix + 1, iy + 1);
            let mut ch = [0u32; 4];
            for k in 0..4 {
                let top_row = p00[k] * (1.0 - fx) + p10[k] * fx;
                let bottom_row = p01[k] * (1.0 - fx) + p11[k] * fx;
                ch[k] = (top_row * (1.0 - fy) + bottom_row * fy).round().clamp(0.0, 255.0) as u32;
            }
            // Premultiplied colour never exceeds its alpha.
            let a = ch[0];
            let (r, g, b) = (ch[1].min(a), ch[2].min(a), ch[3].min(a));
            any |= a != 0;
            px.push((a << 24) | (r << 16) | (g << 8) | b);
        }
    }
    any.then(|| GhostBitmap {
        rect: Rect::new(left, top, w, h),
        px,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = include_str!("../tests/edge-cursor-zones.xml");

    fn layout() -> ZonesLayout {
        ZonesLayout::from_xml(XML).expect("fixture parses")
    }

    fn zone_named(layout: &ZonesLayout, name: &str) -> ZoneId {
        layout
            .main_zones
            .iter()
            .copied()
            .find(|&z| layout.arena[z].name == name)
            .expect("zone in fixture")
    }

    /// An arrow-like pointer: hotspot at its top-left, 20 x 30 opaque.
    const ARROW: Ink = Ink {
        left: 0,
        top: 0,
        right: 20,
        bottom: 30,
    };

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn a_pointer_inside_its_screen_needs_nothing() {
        assert_eq!(plan(&layout(), Point::new(1000, 1000), ARROW), None);
    }

    #[test]
    fn tip_on_the_last_row_of_the_top_screen_cuts_and_ghosts_onto_the_main_one() {
        let l = layout();
        let p = plan(&l, Point::new(2056, -1), ARROW).expect("spills onto Main");
        assert_eq!(p.zone, zone_named(&l, "Top"));
        assert_eq!(p.keep, Rect::new(1024, -1080, 1920, 1080));
        assert_eq!(p.ghosts.len(), 1);
        let g = p.ghosts[0];
        assert_eq!(g.edge, Edge::Bottom);
        assert_eq!(g.target, zone_named(&l, "Main"));
        // Top's bottom link: source 889..3231 -> target 0..3840.
        let scale = 3840.0 / (3231.0 - 889.0);
        assert!(close(g.scale, scale));
        assert!(close(g.hotspot.0, (2056.0 - 889.0) * scale));
        // One source row above the edge = one scaled row above Main's top.
        assert!(close(g.hotspot.1, -scale));
        assert_eq!(g.clip, Rect::new(0, 0, 3840, 2160));
    }

    #[test]
    fn tip_on_the_last_column_of_the_main_screen_ghosts_onto_the_right_one() {
        let l = layout();
        let p = plan(&l, Point::new(3839, 1080), ARROW).expect("spills onto Right");
        assert_eq!(p.zone, zone_named(&l, "Main"));
        assert_eq!(p.ghosts.len(), 1);
        let g = p.ghosts[0];
        assert_eq!(g.edge, Edge::Right);
        assert_eq!(g.target, zone_named(&l, "Right"));
        // Main's right link: source 87..2231 -> target -396..2164.
        let scale = 2560.0 / 2144.0;
        assert!(close(g.scale, scale));
        assert!(close(g.hotspot.0, 3840.0 - scale));
        assert!(close(g.hotspot.1, -396.0 + (1080.0 - 87.0) * scale));
    }

    #[test]
    fn the_ghost_lines_up_with_where_lbm_lands_the_hotspot() {
        // With the tip exactly on the first column past the edge, the ghost hotspot is where
        // LBM's crossing would put the cursor (to_target_pixel, before rounding).
        let l = layout();
        let main = zone_named(&l, "Main");
        let g = ghost(&l, main, Edge::Right, Point::new(3840, 1080)).expect("linked");
        let link = &l.arena[main].right[1];
        assert!(close(g.hotspot.0, 3840.0));
        assert_eq!(g.hotspot.1.floor() as i32, link.to_target_pixel(1080));
    }

    #[test]
    fn a_spill_where_there_is_no_screen_needs_nothing() {
        // Top-left of Main: nothing above x = 100.
        let ink = Ink {
            left: -2,
            top: -5,
            right: 18,
            bottom: 25,
        };
        assert_eq!(plan(&layout(), Point::new(100, 0), ink), None);
    }

    #[test]
    fn a_spill_onto_a_screen_without_a_link_is_cut_but_not_ghosted() {
        // Main's right edge above y = 87 has no link, yet Right covers it in desktop space.
        let l = layout();
        let p = plan(&l, Point::new(3839, 50), ARROW).expect("spills onto Right");
        assert_eq!(p.zone, zone_named(&l, "Main"));
        assert!(p.ghosts.is_empty());
    }

    fn image(width: i32, height: i32, hotspot: (i32, i32), px: Vec<u32>) -> Image {
        Image {
            width,
            height,
            hotspot,
            px,
        }
    }

    #[test]
    fn ink_is_the_opaque_box_around_the_hotspot() {
        let mut px = vec![0u32; 16];
        px[4 + 1] = 0xff00_0000; // (1,1)
        px[3 * 4 + 2] = 0x8000_0000; // (2,3)
        let img = image(4, 4, (1, 1), px);
        assert_eq!(
            img.ink(),
            Some(Ink {
                left: 0,
                top: 0,
                right: 2,
                bottom: 3
            })
        );
        assert_eq!(image(2, 2, (0, 0), vec![0; 4]).ink(), None);
    }

    #[test]
    fn cropping_keeps_only_the_rows_on_the_tips_screen() {
        let img = image(4, 4, (0, 0), vec![0xffff_ffff; 16]);
        // Tip at y = 8 on a screen whose bottom is y = 10: rows 0 and 1 stay.
        let keep = Rect::new(0, 0, 100, 10);
        let crop = img.crop_box(Point::new(10, 8), keep);
        assert_eq!(crop, (0, 0, 4, 2));
        let out = img.cropped(crop);
        for y in 0..4 {
            for x in 0..4 {
                let expected = if y < 2 { 0xffff_ffff } else { 0 };
                assert_eq!(out.px[(y * 4 + x) as usize], expected, "pixel ({x},{y})");
            }
        }
    }

    fn ghost_at(hotspot: (f64, f64), scale: f64, clip: Rect<i32>) -> Ghost {
        Ghost {
            edge: Edge::Bottom,
            target: ZoneId::default(),
            hotspot,
            scale,
            clip,
        }
    }

    #[test]
    fn an_unscaled_ghost_is_the_image_premultiplied() {
        let img = image(2, 2, (0, 0), vec![0xff10_2030, 0x8040_8000, 0x0000_0000, 0xffff_ffff]);
        let g = ghost_at((100.0, 50.0), 1.0, Rect::new(0, 0, 1000, 1000));
        let out = render_ghost(&img, &g).expect("visible");
        assert_eq!(out.rect, Rect::new(100, 50, 2, 2));
        // 0x80 alpha halves the colour (0x40 -> 0x20, 0x80 -> 0x40).
        assert_eq!(out.px, vec![0xff10_2030, 0x8020_4000, 0x0000_0000, 0xffff_ffff]);
    }

    #[test]
    fn a_ghost_is_clipped_to_its_screen() {
        let img = image(2, 2, (0, 0), vec![0xff00_00ff; 4]);
        // Only the bottom row falls on the screen (top edge at y = 51).
        let g = ghost_at((100.0, 50.0), 1.0, Rect::new(0, 51, 1000, 1000));
        let out = render_ghost(&img, &g).expect("visible");
        assert_eq!(out.rect, Rect::new(100, 51, 2, 1));
        assert_eq!(out.px, vec![0xff00_00ff; 2]);
        // Entirely off the screen: nothing to draw.
        let g = ghost_at((100.0, 40.0), 1.0, Rect::new(0, 51, 1000, 1000));
        assert_eq!(render_ghost(&img, &g), None);
    }

    #[test]
    fn a_doubled_ghost_covers_twice_the_pixels() {
        let img = image(2, 2, (0, 0), vec![0xff00_ff00; 4]);
        let g = ghost_at((10.0, 10.0), 2.0, Rect::new(0, 0, 100, 100));
        let out = render_ghost(&img, &g).expect("visible");
        assert_eq!(out.rect, Rect::new(10, 10, 4, 4));
        // The inner 2 x 2 is fully inside the source: solid.
        assert_eq!(out.px[4 + 1], 0xff00_ff00);
        assert_eq!(out.px[2 * 4 + 2], 0xff00_ff00);
    }

    #[test]
    fn ink_scales_outwards_and_grows() {
        let ink = Ink {
            left: -3,
            top: -3,
            right: 20,
            bottom: 26,
        };
        let half = Ink {
            left: -2,
            top: -2,
            right: 10,
            bottom: 13,
        };
        assert_eq!(ink.scaled(0.5), half);
        let grown = Ink {
            left: -7,
            top: -7,
            right: 24,
            bottom: 30,
        };
        assert_eq!(ink.grown(4), grown);
    }

    #[test]
    fn physical_scale_follows_the_link_between_the_two_screens() {
        let l = layout();
        let (top, main) = (zone_named(&l, "Top"), zone_named(&l, "Main"));
        let tip = Point::new(2056, -1);
        assert!(close(physical_scale(&l, tip, top, top), 1.0));
        // An image made for Main, shown on Top: smaller by the inverse of Top's bottom link.
        let link = 3840.0 / (3231.0 - 889.0);
        assert!(close(physical_scale(&l, tip, top, main), 1.0 / link));
    }

    #[test]
    fn drawn_pieces_keep_the_origin_size_on_both_sides() {
        let l = layout();
        let (top, main) = (zone_named(&l, "Top"), zone_named(&l, "Main"));
        let tip = Point::new(2056, -1);
        // The pointer comes from Main: drawn smaller on Top, at its own size on Main.
        let k = physical_scale(&l, tip, top, main);
        let ps = parts(&l, tip, ARROW.scaled(k), k).expect("spills onto Main");
        assert_eq!(ps.len(), 2);
        assert_eq!(ps[0].zone, top);
        assert!(close(ps[0].scale, k));
        assert_eq!(ps[0].hotspot, (2056.0, -1.0));
        assert_eq!(ps[0].clip, Rect::new(1024, -1080, 1920, 1080));
        assert_eq!(ps[1].zone, main);
        assert!(close(ps[1].scale, 1.0));
        assert_eq!(ps[1].clip, Rect::new(0, 0, 3840, 2160));
    }

    #[test]
    fn a_pointer_well_inside_its_screen_has_no_pieces() {
        assert_eq!(parts(&layout(), Point::new(1000, 1000), ARROW.grown(16), 1.0), None);
    }

    #[test]
    fn the_pieces_of_a_drawn_pointer_meet_at_the_edge() {
        // A solid 4 x 8 image, hotspot at its top-left, tip 2 rows above Main's top edge.
        let l = layout();
        let top = zone_named(&l, "Top");
        let img = image(4, 8, (0, 0), vec![0xff20_4060; 32]);
        let tip = Point::new(2056, -2);
        let ps = parts(&l, tip, img.ink().unwrap(), 1.0).expect("spills onto Main");
        let above = render_part(&img, &ps[0]).expect("visible on Top");
        let below = render_part(&img, &ps[1]).expect("visible on Main");
        assert_eq!(ps[0].zone, top);
        assert_eq!(above.rect, Rect::new(2056, -2, 4, 2));
        // The rest starts on Main's first row, scaled by the link.
        assert_eq!(below.rect.top(), 0);
        let scaled_rest = (6.0 * ps[1].scale).ceil() as i32;
        assert!((below.rect.height() - scaled_rest).abs() <= 1);
    }

    #[test]
    fn compose_places_each_piece_in_one_bitmap() {
        let a = GhostBitmap {
            rect: Rect::new(10, 10, 2, 1),
            px: vec![0xff00_00ff, 0xff00_00ff],
        };
        let b = GhostBitmap {
            rect: Rect::new(13, 12, 1, 1),
            px: vec![0x8000_4000],
        };
        let out = compose(&[a, b]).expect("two pieces");
        assert_eq!(out.rect, Rect::new(10, 10, 4, 3));
        assert_eq!(&out.px[0..4], &[0xff00_00ff, 0xff00_00ff, 0, 0]);
        assert_eq!(out.px[2 * 4 + 3], 0x8000_4000);
        assert_eq!(compose(&[]), None);
    }

    #[test]
    fn over_blends_premultiplied() {
        // Half-transparent black over opaque white: opaque mid grey.
        assert_eq!(over(0x8000_0000, 0xffff_ffff), 0xff7f_7f7f);
        assert_eq!(over(0, 0xff12_3456), 0xff12_3456);
    }
}
