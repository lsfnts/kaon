//! Zero-dependency local Content-Addressed Storage (CAS) with fast LZ77 block compression.
//!
//! Format (`KCAS` v1):
//!   [0..4]   magic = b"KCAS"
//!   [4..8]   version = 1u32 LE
//!   [8..12]  flags (bit 0: compressed)
//!   [12..20] uncompressed_len = u64 LE
//!   [20..28] fnv1a_64 checksum of uncompressed payload
//!   [28..]   payload (raw or LZ77 token stream)

use crate::util::{dirname, mkdir, sha1};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

const MAGIC: &[u8; 4] = b"KCAS";
const VERSION: u32 = 1;
const FLAG_COMPRESSED: u32 = 1;
const HEADER_LEN: usize = 28;

const HASH_BITS: usize = 14;
const HASH_SIZE: usize = 1 << HASH_BITS;
const MIN_MATCH: usize = 4;
const MAX_DISTANCE: usize = 65535;

/// Fast FNV-1a 64-bit hash for payload integrity and content fingerprinting.
pub fn fnv1a_64(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Fast 64-bit content hash of a file on disk (streaming 64 KiB chunks).
pub fn hash_file_fast(path: &str) -> Option<u64> {
    use std::io::Read;
    let mut f = fs::File::open(path).ok()?;
    let mut buf = [0u8; 65536];
    let mut h: u64 = 0xcbf29ce484222325;
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    Some(h)
}

#[inline]
fn hash4(src: &[u8], pos: usize) -> usize {
    let v = u32::from_le_bytes([src[pos], src[pos + 1], src[pos + 2], src[pos + 3]]);
    ((v.wrapping_mul(2654435761)) >> (32 - HASH_BITS)) as usize
}

#[inline]
fn write_ext_len(out: &mut Vec<u8>, mut extra: usize) {
    while extra >= 255 {
        out.push(255);
        extra -= 255;
    }
    out.push(extra as u8);
}

/// Compresses `src` using a fast LZ4-style literal/match token stream.
pub fn compress_lz(src: &[u8]) -> Vec<u8> {
    if src.len() < 16 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(src.len() / 2 + 32);
    let mut table = vec![u32::MAX; HASH_SIZE];
    let mut anchor = 0usize;
    let mut ip = 0usize;
    let limit = src.len().saturating_sub(MIN_MATCH);

    while ip < limit {
        let h = hash4(src, ip);
        let prev = table[h];
        table[h] = ip as u32;

        let matched = prev != u32::MAX
            && (ip - prev as usize) <= MAX_DISTANCE
            && (ip - prev as usize) > 0
            && src[prev as usize..prev as usize + 4] == src[ip..ip + 4];

        if !matched {
            ip += 1;
            continue;
        }

        let dist = ip - prev as usize;
        let mut mlen = MIN_MATCH;
        let max_mlen = src.len() - ip;
        while mlen + 8 <= max_mlen
            && src[prev as usize + mlen..prev as usize + mlen + 8] == src[ip + mlen..ip + mlen + 8]
        {
            mlen += 8;
        }
        while mlen < max_mlen && src[prev as usize + mlen] == src[ip + mlen] {
            mlen += 1;
        }

        let lit_len = ip - anchor;
        let tok_lit = lit_len.min(15);
        let tok_mat = (mlen - MIN_MATCH).min(15);
        out.push(((tok_lit as u8) << 4) | (tok_mat as u8));
        if lit_len >= 15 {
            write_ext_len(&mut out, lit_len - 15);
        }
        out.extend_from_slice(&src[anchor..ip]);
        out.extend_from_slice(&(dist as u16).to_le_bytes());
        if mlen - MIN_MATCH >= 15 {
            write_ext_len(&mut out, mlen - MIN_MATCH - 15);
        }

        ip += mlen;
        anchor = ip;
        if ip < limit {
            table[hash4(src, ip - 2)] = (ip - 2) as u32;
        }
    }

    // Trailing literals
    let lit_len = src.len() - anchor;
    let tok_lit = lit_len.min(15);
    out.push((tok_lit as u8) << 4);
    if lit_len >= 15 {
        write_ext_len(&mut out, lit_len - 15);
    }
    out.extend_from_slice(&src[anchor..]);
    out
}

/// Decompresses an LZ4-style token stream into `expected_len` bytes.
pub fn decompress_lz(src: &[u8], expected_len: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(expected_len);
    let mut ip = 0usize;
    while ip < src.len() {
        let token = src[ip];
        ip += 1;
        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                if ip >= src.len() {
                    return Err("truncated literal length".into());
                }
                let b = src[ip] as usize;
                ip += 1;
                lit_len += b;
                if b < 255 {
                    break;
                }
            }
        }
        if ip + lit_len > src.len() {
            return Err("truncated literal payload".into());
        }
        out.extend_from_slice(&src[ip..ip + lit_len]);
        ip += lit_len;
        if ip >= src.len() {
            break;
        }
        if ip + 2 > src.len() {
            return Err("truncated match offset".into());
        }
        let dist = u16::from_le_bytes([src[ip], src[ip + 1]]) as usize;
        ip += 2;
        if dist == 0 || dist > out.len() {
            return Err("invalid match offset".into());
        }
        let mut mlen = (token & 0x0f) as usize + MIN_MATCH;
        if (token & 0x0f) == 15 {
            loop {
                if ip >= src.len() {
                    return Err("truncated match length".into());
                }
                let b = src[ip] as usize;
                ip += 1;
                mlen += b;
                if b < 255 {
                    break;
                }
            }
        }
        if out.len() + mlen > expected_len {
            return Err("decompressed output exceeds expected length".into());
        }
        let start = out.len() - dist;
        if dist >= mlen {
            out.extend_from_within(start..start + mlen);
        } else {
            // Overlapping RLE-style copy
            for i in 0..mlen {
                let b = out[start + i];
                out.push(b);
            }
        }
    }
    if out.len() != expected_len {
        return Err(format!("decompressed length mismatch: got {}, expected {expected_len}", out.len()));
    }
    Ok(out)
}

