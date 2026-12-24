//! Byte-range bookkeeping for the segmented downloader.
//!
//! Everything here is plain data manipulation (no I/O except the small
//! sidecar file), so it can be tested exhaustively. Ranges are half-open:
//! `(start, end)` covers bytes `start..end`.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

pub type Range = (u64, u64);

/// The set of byte ranges that are known to be written to disk.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DoneMap {
    ranges: Vec<Range>,
    /// What came from responses that began inside a slice (see [`SLICE_ALIGN`]). They are
    /// checked against the server when the file is complete, so they are saved with the
    /// progress: a pause or restart in between must not make them look safe.
    risky: Vec<Range>,
}

impl DoneMap {
    pub fn risky(&self) -> &[Range] {
        &self.risky
    }

    /// Records a response that began inside a slice, or how far it got.
    pub fn note_risky(&mut self, start: u64, end: u64) {
        match self.risky.iter_mut().rev().find(|r| r.0 == start) {
            Some(r) => r.1 = end,
            None => self.risky.push((start, end)),
        }
    }

    pub fn from_ranges(mut ranges: Vec<Range>) -> Self {
        ranges.retain(|(s, e)| s < e);
        ranges.sort_unstable();
        let mut map = DoneMap::default();
        for (s, e) in ranges {
            map.insert(s, e);
        }
        map
    }

    /// Adds `start..end`, merging with anything it touches or overlaps.
    pub fn insert(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let (mut new_start, mut new_end) = (start, end);
        let mut out = Vec::with_capacity(self.ranges.len() + 1);
        let mut placed = false;
        for &(s, e) in &self.ranges {
            if e < new_start {
                out.push((s, e));
            } else if s > new_end {
                if !placed {
                    out.push((new_start, new_end));
                    placed = true;
                }
                out.push((s, e));
            } else {
                new_start = new_start.min(s);
                new_end = new_end.max(e);
            }
        }
        if !placed {
            out.push((new_start, new_end));
        }
        self.ranges = out;
    }

    pub fn ranges(&self) -> &[Range] {
        &self.ranges
    }

    /// Total number of bytes covered.
    pub fn covered(&self) -> u64 {
        self.ranges.iter().map(|(s, e)| e - s).sum()
    }

    pub fn is_complete(&self, total: u64) -> bool {
        total == 0 || self.ranges.len() == 1 && self.ranges[0].0 == 0 && self.ranges[0].1 >= total
    }

    /// The parts of `0..total` that are *not* covered yet.
    pub fn gaps(&self, total: u64) -> Vec<Range> {
        let mut gaps = Vec::new();
        let mut cursor = 0u64;
        for &(s, e) in &self.ranges {
            if s > cursor {
                gaps.push((cursor, s.min(total)));
            }
            cursor = cursor.max(e);
            if cursor >= total {
                break;
            }
        }
        if cursor < total {
            gaps.push((cursor, total));
        }
        gaps.retain(|(s, e)| s < e);
        gaps
    }

    /// Forgets `start..end` (it has to be downloaded again).
    pub fn remove(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let mut out = Vec::with_capacity(self.ranges.len() + 1);
        for &(s, e) in &self.ranges {
            if e <= start || s >= end {
                out.push((s, e));
                continue;
            }
            if s < start {
                out.push((s, start));
            }
            if e > end {
                out.push((end, e));
            }
        }
        self.ranges = out;
        // Fetched again, so what the old response sent no longer matters.
        self.risky.retain(|&(s, e)| s < start || e > end);
    }

    /// Drops anything beyond `total` (a defence against a corrupt sidecar).
    pub fn clamp(&mut self, total: u64) {
        self.ranges.retain(|(s, _)| *s < total);
        for r in &mut self.ranges {
            r.1 = r.1.min(total);
        }
    }
}

/// Many CDNs store and serve files in fixed slices (4 MiB is the common size). Some
/// of them answer a range that starts *inside* a slice with the data of the *next*
/// slice while claiming to start where asked, which silently shifts everything that
/// follows. Range requests that start on a slice boundary avoid that path.
pub const SLICE_ALIGN: u64 = 4 * 1024 * 1024;

