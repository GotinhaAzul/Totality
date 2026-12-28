//! ASCII drawings for the native Tern view: plain characters that Tern sets in
//! its mono face and the scoped sheet colors. The wolves are the sprite of
//! `ui::art` at a finer grain, so both interfaces show the same animals.

/// Skoll, who chases the sun.
pub(super) const SKOLL: &str = include_str!("art/skoll.txt");

/// The sun at totality: a hollow core inside its corona.
pub(super) const ECLIPSE: &str = include_str!("art/eclipse.txt");

/// Hati, who chases the moon: Skoll mirrored.
pub(super) const HATI: &str = include_str!("art/hati.txt");

/// The moon crossing the sun, one frame per line. The sheet shows one line at
/// a time and steps through them, so the host animates it without a redraw.
pub(super) const TRANSIT: &str = "\
(    )
(#   )
(##  )
(### )
(####)
( ###)
(  ##)
(   #)";
/// The same mark at rest, while a decision waits or motion is reduced.
pub(super) const TOTAL: &str = "(####)";

const METER_CELLS: usize = 10;

/// `###.......`, split into its filled and empty parts. Any use at all shows
/// one cell, and only a full window fills the last one.
pub(super) fn meter(percent: f64) -> (String, String) {
    let cells = (percent.clamp(0.0, 100.0) / 100.0 * METER_CELLS as f64) as usize;
    let filled = if percent > 0.0 { cells.max(1) } else { 0 };
    ("#".repeat(filled), ".".repeat(METER_CELLS - filled))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawings_are_ascii_and_the_wolves_match() {
        for art in [SKOLL, ECLIPSE, HATI, TRANSIT, TOTAL] {
            assert!(art.is_ascii());
        }
        assert_eq!(SKOLL.lines().count(), HATI.lines().count());
        assert!(TRANSIT.lines().all(|frame| frame.len() == TOTAL.len()));
    }

    #[test]
    fn the_meter_is_honest_at_both_ends() {
        let cells = |p| meter(p).0.len();
        assert_eq!([cells(0.0), cells(0.4), cells(35.0)], [0, 1, 3]);
        assert_eq!([cells(99.0), cells(100.0), cells(140.0)], [9, 10, 10]);
        let (on, off) = meter(35.0);
        assert_eq!(on.len() + off.len(), 10);
    }
}
