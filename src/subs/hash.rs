//! OpenSubtitles "moviehash": file size + the sum of the first and last 64 KiB interpreted as
//! little-endian u64 words (wrapping). Files smaller than 64 KiB use what is there (the head and
//! the tail chunk are then the whole file), and a trailing partial word is zero-padded.
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub const CHUNK: u64 = 64 * 1024;

/// Hash of a local file, as the 16-char lowercase hex string the API expects.
pub fn file_hash(path: &Path) -> std::io::Result<(String, u64)> {
    let mut f = std::fs::File::open(path)?;
    let size = f.metadata()?.len();
    let h = hash_reader(&mut f, size)?;
    Ok((format!("{h:016x}"), size))
}

pub fn hash_reader<R: Read + Seek>(r: &mut R, size: u64) -> std::io::Result<u64> {
    let len = CHUNK.min(size);
    let mut hash = size;
    let mut buf = vec![0u8; len as usize];
    r.seek(SeekFrom::Start(0))?;
    r.read_exact(&mut buf)?;
    hash = hash.wrapping_add(sum_words(&buf));
    r.seek(SeekFrom::Start(size - len))?;
    r.read_exact(&mut buf)?;
    hash = hash.wrapping_add(sum_words(&buf));
    Ok(hash)
}

fn sum_words(buf: &[u8]) -> u64 {
    buf.chunks(8).fold(0u64, |acc, c| {
        let mut w = [0u8; 8];
        w[..c.len()].copy_from_slice(c);
        acc.wrapping_add(u64::from_le_bytes(w))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Independent, deliberately naive implementation over the whole file in memory.
    fn reference(data: &[u8]) -> u64 {
        let size = data.len();
        let mut h: u64 = size as u64;
        let n = size.min(65536);
        let word = |off: usize| -> u64 {
            let mut v: u64 = 0;
            for k in 0..8 {
                let b = if off + k < size {
                    data[off + k] as u64
                } else {
                    0
                };
                v |= b << (8 * k);
            }
            v
        };
        let mut i = 0;
        while i < n {
            // head: bytes beyond n are not part of the chunk
            let mut v = word(i);
            if i + 8 > n {
                v &= (1u64 << (8 * (n - i))) - 1;
            }
            h = h.wrapping_add(v);
            i += 8;
        }
        let start = size - n;
        let mut i = 0;
        while i < n {
            let v = word(start + i);
            h = h.wrapping_add(v);
            i += 8;
        }
        h
    }

    fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
        let mut x = seed;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn matches_reference_on_generated_files() {
        let dir = tempfile::tempdir().unwrap();
        for (i, len) in [
            0usize,
            1,
            7,
            8,
            9,
            1000,
            65535,
            65536,
            65537,
            65539,
            131072,
            200_003,
            3 * 1024 * 1024 + 5,
        ]
        .into_iter()
        .enumerate()
        {
            let data = pseudo_random(len, 0x9E37_79B9_7F4A_7C15 ^ i as u64);
            let p = dir.path().join(format!("f{i}.bin"));
            std::fs::write(&p, &data).unwrap();
            let (hex, size) = file_hash(&p).unwrap();
            assert_eq!(size, len as u64);
            assert_eq!(hex, format!("{:016x}", reference(&data)), "len {len}");
            assert_eq!(hex.len(), 16);
        }
    }

    #[test]
    fn small_file_edge_cases() {
        let mut c = std::io::Cursor::new(Vec::<u8>::new());
        assert_eq!(hash_reader(&mut c, 0).unwrap(), 0);
        // 8 bytes: size + word (head) + word (tail, same bytes)
        let mut c = std::io::Cursor::new(vec![1u8, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(hash_reader(&mut c, 8).unwrap(), 8 + 1 + 1);
        // 3 bytes, zero padded partial word
        let mut c = std::io::Cursor::new(vec![0x01u8, 0x02, 0x03]);
        assert_eq!(hash_reader(&mut c, 3).unwrap(), 3 + 2 * 0x030201);
    }

    #[test]
    fn large_file_uses_only_head_and_tail() {
        let mut data = vec![0u8; 300_000];
        data[0] = 1; // head
        data[150_000] = 0xFF; // middle: ignored
        data[300_000 - 8] = 2; // tail word (tail starts at 300000-65536, aligned to 8 relative)
        let mut c = std::io::Cursor::new(data);
        assert_eq!(hash_reader(&mut c, 300_000).unwrap(), 300_000 + 1 + 2);
    }

    #[test]
    fn wraps_on_overflow() {
        let data = vec![0xFFu8; 65536 * 2];
        let mut c = std::io::Cursor::new(data.clone());
        assert_eq!(
            hash_reader(&mut c, data.len() as u64).unwrap(),
            reference(&data)
        );
    }
}
