//! Compression + splitting (store) and joining + decompression (get).
//! Everything is streamed: memory use stays small regardless of file size.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

/// A finished part on local disk, ready to upload.
#[derive(Debug, Clone)]
pub struct LocalPart {
    pub idx: u32,
    pub path: PathBuf,
    pub size: u64,
    pub sha256: String,
}

/// `Write` sink that rolls over to a new part file every `part_size` bytes.
/// Each completed part is handed to `on_part` (e.g. to upload it).
struct SplitWriter<F: FnMut(LocalPart) -> Result<()>> {
    dir: PathBuf,
    prefix: String,
    part_size: u64,
    idx: u32,
    cur: Option<(BufWriter<File>, PathBuf, u64, Sha256)>,
    on_part: F,
}

impl<F: FnMut(LocalPart) -> Result<()>> SplitWriter<F> {
    fn open_next(&mut self) -> io::Result<()> {
        let path = self.dir.join(format!("{}.part{:04}", self.prefix, self.idx));
        let f = BufWriter::with_capacity(1 << 20, File::create(&path)?);
        self.cur = Some((f, path, 0, Sha256::new()));
        Ok(())
    }

    fn finish_current(&mut self) -> Result<()> {
        if let Some((mut w, path, size, hasher)) = self.cur.take() {
            w.flush()?;
            drop(w);
            let part = LocalPart { idx: self.idx, path, size, sha256: hex::encode(hasher.finalize()) };
            self.idx += 1;
            (self.on_part)(part)?;
        }
        Ok(())
    }
}

impl<F: FnMut(LocalPart) -> Result<()>> Write for SplitWriter<F> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.cur.is_none() {
            self.open_next()?;
        }
        let (w, _, written, hasher) = self.cur.as_mut().unwrap();
        let room = (self.part_size - *written) as usize;
        let n = buf.len().min(room);
        w.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        *written += n as u64;
        if *written >= self.part_size {
            self.finish_current().map_err(io::Error::other)?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some((w, ..)) = self.cur.as_mut() {
            w.flush()?;
        }
        Ok(())
    }
}

/// Compress `input` with zstd and split it into parts of at most `part_size` bytes in `dir`.
/// `on_part` is called in order as soon as each part is complete; it may block (backpressure).
/// Returns the number of parts produced (an empty input still yields one small part).
pub fn compress_split<F>(input: &Path, dir: &Path, prefix: &str, part_size: u64, level: i32, on_part: F) -> Result<u32>
where
    F: FnMut(LocalPart) -> Result<()>,
{
    std::fs::create_dir_all(dir)?;
    let file = File::open(input).with_context(|| format!("open {}", input.display()))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut sink = SplitWriter { dir: dir.to_path_buf(), prefix: prefix.to_string(), part_size, idx: 0, cur: None, on_part };
    {
        let mut enc = zstd::stream::Encoder::new(&mut sink, level)?;
        io::copy(&mut reader, &mut enc)?;
        enc.finish()?;
    }
    sink.finish_current()?;
    Ok(sink.idx)
}

/// SHA-256 of a file, hex encoded.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut f = BufReader::new(File::open(path)?);
    let mut h = Sha256::new();
    io::copy(&mut f, &mut h)?;
    Ok(hex::encode(h.finalize()))
}

/// Verify parts (in order), concatenate and decompress them into `output`.
pub fn join_decompress(parts: &[(PathBuf, String)], output: &Path) -> Result<u64> {
    for (p, expected) in parts {
        let got = sha256_file(p)?;
        if &got != expected {
            bail!("checksum mismatch for {}: expected {expected}, got {got}", p.display());
        }
    }
    let mut chain: Box<dyn Read> = Box::new(io::empty());
    for (p, _) in parts {
        chain = Box::new(chain.chain(BufReader::with_capacity(1 << 20, File::open(p)?)));
    }
    let mut dec = zstd::stream::Decoder::new(chain)?;
    let tmp = output.with_extension("tel3-partial");
    let mut out = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
    let n = io::copy(&mut dec, &mut out)?;
    out.flush()?;
    drop(out);
    std::fs::rename(&tmp, output)?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(data: &[u8], part_size: u64) -> u32 {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.bin");
        std::fs::write(&input, data).unwrap();

        let mut parts = Vec::new();
        let n = compress_split(&input, &dir.path().join("p"), "x", part_size, 3, |p| {
            assert!(p.size <= part_size);
            assert_eq!(p.idx as usize, parts.len());
            parts.push(p);
            Ok(())
        })
        .unwrap();
        assert_eq!(n as usize, parts.len());

        let list: Vec<_> = parts.iter().map(|p| (p.path.clone(), p.sha256.clone())).collect();
        let out = dir.path().join("out.bin");
        let size = join_decompress(&list, &out).unwrap();
        assert_eq!(size as usize, data.len());
        assert_eq!(std::fs::read(&out).unwrap(), data);
        n
    }

    fn pseudo_random(len: usize) -> Vec<u8> {
        let mut x: u64 = 0x9E3779B97F4A7C15;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    #[test]
    fn single_part() {
        assert_eq!(roundtrip(b"hello telegram storage", 1 << 20), 1);
    }

    #[test]
    fn many_parts_incompressible() {
        let n = roundtrip(&pseudo_random(300_000), 64 * 1024);
        assert!(n >= 5, "expected >=5 parts, got {n}");
    }

    #[test]
    fn compressible_shrinks() {
        let n = roundtrip(&vec![b'a'; 2_000_000], 64 * 1024);
        assert_eq!(n, 1);
    }

    #[test]
    fn big_mixed_many_parts() {
        // 40 MB: half random, half compressible, 3 MB parts
        let mut d = pseudo_random(20 << 20);
        d.extend(std::iter::repeat(b"tel3 ").take(4 << 20).flatten());
        let n = roundtrip(&d, 3 << 20);
        assert!(n >= 7, "expected >=7 parts, got {n}");
    }

    #[test]
    fn empty_file() {
        roundtrip(b"", 1024);
    }

    #[test]
    fn corrupted_part_detected() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.bin");
        std::fs::write(&input, pseudo_random(10_000)).unwrap();
        let mut parts = Vec::new();
        compress_split(&input, dir.path(), "x", 4096, 3, |p| {
            parts.push((p.path, p.sha256));
            Ok(())
        })
        .unwrap();
        let mut bytes = std::fs::read(&parts[0].0).unwrap();
        bytes[0] ^= 0xFF;
        std::fs::write(&parts[0].0, bytes).unwrap();
        let err = join_decompress(&parts, &dir.path().join("o")).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"));
    }
}
