//! Fitting columns and hints into a terminal of any width. Pure functions,
//! so the tricky part of browse's layout can be tested without a terminal.

/// Which columns to show, and how wide, when there are `avail` cells.
/// Returns the scrolling strip and the pinned columns separately, so the
/// caller can push the pinned ones to the right edge.
///
/// `widths` are what each column would like (gap included). The last
/// `pinned` columns are always shown: they're the narrow mark columns. The
/// rest scroll sideways as a strip, keeping `focus` in view: the strip
/// starts as far left as it can while still showing all of `focus`. Columns
/// up to the focus may be cut short to fit; columns past it only show whole,
/// since half a column is just noise. Focus on a pinned column shows the
/// strip from its start, where the names are.
pub fn visible(widths: &[u16], pinned: usize, focus: usize, avail: u16) -> (Cols, Cols) {
    let strip_len = widths.len() - pinned;
    let mut left = avail;
    let mut marks = Vec::new();
    for (i, &w) in widths.iter().enumerate().skip(strip_len) {
        let w = w.min(left);
        marks.push((i, w));
        left -= w;
    }
    // R101: `(a..=b)` is an inclusive range; `find` takes the first start
    // whose columns, up to and including the focus, all fit.
    let focus = if focus < strip_len { focus } else { 0 };
    let fits =
        |s: usize| widths[s..=focus].iter().map(|&w| u32::from(w)).sum::<u32>() <= u32::from(left);
    let start = (0..=focus).find(|&s| fits(s)).unwrap_or(focus);
    let mut strip = Vec::new();
    for (i, &w) in widths[..strip_len].iter().enumerate().skip(start) {
        if left == 0 || (i > focus && w > left) {
            break;
        }
        let w = w.min(left);
        strip.push((i, w));
        left -= w;
    }
    (strip, marks)
}

/// Columns to draw: (index, width).
pub type Cols = Vec<(usize, u16)>;

/// Cut `s` to `width` characters, marking the cut with "…".
pub fn truncate(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        return s.to_string();
    }
    if width == 0 {
        return String::new();
    }
    // R101: `chars()` walks characters, not bytes, so a multi-byte name
    // can't be cut in the middle of a character.
    let mut out: String = s.chars().take(width - 1).collect();
    out.push('…');
    out
}

/// Which hints fit in `width` cells: drop the least important (lowest
/// `rank`) until the rest fit, keeping their order. A hint is
/// `(text width, rank)`; `gap` cells go between hints.
pub fn hints_that_fit(hints: &[(usize, u8)], gap: usize, width: usize) -> Vec<usize> {
    let mut keep: Vec<usize> = (0..hints.len()).collect();
    let total = |keep: &[usize]| -> usize {
        keep.iter().map(|&i| hints[i].0).sum::<usize>() + gap * keep.len().saturating_sub(1)
    };
    while total(&keep) > width && !keep.is_empty() {
        // R101: `min_by_key` returns the first of equal minimums; dropping
        // by position keeps the order of what's left.
        let (pos, _) = keep
            .iter()
            .enumerate()
            .min_by_key(|&(_, &i)| hints[i].1)
            .expect("not empty");
        keep.remove(pos);
    }
    keep
}

#[cfg(test)]
mod tests {
    use super::*;

    // Columns: name 30, source 20, size 11, then two marks (2 wide).
    const W: [u16; 5] = [30, 20, 11, 2, 2];
    const MARKS: [(usize, u16); 2] = [(3, 2), (4, 2)];

    #[test]
    fn everything_fits_when_wide() {
        assert_eq!(
            visible(&W, 2, 0, 100),
            (vec![(0, 30), (1, 20), (2, 11)], MARKS.to_vec())
        );
    }

    #[test]
    fn narrow_shows_columns_past_the_focus_only_whole() {
        // 40 cells: marks 4, name 30; the source (20) doesn't fit in 6.
        assert_eq!(visible(&W, 2, 0, 40), (vec![(0, 30)], MARKS.to_vec()));
        // 56: the source fits whole, the size (11) doesn't fit in 2.
        assert_eq!(visible(&W, 2, 0, 56).0, vec![(0, 30), (1, 20)]);
    }

    #[test]
    fn focus_scrolls_the_strip_but_not_the_marks() {
        // Focus on size: name + source + size = 61 > 36, source + size = 31 fits.
        assert_eq!(
            visible(&W, 2, 2, 40),
            (vec![(1, 20), (2, 11)], MARKS.to_vec())
        );
        // Focus on a mark column shows the strip from the start.
        assert_eq!(visible(&W, 2, 3, 40), visible(&W, 2, 0, 40));
        // A focus too wide for the room still starts at the focus.
        assert_eq!(visible(&W, 2, 0, 20).0, vec![(0, 16)]);
    }

    #[test]
    fn truncates_by_character() {
        assert_eq!(truncate("catppuccin.png", 20), "catppuccin.png");
        assert_eq!(truncate("catppuccin.png", 6), "catpp…");
        assert_eq!(truncate("über", 2), "ü…");
        assert_eq!(truncate("x", 0), "");
    }

    #[test]
    fn drops_least_important_hints_first() {
        let hints = [(5, 9), (4, 1), (6, 5), (3, 9)];
        assert_eq!(hints_that_fit(&hints, 2, 100), vec![0, 1, 2, 3]);
        // 5+4+6+3 + 3 gaps*2 = 24; dropping rank 1 gives 5+6+3 + 4 = 18.
        assert_eq!(hints_that_fit(&hints, 2, 20), vec![0, 2, 3]);
        assert_eq!(hints_that_fit(&hints, 2, 10), vec![0, 3]);
    }
}
