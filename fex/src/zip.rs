//! Reads the zip that `/download` returns.
//!
//! The phone's library writes it in streaming mode (general-purpose flag bit 3: sizes and CRC in a
//! data descriptor after each entry, zeros in the local headers), so entries are located through
//! the central directory, which has the real sizes. Icon archives are Store-only (PNGs are already
//! compressed); Deflate is supported too. Zip64 and encryption are not.

use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};

const EOCD_SIG: u32 = 0x0605_4b50;
const CDH_SIG: u32 = 0x0201_4b50;
const LFH_SIG: u32 = 0x0403_4b50;
const DD_SIG: u32 = 0x0807_4b50;
const METHOD_STORE: u16 = 0;
const METHOD_DEFLATE: u16 = 8;
/// Refuse to inflate any single entry past this, whatever its header claims.
const MAX_ENTRY: usize = 256 * 1024 * 1024;
const MAX_ENTRIES: usize = 65_535;
/// UTF-8 general purpose bit flag.
const FLAG_UTF8: u16 = 1 << 11;
/// Streaming data-descriptor flag (bit 3).
const FLAG_DATA_DESCRIPTOR: u16 = 1 << 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The name as stored (may contain `/` for nested paths; callers sanitise).
    pub name: String,
    pub data: Vec<u8>,
}

/// One file to pack into a Store-only zip archive.
#[derive(Debug, Clone)]
pub struct ZipSource {
    /// Relative name stored in the archive (use `/` separators).
    pub name: String,
    /// On-disk path to read the entry bytes from.
    pub path: std::path::PathBuf,
}

