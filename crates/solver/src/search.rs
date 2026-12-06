//! The exhaustive word-placement search (strategy A, BABBLE.md §7.3).
//!
//! Every state is a connected grid that contains the origin. A move lays one
//! candidate word through an existing tile as a whole maximal run. Runs it
//! creates across new cells only have to be contiguous pieces of some
//! candidate (the "partial runs" rule); full words are required at the leaf.

use std::time::Instant;

use dice::{Counts, Letter, total};
use grid::{Dir, Grid, Pos};
use lexicon::{Lexicon, WordId};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::Budget;

pub(crate) struct Outcome {
    pub nodes: u64,
    pub capped: bool,
    /// Candidates and index building.
    #[allow(dead_code, reason = "read by solve_rack (Task 9)")]
    pub cand_us: u64,
    /// The DFS itself.
    #[allow(dead_code, reason = "read by solve_rack (Task 9)")]
    pub search_us: u64,
}

/// A Q-Less rack has 12 tiles. A connected grid of n tiles holding the origin
/// stays within n - 1 of it, well inside the 32x32 board.
const MAX_TILES: usize = 12;

/// How often (in nodes) the wall clock is read.
const CLOCK_EVERY: u64 = 1024;

/// One `by_letter` entry: a candidate with the indexed letter at `i`.
#[derive(Clone, Copy)]
struct Entry {
    /// Offset of the candidate's letters in `Ctx::letters`.
    off: u32,
    i: u8,
    len: u8,
}

/// Visited-set key: the value of `Grid::canonical()`, padded with `u16::MAX`.
type Canon = [u16; MAX_TILES];

/// Read-only per-rack data.
struct Ctx<'a> {
    /// The candidates' letters, concatenated.
    letters: Vec<Letter>,
    /// `by_letter[l]`: every (candidate, index) with letter `l` at `index`,
    /// in ascending (WordId, index) order.
    by_letter: Vec<Vec<Entry>>,
    /// `has[l][25 * j + x]`: bit `b` is set when the word of entry
    /// `by_letter[l][64 * j + b]` contains letter `x`.
    has: Vec<Vec<u64>>,
    /// Letters in the rack (every candidate letter is one).
    rack_mask: u32,
    /// Every contiguous substring (length >= 2) of every candidate, packed.
    pieces: FxHashSet<u64>,
    /// Every candidate, packed like `pieces`.
    words: FxHashMap<u64, WordId>,
    budget: &'a Budget,
    t0: Instant,
}

/// The mutable search state, changed by do/undo.
struct State<'a> {
    grid: Grid,
    /// Placed tiles, in placement order.
    tiles: Vec<(Pos, Letter)>,
    /// Letters not yet on the grid, and how many.
    rem: Counts,
    left: usize,
    visited: FxHashSet<Canon>,
    keys: FxHashSet<Vec<WordId>>,
    nodes: u64,
    capped: bool,
    on_new_key: &'a mut dyn FnMut(&[WordId], &Grid),
}

/// Pack runs of up to 12 letters into a u64, 5 bits per letter. Letters are
/// stored as letter + 1, so the length is implied and the packing is injective.
#[inline]
fn push_letter(code: u64, l: Letter) -> u64 {
    (code << 5) | (l as u64 + 1)
}

#[inline]
fn add(p: Pos, s: Pos) -> Pos {
    (p.0 + s.0, p.1 + s.1)
}

#[inline]
fn sub(p: Pos, s: Pos) -> Pos {
    (p.0 - s.0, p.1 - s.1)
}

/// `Grid::canonical()` computed from the tile list (translation- and
/// transpose-invariant, same encoding), without a board scan or allocation.
fn canonical(tiles: &[(Pos, Letter)]) -> Canon {
    let min_r = tiles.iter().map(|t| t.0.0).min().unwrap_or(0);
    let min_c = tiles.iter().map(|t| t.0.1).min().unwrap_or(0);
    let (mut a, mut b) = ([u16::MAX; MAX_TILES], [u16::MAX; MAX_TILES]);
    for (k, &((r, c), l)) in tiles.iter().enumerate() {
        let (r, c) = ((r - min_r) as u16, (c - min_c) as u16);
        a[k] = (r << 9) | (c << 5) | l as u16;
        b[k] = (c << 9) | (r << 5) | l as u16;
    }
    a[..tiles.len()].sort_unstable();
    b[..tiles.len()].sort_unstable();
    a.min(b)
}

