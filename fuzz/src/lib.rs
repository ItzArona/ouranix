//! Reusable fuzzing harnesses sharing Ouranix's production `src/io_guard.rs` implementation.
//!
//! Run on nightly with cargo-fuzz:
//!   cargo +nightly fuzz run fuzz_nbt
//!   cargo +nightly fuzz run fuzz_schem
//!   cargo +nightly fuzz run fuzz_zip
//!
//! Verify harness compilation & seed smoke tests on stable Rust:
//!   cargo test --manifest-path fuzz/Cargo.toml --lib

#[path = "../../src/io_guard.rs"]
pub mod io_guard;

use std::io::Cursor;

use io_guard::{
    MAX_NBT_ARRAY_LEN, MAX_NBT_COMPOUND_KEYS, MAX_NBT_DEPTH, MAX_NBT_LIST_LEN, MAX_NBT_TOTAL_NODES,
};

const MAX_FUZZ_DECOMPRESS_BYTES: u64 = 4 * 1024 * 1024;

/// Bounded recursive NBT structure walker sharing the EXACT production limits from `src/io_guard.rs`.
fn walk_nbt_payload(data: &[u8], off: &mut usize, tag: u8, depth: u32, nodes: &mut usize) -> Result<(), ()> {
    if depth > MAX_NBT_DEPTH {
        return Err(());
    }
    *nodes = nodes.checked_add(1).ok_or(())?;
    if *nodes > MAX_NBT_TOTAL_NODES {
        return Err(());
    }
    let take = |o: &mut usize, n: usize| -> Result<&[u8], ()> {
        let end = o.checked_add(n).ok_or(())?;
        if end > data.len() {
            return Err(());
        }
        let s = &data[*o..end];
        *o = end;
        Ok(s)
    };
    match tag {
        0 => Ok(()),
        1 => { take(off, 1)?; Ok(()) }
        2 => { take(off, 2)?; Ok(()) }
        3 | 5 => { take(off, 4)?; Ok(()) }
        4 | 6 => { take(off, 8)?; Ok(()) }
        7 => {
            let n = i32::from_be_bytes(take(off, 4)?.try_into().unwrap());
            if n < 0 || (n as usize) > MAX_NBT_ARRAY_LEN { return Err(()); }
            take(off, n as usize)?;
            Ok(())
        }
        8 => {
            let n = u16::from_be_bytes(take(off, 2)?.try_into().unwrap()) as usize;
            take(off, n)?;
            Ok(())
        }
        9 => {
            let elem_tag = take(off, 1)?[0];
            let n = i32::from_be_bytes(take(off, 4)?.try_into().unwrap());
            if n < 0 || (n as usize) > MAX_NBT_LIST_LEN || (elem_tag == 0 && n > 0) { return Err(()); }
            for _ in 0..n {
                walk_nbt_payload(data, off, elem_tag, depth + 1, nodes)?;
            }
            Ok(())
        }
        10 => {
            let mut keys = 0usize;
            loop {
                let t = take(off, 1)?[0];
                if t == 0 { break; }
                keys += 1;
                if keys > MAX_NBT_COMPOUND_KEYS { return Err(()); }
                let nlen = u16::from_be_bytes(take(off, 2)?.try_into().unwrap()) as usize;
                take(off, nlen)?;
                walk_nbt_payload(data, off, t, depth + 1, nodes)?;
            }
            Ok(())
        }
        11 => {
            let n = i32::from_be_bytes(take(off, 4)?.try_into().unwrap());
            if n < 0 || (n as usize) > MAX_NBT_ARRAY_LEN / 4 { return Err(()); }
            take(off, (n as usize).checked_mul(4).ok_or(())?)?;
            Ok(())
        }
        12 => {
            let n = i32::from_be_bytes(take(off, 4)?.try_into().unwrap());
            if n < 0 || (n as usize) > MAX_NBT_ARRAY_LEN / 8 { return Err(()); }
            take(off, (n as usize).checked_mul(8).ok_or(())?)?;
            Ok(())
        }
        _ => Err(()),
    }
}