fn u16_at(b: &[u8], at: usize) -> Result<u16> {
    let s = b.get(at..at + 2).context("zip: truncated")?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn u32_at(b: &[u8], at: usize) -> Result<u32> {
    let s = b.get(at..at + 4).context("zip: truncated")?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

const CRC32_TABLE: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

/// Updates a running IEEE 802.3 CRC-32 state (start with `0`, pass the previous result each call).
pub fn crc32_update(crc: u32, data: &[u8]) -> u32 {
    !data.iter().fold(!crc, |c, &b| CRC32_TABLE[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8))
}

/// CRC-32 (IEEE 802.3, reflected, as zip uses).
pub fn crc32(data: &[u8]) -> u32 {
    crc32_update(0, data)
}

/// Writes `sources` into `dest` as a Store-only streaming-mode zip (flag bit 3 + UTF-8 flag),
/// returning the archive's total byte size. Rejects archives that would need Zip64.
pub fn write_store_zip(dest: &Path, sources: &[ZipSource]) -> Result<u64> {
    if sources.len() >= MAX_ENTRIES {
        bail!("zip: too many entries ({})", sources.len());
    }
    let out_file = File::create(dest).with_context(|| format!("creating zip {}", dest.display()))?;
    let mut out = BufWriter::with_capacity(64 * 1024, out_file);
    let mut central = Vec::new();
    let mut offset: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];

    for src in sources {
        if offset > u32::MAX as u64 {
            bail!("zip: archive exceeds 4 GiB (Zip64 not supported)");
        }
        let name_bytes = src.name.as_bytes();
        if name_bytes.len() > u16::MAX as usize {
            bail!("zip: entry name too long");
        }
        let flags = FLAG_DATA_DESCRIPTOR | FLAG_UTF8;
        let local_offset = offset as u32;

        // Local file header (CRC and sizes live in the trailing data descriptor).
        let mut lfh = Vec::with_capacity(30 + name_bytes.len());
        lfh.extend_from_slice(&LFH_SIG.to_le_bytes());
        lfh.extend_from_slice(&20u16.to_le_bytes()); // version needed
        lfh.extend_from_slice(&flags.to_le_bytes());
        lfh.extend_from_slice(&METHOD_STORE.to_le_bytes());
        lfh.extend_from_slice(&[0; 4]); // mod time, date
        lfh.extend_from_slice(&[0; 12]); // crc, compressed, uncompressed (in descriptor)
        lfh.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        lfh.extend_from_slice(&0u16.to_le_bytes()); // extra len
        lfh.extend_from_slice(name_bytes);
        out.write_all(&lfh)?;
        offset += lfh.len() as u64;

        // Stream file bytes while updating CRC-32.
        let mut f = File::open(&src.path).with_context(|| format!("opening {}", src.path.display()))?;
        let mut crc = 0u32;
        let mut size: u64 = 0;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            crc = crc32_update(crc, &buf[..n]);
            out.write_all(&buf[..n])?;
            size += n as u64;
            if size >= u32::MAX as u64 {
                bail!("zip: entry exceeds 4 GiB (Zip64 not supported)");
            }
        }
        offset += size;

        let mut dd = [0u8; 16];
        dd[0..4].copy_from_slice(&DD_SIG.to_le_bytes());
        dd[4..8].copy_from_slice(&crc.to_le_bytes());
        dd[8..12].copy_from_slice(&(size as u32).to_le_bytes());
        dd[12..16].copy_from_slice(&(size as u32).to_le_bytes());
        out.write_all(&dd)?;
        offset += dd.len() as u64;

        central.extend_from_slice(&CDH_SIG.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&flags.to_le_bytes());
        central.extend_from_slice(&METHOD_STORE.to_le_bytes());
        central.extend_from_slice(&[0; 4]); // mod time, date
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(size as u32).to_le_bytes());
        central.extend_from_slice(&(size as u32).to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0; 12]); // extra, comment, disk, int attr, ext attr (part)
        central.extend_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    if offset > u32::MAX as u64 || central.len() > u32::MAX as usize {
        bail!("zip: archive exceeds 4 GiB (Zip64 not supported)");
    }
    let cd_offset = offset as u32;
    let cd_size = central.len() as u32;
    out.write_all(&central)?;
    offset += central.len() as u64;

    let mut eocd = [0u8; 22];
    eocd[0..4].copy_from_slice(&EOCD_SIG.to_le_bytes());
    eocd[8..10].copy_from_slice(&(sources.len() as u16).to_le_bytes());
    eocd[10..12].copy_from_slice(&(sources.len() as u16).to_le_bytes());
    eocd[12..16].copy_from_slice(&cd_size.to_le_bytes());
    eocd[16..20].copy_from_slice(&cd_offset.to_le_bytes());
    out.write_all(&eocd)?;
    offset += eocd.len() as u64;
    out.flush()?;
    Ok(offset)
}