pub(crate) fn search(
    lex: &Lexicon,
    rack: &Counts,
    budget: &Budget,
    on_new_key: &mut dyn FnMut(&[WordId], &Grid),
) -> Outcome {
    let t0 = Instant::now();
    let n_tiles = total(rack) as usize;
    assert!(n_tiles <= MAX_TILES, "a rack has at most {MAX_TILES} tiles, got {n_tiles}");

    // 1. Candidates, and the quick infeasibility check.
    let cands = lex.candidates(rack);
    let mut n_with = [0u32; 25]; // candidates containing each letter
    for &w in &cands {
        for (l, &c) in lex.words[w as usize].counts.iter().enumerate() {
            n_with[l] += (c > 0) as u32;
        }
    }
    let solvable = !cands.is_empty() && (0..25).all(|l| rack[l] == 0 || n_with[l] > 0);
    if !solvable {
        let cand_us = t0.elapsed().as_micros() as u64;
        return Outcome { nodes: 0, capped: false, cand_us, search_us: 0 };
    }

    // 2. Index: by_letter (plus its letter bitsets), pieces, and words.
    let mut letters = Vec::new();
    let mut by_letter: Vec<Vec<Entry>> = vec![Vec::new(); 25];
    let mut pieces = FxHashSet::default();
    let mut words = FxHashMap::default();
    for &w in &cands {
        let word = &lex.words[w as usize];
        let (off, len) = (letters.len() as u32, word.letters.len() as u8);
        letters.extend_from_slice(&word.letters);
        for (i, &l) in word.letters.iter().enumerate() {
            by_letter[l as usize].push(Entry { off, i: i as u8, len });
        }
        words.insert(word.letters.iter().fold(0, |c, &l| push_letter(c, l)), w);
        for a in 0..word.letters.len() - 1 {
            let mut code = push_letter(0, word.letters[a]);
            for &l in &word.letters[a + 1..] {
                code = push_letter(code, l);
                pieces.insert(code);
            }
        }
    }
    let has = by_letter
        .iter()
        .map(|entries| {
            let mut h = vec![0u64; entries.len().div_ceil(64) * 25];
            for (k, e) in entries.iter().enumerate() {
                for &x in &letters[e.off as usize..][..e.len as usize] {
                    h[k / 64 * 25 + x as usize] |= 1 << (k % 64);
                }
            }
            h
        })
        .collect();
    let rack_mask = (0..25).fold(0u32, |m, l| m | ((rack[l] > 0) as u32) << l);
    let cand_us = t0.elapsed().as_micros() as u64;

    // 3. Pivot: the rack letter in the fewest candidates (ties: lowest letter).
    // Seeds: the candidates holding it, ascending, Across from the origin.
    let pivot = (0..25).filter(|&l| rack[l] > 0).min_by_key(|&l| (n_with[l], l)).unwrap();
    let t_search = Instant::now();
    let ctx = Ctx { letters, by_letter, has, rack_mask, pieces, words, budget, t0 };
    let mut st = State {
        grid: Grid::new(),
        tiles: Vec::with_capacity(n_tiles),
        rem: *rack,
        left: n_tiles,
        visited: FxHashSet::default(),
        keys: FxHashSet::default(),
        nodes: 0,
        capped: false,
        on_new_key,
    };
    for &w in &cands {
        let word = &lex.words[w as usize];
        if word.counts[pivot] == 0 {
            continue;
        }
        for (k, &l) in word.letters.iter().enumerate() {
            let p = (0, k as i8);
            st.grid.set(p, l);
            st.tiles.push((p, l));
            st.rem[l as usize] -= 1;
        }
        st.left -= word.letters.len();
        st.nodes += 1;
        visit(&ctx, &mut st);
        for &(p, l) in &st.tiles {
            st.grid.clear(p);
            st.rem[l as usize] += 1;
        }
        st.tiles.clear();
        st.left = n_tiles;
        if st.capped {
            break;
        }
    }
    let search_us = t_search.elapsed().as_micros() as u64;
    Outcome { nodes: st.nodes, capped: st.capped, cand_us, search_us }
}

