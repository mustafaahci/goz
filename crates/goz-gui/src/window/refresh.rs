//! A refresh shows its rows all at once, and in place.
//!
//! gozd answers a refresh a block at a time: the first rows soon, but the
//! ones on screen, far down millions of results, a second later. Shown as
//! they came, the first block alone took the selection away (and with it
//! the preview) until the other came, and a refresh after it, sooner than
//! that, kept the other from ever coming. So a refresh's blocks are held
//! back ([`Gather`]) until all it asked for are here, and the rows before it
//! stay on screen, selected and usable, meanwhile.
//!
//! Files added or removed above the view move every row below them. The
//! rows held before and after say how far ([`shift`]), and the list scrolls
//! by as much, so the files in view stay where they are. At the very top the
//! list stays there: new files show up. When the files in view moved to a
//! block not asked for, it is asked for too. So is the selected file's when
//! it is in none: each block is the index a moment later, and the file may
//! have crossed from one to the other in between.

use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use windows_sys::Win32::Graphics::Gdi::{RDW_FRAME, RDW_INVALIDATE};
use windows_sys::Win32::UI::Controls::{LVNI_FOCUSED, LVNI_SELECTED};

use super::{App, TIMER_REFRESH};
use crate::client::{BLOCK_ROWS, Failure, Job, Reply};
use crate::win::{self, lv};

/// How long a refresh put off for rows wanted now waits.
const PUT_OFF_MS: u32 = 1000;

/// How often a refresh asks for more before it shows what it has.
const ROUNDS: u32 = 2;

/// How many rows around where the selected file should be are looked in.
const NEAR: usize = 16;

/// The blocks of a refresh, held back until all are here.
#[derive(Default)]
pub struct Gather {
    asked: BTreeSet<u32>,
    waiting: BTreeSet<u32>,
    came: Vec<Reply>,
    /// How often more was asked for.
    rounds: u32,
    /// Another refresh was wanted meanwhile: it runs after this one.
    pub again: Cell<bool>,
}

impl Gather {
    /// Waits for `blocks` too: those not asked for yet, which are given.
    fn ask(&mut self, blocks: impl IntoIterator<Item = u32>) -> Vec<u32> {
        let new: Vec<u32> = blocks
            .into_iter()
            .filter(|&b| self.asked.insert(b))
            .collect();
        self.waiting.extend(&new);
        new
    }

    /// Waits for `blocks` again, asked for or not.
    fn ask_again(&mut self, blocks: impl IntoIterator<Item = u32>) -> Vec<u32> {
        let blocks: BTreeSet<u32> = blocks.into_iter().collect();
        self.asked.extend(&blocks);
        self.waiting.extend(&blocks);
        blocks.into_iter().collect()
    }

    /// Takes the answer for `block`, in place of an earlier one; whether it
    /// was the last one.
    fn take(&mut self, block: u32, reply: Reply) -> bool {
        self.waiting.remove(&block);
        self.came.retain(|r| match r {
            Reply::Block { block: b, .. } | Reply::Failed { block: b, .. } => *b != block,
            _ => true,
        });
        self.came.push(reply);
        self.waiting.is_empty()
    }

    /// The rows that came, each with its place; the newest answer's first.
    fn rows(&self) -> impl Iterator<Item = (usize, &[u16])> {
        self.came.iter().rev().flat_map(|reply| {
            let (block, rows) = match reply {
                Reply::Block { block, rows, .. } => (*block, &rows[..]),
                _ => (0, &[][..]),
            };
            let first = block as usize * BLOCK_ROWS as usize;
            rows.iter()
                .enumerate()
                .map(move |(i, row)| (first + i, &row.path[..]))
        })
    }

    /// How many rows there are now, as the last answer says.
    fn total(&self) -> u64 {
        let total = |r: &Reply| match r {
            Reply::Block { total, .. } => Some(*total),
            _ => None,
        };
        self.came.iter().rev().find_map(total).unwrap_or(0)
    }
}

/// How many rows further down the files around row `near` of `old` are in
/// `new`: as far as the nearest file that is in both, the one below first.
/// `None` when no file is.
fn shift<'a>(
    old: &HashMap<&[u16], usize>,
    new: impl Iterator<Item = (usize, &'a [u16])>,
    near: usize,
) -> Option<isize> {
    new.filter_map(|(now, path)| old.get(path).map(|&was| (was, now)))
        .min_by_key(|&(was, _)| (was.abs_diff(near), was < near))
        .map(|(was, now)| now as isize - was as isize)
}