/// Every file entry (directories skipped), in central-directory order.
pub fn read_all(archive: &[u8]) -> Result<Vec<Entry>> {
    // End of central directory: 22 bytes + up to 64 KiB of comment, searched from the end.
    if archive.len() < 22 {
        bail!("zip: too short");
    }
    let lowest = archive.len().saturating_sub(22 + 0xFFFF);
    let eocd = (lowest..=archive.len() - 22)
        .rev()
        .find(|&i| u32_at(archive, i).ok() == Some(EOCD_SIG))
        .context("zip: no end-of-central-directory record")?;
    let count = u16_at(archive, eocd + 10)? as usize;
    let cd_size = u32_at(archive, eocd + 12)?;
    let cd_offset = u32_at(archive, eocd + 16)?;
    if count == 0xFFFF || cd_size == u32::MAX || cd_offset == u32::MAX {
        bail!("zip: Zip64 archives are not supported");
    }
    if count > MAX_ENTRIES {
        bail!("zip: too many entries");
    }
    let mut at = cd_offset as usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if u32_at(archive, at)? != CDH_SIG {
            bail!("zip: bad central directory header at {at}");
        }
        let flags = u16_at(archive, at + 8)?;
        let method = u16_at(archive, at + 10)?;
        let crc = u32_at(archive, at + 16)?;
        let csize = u32_at(archive, at + 20)? as usize;
        let usize_ = u32_at(archive, at + 24)? as usize;
        let name_len = u16_at(archive, at + 28)? as usize;
        let extra_len = u16_at(archive, at + 30)? as usize;
        let comment_len = u16_at(archive, at + 32)? as usize;
        let local = u32_at(archive, at + 42)? as usize;
        let name_bytes = archive.get(at + 46..at + 46 + name_len).context("zip: truncated name")?;
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        at += 46 + name_len + extra_len + comment_len;

        if name.ends_with('/') {
            continue;
        }
        if flags & 1 != 0 {
            bail!("zip: an entry is encrypted");
        }
        if csize == u32::MAX as usize || usize_ == u32::MAX as usize {
            bail!("zip: an entry needs Zip64");
        }
        if usize_ > MAX_ENTRY {
            bail!("zip: an entry is too large ({usize_} bytes)");
        }
        if u32_at(archive, local)? != LFH_SIG {
            bail!("zip: bad local header");
        }
        let start = local + 30 + u16_at(archive, local + 26)? as usize + u16_at(archive, local + 28)? as usize;
        let raw = archive.get(start..start + csize).context("zip: an entry runs past the end")?;
        let data = match method {
            METHOD_STORE => {
                if csize != usize_ {
                    bail!("zip: a stored entry has mismatched sizes");
                }
                raw.to_vec()
            }
            METHOD_DEFLATE => miniz_oxide::inflate::decompress_to_vec_with_limit(raw, usize_)
                .map_err(|e| anyhow::anyhow!("zip: inflating an entry: {e:?}"))?,
            m => bail!("zip: an entry uses unsupported compression method {m}"),
        };
        if data.len() != usize_ {
            bail!("zip: an entry is {} bytes, expected {usize_}", data.len());
        }
        if crc32(&data) != crc {
            bail!("zip: CRC mismatch in an entry");
        }
        out.push(Entry { name, data });
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Builds a streaming-mode zip like the phone's (flag bit 3, zeros in the local headers, a data
    /// descriptor after each entry). `deflate` stores each entry as one raw Deflate block.
    pub(crate) fn build_zip(entries: &[(&str, &[u8])], deflate: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let crc = crc32(data);
            let body = if deflate { miniz_oxide::deflate::compress_to_vec(data, 6) } else { data.to_vec() };
            let method: u16 = if deflate { 8 } else { 0 };
            let offset = out.len() as u32;
            out.extend_from_slice(&LFH_SIG.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&8u16.to_le_bytes()); // flags: data descriptor
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&[0; 4]); // time, date
            out.extend_from_slice(&[0; 12]); // crc, sizes: in the descriptor
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&body);
            out.extend_from_slice(&0x0807_4b50u32.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());

            central.extend_from_slice(&CDH_SIG.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&8u16.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&[0; 4]);
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(body.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&[0; 12]); // extra, comment, disk, int attr, ext attr (part)
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn crc32_known_answers() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b"The quick brown fox jumps over the lazy dog"), 0x414F_A339);
    }

    #[test]
    fn reads_streaming_store_and_deflate_archives() {
        let png = b"\x89PNG\r\n\x1a\nnot really an image";
        for deflate in [false, true] {
            let zip = build_zip(&[("a.b_a.b.Main.png", png), ("dir/", b""), ("10_c.d_c.d.Main.png", b"x")], deflate);
            let entries = read_all(&zip).unwrap();
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0], Entry { name: "a.b_a.b.Main.png".into(), data: png.to_vec() });
            assert_eq!(entries[1].name, "10_c.d_c.d.Main.png");
        }
    }

    #[test]
    fn rejects_corruption() {
        let mut zip = build_zip(&[("a.png", b"hello world")], false);
        assert!(read_all(&zip[..zip.len() - 1]).is_err());
        let i = zip.windows(5).position(|w| w == b"hello").unwrap();
        zip[i] = b'j';
        assert!(read_all(&zip).unwrap_err().to_string().contains("CRC"));
        assert!(read_all(b"PK").is_err());
    }
}
