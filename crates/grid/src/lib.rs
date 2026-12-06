//! The board the solver places words on, plus rule validation.

use dice::{ALPHABET, Counts, Letter, counts_of};

/// Board side. The origin is cell (16, 16).
pub const SIZE: usize = 32;
const ORIGIN: i16 = (SIZE / 2) as i16;
const EMPTY: u8 = 0xFF;

/// (row, col) relative to the origin.
pub type Pos = (i8, i8);

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Dir {
    Across,
    Down,
}

impl Dir {
    pub fn step(self) -> Pos {
        match self {
            Dir::Across => (0, 1),
            Dir::Down => (1, 0),
        }
    }
    pub fn other(self) -> Dir {
        match self {
            Dir::Across => Dir::Down,
            Dir::Down => Dir::Across,
        }
    }
}

#[derive(Clone)]
pub struct Grid {
    cells: [u8; SIZE * SIZE],
}

pub struct Run {
    pub start: Pos,
    pub dir: Dir,
    pub letters: Vec<Letter>,
}

#[derive(PartialEq, Debug)]
pub enum Invalid {
    WrongTiles,
    Disconnected,
    TwoLetterRun(String),
    NotAWord(String),
}

#[inline]
fn index(p: Pos) -> Option<usize> {
    let r = p.0 as i16 + ORIGIN;
    let c = p.1 as i16 + ORIGIN;
    if (0..SIZE as i16).contains(&r) && (0..SIZE as i16).contains(&c) {
        Some(r as usize * SIZE + c as usize)
    } else {
        None
    }
}

#[inline]
fn add(p: Pos, s: Pos) -> Pos {
    (p.0.wrapping_add(s.0), p.1.wrapping_add(s.1))
}

fn letters_text(l: &[Letter]) -> String {
    l.iter().map(|&x| ALPHABET[x as usize] as char).collect()
}

impl Default for Grid {
    fn default() -> Self {
        Self::new()
    }
}

impl Grid {
    pub fn new() -> Grid {
        Grid { cells: [EMPTY; SIZE * SIZE] }
    }

    /// None when empty or off-board.
    #[inline]
    pub fn get(&self, p: Pos) -> Option<Letter> {
        let v = self.cells[index(p)?];
        (v != EMPTY).then_some(v)
    }

    /// Panics if `p` is off-board.
    #[inline]
    pub fn set(&mut self, p: Pos, l: Letter) {
        self.cells[index(p).expect("set off-board")] = l;
    }

    /// Panics if `p` is off-board.
    #[inline]
    pub fn clear(&mut self, p: Pos) {
        self.cells[index(p).expect("clear off-board")] = EMPTY;
    }

    /// All tiles, row-major.
    pub fn tiles(&self) -> Vec<(Pos, Letter)> {
        let mut out = Vec::new();
        for (i, &v) in self.cells.iter().enumerate() {
            if v != EMPTY {
                let r = (i / SIZE) as i16 - ORIGIN;
                let c = (i % SIZE) as i16 - ORIGIN;
                out.push(((r as i8, c as i8), v));
            }
        }
        out
    }

    /// Maximal run through occupied `p`: (start, length). Length 1 if alone.
    #[inline]
    pub fn run_at(&self, p: Pos, dir: Dir) -> (Pos, usize) {
        let s = dir.step();
        let back = (-s.0, -s.1);
        let mut start = p;
        while self.get(add(start, back)).is_some() {
            start = add(start, back);
        }
        let mut len = 1;
        while self.get(add(start, (s.0 * len as i8, s.1 * len as i8))).is_some() {
            len += 1;
        }
        (start, len)
    }

    /// All runs of length >= 2: Across first, then Down; each by row-major start.
    pub fn runs(&self) -> Vec<Run> {
        let tiles = self.tiles();
        let mut out = Vec::new();
        for dir in [Dir::Across, Dir::Down] {
            let s = dir.step();
            let back = (-s.0, -s.1);
            for &(p, _) in &tiles {
                if self.get(add(p, back)).is_some() {
                    continue;
                }
                let (start, len) = self.run_at(p, dir);
                if len >= 2 {
                    let letters = (0..len as i8)
                        .map(|k| self.get(add(start, (s.0 * k, s.1 * k))).unwrap())
                        .collect();
                    out.push(Run { start, dir, letters });
                }
            }
        }
        out
    }

    /// True when all tiles form one 4-connected group (an empty grid counts as connected).
    pub fn is_connected(&self) -> bool {
        let tiles = self.tiles();
        let Some(&(first, _)) = tiles.first() else { return true };
        let mut seen = [false; SIZE * SIZE];
        let mut stack = vec![first];
        seen[index(first).unwrap()] = true;
        let mut reached = 0;
        while let Some(p) = stack.pop() {
            reached += 1;
            for s in [(0, 1), (0, -1), (1, 0), (-1, 0)] {
                let q = add(p, s);
                if let Some(i) = index(q)
                    && self.cells[i] != EMPTY
                    && !seen[i]
                {
                    seen[i] = true;
                    stack.push(q);
                }
            }
        }
        reached == tiles.len()
    }

    /// Translation- and transpose-invariant key.
    pub fn canonical(&self) -> Vec<u16> {
        let tiles = self.tiles();
        let min_r = tiles.iter().map(|t| t.0.0).min().unwrap_or(0);
        let min_c = tiles.iter().map(|t| t.0.1).min().unwrap_or(0);
        let encode = |transpose: bool| {
            let mut v: Vec<u16> = tiles
                .iter()
                .map(|&((r, c), l)| {
                    let (r, c) = ((r - min_r) as u16, (c - min_c) as u16);
                    let (r, c) = if transpose { (c, r) } else { (r, c) };
                    (r << 9) | (c << 5) | l as u16
                })
                .collect();
            v.sort_unstable();
            v
        };
        encode(false).min(encode(true))
    }