/// Moves `cut` (between `lo` and `hi`) onto a slice boundary when that still leaves
/// at least `min` bytes on each side; otherwise keeps it (small files are left alone).
pub fn aligned_cut(cut: u64, lo: u64, hi: u64, min: u64) -> u64 {
    let fits = |c: u64| c >= lo.saturating_add(min) && hi.saturating_sub(c) >= min && c > lo && c < hi;
    let down = cut - cut % SLICE_ALIGN;
    if fits(down) {
        return down;
    }
    let up = down + SLICE_ALIGN;
    if fits(up) {
        return up;
    }
    cut
}

/// Finds stretches that hold a copy of the data at the next slice boundary: the exact
/// fingerprint of a CDN answering a mid-slice range with the next slice. For every
/// boundary `b`, the first 4 KiB at `b` is looked for in `(b - slice, b)`; compressed or
/// random data never repeats there by chance. A copy shorter than that is found when it
/// runs up to the boundary. Returns each copy as `start..end`; they are only suspects.
/// `read(offset, len)` returns the file's bytes (fewer only at the end of the file).
pub fn find_slice_copies(total: u64, slice: u64, mut read: impl FnMut(u64, usize) -> Vec<u8>) -> Vec<Range> {
    const PROBE: usize = 4096;
    const SHORTEST: usize = 16;
    let mut out = Vec::new();
    let mut b = slice;
    while b + PROBE as u64 <= total {
        let window = read(b - slice, (slice as usize) + PROBE);
        if window.len() < slice as usize + PROBE {
            break;
        }
        let (before, probe) = window.split_at(slice as usize);
        let probe = &probe[..PROBE];
        // Ignore a probe that is one repeated byte (sparse zeros, padding): it would match anywhere.
        if probe.iter().any(|&x| x != probe[0]) {
            if let Some(at) = memchr::memmem::find(&before[1..], probe) {
                let s = b - slice + 1 + at as u64;
                // How long the copy runs: compare file[s..] with file[b..] in blocks.
                let mut n = 0u64;
                let step = 64 * 1024u64;
                loop {
                    let want = step.min(total - b - n) as usize;
                    if want == 0 {
                        break;
                    }
                    let x = read(s + n, want);
                    let y = read(b + n, want);
                    let same = x.iter().zip(&y).take_while(|(p, q)| p == q).count();
                    n += same as u64;
                    if same < want || s + n >= b {
                        break;
                    }
                }
                out.push((s, (s + n).min(b)));
            } else if let Some(n) = (SHORTEST..PROBE).rev().find(|&n| before.ends_with(&probe[..n]) && probe[..n].iter().any(|&x| x != probe[0])) {
                out.push((b - n as u64, b));
            }
        }
        b += slice;
    }
    out
}

/// Cuts the missing `gaps` into about `parts` pieces (never smaller than
/// `min_piece`), so each connection starts with a sizeable range of its own.
pub fn split_gaps(gaps: &[Range], parts: usize, min_piece: u64) -> Vec<Range> {
    let missing: u64 = gaps.iter().map(|(s, e)| e - s).sum();
    if missing == 0 {
        return Vec::new();
    }
    let piece = (missing / parts.max(1) as u64).max(min_piece).max(1);
    let mut out = Vec::new();
    for &(s, e) in gaps {
        let mut cur = s;
        while cur < e {
            let mut next = (cur + piece).min(e);
            if next < e {
                next = aligned_cut(next, cur, e, min_piece.min(piece));
            }
            // Don't leave a sliver at the end of a gap.
            if e - next < piece / 2 {
                next = e;
            }
            out.push((cur, next));
            cur = next;
        }
    }
    out
}