/// Encodes a payload into a checksummed `KCAS` container (auto-falls back to raw if incompressible).
pub fn encode_kcas(raw: &[u8], compress: bool) -> Vec<u8> {
    let csum = fnv1a_64(raw);
    let (flags, body) = if compress && raw.len() >= 64 {
        let c = compress_lz(raw);
        if !c.is_empty() && c.len() + 16 < raw.len() {
            (FLAG_COMPRESSED, c)
        } else {
            (0, raw.to_vec())
        }
    } else {
        (0, raw.to_vec())
    };
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&(raw.len() as u64).to_le_bytes());
    out.extend_from_slice(&csum.to_le_bytes());
    out.extend_from_slice(&body);
    out
}

/// Decodes and verifies a `KCAS` container.
pub fn decode_kcas(blob: &[u8]) -> Result<Vec<u8>, String> {
    if blob.len() < HEADER_LEN || &blob[0..4] != MAGIC {
        return Err("invalid KCAS magic".into());
    }
    let ver = u32::from_le_bytes(blob[4..8].try_into().unwrap());
    if ver != VERSION {
        return Err(format!("unsupported KCAS version {ver}"));
    }
    let flags = u32::from_le_bytes(blob[8..12].try_into().unwrap());
    let orig_len = u64::from_le_bytes(blob[12..20].try_into().unwrap()) as usize;
    let csum = u64::from_le_bytes(blob[20..28].try_into().unwrap());
    let body = &blob[HEADER_LEN..];
    let raw = if flags & FLAG_COMPRESSED != 0 {
        decompress_lz(body, orig_len)?
    } else {
        if body.len() != orig_len {
            return Err("raw KCAS length mismatch".into());
        }
        body.to_vec()
    };
    if fnv1a_64(&raw) != csum {
        return Err("KCAS checksum mismatch".into());
    }
    Ok(raw)
}

/// Local Content-Addressed Artifact Store for build edges.
#[derive(Clone)]
pub struct CasStore {
    pub dir: String,
    pub compress: bool,
}

impl CasStore {
    pub fn new(dir: String, compress: bool) -> Self {
        Self { dir, compress }
    }

