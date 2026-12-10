//! Vim-motion navigation for the flat worktree list (see `grid::move_in_list`):
//! `j`/`k` move down/up and clamp at the ends, `g` jumps to the first item,
//! `G` to the last or, with a count prefix (`nG`), to the nth (1-based, clamped).

/// A single vim-motion action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motion {
    Up,
    Down,
    First,
    /// `G` with optional 1-based count prefix.
    Last {
        count: Option<usize>,
    },
}

/// Clamp a selection index whenever the item list shrinks.
pub fn clamp_selection(current: usize, item_count: usize) -> usize {
    if item_count == 0 {
        0
    } else {
        current.min(item_count - 1)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // clamp_selection
    // -----------------------------------------------------------------------

    #[test]
    fn clamp_when_list_shrinks() {
        // 5 items → 3 items; selection was 4 → should become 2.
        assert_eq!(clamp_selection(4, 3), 2);
    }

    #[test]
    fn clamp_valid_selection_unchanged() {
        assert_eq!(clamp_selection(1, 5), 1);
    }

    #[test]
    fn clamp_empty_list_returns_zero() {
        assert_eq!(clamp_selection(99, 0), 0);
    }
}