/// Where to cut an in-flight range `pos..end` so another connection can take
/// the upper half. `None` if too little is left to be worth a new request.
pub fn steal_point(pos: u64, end: u64, min_steal: u64) -> Option<u64> {
    let remaining = end.saturating_sub(pos);
    if remaining >= min_steal.saturating_mul(2) {
        Some(aligned_cut(pos + remaining / 2, pos, end, min_steal))
    } else {
        None
    }
}

// ───────────────────────────── sidecar file ─────────────────────────────

#[derive(Serialize, Deserialize)]
struct MapFile {
    version: u32,
    total: u64,
    done: Vec<Range>,
    #[serde(default)]
    risky: Vec<Range>,
}

/// Loads the saved progress, but only if it was written for a file of the
/// same size. Anything unreadable or mismatched means "start over".
pub fn load_map(path: &Path, total: u64) -> Option<DoneMap> {
    let text = std::fs::read_to_string(path).ok()?;
    let file: MapFile = serde_json::from_str(&text).ok()?;
    if file.version != 1 || file.total != total {
        return None;
    }
    let mut map = DoneMap::from_ranges(file.done);
    map.clamp(total);
    map.risky = file.risky.into_iter().filter(|&(s, e)| s < e && s < total).map(|(s, e)| (s, e.min(total))).collect();
    Some(map)
}

