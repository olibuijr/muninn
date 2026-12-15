//! Compact BM25 posting lists: per term the (chunk id, term frequency) pairs, ids ascending.
//!
//! Lists built by [Postings::rebuild] live in one shared byte arena: LEB128 varints, the id as a
//! delta from the previous one, restarting at an absolute id every [BLOCK] postings so a skip
//! table can seek into a long list. That is about 2-3 bytes per posting instead of the 8 of a
//! `(u32, u32)` pair, and no heap block per term. Postings added after the last rebuild (ingest,
//! live edits) go to a per-term tail of plain pairs; their ids are always above every id in the
//! arena, so arena then tail is still ascending.

use std::collections::HashMap;

/// Postings per skip block.
pub const BLOCK: usize = 64;

#[derive(Clone, Copy, Default)]
struct Span {
    /// Byte offset of the term's list in `bytes`.
    off: u32,
    /// Postings in the arena part.
    n: u32,
}

#[derive(Default)]
pub struct Postings {
    spans: Vec<Span>,
    bytes: Vec<u8>,
    /// Per block of a long list: (first id, byte offset relative to the list start).
    skips: Vec<(u32, u32)>,
    /// Term -> index of its first block in `skips`, for lists longer than one block (most
    /// terms are short, so a per-term field would cost more than this map).
    long: HashMap<u32, u32>,
    tail: HashMap<u32, Vec<(u32, u32)>>,
    tail_len: usize,
    arena_len: usize,
}

fn put_varint(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn get_varint(b: &[u8], pos: &mut usize) -> u32 {
    let mut v = 0u32;
    let mut shift = 0;
    loop {
        let x = b[*pos];
        *pos += 1;
        v |= ((x & 0x7f) as u32) << shift;
        if x < 0x80 {
            return v;
        }
        shift += 7;
    }
}

impl Postings {
    /// Appends a posting; `id` must be above every id already in the term's list.
    pub fn push(&mut self, term: u32, id: u32, tf: u32) {
        self.tail.entry(term).or_default().push((id, tf));
        self.tail_len += 1;
    }

    /// The term's list (empty for an unknown term).
    pub fn get(&self, term: u32) -> List<'_> {
        let span = self.spans.get(term as usize).copied().unwrap_or_default();
        let skips = match self.long.get(&term) {
            Some(&at) => {
                let at = at as usize;
                &self.skips[at..at + (span.n as usize).div_ceil(BLOCK)]
            }
            None => &[][..],
        };
        List {
            bytes: &self.bytes[span.off as usize..],
            skips,
            n: span.n as usize,
            tail: self.tail.get(&term).map_or(&[], |v| v.as_slice()),
        }
    }

    /// Posting entries (arena and tail).
    pub fn len(&self) -> usize {
        self.arena_len + self.tail_len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Entries added since the last rebuild.
    pub fn tail_len(&self) -> usize {
        self.tail_len
    }

    /// Whether the tail is big enough that folding it into the arena pays off: at least 64k
    /// entries and half the arena, so rebuilds stay amortized O(1) per posting.
    pub fn wants_rebuild(&self) -> bool {
        self.tail_len >= 65_536 && self.tail_len * 2 >= self.arena_len
    }

    /// Approximate heap bytes.
    pub fn heap_bytes(&self) -> usize {
        self.bytes.capacity()
            + self.spans.capacity() * std::mem::size_of::<Span>()
            + self.skips.capacity() * 8
            + self.long.capacity() * 9
            // Tail pairs plus each term's Vec header and map slot; growth slack is not counted.
            + self.tail_len * 8
            + self.tail.capacity() * 41
    }

    /// Re-encodes every list (arena and tail) into a fresh arena. `remap` gives each old id its
    /// new id, or None to drop the posting; it must keep the order of the ids it keeps.
    /// `terms` is the number of terms (ids `0..terms`).
    pub fn rebuild(&mut self, terms: usize, remap: impl Fn(u32) -> Option<u32>) {
        let mut out = Postings {
            spans: Vec::with_capacity(terms),
            bytes: Vec::with_capacity(self.bytes.len() + self.tail_len * 3),
            ..Default::default()
        };
        let mut buf: Vec<(u32, u32)> = Vec::new();
        for t in 0..terms as u32 {
            buf.clear();
            buf.extend(
                self.get(t)
                    .iter()
                    .filter_map(|(id, f)| remap(id).map(|n| (n, f))),
            );
            let off = out.bytes.len() as u32;
            let skip = out.skips.len() as u32;
            let long = buf.len() > BLOCK;
            let mut prev = 0;
            for (i, &(id, f)) in buf.iter().enumerate() {
                if i.is_multiple_of(BLOCK) {
                    if long {
                        out.skips.push((id, out.bytes.len() as u32 - off));
                    }
                    put_varint(&mut out.bytes, id);
                } else {
                    put_varint(&mut out.bytes, id - prev);
                }
                put_varint(&mut out.bytes, f);
                prev = id;
            }
            if long {
                out.long.insert(t, skip);
            }
            out.arena_len += buf.len();
            out.spans.push(Span {
                off,
                n: buf.len() as u32,
            });
        }
        out.bytes.shrink_to_fit();
        out.skips.shrink_to_fit();
        *self = out;
    }
}

/// One term's posting list: the arena part, then the tail.
pub struct List<'a> {
    bytes: &'a [u8],
    skips: &'a [(u32, u32)],
    n: usize,
    tail: &'a [(u32, u32)],
}

