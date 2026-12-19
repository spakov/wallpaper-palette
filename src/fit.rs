//! How well an image fits a display: good, ok or bad.
//!
//! Wallpapers are scaled to *cover* the screen, then cropped. Two things
//! can go wrong:
//! - **upscale**: the image is smaller than the screen and gets blurry.
//! - **crop**: the aspect ratios differ and part of the image is cut off.

use std::fmt;
use std::path::Path;

use crate::manifest::Size;

/// Up to this upscale it still looks fine; past `BAD_UPSCALE` it's blurry.
const OK_UPSCALE: f64 = 1.0;
const BAD_UPSCALE: f64 = 1.5;
/// Fraction of the image cut off. 16:9 on 21:9 loses ~26%: normal for ultrawides.
const OK_CROP: f64 = 0.10;
const BAD_CROP: f64 = 0.35;

// R101: deriving `PartialOrd, Ord` on an enum orders the variants as written,
// so `Level::Good < Level::Bad` and `max()` picks the worse of two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Good,
    Ok,
    Bad,
}

#[derive(Debug, Clone, Copy)]
pub struct Fit {
    pub level: Level,
    /// How much the image is scaled up to cover the display (1.0 = none).
    pub upscale: f64,
    /// Fraction of the image cropped away, 0.0..1.0.
    pub crop: f64,
    /// A flat image (a solid color): any size and shape fits.
    pub flat: bool,
}

impl Fit {
    pub fn of(w: u32, h: u32, display: Size) -> Fit {
        let (w, h) = (f64::from(w), f64::from(h));
        let (dw, dh) = (f64::from(display.w), f64::from(display.h));
        let upscale = (dw / w).max(dh / h).max(1.0);
        let (a, b) = (w / h, dw / dh);
        let crop = 1.0 - a.min(b) / a.max(b);

        let rate = |x: f64, ok: f64, bad: f64| {
            if x > bad {
                Level::Bad
            } else if x > ok {
                Level::Ok
            } else {
                Level::Good
            }
        };
        let level = rate(upscale, OK_UPSCALE, BAD_UPSCALE).max(rate(crop, OK_CROP, BAD_CROP));
        Fit {
            level,
            upscale,
            crop,
            flat: false,
        }
    }

    /// The same fit, for a flat image: always good, since scaling a solid
    /// color blurs nothing and cropping it loses nothing.
    pub fn flat(self) -> Fit {
        Fit {
            level: Level::Good,
            flat: true,
            ..self
        }
    }

    /// Read just the image header (no decoding) and rate it.
    pub fn of_file(path: &Path, display: Size) -> Option<Fit> {
        // R101: `.ok()?` turns "couldn't read the size" into `None`.
        let d = imagesize::size(path).ok()?;
        Some(Fit::of(d.width as u32, d.height as u32, display))
    }
}

// R101: implementing `Display` is what makes `format!("{fit}")` work.
impl fmt::Display for Fit {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if self.flat {
            return write!(f, "flat: fits");
        }
        let mut parts = Vec::new();
        if self.upscale > 1.005 {
            parts.push(format!("upscaled {:.1}x", self.upscale));
        }
        if self.crop >= 0.01 {
            parts.push(format!("crops {:.0}%", self.crop * 100.0));
        }
        if parts.is_empty() {
            parts.push("fits".into());
        }
        write!(f, "{}", parts.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDE: Size = Size { w: 3440, h: 1440 };
    const HD: Size = Size { w: 1920, h: 1080 };

    #[test]
    fn levels() {
        assert_eq!(Fit::of(5120, 2160, WIDE).level, Level::Good);
        assert_eq!(Fit::of(3840, 2160, HD).level, Level::Good);
        // 16:9 on an ultrawide: crops ~26%, no upscale.
        assert_eq!(Fit::of(3840, 2160, WIDE).level, Level::Ok);
        // Slight upscale.
        assert_eq!(Fit::of(2912, 1632, WIDE).level, Level::Ok);
        // 1080p on 3440x1440: upscaled 1.8x.
        assert_eq!(Fit::of(1920, 1080, WIDE).level, Level::Bad);
        // 3:2 on 21:9: crops 37%.
        assert_eq!(Fit::of(4738, 3159, WIDE).level, Level::Bad);
    }

    #[test]
    fn describe() {
        assert_eq!(Fit::of(3840, 2160, HD).to_string(), "fits");
        let solid = Fit::of(64, 64, WIDE).flat();
        assert_eq!(
            (solid.level, solid.to_string().as_str()),
            (Level::Good, "flat: fits")
        );
        assert_eq!(Fit::of(3840, 2160, WIDE).to_string(), "crops 26%");
        assert_eq!(
            Fit::of(1920, 1080, WIDE).to_string(),
            "upscaled 1.8x, crops 26%"
        );
    }
}