/// Writes the map atomically (temp file + rename) so a crash can never leave
/// a half-written sidecar behind.
pub fn save_map(path: &Path, total: u64, map: &DoneMap) -> io::Result<()> {
    let body = serde_json::to_string(&MapFile { version: 1, total, done: map.ranges().to_vec(), risky: map.risky.clone() })
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
    let tmp = path.with_extension("map.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_merges_touching_and_overlapping() {
        let mut m = DoneMap::default();
        m.insert(10, 20);
        m.insert(30, 40);
        assert_eq!(m.ranges(), &[(10, 20), (30, 40)]);
        m.insert(20, 30); // bridges the gap exactly
        assert_eq!(m.ranges(), &[(10, 40)]);
        m.insert(0, 5);
        m.insert(5, 12);
        assert_eq!(m.ranges(), &[(0, 40)]);
        m.insert(35, 100);
        assert_eq!(m.ranges(), &[(0, 100)]);
        assert_eq!(m.covered(), 100);
    }

    #[test]
    fn gaps_are_the_complement() {
        let m = DoneMap::from_ranges(vec![(10, 20), (30, 40)]);
        assert_eq!(m.gaps(50), vec![(0, 10), (20, 30), (40, 50)]);
        assert_eq!(m.gaps(40), vec![(0, 10), (20, 30)]);
        assert!(DoneMap::default().gaps(0).is_empty());
        assert_eq!(DoneMap::default().gaps(7), vec![(0, 7)]);
    }

    #[test]
    fn completeness() {
        let mut m = DoneMap::default();
        assert!(!m.is_complete(100));
        m.insert(0, 60);
        m.insert(60, 100);
        assert!(m.is_complete(100));
        assert!(!m.is_complete(101));
    }

    #[test]
    fn split_covers_everything_exactly_once() {
        let gaps = vec![(0, 1_000_003), (2_000_000, 2_500_000)];
        for parts in [1usize, 3, 8, 32] {
            let pieces = split_gaps(&gaps, parts, 1_000);
            let mut m = DoneMap::default();
            let mut sum = 0;
            for (s, e) in &pieces {
                assert!(s < e);
                m.insert(*s, *e);
                sum += e - s;
            }
            assert_eq!(sum, 1_500_003, "pieces must not overlap (parts={parts})");
            assert_eq!(m.covered(), 1_500_003);
        }
    }

    #[test]
    fn split_respects_minimum_piece() {
        let pieces = split_gaps(&[(0, 10_000)], 32, 4_000);
        // 32 parts were requested, but no piece (except the tail) may be below the minimum.
        assert_eq!(pieces.len(), 3, "{pieces:?}");
        assert!(pieces[..pieces.len() - 1].iter().all(|(s, e)| e - s >= 4_000), "{pieces:?}");
    }

    #[test]
    fn copies_of_the_next_slice_are_found_exactly() {
        let slice = 64 * 1024u64;
        // Pseudo-random bytes, like compressed data.
        let mut x = 0x1234_5678u32;
        let mut data: Vec<u8> = (0..slice * 6)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        assert!(find_slice_copies(data.len() as u64, slice, |o, n| data[o as usize..(o as usize + n).min(data.len())].to_vec()).is_empty());
        // A short wrong answer: 10 000 bytes at 150 000 hold the data from 196 608 (the next boundary).
        let (s, b, n) = (150_000usize, 3 * slice as usize, 10_000usize);
        let copy = data[b..b + n].to_vec();
        data[s..s + n].copy_from_slice(&copy);
        let found = find_slice_copies(data.len() as u64, slice, |o, k| data[o as usize..(o as usize + k).min(data.len())].to_vec());
        assert_eq!(found, vec![(s as u64, (s + n) as u64)]);

        // Only the last 900 bytes before a boundary are wrong.
        let (b, n) = (4 * slice as usize, 900usize);
        let copy = data[b..b + n].to_vec();
        data[b - n..b].copy_from_slice(&copy);
        let found = find_slice_copies(data.len() as u64, slice, |o, k| data[o as usize..(o as usize + k).min(data.len())].to_vec());
        assert_eq!(found[1], ((b - n) as u64, b as u64));
    }

    #[test]
    fn risky_stretches_are_saved_with_the_progress() {
        let path = std::env::temp_dir().join(format!("nexdrop_risky_{}.map", uuid::Uuid::new_v4()));
        let mut map = DoneMap::from_ranges(vec![(0, 5000)]);
        map.note_risky(1000, 9000); // where it was going
        map.note_risky(1000, 4000); // where it ended
        map.note_risky(4500, 5000);
        save_map(&path, 10_000, &map).unwrap();
        assert_eq!(load_map(&path, 10_000).unwrap().risky(), &[(1000, 4000), (4500, 5000)]);
        map.remove(1000, 4000);
        assert_eq!(map.risky(), &[(4500, 5000)]);
        // Progress saved by an older version.
        std::fs::write(&path, r#"{"version":1,"total":10000,"done":[[0,5000]]}"#).unwrap();
        let old = load_map(&path, 10_000).unwrap();
        assert_eq!((old.covered(), old.risky().len()), (5000, 0));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn big_cuts_land_on_slice_boundaries() {
        const MIB: u64 = 1024 * 1024;
        // Half of 693.9..1000 MiB is mid-slice: the cut moves to a 4 MiB boundary.
        let cut = steal_point(727_596_718, 1000 * MIB, 256 * 1024).unwrap();
        assert_eq!(cut % (4 * MIB), 0, "{cut}");
        assert!(cut > 727_596_718 && cut < 1000 * MIB);
        // Initial pieces of a file whose size isn't a round number still start on boundaries.
        for (s, _) in split_gaps(&[(0, 2_147_483_000)], 8, MIB) {
            assert_eq!(s % (4 * MIB), 0, "{s}");
        }
        // Too small to move without starving one side: left alone.
        assert_eq!(aligned_cut(1_500_000, 1_000_000, 2_000_000, 400_000), 1_500_000);
    }

    #[test]
    fn steal_point_halves_the_remainder() {
        assert_eq!(steal_point(0, 100, 10), Some(50));
        assert_eq!(steal_point(40, 100, 10), Some(70));
        assert_eq!(steal_point(0, 19, 10), None);
        assert_eq!(steal_point(100, 100, 1), None);
    }

    #[test]
    fn sidecar_round_trip_and_validation() {
        let dir = std::env::temp_dir().join(format!("nexdrop_map_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.nexpart.map");
        let map = DoneMap::from_ranges(vec![(0, 10), (50, 60)]);
        save_map(&path, 100, &map).unwrap();

        assert_eq!(load_map(&path, 100), Some(map));
        assert_eq!(load_map(&path, 101), None, "different size means a different file");
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load_map(&path, 100), None);
        assert_eq!(load_map(&dir.join("missing"), 100), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
