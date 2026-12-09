//! A file's bytes, held in chunks that copies share.
//!
//! Every crash state is a copy of the disk with a few blocks changed. A
//! file held as one buffer would be copied whole for each state; held in
//! chunks, a copy shares every chunk it does not change, and its digest is
//! built from digests the chunks already carry.
//!
//! The chunks are held in groups, and a copy shares every group it does not
//! change. So a copy of a large file costs one pointer for each group, not
//! one for each chunk, and so does its digest.

use std::sync::{Arc, OnceLock};

/// The size of a chunk in bytes. Every chunk of a file but its last is this
/// long; the last holds what is left.
pub(crate) const CHUNK: usize = 64 * 1024;

#[derive(Debug)]
struct Chunk {
    bytes: Vec<u8>,
    digest: OnceLock<u128>,
}

impl Chunk {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            digest: OnceLock::new(),
        }
    }

    fn digest(&self) -> u128 {
        *self.digest.get_or_init(|| digest_of(&self.bytes))
    }
}

/// A changed copy has a digest of its own to compute.
impl Clone for Chunk {
    fn clone(&self) -> Self {
        Self::new(self.bytes.clone())
    }
}

/// How many chunks a group holds. Every group of a file but its last holds
/// this many.
const GROUP: usize = 64;

/// A run of chunks, with one digest for all of them.
#[derive(Clone, Debug, Default)]
struct Group {
    chunks: Vec<Arc<Chunk>>,
    digest: OnceLock<u128>,
}

impl Group {
    /// One value made of every chunk's digest, in order.
    fn digest(&self) -> u128 {
        *self.digest.get_or_init(|| {
            let mut all: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
            for chunk in &self.chunks {
                all =
                    (all ^ chunk.digest()).wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013B);
                all ^= all >> 61;
            }
            all
        })
    }
}

/// A full group of chunks of zeroes, shared by every large hole.
fn zero_group() -> Arc<Group> {
    static ZEROES: OnceLock<Arc<Group>> = OnceLock::new();
    Arc::clone(ZEROES.get_or_init(|| {
        Arc::new(Group {
            chunks: vec![zeroes(); GROUP],
            digest: OnceLock::new(),
        })
    }))
}

/// A full chunk of zeroes, shared by every hole of every file.
fn zeroes() -> Arc<Chunk> {
    static ZEROES: OnceLock<Arc<Chunk>> = OnceLock::new();
    Arc::clone(ZEROES.get_or_init(|| Arc::new(Chunk::new(vec![0; CHUNK]))))
}

/// A 128-bit digest of `bytes`, eight bytes at a time. Not cryptographic:
/// it tells crash states apart, nothing more.
fn digest_of(bytes: &[u8]) -> u128 {
    let (mut a, mut b) = (0x9E37_79B9_7F4A_7C15_u64, 0xC2B2_AE3D_27D4_EB4F_u64);
    let mut mix = |word: u64| {
        a = (a ^ word).wrapping_mul(0xFF51_AFD7_ED55_8CCD);
        a ^= a >> 29;
        b = (b.rotate_left(27) ^ word).wrapping_mul(0xC4CE_B9FE_1A85_EC53);
        b ^= b >> 31;
    };
    let mut words = bytes.chunks_exact(8);
    for word in &mut words {
        let mut raw = [0u8; 8];
        raw.copy_from_slice(word);
        mix(u64::from_le_bytes(raw));
    }
    let mut tail = [0u8; 8];
    let rest = words.remainder();
    tail[..rest.len()].copy_from_slice(rest);
    mix(u64::from_le_bytes(tail));
    mix(bytes.len() as u64);
    (u128::from(a) << 64) | u128::from(b)
}

/// The bytes of one file.
#[derive(Clone, Debug, Default)]
pub(crate) struct Bytes {
    groups: Vec<Arc<Group>>,
    len: u64,
}

impl From<&[u8]> for Bytes {
    fn from(bytes: &[u8]) -> Self {
        let mut out = Self::default();
        out.write_at(0, bytes);
        out
    }
}

