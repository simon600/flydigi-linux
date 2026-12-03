//! Where the dock's 162 LEDs sit: a downward-pointing triangle on a hex grid,
//! 16 rows of 14, 15, 16, 15, 14, 13 … 3, numbered row by row from the top
//! left (the frame order). Positions use doubled columns: `x2` steps by 2
//! along a row and neighbouring rows are offset by 1, so LEDs straight above
//! one another share `x2`.

use crate::{Rgb, LED_COUNT};
use std::sync::OnceLock;

pub const ROW_LENGTHS: [usize; 16] = [14, 15, 16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3];

/// One full frame for the dock's 162 LEDs, in wire order
pub type Frame = [Rgb; LED_COUNT];

/// Built-in static patterns for the dock's triangular hex grid
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// Every LED in `color`
    Full,
    /// Outer `width` ring(s) in `color`, inside in `background`
    Outline,
    /// Concentric rings cycling through `colors` (or `[color, background]`)
    Rings,
    /// Horizontal rows cycling through `colors` (or `[color, background]`)
    Stripes,
    /// Hex 3-colouring: one third in `color` (or cycling `colors`)
    Dots,
    /// Smooth top-to-bottom gradient across `colors` (or `[color, background]`)
    Gradient,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Led {
    pub row: usize,
    pub col: usize,
    /// Doubled column, centred on 0
    pub x2: i32,
}

pub fn leds() -> Vec<Led> {
    let mut out = Vec::with_capacity(LED_COUNT);
    for (row, &len) in ROW_LENGTHS.iter().enumerate() {
        for col in 0..len {
            out.push(Led { row, col, x2: 2 * col as i32 - (len as i32 - 1) });
        }
    }
    out
}

/// Each LED's hex neighbours (up to 6), by index
pub fn neighbours() -> Vec<Vec<usize>> {
    let leds = leds();
    leds.iter()
        .map(|a| {
            leds.iter()
                .enumerate()
                .filter(|(_, b)| {
                    let dr = a.row.abs_diff(b.row);
                    let dx = (a.x2 - b.x2).abs();
                    (dr == 0 && dx == 2) || (dr == 1 && dx == 1)
                })
                .map(|(i, _)| i)
                .collect()
        })
        .collect()
}

/// Rings from the edge: 0 for the LEDs on the outline, 1 for the ones just
/// inside, and so on
pub fn edge_depth() -> Vec<u8> {
    let nb = neighbours();
    let mut depth: Vec<Option<u8>> = nb.iter().map(|n| (n.len() < 6).then_some(0)).collect();
    let mut level = 0u8;
    while depth.iter().any(Option::is_none) {
        let next: Vec<usize> = (0..LED_COUNT)
            .filter(|&i| depth[i].is_none() && nb[i].iter().any(|&j| depth[j] == Some(level)))
            .collect();
        level += 1;
        for i in next {
            depth[i] = Some(level);
        }
    }
    depth.into_iter().map(|d| d.unwrap_or(0)).collect()
}

/// A 3-colouring of the hex grid (0, 1, 2): no two neighbours share one, so
/// one class is an evenly spaced third of the LEDs
pub fn hex_class(led: &Led) -> u8 {
    // Axial coordinates: q = (x2 - row) / 2 (x2 + row is odd for every LED on
    // this panel, so shift by one), r = row; the class is (q - r) mod 3
    let q = (led.x2 - led.row as i32 - 1).div_euclid(2);
    (q - led.row as i32).rem_euclid(3) as u8
}

struct Geometry {
    leds: Vec<Led>,
    depth: Vec<u8>,
}

fn geometry() -> &'static Geometry {
    static G: OnceLock<Geometry> = OnceLock::new();
    G.get_or_init(|| Geometry { leds: leds(), depth: edge_depth() })
}

fn lerp(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    [m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2])]
}