/// Fuzz Target 1: NBT decompression (gzip / zlib / raw) + depth/bounds-checked NBT binary parser.
pub fn fuzz_nbt_bytes(data: &[u8]) {
    let payload = if data.len() >= 2 && data[0] == 0x1F && data[1] == 0x8B {
        match io_guard::read_gzip_bounded(data, MAX_FUZZ_DECOMPRESS_BYTES, "fuzz_nbt_gz") {
            Ok(v) => v,
            Err(_) => return,
        }
    } else if data.len() >= 2 && data[0] == 0x78 && matches!(data[1], 0x01 | 0x5E | 0x9C | 0xDA) {
        match io_guard::read_zlib_bounded(data, MAX_FUZZ_DECOMPRESS_BYTES, "fuzz_nbt_zlib") {
            Ok(v) => v,
            Err(_) => return,
        }
    } else {
        data.to_vec()
    };

    if payload.len() >= 3 && payload[0] == 10 {
        let nlen = u16::from_be_bytes([payload[1], payload[2]]) as usize;
        if let Some(next) = 3usize.checked_add(nlen)
            && next <= payload.len()
        {
            let mut off = next;
            let mut nodes = 0usize;
            let _ = walk_nbt_payload(&payload, &mut off, 10, 0, &mut nodes);
        }
    }
}

/// Fuzz Target 2: Schematic / image / SNBT / mcfunction sanitization pipeline.
pub fn fuzz_schem_bytes(data: &[u8]) {
    fuzz_nbt_bytes(data);
    let _ = io_guard::decode_image_bounded(data, 4096, 4096, 32 * 1024 * 1024);
    let _ = io_guard::decode_image_skin(data);
    if let Ok(s) = std::str::from_utf8(data) {
        let snbt = io_guard::escape_snbt_single_line(s);
        assert!(!snbt.contains('\n') && !snbt.contains('\r'));
        let blk = io_guard::sanitize_mc_block_spec(s);
        assert!(!blk.contains('\n') && !blk.contains('\r') && !blk.contains(' '));
        let html = io_guard::escape_html_strict(s);
        assert!(!html.contains('<') && !html.contains('>'));
        let _ = io_guard::validate_single_filename(s);
        let _ = io_guard::sanitize_safe_stem(s, "fallback");
    }
}

/// Fuzz Target 3: ZIP/JAR archive container + bounded per-entry & cumulative archive reader.
pub fn fuzz_zip_bytes(data: &[u8]) {
    let Ok(mut za) = zip::ZipArchive::new(Cursor::new(data)) else {
        return;
    };
    let mut total_used = 0u64;
    let max_entries = za.len().min(256);
    for i in 0..max_entries {
        if let Ok(mut f) = za.by_index(i) {
            let Ok(name) = f.name() else { continue };
            let _ = io_guard::validate_single_filename(&name);
            if !f.is_dir() {
                let _ = io_guard::read_zip_entry_bounded(
                    &mut f,
                    2 * 1024 * 1024,
                    &mut total_used,
                    8 * 1024 * 1024,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fuzz_harnesses_smoke_adversarial_inputs() {
        // 1. Deeply nested NBT (5000 nested compounds) must return without stack overflow
        let mut deep = vec![10u8, 0, 0];
        for _ in 0..5000 {
            deep.extend_from_slice(&[10, 0, 1, b'a']);
        }
        fuzz_nbt_bytes(&deep);

        // 2. Arbitrary text / injection / truncated PNG input into schem harness
        fuzz_schem_bytes(b"<script>alert('x')</script>\nop @a\r\nCON:ads");
        fuzz_schem_bytes(b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x01\x86\xa0\x00\x01\x86\xa0\x08\x06\x00\x00\x00");

        // 3. Garbage & empty ZIP into zip harness
        fuzz_zip_bytes(b"PK\x03\x04corrupted_zip_payload");
        fuzz_zip_bytes(b"PK\x05\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00");
    }
}
