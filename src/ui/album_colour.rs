//! The colour of what is playing, taken from its cover.
//!
//! The window is grey: a fixed accent colour, belonging to nothing,
//! would read as a mistake. This colour
//! belongs to something: it is the cover's own, so it names the album
//! playing, on the play button, the seek bar and the playing row of the
//! library and the Queue. A grey cover gives no colour and the window
//! stays as it was; no cover, the same.
//!
//! **Read once per track that changes the cover**, from the picture
//! already decoded for the transport bar (256 pixels at most on a side),
//! so it costs one pass over at most 65 536 pixels and nothing after.
//!
//! **Its lightness is fixed**, and only its hue and how much of it there
//! is come from the cover: a dark cover would otherwise give a colour
//! that cannot be read on a dark window, and a pale one a play button
//! whose icon disappears. At [`LIGHTNESS`] the dark icon on it and the
//! colour on the window's background both stay readable whatever the
//! cover.

/// The lightness every album colour is drawn at, in HSL's 0..1.
const LIGHTNESS: f64 = 0.66;
/// The most saturation an album colour is given: a vivid cover gives a
/// strong colour, never a loud one.
const MOST_SATURATION: f64 = 0.62;
/// Below this share of vivid pixels the cover is called grey and gives
/// no colour. A black-and-white cover with a small coloured stamp is
/// grey; a cover a fifth of which is strongly coloured is not.
const LEAST_VIVID: f64 = 0.06;

/// An album colour, 0..=255 a channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colour {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Colour {
    pub fn css(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
}

/// The colour of a cover given as rows of pixels (`channels` 3 or 4 bytes
/// each, `rowstride` bytes a row), or `None` for a grey one.
///
/// Each pixel weighs by how vivid it is (saturation times value), so
/// black, white and grey count for nothing and a coloured area for as
/// much as it is coloured. Hues are averaged as directions on the colour
/// wheel, not as numbers, so red at 350° and red at 10° give red, not
/// cyan.
pub fn of_pixels(pixels: &[u8], width: usize, height: usize, rowstride: usize, channels: usize) -> Option<Colour> {
    let (mut x, mut y, mut weight, mut saturation) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    let mut count = 0usize;
    for row in 0..height {
        let line = pixels.get(row * rowstride..)?;
        for col in 0..width {
            let p = line.get(col * channels..col * channels + 3)?;
            let (h, s, v) = hsv(p[0], p[1], p[2]);
            let w = s * v;
            x += w * h.to_radians().cos();
            y += w * h.to_radians().sin();
            weight += w;
            saturation += w * s;
            count += 1;
        }
    }
    if count == 0 || weight / (count as f64) < LEAST_VIVID {
        return None;
    }
    let hue = y.atan2(x).to_degrees().rem_euclid(360.0);
    let s = (saturation / weight).min(MOST_SATURATION);
    let (r, g, b) = hsl_to_rgb(hue, s, LIGHTNESS);
    Some(Colour { r, g, b })
}

fn hsv(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
    let (r, g, b) = (r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let h = if d == 0.0 {
        0.0
    } else if max == r {
        60.0 * ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    let s = if max == 0.0 { 0.0 } else { d / max };
    (h, s, max)
}

fn hsl_to_rgb(h: f64, s: f64, l: f64) -> (u8, u8, u8) {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = match (h / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let to = |v: f64| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    (to(r), to(g), to(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(pixel: impl Fn(usize, usize) -> [u8; 3], side: usize) -> Vec<u8> {
        (0..side).flat_map(|y| (0..side).map(move |x| (x, y))).flat_map(|(x, y)| pixel(x, y)).collect()
    }

    fn hue_of(c: Colour) -> f64 {
        hsv(c.r, c.g, c.b).0
    }

    #[test]
    fn a_grey_cover_gives_no_colour() {
        let px = image(|x, y| if (x + y) % 2 == 0 { [0, 0, 0] } else { [230, 230, 230] }, 32);
        assert_eq!(of_pixels(&px, 32, 32, 32 * 3, 3), None);
    }

    #[test]
    fn a_small_stamp_on_black_and_white_is_still_grey() {
        // Two pixels in a hundred strongly red.
        let px = image(|x, y| if y * 10 + x < 2 { [220, 20, 20] } else if x % 2 == 0 { [0, 0, 0] } else { [255, 255, 255] }, 10);
        assert_eq!(of_pixels(&px, 10, 10, 30, 3), None);
    }

    #[test]
    fn a_red_cover_is_red_at_the_fixed_lightness() {
        let px = image(|_, _| [200, 30, 30], 16);
        let c = of_pixels(&px, 16, 16, 48, 3).unwrap();
        let h = hue_of(c);
        assert!(!(15.0..=345.0).contains(&h), "{c:?} at hue {h}");
        let l = (c.r.max(c.g).max(c.b) as f64 + c.r.min(c.g).min(c.b) as f64) / 2.0 / 255.0;
        assert!((l - LIGHTNESS).abs() < 0.01, "{c:?} at lightness {l}");
    }

    #[test]
    fn reds_either_side_of_zero_average_to_red() {
        // Half the cover at hue 350, half at hue 10: red, not cyan.
        let px = image(|x, _| if x < 8 { [220, 20, 53] } else { [220, 53, 20] }, 16);
        let h = hue_of(of_pixels(&px, 16, 16, 48, 3).unwrap());
        assert!(!(15.0..=345.0).contains(&h), "hue {h}");
    }

    #[test]
    fn grey_pixels_do_not_pull_the_hue() {
        // A blue quarter on a mid-grey field stays blue.
        let px = image(|x, y| if x < 8 && y < 8 { [30, 60, 220] } else { [128, 128, 128] }, 16);
        let h = hue_of(of_pixels(&px, 16, 16, 48, 3).unwrap());
        assert!((215.0..=240.0).contains(&h), "hue {h}");
    }

    #[test]
    fn the_alpha_channel_and_row_padding_are_stepped_over() {
        // Four channels and two bytes of padding at the end of each row.
        let side = 4;
        let stride = side * 4 + 2;
        let mut px = vec![0u8; stride * side];
        for y in 0..side {
            for x in 0..side {
                px[y * stride + x * 4..y * stride + x * 4 + 4].copy_from_slice(&[20, 180, 40, 255]);
            }
        }
        let h = hue_of(of_pixels(&px, side, side, stride, 4).unwrap());
        assert!((110.0..=140.0).contains(&h), "hue {h}");
    }

    #[test]
    fn saturation_is_held_under_its_ceiling() {
        let px = image(|_, _| [255, 0, 0], 8);
        let c = of_pixels(&px, 8, 8, 24, 3).unwrap();
        let (_, s, _) = hsv(c.r, c.g, c.b);
        // HSV saturation of an HSL colour at s = 0.62, l = 0.66 is about 0.6.
        assert!(s < 0.75, "{c:?} saturation {s}");
    }
}