/// 4. Visit the state on the grid.
fn visit(ctx: &Ctx, st: &mut State) {
    if st.nodes >= ctx.budget.max_nodes
        || (st.nodes.is_multiple_of(CLOCK_EVERY)
            && ctx.budget.max_time.is_some_and(|t| ctx.t0.elapsed() >= t))
    {
        st.capped = true;
        return;
    }
    if !st.visited.insert(canonical(&st.tiles)) {
        return;
    }
    if st.left == 0 {
        leaf(ctx, st);
        return;
    }

    // 5. Moves: each tile in row-major order, each Dir, each by_letter entry.
    // The filters below only skip moves that try_move would reject, so the
    // moves tried, and their order, are those of the plain loop.
    let n = st.tiles.len();
    let mut buf = [((0i8, 0i8), 0 as Letter); MAX_TILES];
    buf[..n].copy_from_slice(&st.tiles);
    let tiles = &mut buf[..n];
    tiles.sort_unstable_by_key(|t| t.0);
    let rem_mask = st.rem.iter().enumerate().fold(0u32, |m, (l, &c)| m | ((c > 0) as u32) << l);
    for &(p, l) in tiles.iter() {
        for dir in [Dir::Across, Dir::Down] {
            let s = dir.step();
            // Every move here needs the cell before p empty: for i > 0 it is a
            // covered cell before p, for i = 0 the cell before the word.
            if st.grid.get(sub(p, s)).is_some() {
                continue;
            }
            // The line through p: `gap_before` empty cells, then the run of
            // `run_len` tiles from p, then `gap_after` empty cells. Gaps are
            // capped at 12, beyond which no word reaches. `ahead` has bit d
            // set when the cell d steps after p holds a tile; the covered
            // tiles are all among those.
            let (mut ahead, mut line_mask, mut gap_before) = (0u32, 0u32, 12);
            for &(q, x) in tiles.iter() {
                let (same_line, d) = match dir {
                    Dir::Across => (q.0 == p.0, q.1 - p.1),
                    Dir::Down => (q.1 == p.1, q.0 - p.0),
                };
                if same_line && d >= 0 {
                    ahead |= 1 << d;
                    line_mask |= 1 << x;
                } else if same_line {
                    gap_before = gap_before.min((-d - 1) as usize);
                }
            }
            let line_n = ahead.count_ones() as usize;
            let run_len = ahead.trailing_ones() as usize;
            let gap_after = ((ahead >> run_len).trailing_zeros() as usize).min(12);
            let mut run = [l; MAX_TILES];
            for (k, r) in run[..run_len].iter_mut().enumerate().skip(1) {
                *r = st.grid.get((p.0 + k as i8 * s.0, p.1 + k as i8 * s.1)).unwrap();
            }
            // New letters come from the rack, so a word needs at most
            // left + line_n letters, and only letters left or on the line.
            let max_len = st.left + line_n;
            let forbidden = ctx.rack_mask & !(rem_mask | line_mask);
            let has = &ctx.has[l as usize];
            for (j, chunk) in ctx.by_letter[l as usize].chunks(64).enumerate() {
                let row = &has[25 * j..][..25];
                let mut bits = u64::MAX >> (64 - chunk.len());
                let mut f = forbidden;
                while f != 0 {
                    bits &= !row[f.trailing_zeros() as usize];
                    f &= f - 1;
                }
                while bits != 0 {
                    let e = chunk[bits.trailing_zeros() as usize];
                    bits &= bits - 1;
                    // The word puts its first i letters on new cells before p,
                    // then must cover the run from p, and must not end right
                    // before the next tile. If it starts at p and ends with the
                    // run, it places nothing.
                    let (i, len) = (e.i as usize, e.len as usize);
                    let tail = len - i;
                    if len > max_len
                        || i > st.left
                        || i >= gap_before
                        || tail < run_len
                        || tail - run_len == gap_after
                        || (i == 0 && tail == run_len)
                        || (1..run_len).any(|k| ctx.letters[e.off as usize + i + k] != run[k])
                    {
                        continue;
                    }
                    try_move(ctx, st, p, dir, e);
                    if st.capped {
                        return;
                    }
                }
            }
        }
    }
}

/// A complete grid: count it if every run is a word. These are the runs of
/// `grid.runs()`, read from the tile list. A run uses only rack letters, so it
/// is a lexicon word exactly when it is a candidate.
fn leaf(ctx: &Ctx, st: &mut State) {
    let mut key = [0 as WordId; 2 * MAX_TILES];
    let mut n = 0;
    for &(p, _) in &st.tiles {
        for dir in [Dir::Across, Dir::Down] {
            let s = dir.step();
            if st.grid.get(sub(p, s)).is_some() || st.grid.get(add(p, s)).is_none() {
                continue;
            }
            let (mut code, mut c) = (0, p);
            while let Some(x) = st.grid.get(c) {
                code = push_letter(code, x);
                c = add(c, s);
            }
            match ctx.words.get(&code) {
                Some(&id) => key[n] = id,
                None => return,
            }
            n += 1;
        }
    }
    let key = &mut key[..n];
    key.sort_unstable();
    if !st.keys.contains(&key[..]) {
        (st.on_new_key)(key, &st.grid);
        st.keys.insert(key.to_vec());
    }
}