struct Cursor<'a> {
    bytes: &'a [u8],
    n: usize,
    pos: usize,
    /// Index of the next posting to decode.
    i: usize,
    prev: u32,
}

impl Cursor<'_> {
    fn next(&mut self) -> Option<(u32, u32)> {
        if self.i >= self.n {
            return None;
        }
        let d = get_varint(self.bytes, &mut self.pos);
        let f = get_varint(self.bytes, &mut self.pos);
        let id = if self.i.is_multiple_of(BLOCK) {
            d
        } else {
            self.prev + d
        };
        self.prev = id;
        self.i += 1;
        Some((id, f))
    }
}

impl<'a> List<'a> {
    pub fn len(&self) -> usize {
        self.n + self.tail.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn cursor(&self) -> Cursor<'a> {
        Cursor {
            bytes: self.bytes,
            n: self.n,
            pos: 0,
            i: 0,
            prev: 0,
        }
    }

    /// Every (id, tf), ascending by id.
    pub fn iter(&self) -> impl Iterator<Item = (u32, u32)> + 'a {
        let mut c = self.cursor();
        std::iter::from_fn(move || c.next()).chain(self.tail.iter().copied())
    }

    /// Calls `f(id, tf)` for each posting whose id is in `ids` (sorted ascending, distinct),
    /// skipping whole blocks of the list between them.
    pub fn for_each_in(&self, ids: &[u32], mut f: impl FnMut(u32, u32)) {
        let mut c = self.cursor();
        let mut head = c.next();
        let mut rest = ids;
        while let (Some(&t), Some((hid, _))) = (rest.first(), head) {
            if hid < t && !self.skips.is_empty() {
                // Jump to the last block that starts at or before t, if it is past the head's block.
                let cur = (c.i - 1) / BLOCK;
                let ahead = self.skips[cur + 1..].partition_point(|s| s.0 <= t);
                if ahead > 0 {
                    let b = cur + ahead;
                    c.pos = self.skips[b].1 as usize;
                    c.i = b * BLOCK;
                    head = c.next();
                }
            }
            while let Some((hid, _)) = head
                && hid < t
            {
                head = c.next();
            }
            if let Some((hid, tf)) = head
                && hid == t
            {
                f(hid, tf);
            }
            rest = &rest[1..];
        }
        let mut tail = self.tail;
        for &t in ids {
            let at = tail.partition_point(|(x, _)| *x < t);
            tail = &tail[at..];
            if let Some(&(x, tf)) = tail.first()
                && x == t
            {
                f(x, tf);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lists(n_terms: u32) -> Vec<Vec<(u32, u32)>> {
        (0..n_terms)
            .map(|t| {
                (0..2000u32)
                    .filter(|id| id % (t + 1) == 0)
                    .map(|id| (id, 1 + (id * 7 + t) % 5))
                    .collect()
            })
            .collect()
    }

    #[test]
    fn arena_and_tail_round_trip_and_seek() {
        let want = lists(40);
        let mut p = Postings::default();
        // First half through a rebuild, the rest as tail.
        for (t, l) in want.iter().enumerate() {
            for &(id, f) in l.iter().filter(|x| x.0 < 1000) {
                p.push(t as u32, id, f);
            }
        }
        p.rebuild(want.len(), Some);
        for (t, l) in want.iter().enumerate() {
            for &(id, f) in l.iter().filter(|x| x.0 >= 1000) {
                p.push(t as u32, id, f);
            }
        }
        assert_eq!(p.len(), want.iter().map(Vec::len).sum::<usize>());
        let probes: Vec<u32> = (0..2000).filter(|i| i % 37 == 0 || i % 129 == 3).collect();
        for (t, l) in want.iter().enumerate() {
            let got = p.get(t as u32);
            assert_eq!(got.len(), l.len());
            assert_eq!(got.iter().collect::<Vec<_>>(), *l, "term {t}");
            let mut seen = vec![];
            got.for_each_in(&probes, |id, f| seen.push((id, f)));
            let exp: Vec<_> = l
                .iter()
                .copied()
                .filter(|x| probes.contains(&x.0))
                .collect();
            assert_eq!(seen, exp, "term {t}");
        }
        assert!(p.get(999).is_empty());
        // Rebuild with a monotonic remap that drops odd ids.
        p.rebuild(want.len(), |id| (id % 2 == 0).then_some(id / 2));
        for (t, l) in want.iter().enumerate() {
            let exp: Vec<_> = l
                .iter()
                .filter(|x| x.0 % 2 == 0)
                .map(|&(id, f)| (id / 2, f))
                .collect();
            assert_eq!(p.get(t as u32).iter().collect::<Vec<_>>(), exp);
        }
        assert_eq!(p.tail_len(), 0);
        assert!(
            p.heap_bytes() < p.len() * 4,
            "{} bytes for {}",
            p.heap_bytes(),
            p.len()
        );
    }

    #[test]
    fn varints_cover_the_u32_range() {
        let mut b = vec![];
        for v in [0, 1, 127, 128, 16_383, 16_384, u32::MAX] {
            b.clear();
            put_varint(&mut b, v);
            let mut pos = 0;
            assert_eq!(get_varint(&b, &mut pos), v);
            assert_eq!(pos, b.len());
        }
    }
}
