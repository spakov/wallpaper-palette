//! Crop geometry: which part of an image each screen shows.
//!
//! A display is laid out as a canvas: one screen, or several side by side
//! (a span), with optional gaps for the bezels. The image is scaled to
//! *cover* the canvas and the anchor decides which part survives the crop:
//! (0, 0) keeps the top-left, (0.5, 0.5) the center, (1, 1) the bottom-right.
//!
//! Pure math, no I/O: export, apply and the browse frame all use it.

use crate::manifest::Size;

/// Where the crop sits, as fractions of the slack on each axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Anchor {
    pub x: f64,
    pub y: f64,
}

impl Anchor {
    pub const CENTER: Anchor = Anchor { x: 0.5, y: 0.5 };

    /// Move by (dx, dy), staying inside 0..=1.
    pub fn nudged(self, dx: f64, dy: f64) -> Anchor {
        Anchor {
            x: (self.x + dx).clamp(0.0, 1.0),
            y: (self.y + dy).clamp(0.0, 1.0),
        }
    }

    pub fn is_center(self) -> bool {
        (self.x - 0.5).abs() < 1e-6 && (self.y - 0.5).abs() < 1e-6
    }
}

impl Default for Anchor {
    fn default() -> Self {
        Anchor::CENTER
    }
}

/// A rectangle in image pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Screens placed on a shared canvas, in canvas pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub canvas: Size,
    /// (x, y) offset of each screen, and its size.
    pub screens: Vec<(u32, u32, Size)>,
}

impl Layout {
    /// One screen: the canvas is the screen.
    pub fn single(size: Size) -> Layout {
        Layout {
            canvas: size,
            screens: vec![(0, 0, size)],
        }
    }

    /// Screens left to right, `gap` pixels apart, vertically centered (so
    /// screens of different heights line up through their middles).
    pub fn row(sizes: &[Size], gap: u32) -> Layout {
        let h = sizes.iter().map(|s| s.h).max().unwrap_or(0);
        let mut x = 0;
        let mut screens = Vec::new();
        for (i, s) in sizes.iter().enumerate() {
            if i > 0 {
                x += gap;
            }
            screens.push((x, (h - s.h) / 2, *s));
            x += s.w;
        }
        Layout {
            canvas: Size { w: x, h },
            screens,
        }
    }
}

/// Which way the crop can move: (sideways, up/down). An image wider than
/// the canvas crops its sides, a taller one its top and bottom; a matching
/// one doesn't crop at all.
pub fn slack(w: u32, h: u32, layout: &Layout) -> (bool, bool) {
    let image = f64::from(w) * f64::from(layout.canvas.h);
    let canvas = f64::from(layout.canvas.w) * f64::from(h);
    // Compare w/h with cw/ch without dividing; within 0.5% counts as equal.
    let tol = canvas * 0.005;
    (image > canvas + tol, image < canvas - tol)
}