/// The blocks of `rows`, of a result of `total` rows.
fn blocks_of(rows: Range<usize>, total: u64) -> Range<u32> {
    let end = rows.end.min(usize::try_from(total).unwrap_or(usize::MAX));
    if rows.start >= end {
        return 0..0;
    }
    let block = |row: usize| (row / BLOCK_ROWS as usize) as u32;
    block(rows.start)..block(end - 1) + 1
}

fn moved_by(rows: &Range<usize>, by: isize) -> Range<usize> {
    rows.start.saturating_add_signed(by)..rows.end.saturating_add_signed(by)
}

/// What an answer from gozd makes of a refresh.
pub(super) enum Gathered {
    /// Not a refresh's: taken as it is.
    Alone(Reply),
    /// The refresh has more to come.
    Waiting,
    /// All of it, in the order to take it in, and how far down the files in
    /// view moved.
    Whole(Vec<Reply>, isize),
}

impl App {
    /// The blocks a refresh of the rows on screen asks for: the first, the
    /// selected file's and the ones in view, which come first.
    pub(super) fn refresh_blocks(&self, gather: &mut Gather) -> Vec<u32> {
        let (view, chosen) = (self.visible_items(), self.chosen_row());
        let m = self.model.borrow();
        let chosen = chosen.filter(|&i| m.peek(i).is_some());
        gather.ask(
            core::iter::once(0)
                .chain(
                    chosen
                        .into_iter()
                        .flat_map(|i| blocks_of(i..i + 1, m.total)),
                )
                .chain(blocks_of(view, m.total)),
        )
    }

    /// The selected row the preview follows: the focused one, else the first.
    fn chosen_row(&self) -> Option<usize> {
        let row = lv::next_item(self.list, -1, LVNI_FOCUSED | LVNI_SELECTED);
        let row = if row < 0 {
            lv::next_item(self.list, -1, LVNI_SELECTED)
        } else {
            row
        };
        usize::try_from(row).ok()
    }

    /// Holds `reply` back if it is part of a refresh with more to come.
    pub(super) fn gather(&self, reply: Reply) -> Gathered {
        let (epoch, block) = match &reply {
            Reply::Block { epoch, block, .. }
            // Refused, its rows stay empty; any other failure is the whole
            // refresh's.
            | Reply::Failed { epoch, block, failure: Failure::Refused(_) } => (*epoch, *block),
            _ => return Gathered::Alone(reply),
        };
        let (view, chosen) = (self.visible_items(), self.chosen_row());
        let mut m = self.model.borrow_mut();
        let Some(mut pending) = m
            .pending
            .take_if(|p| p.epoch == epoch && p.gather.is_some())
        else {
            return Gathered::Alone(reply);
        };
        let gather = pending.gather.as_mut().expect("checked above");
        if !gather.take(block, reply) {
            m.pending = Some(pending);
            return Gathered::Waiting;
        }
        let old: HashMap<&[u16], usize> = m.held_rows().map(|(i, r)| (&r.path[..], i)).collect();
        // At the top, new files are to show.
        let moved = match view.start {
            0 => 0,
            top => shift(&old, gather.rows(), top).unwrap_or(0),
        };
        let total = gather.total();
        let view = blocks_of(moved_by(&view, moved), total);
        let mut more = Vec::new();
        if gather.rounds < ROUNDS {
            gather.rounds += 1;
            if let Some(i) = chosen
                && let Some(file) = m.peek(i)
                && !gather.rows().any(|(_, path)| *path == *file.path)
                && let Some(by) = shift(&old, gather.rows(), i)
            {
                let i = i.saturating_add_signed(by);
                more = gather.ask_again(blocks_of(i.saturating_sub(NEAR)..i + NEAR, total));
            }
            more.extend(gather.ask(view.clone()));
        }
        if !more.is_empty() {
            let search = Arc::clone(&pending.search);
            m.pending = Some(pending);
            drop(m);
            for block in more {
                let search = Arc::clone(&search);
                self.worker.push(Job::Block {
                    epoch,
                    block,
                    search,
                });
            }
            return Gathered::Waiting;
        }
        let mut came = core::mem::take(&mut gather.came);
        // The first taken in are the first to go when there is no room, and
        // a refused block is no failure of the others.
        came.sort_by_key(|reply| match reply {
            Reply::Block { block, .. } => (false, *block != 0, Reverse(block.abs_diff(view.start))),
            _ => (true, false, Reverse(0)),
        });
        m.pending = Some(pending);
        Gathered::Whole(came, moved)
    }