impl Bytes {
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// How many chunks the file has.
    fn count(&self) -> usize {
        match self.groups.split_last() {
            Some((last, full)) => full.len() * GROUP + last.chunks.len(),
            None => 0,
        }
    }

    fn chunk(&self, index: usize) -> Option<&Arc<Chunk>> {
        self.groups.get(index / GROUP)?.chunks.get(index % GROUP)
    }

    /// A chunk to change. Its group stops being shared, and the group's
    /// digest is to be computed again.
    fn chunk_mut(&mut self, index: usize) -> Option<&mut Arc<Chunk>> {
        let group = Arc::make_mut(self.groups.get_mut(index / GROUP)?);
        group.digest = OnceLock::new();
        group.chunks.get_mut(index % GROUP)
    }

    /// Drops every chunk from `chunks` on.
    fn truncate(&mut self, chunks: usize) {
        self.groups.truncate(chunks.div_ceil(GROUP));
        let keep = chunks - self.groups.len().saturating_sub(1) * GROUP;
        if let Some(last) = self.groups.last_mut() {
            if last.chunks.len() > keep {
                let last = Arc::make_mut(last);
                last.chunks.truncate(keep);
                last.digest = OnceLock::new();
            }
        }
    }

    /// Adds chunks of zeroes until there are `chunks`.
    fn extend(&mut self, chunks: usize) {
        let mut have = self.count();
        while have < chunks {
            if have % GROUP == 0 {
                if chunks - have >= GROUP {
                    self.groups.push(zero_group());
                    have += GROUP;
                    continue;
                }
                self.groups.push(Arc::new(Group::default()));
            }
            if let Some(last) = self.groups.last_mut() {
                let last = Arc::make_mut(last);
                last.chunks.push(zeroes());
                last.digest = OnceLock::new();
            }
            have += 1;
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Copies what the file holds from `offset` on into `buf`. How many
    /// bytes that was: fewer than `buf.len()` at the end of the file.
    pub(crate) fn read_at(&self, offset: u64, buf: &mut [u8]) -> usize {
        if offset >= self.len {
            return 0;
        }
        let want = usize::try_from(self.len - offset)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let mut done = 0;
        while done < want {
            let at = offset + done as u64;
            let (index, within) = ((at / CHUNK as u64) as usize, (at % CHUNK as u64) as usize);
            let Some(chunk) = self.chunk(index) else {
                break;
            };
            let n = (chunk.bytes.len().saturating_sub(within)).min(want - done);
            if n == 0 {
                break;
            }
            buf[done..done + n].copy_from_slice(&chunk.bytes[within..within + n]);
            done += n;
        }
        done
    }

    /// Sets the length. A longer file reads as zeroes past its old end.
    pub(crate) fn set_len(&mut self, len: u64) {
        let chunks = usize::try_from(len.div_ceil(CHUNK as u64)).unwrap_or(usize::MAX);
        let last = (len - (chunks.saturating_sub(1) as u64) * CHUNK as u64) as usize;
        if len < self.len {
            self.truncate(chunks);
        } else {
            // The old last chunk becomes a full one before any is added.
            let have = self.count();
            if 0 < have && have < chunks && self.short(have - 1, CHUNK) {
                if let Some(old) = self.chunk_mut(have - 1) {
                    Arc::make_mut(old).grow(CHUNK);
                }
            }
            self.extend(chunks);
        }
        if chunks > 0
            && self
                .chunk(chunks - 1)
                .is_some_and(|c| c.bytes.len() != last)
        {
            if let Some(end) = self.chunk_mut(chunks - 1) {
                Arc::make_mut(end).resize(last);
            }
        }
        self.len = len;
    }

    /// Whether chunk `index` is there and holds fewer than `len` bytes.
    fn short(&self, index: usize, len: usize) -> bool {
        self.chunk(index).is_some_and(|c| c.bytes.len() < len)
    }

    /// Writes `data` at `offset`, growing the file if it ends before the
    /// write does.
    pub(crate) fn write_at(&mut self, offset: u64, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let end = offset.saturating_add(data.len() as u64);
        if end > self.len {
            self.set_len(end);
        }
        let mut done = 0;
        while done < data.len() {
            let at = offset + done as u64;
            let (index, within) = ((at / CHUNK as u64) as usize, (at % CHUNK as u64) as usize);
            let Some(chunk) = self.chunk(index) else {
                break;
            };
            let n = (chunk.bytes.len().saturating_sub(within)).min(data.len() - done);
            if n == 0 {
                break;
            }
            let piece = &data[done..done + n];
            // A write of what is already there changes nothing and shares
            // the chunk, and its group, still.
            if chunk.bytes[within..within + n] != *piece {
                if let Some(chunk) = self.chunk_mut(index) {
                    let chunk = Arc::make_mut(chunk);
                    chunk.bytes[within..within + n].copy_from_slice(piece);
                    chunk.digest = OnceLock::new();
                }
            }
            done += n;
        }
    }

    /// These bytes with `top` laid over them from offset 0: `top` where it
    /// has bytes, these past its end.
    pub(crate) fn under(&self, top: &Bytes) -> Bytes {
        if top.len >= self.len {
            return top.clone();
        }
        let mut out = self.clone();
        let whole = (top.len / CHUNK as u64) as usize;
        // Whole groups first, then the whole chunks after them.
        let groups = whole / GROUP;
        for (mine, theirs) in out.groups.iter_mut().zip(&top.groups).take(groups) {
            *mine = Arc::clone(theirs);
        }
        for index in groups * GROUP..whole {
            if let (Some(theirs), Some(mine)) = (top.chunk(index), out.chunk_mut(index)) {
                *mine = Arc::clone(theirs);
            }
        }
        if let Some(last) = top.chunk(whole) {
            out.write_at((whole * CHUNK) as u64, &last.bytes);
        }
        out
    }

    /// Every byte, in one buffer.
    pub(crate) fn to_vec(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(usize::try_from(self.len).unwrap_or(0));
        for piece in self.pieces() {
            out.extend_from_slice(piece);
        }
        out
    }

    /// The file's bytes piece by piece, in order.
    pub(crate) fn pieces(&self) -> impl Iterator<Item = &[u8]> {
        self.groups
            .iter()
            .flat_map(|group| group.chunks.iter().map(|chunk| chunk.bytes.as_slice()))
    }

    /// Feeds what identifies these bytes to `eat`: the length and each
    /// group's digest. Two files with the same bytes feed the same.
    pub(crate) fn digest_into(&self, eat: &mut impl FnMut(&[u8])) {
        eat(&self.len.to_le_bytes());
        for group in &self.groups {
            eat(&group.digest().to_le_bytes());
        }
    }
}

impl Chunk {
    /// Makes the chunk `len` bytes long, zero-filled where it grows.
    fn resize(&mut self, len: usize) {
        self.bytes.resize(len, 0);
        self.digest = OnceLock::new();
    }

    fn grow(&mut self, len: usize) {
        if self.bytes.len() < len {
            self.resize(len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether the two hold chunk `index` as one chunk.
    fn shared(a: &Bytes, b: &Bytes, index: usize) -> bool {
        match (a.chunk(index), b.chunk(index)) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    fn digest(bytes: &Bytes) -> Vec<u8> {
        let mut out = Vec::new();
        bytes.digest_into(&mut |b| out.extend_from_slice(b));
        out
    }

    /// The same operations on a plain buffer.
    fn reference(ops: &[(u64, Vec<u8>, Option<u64>)]) -> (Bytes, Vec<u8>) {
        let (mut bytes, mut plain) = (Bytes::default(), Vec::new());
        for (offset, data, set_len) in ops {
            bytes.write_at(*offset, data);
            if !data.is_empty() {
                let end = *offset as usize + data.len();
                if plain.len() < end {
                    plain.resize(end, 0);
                }
                plain[*offset as usize..end].copy_from_slice(data);
            }
            if let Some(len) = set_len {
                bytes.set_len(*len);
                plain.resize(*len as usize, 0);
            }
        }
        (bytes, plain)
    }

    #[test]
    fn test_bytes_behave_like_one_buffer_across_chunk_boundaries() {
        let c = CHUNK as u64;
        let ops = [
            (0, vec![1u8; 10], None),
            // Over the first boundary, leaving a gap before it.
            (c - 3, vec![2u8; 7], None),
            // A hole of two whole chunks, then a short tail.
            (4 * c + 5, vec![3u8; 9], None),
            // Cut inside a chunk, then grown again: the cut bytes are gone.
            (0, Vec::new(), Some(c + 2)),
            (0, Vec::new(), Some(3 * c)),
            (2 * c - 1, vec![4u8; 2], None),
            (0, Vec::new(), Some(0)),
            (7, vec![5u8; 3], None),
        ];
        for upto in 1..=ops.len() {
            let (bytes, plain) = reference(&ops[..upto]);
            assert_eq!(bytes.len(), plain.len() as u64, "after {upto} operations");
            assert_eq!(bytes.to_vec(), plain, "after {upto} operations");
            assert_eq!(
                bytes.pieces().map(<[u8]>::len).sum::<usize>(),
                plain.len(),
                "after {upto} operations"
            );
            // Reads at every kind of offset, short at the end.
            for offset in [0, 5, c - 2, c, 2 * c + 1, plain.len() as u64, u64::MAX] {
                let mut buf = vec![9u8; 2 * CHUNK + 3];
                let n = bytes.read_at(offset, &mut buf);
                let want = plain
                    .get(offset.min(plain.len() as u64) as usize..)
                    .unwrap();
                let want = &want[..want.len().min(buf.len())];
                assert_eq!(&buf[..n], want, "offset {offset} after {upto} operations");
            }
        }
        assert!(Bytes::default().is_empty());
        assert_eq!(Bytes::from(&b"abc"[..]).to_vec(), b"abc");
    }

    #[test]
    fn test_bytes_with_the_same_content_have_the_same_digest_however_they_were_made() {
        let c = CHUNK as u64;
        let mut a = Bytes::default();
        a.write_at(0, &vec![7u8; CHUNK + 100]);
        let mut b = Bytes::default();
        b.set_len(c + 100);
        b.write_at(c, &[7u8; 100]);
        b.write_at(0, &vec![7u8; CHUNK]);
        assert_eq!(digest(&a), digest(&b));
        // One byte, a different length, or a moved byte: another digest.
        let mut other = a.clone();
        other.write_at(c + 99, &[8]);
        assert_ne!(digest(&a), digest(&other));
        let mut longer = a.clone();
        longer.set_len(c + 101);
        assert_ne!(digest(&a), digest(&longer));
        assert_ne!(digest_of(&[1, 0]), digest_of(&[0, 1]));
        assert_ne!(digest_of(&[0; 8]), digest_of(&[0; 9]));
        assert_ne!(digest_of(&[]), digest_of(&[0]));
        // A hole and written zeroes are the same bytes.
        let mut hole = Bytes::default();
        hole.set_len(3 * c);
        let mut written = Bytes::default();
        written.write_at(0, &vec![0u8; 3 * CHUNK]);
        assert_eq!(digest(&hole), digest(&written));
    }

    #[test]
    fn test_a_copy_shares_the_chunks_it_does_not_change() {
        let mut a = Bytes::default();
        a.write_at(0, &vec![1u8; 3 * CHUNK]);
        let mut b = a.clone();
        b.write_at(CHUNK as u64 + 1, &[2]);
        assert!(shared(&a, &b, 0));
        assert!(!shared(&a, &b, 1));
        assert!(shared(&a, &b, 2));
        // Writing what is already there shares everything.
        let mut c = a.clone();
        c.write_at(5, &[1, 1, 1]);
        assert!(shared(&a, &c, 0));
        assert!(Arc::ptr_eq(&a.groups[0], &c.groups[0]));
        // Laid under another: the other's bytes, then these.
        let mut long = Bytes::default();
        long.write_at(0, &vec![3u8; 2 * CHUNK + 10]);
        let mut short = Bytes::default();
        short.write_at(0, &vec![4u8; CHUNK + 5]);
        let both = long.under(&short);
        let mut want = vec![4u8; CHUNK + 5];
        want.extend_from_slice(&vec![3u8; CHUNK + 5]);
        assert_eq!(both.to_vec(), want);
        assert!(shared(&both, &short, 0));
        assert_eq!(short.under(&long).to_vec(), long.to_vec());
        // A large empty file costs one chunk.
        let mut sparse = Bytes::default();
        sparse.set_len(1 << 30);
        assert!(Arc::ptr_eq(
            sparse.chunk(0).unwrap(),
            sparse.chunk(1000).unwrap()
        ));
        assert!(Arc::ptr_eq(&sparse.groups[0], &sparse.groups[15]));
        assert_eq!(a.to_vec(), vec![1u8; 3 * CHUNK]);
    }

    /// The same on a file that is mostly a hole, which costs little enough
    /// to run anywhere.
    #[test]
    fn test_a_copy_of_a_sparse_file_shares_the_groups_it_does_not_change() {
        let g = (GROUP * CHUNK) as u64;
        let mut a = Bytes::default();
        a.set_len(3 * g + 10);
        assert_eq!((a.groups.len(), a.count()), (4, 3 * GROUP + 1));
        let mut b = a.clone();
        b.write_at(g + 7, &[2]);
        assert!(Arc::ptr_eq(&a.groups[0], &b.groups[0]));
        assert!(!Arc::ptr_eq(&a.groups[1], &b.groups[1]));
        assert!(Arc::ptr_eq(&a.groups[2], &b.groups[2]));
        assert!(shared(&a, &b, GROUP + 1));
        assert_ne!(digest(&a), digest(&b));
        let mut buf = [9u8; 3];
        assert_eq!(b.read_at(g + 6, &mut buf), 3);
        assert_eq!(buf, [0, 2, 0]);
        b.write_at(g + 7, &[0]);
        assert_eq!(digest(&a), digest(&b));
        // Cut inside the second group, then to nothing.
        b.set_len(g + CHUNK as u64 + 1);
        assert_eq!((b.groups.len(), b.count()), (2, GROUP + 2));
        assert!(Arc::ptr_eq(&a.groups[0], &b.groups[0]));
        b.set_len(0);
        assert!(b.groups.is_empty());
    }

    #[test]
    #[cfg_attr(miri, ignore = "megabytes of plain copying")]
    fn test_a_copy_shares_the_groups_it_does_not_change() {
        let g = (GROUP * CHUNK) as u64;
        let mut a = Bytes::default();
        a.write_at(0, &vec![1u8; 3 * GROUP * CHUNK + 10]);
        assert_eq!(a.groups.len(), 4);
        let before = digest(&a);
        let mut b = a.clone();
        b.write_at(g + 7, &[2]);
        assert!(Arc::ptr_eq(&a.groups[0], &b.groups[0]));
        assert!(!Arc::ptr_eq(&a.groups[1], &b.groups[1]));
        assert!(Arc::ptr_eq(&a.groups[2], &b.groups[2]));
        assert!(Arc::ptr_eq(&a.groups[3], &b.groups[3]));
        // In the changed group the other chunks are shared still.
        assert!(!shared(&a, &b, GROUP));
        assert!(shared(&a, &b, GROUP + 1));
        // The change shows in the digest, and the original keeps its own.
        assert_ne!(digest(&a), digest(&b));
        assert_eq!(digest(&a), before);
        // Changed back, the bytes and the digest are the first ones again.
        b.write_at(g + 7, &[1]);
        assert_eq!(digest(&a), digest(&b));
        assert_eq!(a.to_vec(), b.to_vec());

        // Cut inside the second group and grown past the third: what was
        // cut reads as zeroes, and the count of chunks follows the length.
        let mut c = a.clone();
        c.set_len(g + 5);
        assert_eq!((c.groups.len(), c.count()), (2, GROUP + 1));
        c.set_len(2 * g + CHUNK as u64 + 1);
        assert_eq!((c.groups.len(), c.count()), (3, 2 * GROUP + 2));
        let mut plain = vec![1u8; GROUP * CHUNK + 5];
        plain.resize(2 * GROUP * CHUNK + CHUNK + 1, 0);
        assert_eq!(c.to_vec(), plain);
        let mut made = Bytes::default();
        made.write_at(0, &plain);
        assert_eq!(digest(&c), digest(&made));
        let mut buf = [9u8; 8];
        assert_eq!(c.read_at(g + 2, &mut buf), 8);
        assert_eq!(buf, [1, 1, 1, 0, 0, 0, 0, 0]);
        c.set_len(0);
        assert!(c.groups.is_empty() && c.is_empty());

        // Laid under a longer file, whole groups of the top are shared.
        let mut top = Bytes::default();
        top.write_at(0, &vec![5u8; GROUP * CHUNK + 2 * CHUNK + 3]);
        let both = a.under(&top);
        assert!(Arc::ptr_eq(&both.groups[0], &top.groups[0]));
        assert!(shared(&both, &top, GROUP + 1));
        let mut want = vec![5u8; GROUP * CHUNK + 2 * CHUNK + 3];
        want.resize(3 * GROUP * CHUNK + 10, 1);
        assert_eq!(both.to_vec(), want);
        let mut made = Bytes::default();
        made.write_at(0, &want);
        assert_eq!(digest(&both), digest(&made));
    }

    /// Random writes and length changes over several groups, held against
    /// a plain buffer. A copy taken on the way keeps what it had, and the
    /// digest is that of the same bytes written in one piece.
    #[test]
    #[cfg_attr(miri, ignore = "megabytes of plain copying")]
    fn test_bytes_over_several_groups_behave_like_one_buffer() {
        let mut rng = crate::rng::Rng::new(0x000B_17E5);
        let span = (3 * GROUP * CHUNK) as u64;
        for round in 0..6u64 {
            let (mut bytes, mut plain) = (Bytes::default(), Vec::new());
            let mut kept: Option<(Bytes, Vec<u8>)> = None;
            for step in 0..40u64 {
                match rng.below(10) {
                    0 | 1 => {
                        // Often on a boundary of a chunk or of a group.
                        let len = match rng.below(4) {
                            0 => rng.below(span / CHUNK as u64) * CHUNK as u64,
                            1 => rng.below(4) * (GROUP * CHUNK) as u64,
                            _ => rng.below(span),
                        };
                        bytes.set_len(len);
                        plain.resize(len as usize, 0);
                    }
                    2 => kept = Some((bytes.clone(), plain.clone())),
                    _ => {
                        let offset = match rng.below(3) {
                            0 => {
                                (rng.below(3) * (GROUP * CHUNK) as u64).saturating_sub(rng.below(9))
                            }
                            _ => rng.below(span),
                        };
                        let len = (rng.below(3 * CHUNK as u64) + 1) as usize;
                        let data = vec![(rng.below(255) + 1) as u8; len];
                        bytes.write_at(offset, &data);
                        let end = offset as usize + len;
                        if plain.len() < end {
                            plain.resize(end, 0);
                        }
                        plain[offset as usize..end].copy_from_slice(&data);
                    }
                }
                assert_eq!(
                    bytes.len(),
                    plain.len() as u64,
                    "round {round}, step {step}"
                );
                assert_eq!(
                    bytes.count(),
                    plain.len().div_ceil(CHUNK),
                    "round {round}, step {step}"
                );
                let offset = rng.below(plain.len() as u64 + 1);
                let mut buf = vec![9u8; CHUNK + 17];
                let n = bytes.read_at(offset, &mut buf);
                let want = &plain[offset as usize..];
                assert_eq!(
                    &buf[..n],
                    &want[..want.len().min(buf.len())],
                    "round {round}, step {step}, offset {offset}"
                );
            }
            assert_eq!(bytes.to_vec(), plain, "round {round}");
            assert_eq!(
                digest(&bytes),
                digest(&Bytes::from(plain.as_slice())),
                "round {round}"
            );
            if let Some((copy, was)) = kept {
                assert_eq!(copy.to_vec(), was, "round {round}");
                assert_eq!(digest(&copy), digest(&Bytes::from(was.as_slice())));
            }
        }
    }
}