/// The part of a `w`×`h` image each screen shows, in layout order.
pub fn regions(w: u32, h: u32, layout: &Layout, anchor: Anchor) -> Vec<Region> {
    let (w, h) = (f64::from(w), f64::from(h));
    let (cw, ch) = (f64::from(layout.canvas.w), f64::from(layout.canvas.h));
    if w <= 0.0 || h <= 0.0 || cw <= 0.0 || ch <= 0.0 {
        return Vec::new();
    }

    // The biggest canvas-shaped rectangle that fits in the image.
    let (vw, vh) = if w / h > cw / ch {
        (h * cw / ch, h) // image is wider: crop the sides
    } else {
        (w, w * ch / cw) // image is taller: crop top and bottom
    };
    // The anchor spends the slack: 0 = all of it on the right/bottom.
    let vx = (w - vw) * anchor.x;
    let vy = (h - vh) * anchor.y;
    let scale = vw / cw; // image pixels per canvas pixel

    layout
        .screens
        .iter()
        .map(|&(ox, oy, s)| {
            let x = vx + f64::from(ox) * scale;
            let y = vy + f64::from(oy) * scale;
            let rw = f64::from(s.w) * scale;
            let rh = f64::from(s.h) * scale;
            // Round to whole pixels, staying inside the image.
            let rx = (x.round() as u32).min(w as u32 - 1);
            let ry = (y.round() as u32).min(h as u32 - 1);
            Region {
                x: rx,
                y: ry,
                w: (rw.round() as u32).clamp(1, w as u32 - rx),
                h: (rh.round() as u32).clamp(1, h as u32 - ry),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDE: Size = Size { w: 3440, h: 1440 };

    fn one(w: u32, h: u32, layout: &Layout, a: Anchor) -> Region {
        regions(w, h, layout, a)[0]
    }

    #[test]
    fn centered_crop_of_16_9_on_ultrawide() {
        // 3840x2160 covering 3440x1440: keep full width, crop height to 1607.
        let r = one(3840, 2160, &Layout::single(WIDE), Anchor::CENTER);
        assert_eq!((r.x, r.w), (0, 3840));
        assert_eq!(r.h, 1607);
        assert_eq!(r.y, 276); // (2160 - 1607.4) / 2, rounded
    }

    #[test]
    fn anchor_moves_crop_to_edges() {
        let l = Layout::single(WIDE);
        assert_eq!(one(3840, 2160, &l, Anchor { x: 0.5, y: 0.0 }).y, 0);
        let bottom = one(3840, 2160, &l, Anchor { x: 0.5, y: 1.0 });
        assert_eq!(bottom.y + bottom.h, 2160);
        // Horizontal anchor does nothing when only height is cropped.
        assert_eq!(one(3840, 2160, &l, Anchor { x: 0.0, y: 0.5 }).x, 0);
    }

    #[test]
    fn same_aspect_is_whole_image() {
        let r = one(6880, 2880, &Layout::single(WIDE), Anchor { x: 0.0, y: 1.0 });
        assert_eq!(
            r,
            Region {
                x: 0,
                y: 0,
                w: 6880,
                h: 2880
            }
        );
    }

    #[test]
    fn span_of_two_1920x1200_with_gap() {
        let s = Size { w: 1920, h: 1200 };
        let l = Layout::row(&[s, s], 40);
        assert_eq!(l.canvas, Size { w: 3880, h: 1200 });
        // A 3880x1200 image maps 1:1: the gap's 40 columns belong to no screen.
        let rs = regions(3880, 1200, &l, Anchor::CENTER);
        assert_eq!(
            rs[0],
            Region {
                x: 0,
                y: 0,
                w: 1920,
                h: 1200
            }
        );
        assert_eq!(
            rs[1],
            Region {
                x: 1960,
                y: 0,
                w: 1920,
                h: 1200
            }
        );
    }

    #[test]
    fn span_regions_scale_with_image() {
        let s = Size { w: 1920, h: 1200 };
        let l = Layout::row(&[s, s], 0);
        // 7680x2400 is exactly 2x the canvas: each half is one screen.
        let rs = regions(7680, 2400, &l, Anchor::CENTER);
        assert_eq!(
            rs[0],
            Region {
                x: 0,
                y: 0,
                w: 3840,
                h: 2400
            }
        );
        assert_eq!(
            rs[1],
            Region {
                x: 3840,
                y: 0,
                w: 3840,
                h: 2400
            }
        );
    }

    #[test]
    fn mixed_heights_center_vertically() {
        let l = Layout::row(&[Size { w: 1920, h: 1200 }, Size { w: 1920, h: 1080 }], 0);
        assert_eq!(l.screens[1].1, 60);
    }

    #[test]
    fn slack_follows_shape() {
        let l = Layout::single(WIDE);
        assert_eq!(slack(3840, 2160, &l), (false, true)); // 16:9 on 21:9: top/bottom
        assert_eq!(slack(10000, 1440, &l), (true, false));
        assert_eq!(slack(6880, 2880, &l), (false, false));
    }

    #[test]
    fn nudge_clamps() {
        let a = Anchor::CENTER.nudged(0.7, -0.9);
        assert_eq!((a.x, a.y), (1.0, 0.0));
    }
}
