//! Mapping between model coordinates and physical pixels.

use crate::{ControlError, Result};

/// Point on the captured screen, `0..=1000` on both axes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

/// A screen in physical pixels. The origin can be negative: screens
/// left of or above the primary one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl Point {
    pub fn validate(self) -> Result<()> {
        // `contains` is false for NaN, too.
        if (0.0..=1000.0).contains(&self.x) && (0.0..=1000.0).contains(&self.y) {
            Ok(())
        } else {
            Err(ControlError::Invalid(
                "x and y must be between 0 and 1000".into(),
            ))
        }
    }

    /// Physical pixel on `screen`, always inside it.
    #[must_use]
    pub fn to_pixel(self, screen: ScreenRect) -> (i32, i32) {
        let axis = |v: f64, origin: i32, len: i32| {
            let max = (len - 1).max(0);
            origin + ((v / 1000.0 * f64::from(len)).floor() as i32).clamp(0, max)
        };
        (
            axis(self.x, screen.left, screen.width),
            axis(self.y, screen.top, screen.height),
        )
    }
}

/// `0..=65535` coordinates over the virtual desktop for `SendInput`,
/// aimed at the pixel's centre so rounding never hits a neighbour.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn to_absolute(pixel: (i32, i32), desktop: ScreenRect) -> (i32, i32) {
    let axis = |v: i32, origin: i32, len: i32| {
        let offset = i64::from(v) - i64::from(origin);
        ((offset * 2 + 1) * 65_536 / (i64::from(len.max(1)) * 2)).clamp(0, 65_535) as i32
    };
    (
        axis(pixel.0, desktop.left, desktop.width),
        axis(pixel.1, desktop.top, desktop.height),
    )
}

/// Size with the longer side at most `max_side`; never enlarged.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn fit(width: i32, height: i32, max_side: u32) -> (i32, i32) {
    let longest = f64::from(width.max(height).max(1));
    let scale = (f64::from(max_side.max(64)) / longest).min(1.0);
    let side = |v: i32| ((f64::from(v) * scale).round() as i32).max(1);
    (side(width), side(height))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEFT_SCREEN: ScreenRect = ScreenRect {
        left: -2560,
        top: -200,
        width: 2560,
        height: 1440,
    };

    #[test]
    fn points_stay_on_their_screen_even_with_negative_origin() {
        let at = |x, y| Point { x, y }.to_pixel(LEFT_SCREEN);
        assert_eq!(at(0.0, 0.0), (-2560, -200));
        assert_eq!(at(500.0, 500.0), (-1280, 520));
        assert_eq!(at(1000.0, 1000.0), (-1, 1239));
        assert!(
            Point {
                x: f64::NAN,
                y: 1.0
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn absolute_coordinates_hit_the_same_pixel_again() {
        let desktop = ScreenRect {
            left: -2560,
            top: -200,
            width: 6400,
            height: 2160,
        };
        for x in (-2560..3840).step_by(7) {
            let (ax, _) = to_absolute((x, 0), desktop);
            // How Windows maps the value back to a pixel.
            let back = (i64::from(ax) * i64::from(desktop.width) / 65_536) as i32 + desktop.left;
            assert_eq!(back, x);
        }
    }

    #[test]
    fn frames_shrink_but_never_grow() {
        assert_eq!(fit(2560, 1440, 1280), (1280, 720));
        assert_eq!(fit(800, 600, 1280), (800, 600));
    }
}
