//! The pad's own button mapping, applied on the way to the virtual pad.
//!
//! In third-party mode (the claim) the Apex 6 reports its raw buttons and
//! skips the active profile's overrides (openflydigi's "M1 = X"), so the
//! daemon reads layer 0 of the profile (`flydigi::profile`) and applies the
//! plain button-to-button ones to every input report: a remapped button
//! reports its target instead of itself, as the pad's own Xbox interface
//! would. Timing / turbo / keyboard / macro / layer bindings aren't
//! reproduced (the button stays itself).
//!
//! Button bits in the vendor input report (`5A A5 EF`), from SDL's HIDAPI
//! Flydigi driver and checked on the pad: [11] D-pad up/right/down/left 0x01
//! 0x02 0x04 0x08, A 0x10, B 0x20, Back 0x40, X 0x80; [12] Y 0x01, Start 0x02,
//! LB 0x04, RB 0x08, LS 0x40, RS 0x80; [13] C 0x01, Z 0x02, M1-M4 0x04-0x20,
//! LM 0x40, RM 0x80.

use flydigi::profile::{Binding, BUTTONS};

/// A button's place in the report: (byte, bit)
type Bit = (usize, u8);

/// (byte, bit) of each button id in `flydigi::profile::BUTTONS` order
const BITS: [Bit; 22] = [
    (11, 0x10), // a
    (11, 0x20), // b
    (11, 0x80), // x
    (12, 0x01), // y
    (12, 0x04), // lb
    (12, 0x08), // rb
    (11, 0x40), // back
    (12, 0x02), // start
    (12, 0x40), // ls
    (12, 0x80), // rs
    (11, 0x01), // up
    (11, 0x04), // down
    (11, 0x08), // left
    (11, 0x02), // right
    (13, 0x01), // c
    (13, 0x02), // z
    (13, 0x04), // m1
    (13, 0x08), // m2
    (13, 0x10), // m3
    (13, 0x20), // m4
    (13, 0x40), // lm
    (13, 0x80), // rm
];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Remap {
    /// (source bit, target bit or None for "nothing")
    rules: Vec<(Bit, Option<Bit>)>,
    /// "m1 → x" for the log and the socket
    pub described: Vec<(String, String)>,
    /// Bindings left alone (not plain button remaps)
    pub skipped: Vec<String>,
}

impl Remap {
    pub fn from_layer0(entries: &[(u8, Binding)]) -> Remap {
        let mut r = Remap::default();
        let name = |id: u8| BUTTONS.get(id as usize).map_or(format!("button {id}"), |n| n.to_string());
        for (source, binding) in entries {
            let Some(&src) = BITS.get(*source as usize) else { continue };
            match binding {
                Binding::Button(t) if *t == *source => {}
                Binding::Button(t) => match BITS.get(*t as usize) {
                    Some(&dst) => {
                        r.rules.push((src, Some(dst)));
                        r.described.push((name(*source), name(*t)));
                    }
                    None => r.skipped.push(format!("{} (to {})", name(*source), name(*t))),
                },
                Binding::Nothing => {
                    r.rules.push((src, None));
                    r.described.push((name(*source), "nothing".into()));
                }
                Binding::Other => r.skipped.push(name(*source)),
            }
        }
        r
    }

    /// Rewrite an input report's buttons: sources read from the raw report,
    /// so swaps (A ↔ B) work
    pub fn apply(&self, report: &mut [u8; 32]) {
        if self.rules.is_empty() || report[..3] != [0x5A, 0xA5, 0xEF] {
            return;
        }
        let raw = *report;
        for &((byte, bit), _) in &self.rules {
            report[byte] &= !bit;
        }
        for &((byte, bit), target) in &self.rules {
            if raw[byte] & bit != 0 {
                if let Some((tb, tbit)) = target {
                    report[tb] |= tbit;
                }
            }
        }
    }

    /// "m1 → x, rm → a"
    pub fn summary(&self) -> String {
        if self.described.is_empty() {
            return "none".into();
        }
        self.described.iter().map(|(s, t)| format!("{s} → {t}")).collect::<Vec<_>>().join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(b11: u8, b12: u8, b13: u8) -> [u8; 32] {
        let mut r = [0u8; 32];
        r[..3].copy_from_slice(&[0x5A, 0xA5, 0xEF]);
        (r[11], r[12], r[13]) = (b11, b12, b13);
        r
    }

    #[test]
    fn m1_to_x_and_rm_to_a() {
        // The pad's profile: m1 → x (16 → 2), m6 (RM) → a (21 → 0)
        let remap = Remap::from_layer0(&[(16, Binding::Button(2)), (21, Binding::Button(0))]);
        assert_eq!(remap.summary(), "m1 → x, rm → a");
        let mut r = report(0, 0, 0x04);
        remap.apply(&mut r);
        assert_eq!((r[11], r[13]), (0x80, 0), "M1 reports X");
        let mut r = report(0, 0, 0x80);
        remap.apply(&mut r);
        assert_eq!((r[11], r[13]), (0x10, 0), "RM reports A");
        // Untouched buttons stay, X held with M1 is still X
        let mut r = report(0x80 | 0x01, 0x02, 0x04 | 0x08);
        remap.apply(&mut r);
        assert_eq!((r[11], r[12], r[13]), (0x81, 0x02, 0x08));
    }

    #[test]
    fn swaps_and_nothing() {
        let remap = Remap::from_layer0(&[(0, Binding::Button(1)), (1, Binding::Button(0)), (17, Binding::Nothing), (18, Binding::Other)]);
        let mut r = report(0x10, 0, 0x08 | 0x10);
        remap.apply(&mut r);
        assert_eq!((r[11], r[13]), (0x20, 0x10), "A reports B, M2 nothing, M3 (macro) untouched");
        assert_eq!(remap.skipped, vec!["m3".to_string()]);
    }

    #[test]
    fn leaves_other_reports() {
        let remap = Remap::from_layer0(&[(16, Binding::Button(2))]);
        let mut r = report(0, 0, 0x04);
        r[2] = 0x01;
        let before = r;
        remap.apply(&mut r);
        assert_eq!(r, before);
    }
}
