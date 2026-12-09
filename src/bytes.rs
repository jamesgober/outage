//! A file's bytes, held in chunks that copies share.
//!
//! Every crash state is a copy of the disk with a few blocks changed. A
//! file held as one buffer would be copied whole for each state; held in
//! chunks, a copy shares every chunk it does not change, and its digest is
//! built from digests the chunks already carry.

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
    chunks: Vec<Arc<Chunk>>,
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
            let Some(chunk) = self.chunks.get(index) else {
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
            self.chunks.truncate(chunks);
        } else {
            // The old last chunk becomes a full one before any is added.
            if self.chunks.len() < chunks {
                if let Some(old) = self.chunks.last_mut() {
                    if old.bytes.len() < CHUNK {
                        Arc::make_mut(old).grow(CHUNK);
                    }
                }
            }
            while self.chunks.len() < chunks {
                self.chunks.push(zeroes());
            }
        }
        if let Some(end) = self.chunks.last_mut() {
            if end.bytes.len() != last {
                Arc::make_mut(end).resize(last);
            }
        }
        self.len = len;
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
            let Some(chunk) = self.chunks.get_mut(index) else {
                break;
            };
            let n = (chunk.bytes.len().saturating_sub(within)).min(data.len() - done);
            if n == 0 {
                break;
            }
            let piece = &data[done..done + n];
            // A write of what is already there changes nothing and shares
            // the chunk still.
            if chunk.bytes[within..within + n] != *piece {
                let chunk = Arc::make_mut(chunk);
                chunk.bytes[within..within + n].copy_from_slice(piece);
                chunk.digest = OnceLock::new();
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
        for (mine, theirs) in out.chunks.iter_mut().zip(&top.chunks).take(whole) {
            *mine = Arc::clone(theirs);
        }
        if let Some(last) = top.chunks.get(whole) {
            out.write_at((whole * CHUNK) as u64, &last.bytes);
        }
        out
    }

    /// Every byte, in one buffer.
    pub(crate) fn to_vec(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(usize::try_from(self.len).unwrap_or(0));
        for chunk in &self.chunks {
            out.extend_from_slice(&chunk.bytes);
        }
        out
    }

    /// The file's bytes piece by piece, in order.
    pub(crate) fn pieces(&self) -> impl Iterator<Item = &[u8]> {
        self.chunks.iter().map(|chunk| chunk.bytes.as_slice())
    }

    /// Feeds what identifies these bytes to `eat`: the length and each
    /// chunk's digest. Two files with the same bytes feed the same.
    pub(crate) fn digest_into(&self, eat: &mut impl FnMut(&[u8])) {
        eat(&self.len.to_le_bytes());
        for chunk in &self.chunks {
            eat(&chunk.digest().to_le_bytes());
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
        assert!(Arc::ptr_eq(&a.chunks[0], &b.chunks[0]));
        assert!(!Arc::ptr_eq(&a.chunks[1], &b.chunks[1]));
        assert!(Arc::ptr_eq(&a.chunks[2], &b.chunks[2]));
        // Writing what is already there shares everything.
        let mut c = a.clone();
        c.write_at(5, &[1, 1, 1]);
        assert!(Arc::ptr_eq(&a.chunks[0], &c.chunks[0]));
        // Laid under another: the other's bytes, then these.
        let mut long = Bytes::default();
        long.write_at(0, &vec![3u8; 2 * CHUNK + 10]);
        let mut short = Bytes::default();
        short.write_at(0, &vec![4u8; CHUNK + 5]);
        let both = long.under(&short);
        let mut want = vec![4u8; CHUNK + 5];
        want.extend_from_slice(&vec![3u8; CHUNK + 5]);
        assert_eq!(both.to_vec(), want);
        assert!(Arc::ptr_eq(&both.chunks[0], &short.chunks[0]));
        assert_eq!(short.under(&long).to_vec(), long.to_vec());
        // A large empty file costs one chunk.
        let mut sparse = Bytes::default();
        sparse.set_len(1 << 30);
        assert!(Arc::ptr_eq(&sparse.chunks[0], &sparse.chunks[1000]));
        assert_eq!(a.to_vec(), vec![1u8; 3 * CHUNK]);
    }
}