/// Render a static shape onto the dock's 162-LED grid.
///
/// When `colors` is empty, `[color, background]` is used for multi-colour shapes
/// (`Rings`, `Stripes`, `Gradient`), and `Dots` lights class 0 in `color` on `background`.
pub fn render_shape(shape: Shape, color: Rgb, background: Rgb, width: u8, colors: &[Rgb]) -> Frame {
    let g = geometry();
    let pair = [color, background];
    let list: &[Rgb] = if colors.is_empty() { &pair } else { colors };
    let cycle = |n: usize| list[n % list.len()];
    let last_row = (ROW_LENGTHS.len() - 1) as f32;
    let mut frame = [[0u8; 3]; LED_COUNT];
    for (i, px) in frame.iter_mut().enumerate() {
        let led = &g.leds[i];
        *px = match shape {
            Shape::Full => color,
            Shape::Outline => {
                if g.depth[i] < width.max(1) { color } else { background }
            }
            Shape::Rings => cycle(g.depth[i] as usize),
            Shape::Stripes => cycle(led.row),
            Shape::Dots => {
                let class = hex_class(led) as usize;
                if colors.is_empty() {
                    if class == 0 { color } else { background }
                } else {
                    cycle(class)
                }
            }
            Shape::Gradient => {
                if list.len() == 1 {
                    list[0]
                } else {
                    let pos = led.row as f32 / last_row * (list.len() - 1) as f32;
                    let k = (pos.floor() as usize).min(list.len() - 2);
                    lerp(list[k], list[k + 1], pos - k as f32)
                }
            }
        };
    }
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    const C: Rgb = [10, 20, 30];
    const B: Rgb = [0, 0, 0];

    fn count(frame: &Frame, c: Rgb) -> usize {
        frame.iter().filter(|x| **x == c).count()
    }

    #[test]
    fn shape_full_and_outline() {
        assert_eq!(count(&render_shape(Shape::Full, C, B, 1, &[]), C), LED_COUNT);
        let outline = render_shape(Shape::Outline, C, B, 1, &[]);
        assert_eq!(count(&outline, C), 14 + 3 + 2 * 14);
        let thick = render_shape(Shape::Outline, C, B, 2, &[]);
        assert!(count(&thick, C) > count(&outline, C));
    }

    #[test]
    fn shape_dots_stripes_rings_gradient() {
        let n = count(&render_shape(Shape::Dots, C, B, 1, &[]), C);
        assert!((50..=58).contains(&n), "{n}");

        let grad = render_shape(Shape::Gradient, C, B, 1, &[[0, 0, 0], [150, 150, 150]]);
        assert_eq!(grad[0], [0, 0, 0]);
        assert_eq!(grad[LED_COUNT - 1], [150, 150, 150]);
        assert_eq!(grad[14 + 15], [20, 20, 20]);

        let stripes = render_shape(Shape::Stripes, C, B, 1, &[[1, 0, 0], [2, 0, 0], [3, 0, 0]]);
        assert_eq!((stripes[0], stripes[14], stripes[29], stripes[45]), ([1, 0, 0], [2, 0, 0], [3, 0, 0], [1, 0, 0]));

        let rings = render_shape(Shape::Rings, C, B, 1, &[]);
        assert_eq!(rings[0], C);
    }

    #[test]
    fn counts() {
        assert_eq!(leds().len(), LED_COUNT);
        assert_eq!(ROW_LENGTHS.iter().sum::<usize>(), LED_COUNT);
    }

    #[test]
    fn neighbours_are_symmetric_and_at_most_six() {
        let nb = neighbours();
        for (i, n) in nb.iter().enumerate() {
            assert!(n.len() <= 6 && !n.is_empty());
            for &j in n {
                assert!(nb[j].contains(&i));
            }
        }
        // Somewhere inside has all six
        assert!(nb.iter().any(|n| n.len() == 6));
    }

    #[test]
    fn edge_is_rows_ends_and_top_and_bottom() {
        let d = edge_depth();
        let leds = leds();
        for (i, l) in leds.iter().enumerate() {
            let on_edge = l.row == 0 || l.row == 15 || l.col == 0 || l.col == ROW_LENGTHS[l.row] - 1;
            assert_eq!(d[i] == 0, on_edge, "{l:?}");
        }
        assert!(*d.iter().max().unwrap() >= 3);
    }

    #[test]
    fn hex_classes_never_touch() {
        let leds = leds();
        for (i, n) in neighbours().iter().enumerate() {
            for &j in n {
                assert_ne!(hex_class(&leds[i]), hex_class(&leds[j]), "{:?} {:?}", leds[i], leds[j]);
            }
        }
    }
}