    pub fn default_dir() -> String {
        let base = if cfg!(windows) {
            std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into())
        } else {
            std::env::var("XDG_CACHE_HOME")
                .or_else(|_| std::env::var("HOME").map(|h| format!("{h}/.cache")))
                .unwrap_or_else(|_| "/tmp".into())
        };
        format!("{}/kaon/cas", base.replace('\\', "/"))
    }

    /// Computes a deterministic SHA-1 action key from command hash, inputs, and discovered headers.
    pub fn action_key(cmd_hash: u64, input_hashes: &[(String, u64)], output_names: &[String]) -> String {
        let mut s = format!("v1:{cmd_hash:016x}\n");
        for (p, h) in input_hashes {
            s.push_str(&format!("I:{p}:{h:016x}\n"));
        }
        for o in output_names {
            s.push_str(&format!("O:{o}\n"));
        }
        sha1(&s)
    }

    fn entry_path(&self, key: &str) -> String {
        let shard = &key[..2.min(key.len())];
        format!("{}/{shard}/{key}.kcas", self.dir)
    }

    /// Stores a multi-file artifact bundle into the CAS atomically.
    pub fn put_bundle(&self, key: &str, files: &[(String, Vec<u8>)]) -> Result<usize, String> {
        // Bundle format: count(u32) + repeated [name_len(u32), name, data_len(u64), data]
        let mut raw = Vec::new();
        raw.extend_from_slice(&(files.len() as u32).to_le_bytes());
        for (name, data) in files {
            raw.extend_from_slice(&(name.len() as u32).to_le_bytes());
            raw.extend_from_slice(name.as_bytes());
            raw.extend_from_slice(&(data.len() as u64).to_le_bytes());
            raw.extend_from_slice(data);
        }
        let encoded = encode_kcas(&raw, self.compress);
        let path = self.entry_path(key);
        let parent = dirname(&path);
        if !parent.is_empty() {
            mkdir(parent)?;
        }
        let tmp = format!("{path}.tmp.{}", std::process::id());
        fs::write(&tmp, &encoded).map_err(|e| format!("CAS write {tmp}: {e}"))?;
        let _ = fs::rename(&tmp, &path);
        let _ = fs::remove_file(&tmp);
        Ok(encoded.len())
    }

    /// Restores a multi-file artifact bundle from the CAS into `build_dir`.
    pub fn restore_bundle(&self, key: &str, build_dir: &str) -> Option<HashMap<String, u64>> {
        let path = self.entry_path(key);
        let blob = fs::read(&path).ok()?;
        let raw = decode_kcas(&blob).ok()?;
        if raw.len() < 4 {
            return None;
        }
        let count = u32::from_le_bytes(raw[0..4].try_into().ok()?) as usize;
        let mut pos = 4usize;
        let mut restored = HashMap::with_capacity(count);
        for _ in 0..count {
            if pos + 4 > raw.len() {
                return None;
            }
            let nlen = u32::from_le_bytes(raw[pos..pos + 4].try_into().ok()?) as usize;
            pos += 4;
            if pos + nlen + 8 > raw.len() {
                return None;
            }
            let name = std::str::from_utf8(&raw[pos..pos + nlen]).ok()?.to_string();
            pos += nlen;
            let dlen = u64::from_le_bytes(raw[pos..pos + 8].try_into().ok()?) as usize;
            pos += 8;
            if pos + dlen > raw.len() {
                return None;
            }
            let data = &raw[pos..pos + dlen];
            pos += dlen;
            let full = if Path::new(&name).is_absolute() {
                name.clone()
            } else {
                format!("{build_dir}/{name}")
            };
            let parent = dirname(&full);
            if !parent.is_empty() {
                let _ = mkdir(parent);
            }
            fs::write(&full, data).ok()?;
            restored.insert(name, fnv1a_64(data));
        }
        Some(restored)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kcas_roundtrip_compressible_and_incompressible() {
        let mut text = Vec::new();
        for i in 0..200 {
            text.extend_from_slice(format!("kaon-shuriken-cas-line-{:04}: the quick brown fox jumps over the lazy dog\n", i % 17).as_bytes());
        }
        let enc = encode_kcas(&text, true);
        assert!(enc.len() < text.len() / 2, "expected strong compression, got {} vs {}", enc.len(), text.len());
        let dec = decode_kcas(&enc).unwrap();
        assert_eq!(dec, text);

        // RLE overlapping match
        let rle = vec![b'A'; 4096];
        let enc_rle = encode_kcas(&rle, true);
        assert!(enc_rle.len() < 128);
        assert_eq!(decode_kcas(&enc_rle).unwrap(), rle);

        // Incompressible pseudo-random bytes
        let mut state = 0x123456789abcdef0u64;
        let mut rnd = vec![0u8; 1024];
        for b in &mut rnd {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            *b = (state >> 56) as u8;
        }
        let enc_rnd = encode_kcas(&rnd, true);
        assert_eq!(decode_kcas(&enc_rnd).unwrap(), rnd);

        // Corruption rejection
        let mut bad = enc.clone();
        bad[HEADER_LEN + 3] ^= 0xff;
        assert!(decode_kcas(&bad).is_err());
    }

    #[test]
    fn cas_store_put_and_restore() {
        let dir = format!("{}/kaon-cas-test-{}", std::env::temp_dir().to_string_lossy().replace('\\', "/"), std::process::id());
        let cas = CasStore::new(format!("{dir}/store"), true);
        let key = CasStore::action_key(42, &[("main.c".into(), 100)], &["obj/main.o".into()]);
        let payload = b"ELF-mock-object-content-repeated-repeated-repeated-repeated".to_vec();
        cas.put_bundle(&key, &[("obj/main.o".into(), payload.clone())]).unwrap();
        let out_dir = format!("{dir}/build");
        let restored = cas.restore_bundle(&key, &out_dir).expect("CAS hit expected");
        assert_eq!(restored.get("obj/main.o"), Some(&fnv1a_64(&payload)));
        assert_eq!(fs::read(format!("{out_dir}/obj/main.o")).unwrap(), payload);
        let _ = fs::remove_dir_all(&dir);
    }
}
