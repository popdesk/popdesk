//! Where the other PC's picture is in the window, and where the mouse is on it.

use crate::protocol::Position;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// The largest centred area with the picture's shape. Never stretches.
pub fn fit(picture: (u32, u32), window: (u32, u32)) -> Area {
    let (pw, ph) = (u64::from(picture.0.max(1)), u64::from(picture.1.max(1)));
    let (ww, wh) = (u64::from(window.0), u64::from(window.1));
    let (width, height) = if ww * ph <= wh * pw {
        (ww, ww * ph / pw)
    } else {
        (wh * pw / ph, wh)
    };
    Area {
        x: ((ww - width) / 2) as i32,
        y: ((wh - height) / 2) as i32,
        width: width.max(1) as i32,
        height: height.max(1) as i32,
    }
}

/// Where a point in the window is on the remote screen. Points beside the
/// picture count as its nearest edge, so edges and corners are easy to hit.
pub fn to_remote(area: Area, x: i32, y: i32) -> Position {
    let scale = |value: i32, length: i32| {
        let last = (length - 1).max(1);
        (value.clamp(0, last) as i64 * 65535 / i64::from(last)) as u16
    };
    Position {
        x: scale(x - area.x, area.width),
        y: scale(y - area.y, area.height),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_picture_in_shape() {
        let area = |x, y, width, height| Area {
            x,
            y,
            width,
            height,
        };
        assert_eq!(fit((1920, 1080), (1920, 1080)), area(0, 0, 1920, 1080));
        assert_eq!(fit((1920, 1080), (1920, 1200)), area(0, 60, 1920, 1080));
        assert_eq!(fit((1920, 1080), (1000, 200)), area(322, 0, 355, 200));
        assert_eq!(fit((1920, 1080), (0, 0)), area(0, 0, 1, 1));
    }

    #[test]
    fn maps_the_mouse_to_the_remote_screen() {
        let area = fit((1920, 1080), (1920, 1200));
        let at = |x, y| {
            let p = to_remote(area, x, y);
            (p.x, p.y)
        };
        assert_eq!(at(0, 60), (0, 0));
        assert_eq!(at(1919, 1139), (65535, 65535));
        assert_eq!(at(0, 0), (0, 0), "above the picture counts as its top edge");
        assert_eq!(at(5000, 5000), (65535, 65535));
        assert_eq!(at(-3, 600).0, 0);
    }
}