/// Lay entry `e`'s word along `dir` with its letter `e.i` on the tile at `p`,
/// if legal, and search below it.
#[inline]
fn try_move(ctx: &Ctx, st: &mut State, p: Pos, dir: Dir, e: Entry) {
    let word = &ctx.letters[e.off as usize..][..e.len as usize];
    let (len, i) = (e.len as i8, e.i as i8);
    let s = dir.step();
    let start = (p.0 - i * s.0, p.1 - i * s.1);
    let at = |k: i8| (start.0 + k * s.0, start.1 + k * s.1);

    // The word must be the whole maximal run.
    if st.grid.get(at(-1)).is_some() || st.grid.get(at(len)).is_some() {
        return;
    }

    // Covered cells: occupied ones must match; new ones must fit the letters
    // left. An occupied cell before p means this (dir, start, w) was already
    // tried from that earlier tile (tiles go in row-major order), or cannot
    // match there. Nothing is written yet, so a word that would run off the
    // board fails the letter check first.
    let mut new = [((0i8, 0i8), 0 as Letter); MAX_TILES];
    let mut n_new = 0;
    let mut ok = true;
    for k in 0..len {
        let q = at(k);
        let x = word[k as usize];
        match st.grid.get(q) {
            Some(y) => {
                if k < i || y != x {
                    ok = false;
                    break;
                }
            }
            None => {
                if st.rem[x as usize] == 0 {
                    ok = false;
                    break;
                }
                st.rem[x as usize] -= 1;
                new[n_new] = (q, x);
                n_new += 1;
            }
        }
    }
    ok &= n_new > 0;

    // The perpendicular run through each new cell: length 1, or a piece.
    // Cells off the word's line are untouched by this move, so the grid can
    // be read before writing.
    if ok {
        let t = dir.other().step();
        for &(q, x) in &new[..n_new] {
            let mut a = q;
            while st.grid.get(sub(a, t)).is_some() {
                a = sub(a, t);
            }
            let (mut code, mut run, mut c) = (0, 0, a);
            while c != q {
                code = push_letter(code, st.grid.get(c).unwrap());
                run += 1;
                c = add(c, t);
            }
            code = push_letter(code, x);
            run += 1;
            c = add(q, t);
            while let Some(y) = st.grid.get(c) {
                code = push_letter(code, y);
                run += 1;
                c = add(c, t);
            }
            if run >= 2 && !ctx.pieces.contains(&code) {
                ok = false;
                break;
            }
        }
    }

    if ok {
        for &(q, x) in &new[..n_new] {
            st.grid.set(q, x);
            st.tiles.push((q, x));
        }
        st.left -= n_new;
        st.nodes += 1;
        visit(ctx, st);
        for &(q, _) in &new[..n_new] {
            st.grid.clear(q);
        }
        st.tiles.truncate(st.tiles.len() - n_new);
        st.left += n_new;
    }
    for &(_, x) in &new[..n_new] {
        st.rem[x as usize] += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_matches_grid_canonical() {
        let shapes = ["CAT/O../W..", "COW/A../T..", ".G...L./ROOMFUL/.D...T./.....Z.", "...L./..DOL/.FOR./MUG../.T.../.Z..."];
        for s in shapes {
            let g = Grid::parse(s).unwrap();
            for (dr, dc) in [(0, 0), (-7, 3), (4, -11)] {
                let mut moved = Grid::new();
                let mut tiles = Vec::new();
                for ((r, c), l) in g.tiles() {
                    moved.set((r + dr, c + dc), l);
                    tiles.push(((r + dr, c + dc), l));
                }
                tiles.reverse(); // order of the list must not matter
                let want = moved.canonical();
                let got = canonical(&tiles);
                assert_eq!(&got[..want.len()], &want[..], "{s}");
                assert!(got[want.len()..].iter().all(|&v| v == u16::MAX));
            }
        }
    }
}