    /// Takes in a whole refresh, the files in view `moved` rows further
    /// down: they stay where they are on screen.
    pub(super) fn show_refresh(&self, replies: Vec<Reply>, moved: isize) {
        let took = |r: &Reply| match r {
            Reply::Block { elapsed, .. } => *elapsed,
            _ => Duration::ZERO,
        };
        let slowest = replies.iter().map(took).max().unwrap_or_default();
        // The scroll would show the old rows in the new ones' places.
        let quiet = moved != 0 && !self.list_frozen.get() && win::is_visible(self.list);
        if quiet {
            win::set_redraw(self.list, false);
        }
        for reply in replies {
            self.take_reply(reply);
        }
        // The next live update waits by what this one cost.
        self.model.borrow_mut().elapsed = Some(slowest);
        if moved != 0 {
            let dy = self.scroll_for(moved);
            if dy != 0 {
                lv::scroll(self.list, 0, dy);
            }
        }
        if quiet {
            win::set_redraw(self.list, true);
            win::redraw(self.list, None, RDW_INVALIDATE | RDW_FRAME);
        }
    }

    /// Rows are wanted now while a refresh is on its way, which gozd is
    /// asked for alone: it is put off. A content search's refresh only reads
    /// what was found, and is left. Whether one was: the blocks asked for
    /// before are forgotten then.
    pub(super) fn put_off_refresh(&self) -> bool {
        let shown = {
            let mut m = self.model.borrow_mut();
            let refresh =
                |p: &mut crate::model::Pending| p.gather.is_some() && p.search.content.is_none();
            if m.pending.take_if(refresh).is_none() {
                return false;
            }
            m.forget_requests();
            m.shown
        };
        self.worker.begin(shown);
        // A timer of this window.
        win::set_timer(self.hwnd, TIMER_REFRESH, PUT_OFF_MS);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: usize = BLOCK_ROWS as usize;

    fn block(block: u32, total: u64) -> Reply {
        Reply::Block {
            epoch: 1,
            block,
            rows: Vec::new(),
            total,
            incomplete: false,
            metadata_pending: false,
            total_size: None,
            offline: Vec::new(),
            elapsed: Duration::ZERO,
        }
    }

    #[test]
    fn a_refresh_is_whole_once_every_block_is_here() {
        let mut g = Gather::default();
        assert_eq!(g.ask([0, 7, 0, 7, 8]), [0, 7, 8]);
        assert!(!g.take(7, block(7, 9000)));
        assert!(!g.take(0, block(0, 9001)));
        // The files moved on to the next block meanwhile.
        assert_eq!(g.ask([8, 9]), [9]);
        assert!(!g.take(8, block(8, 9002)));
        assert!(g.take(9, block(9, 9003)));
        assert_eq!(g.total(), 9003);
        // A file in neither 8 nor 9: both are looked in once more.
        assert_eq!(g.ask_again([9, 8]), [8, 9]);
        assert!(!g.take(9, block(9, 9004)));
        assert!(g.take(8, block(8, 9005)));
        assert_eq!((g.came.len(), g.total()), (4, 9005));
    }

    #[test]
    fn files_move_as_far_as_the_nearest_one_found() {
        let name = |s: &str| -> Vec<u16> { s.encode_utf16().collect() };
        let (a, b, c, d, new) = (name("a"), name("b"), name("c"), name("d"), name("new"));
        let old = HashMap::from([(&a[..], 10), (&b[..], 11), (&c[..], 12), (&d[..], 13)]);
        let by = |rows: &[(usize, &[u16])], near| shift(&old, rows.iter().copied(), near);
        // Two came in above all, and one between b and c.
        let rows = [
            (12, &a[..]),
            (13, &b[..]),
            (14, &new[..]),
            (15, &c[..]),
            (16, &d[..]),
        ];
        assert_eq!(by(&rows, 10), Some(2));
        assert_eq!(by(&rows, 13), Some(3));
        // b is gone: c, below it, says how far, not a above.
        let rows = [(10, &a[..]), (11, &c[..]), (12, &d[..])];
        assert_eq!(by(&rows, 11), Some(-1));
        assert_eq!(by(&[(5, &new[..])], 11), None);
        assert_eq!(by(&[], 11), None);
    }

    #[test]
    fn the_blocks_of_rows_end_with_the_result() {
        assert_eq!(blocks_of(0..30, 5_000_000), 0..1);
        assert_eq!(blocks_of(B - 1..B + 1, 5_000_000), 0..2);
        assert_eq!(blocks_of(B - 1..B, 5_000_000), 0..1);
        assert_eq!(blocks_of(B * 3..B * 3 + 40, B as u64 * 3), 0..0);
        assert_eq!(blocks_of(0..1, 0), 0..0);
        assert_eq!(moved_by(&(5..40), -10), 0..30);
    }
}
