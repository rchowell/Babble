//! Polyomino brute force: the definition of correct for the fast search.
//! Deliberately independent of `grid` and `search`.

use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;

use dice::{Counts, total};
use lexicon::{Lexicon, WordId};

type Shape = Vec<(i8, i8)>;

fn normalize(mut cells: Shape) -> Shape {
    let r0 = cells.iter().map(|c| c.0).min().unwrap();
    let c0 = cells.iter().map(|c| c.1).min().unwrap();
    for c in &mut cells {
        *c = (c.0 - r0, c.1 - c0);
    }
    cells.sort_unstable();
    cells
}

const MAX_N: usize = 12;

/// All fixed n-ominoes, normalized (min row/col 0, cells sorted), list sorted. Cached per n.
fn shapes(n: usize) -> &'static [Shape] {
    assert!((1..=MAX_N).contains(&n), "polyomino size {n} out of range");
    static CACHE: [OnceLock<Vec<Shape>>; MAX_N] = [const { OnceLock::new() }; MAX_N];
    CACHE[n - 1].get_or_init(|| {
        if n == 1 {
            return vec![vec![(0, 0)]];
        }
        let mut seen: HashSet<Shape> = HashSet::new();
        for small in shapes(n - 1) {
            for &(r, c) in small {
                for (dr, dc) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                    let cell = (r + dr, c + dc);
                    if small.contains(&cell) {
                        continue;
                    }
                    let mut cells = small.clone();
                    cells.push(cell);
                    seen.insert(normalize(cells));
                }
            }
        }
        let mut all: Vec<Shape> = seen.into_iter().collect();
        all.sort_unstable();
        all
    })
}

pub fn polyominoes(n: usize) -> Vec<Vec<(i8, i8)>> {
    shapes(n).to_vec()
}

/// A slot: indices into the shape's cell list, in reading order.
fn slots(shape: &Shape) -> Option<Vec<Vec<usize>>> {
    let find = |p: (i8, i8)| shape.binary_search(&p).ok();
    let mut out = Vec::new();
    for (i, &(r, c)) in shape.iter().enumerate() {
        for (dr, dc) in [(0, 1), (1, 0)] {
            if find((r - dr, c - dc)).is_some() {
                continue; // not the start of a maximal run
            }
            let mut run = vec![i];
            while let Some(j) = find((r + dr * run.len() as i8, c + dc * run.len() as i8)) {
                run.push(j);
            }
            match run.len() {
                1 => {}
                2 => return None,
                _ => out.push(run),
            }
        }
    }
    Some(out)
}

struct Fill<'a> {
    lex: &'a Lexicon,
    by_len: Vec<Vec<WordId>>,
    rack: &'a Counts,
    slots: &'a [Vec<usize>],
    cells: Vec<Option<u8>>,
    used: Counts,
    picked: Vec<WordId>,
    out: &'a mut BTreeSet<Vec<WordId>>,
}

impl Fill<'_> {
    fn go(&mut self, k: usize) {
        if k == self.slots.len() {
            let mut key = self.picked.clone();
            key.sort_unstable();
            self.out.insert(key);
            return;
        }
        let slot = &self.slots[k];
        for wi in 0..self.by_len[slot.len()].len() {
            let id = self.by_len[slot.len()][wi];
            let letters = &self.lex.words[id as usize].letters;
            let mut placed = Vec::new();
            let mut ok = true;
            for (&cell, &l) in slot.iter().zip(letters.iter()) {
                match self.cells[cell] {
                    Some(x) if x == l => {}
                    Some(_) => {
                        ok = false;
                        break;
                    }
                    None => {
                        if self.used[l as usize] == self.rack[l as usize] {
                            ok = false;
                            break;
                        }
                        self.cells[cell] = Some(l);
                        self.used[l as usize] += 1;
                        placed.push((cell, l));
                    }
                }
            }
            if ok {
                self.picked.push(id);
                self.go(k + 1);
                self.picked.pop();
            }
            for (cell, l) in placed {
                self.cells[cell] = None;
                self.used[l as usize] -= 1;
            }
        }
    }
}

/// Every solution key (sorted multiset of all runs) using exactly the rack's tiles.
pub fn solve_reference(lex: &Lexicon, rack: &Counts) -> BTreeSet<Vec<WordId>> {
    let n = total(rack) as usize;
    let mut out = BTreeSet::new();
    if n == 0 || n > MAX_N {
        return out;
    }
    let mut by_len: Vec<Vec<WordId>> = vec![Vec::new(); n + 1];
    for id in lex.candidates(rack) {
        let len = lex.words[id as usize].letters.len();
        if len <= n {
            by_len[len].push(id);
        }
    }
    for shape in shapes(n) {
        let Some(mut sl) = slots(shape) else { continue };
        if sl.is_empty() {
            continue; // a lone tile forms no word
        }
        sl.sort_by_key(|s| std::cmp::Reverse(s.len()));
        Fill {
            lex,
            by_len: by_len.clone(),
            rack,
            slots: &sl,
            cells: vec![None; n],
            used: [0; 25],
            picked: Vec::new(),
            out: &mut out,
        }
        .go(0);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polyomino_counts() {
        let counts: Vec<usize> = (1..=10).map(|n| polyominoes(n).len()).collect();
        assert_eq!(counts, [1, 2, 6, 19, 63, 216, 760, 2_725, 9_910, 36_446]);
    }
}