    /// Bounding box only; rows joined by '/', '.' = empty.
    pub fn render(&self) -> String {
        let tiles = self.tiles();
        if tiles.is_empty() {
            return String::new();
        }
        let r0 = tiles.iter().map(|t| t.0.0).min().unwrap();
        let r1 = tiles.iter().map(|t| t.0.0).max().unwrap();
        let c0 = tiles.iter().map(|t| t.0.1).min().unwrap();
        let c1 = tiles.iter().map(|t| t.0.1).max().unwrap();
        let rows: Vec<String> = (r0..=r1)
            .map(|r| {
                (c0..=c1)
                    .map(|c| match self.get((r, c)) {
                        Some(l) => ALPHABET[l as usize] as char,
                        None => '.',
                    })
                    .collect()
            })
            .collect();
        rows.join("/")
    }

    /// Inverse of `render`, with the top-left at (0, 0). None on bad characters,
    /// ragged rows, or a size that does not fit the board.
    pub fn parse(s: &str) -> Option<Grid> {
        let mut g = Grid::new();
        let mut width = None;
        for (r, row) in s.split('/').enumerate() {
            if *width.get_or_insert(row.len()) != row.len() || r >= SIZE / 2 || row.len() > SIZE / 2 {
                return None;
            }
            for (c, ch) in row.bytes().enumerate() {
                if ch == b'.' {
                    continue;
                }
                let l = ALPHABET.iter().position(|&a| a == ch)?;
                g.set((r as i8, c as i8), l as Letter);
            }
        }
        Some(g)
    }
}

/// Check the grid against the rack and the rules. Ok carries the sorted words.
pub fn validate(
    g: &Grid,
    rack: &Counts,
    is_word: impl Fn(&[Letter]) -> bool,
) -> Result<Vec<String>, Invalid> {
    let letters: Vec<Letter> = g.tiles().into_iter().map(|t| t.1).collect();
    if counts_of(&letters) != *rack {
        return Err(Invalid::WrongTiles);
    }
    if !g.is_connected() {
        return Err(Invalid::Disconnected);
    }
    let mut words = Vec::new();
    for run in g.runs() {
        let t = letters_text(&run.letters);
        if run.letters.len() == 2 {
            return Err(Invalid::TwoLetterRun(t));
        }
        if !is_word(&run.letters) {
            return Err(Invalid::NotAWord(t));
        }
        words.push(t);
    }
    words.sort();
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dice::{Letter, ALPHABET, counts_from_str};

    fn text(l: &[Letter]) -> String {
        l.iter().map(|&x| ALPHABET[x as usize] as char).collect()
    }

    const EXAMPLE: &str = ".G...L./ROOMFUL/.D...T./.....Z.";
    #[test] fn render_parse_round_trip() { assert_eq!(Grid::parse(EXAMPLE).unwrap().render(), EXAMPLE); }
    #[test] fn runs_and_run_at() {
        let g = Grid::parse(EXAMPLE).unwrap();
        assert_eq!(g.runs().iter().map(|r| text(&r.letters)).collect::<Vec<_>>(), ["ROOMFUL", "GOD", "LUTZ"]);
        assert_eq!((g.run_at((1, 4), Dir::Across), g.run_at((1, 4), Dir::Down)), (((1, 0), 7), ((1, 4), 1)));
    }
    #[test] fn validate_rules() {
        let words = ["GOD", "LUTZ", "ROOMFUL", "CAT", "DOG"];
        let is_word = |l: &[Letter]| words.contains(&text(l).as_str());
        let v = |g: &str, rack: &str| validate(&Grid::parse(g).unwrap(), &counts_from_str(rack).unwrap(), is_word);
        assert_eq!(v(EXAMPLE, "DFGLLMOORTUZ"), Ok(vec!["GOD".into(), "LUTZ".into(), "ROOMFUL".into()]));
        assert_eq!(v(EXAMPLE, "DFGLLMOORTUS"), Err(Invalid::WrongTiles));
        assert_eq!(v("CAT/.../DOG", "ACDGOT"), Err(Invalid::Disconnected));
        assert_eq!(v("CAT/A..", "AACT"), Err(Invalid::TwoLetterRun("CA".into())));
        assert_eq!(v("CAT/O../W..", "ACOTW"), Err(Invalid::NotAWord("COW".into())));
    }
    #[test] fn canonical_ignores_translation_and_transpose() {
        let a = Grid::parse("CAT/O../W..").unwrap();
        let mut moved = Grid::new();
        for ((r, c), l) in a.tiles() { moved.set((r + 3, c - 5), l); }
        assert_eq!(a.canonical(), Grid::parse("COW/A../T..").unwrap().canonical());
        assert_eq!(a.canonical(), moved.canonical());
        assert_ne!(a.canonical(), Grid::parse("CAT/A../W..").unwrap().canonical());
    }
    #[test] fn parse_rejects_bad_input() {
        assert!(Grid::parse("CQT").is_none());
        assert!(Grid::parse("CAT/A.").is_none());
        assert!(Grid::parse("cat").is_none());
    }
    #[test] fn off_board_get_is_none() {
        assert_eq!(Grid::new().get((100, 0)), None);
        assert_eq!(Grid::new().get((0, -100)), None);
    }
}
