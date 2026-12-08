//! Centralized I/O, Decompression, Image-Decoding, Path-Confinement, and Output-Escaping Guards.
//!
//! Defends Ouranix against:
//! 1. Decompression bombs (gzip / zlib / ZIP / JAR) via hard byte caps before & during inflate.
//! 2. Pixel-dimension / allocation bombs (e.g. 100k×100k PNG IHDR) via `image::Limits`.
//! 3. Windows & POSIX path traversal (`..`, absolute/UNC paths, NTFS ADS `:`, trailing `.`/space,
//!    Windows reserved device names `CON`/`PRN`/`AUX`/`NUL`/`COM1..9`/`LPT1..9`, and symlinks).
//! 4. Command / SNBT / HTML / HTTP-header injection across `.mcfunction`, HTML, and download endpoints.

use flate2::read::{GzDecoder, ZlibDecoder};
use image::{DynamicImage, ImageReader, Limits};
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

/// Shared NBT structural limits enforced identically by `import_world::NbtCur` and `fuzz/src/lib.rs`.
pub const MAX_NBT_DEPTH: u32 = 64;
pub const MAX_NBT_LIST_LEN: usize = 512_000;
pub const MAX_NBT_COMPOUND_KEYS: usize = 131_072;
pub const MAX_NBT_ARRAY_LEN: usize = 64 * 1024 * 1024;
pub const MAX_NBT_TOTAL_NODES: usize = 4_000_000;
pub const MAX_NBT_TOTAL_ALLOC_BYTES: usize = 256 * 1024 * 1024;

/// Max decompressed NBT payload for imported schematics (`.schem` / `.litematic` / `.schematic` / `.nbt`).
pub const MAX_DECOMPRESSED_NBT_BYTES: u64 = 128 * 1024 * 1024;
/// Max decompressed payload for a single Anvil chunk or `level.dat`.
pub const MAX_DECOMPRESSED_CHUNK_BYTES: u64 = 16 * 1024 * 1024;
/// Max decompressed payload for `.ouranix` saved project snapshots and internal undo chunk maps.
pub const MAX_DECOMPRESSED_WORLD_SNAP_BYTES: u64 = 512 * 1024 * 1024;
/// Max decompressed size of a single entry inside an uploaded ZIP/JAR archive.
pub const MAX_ZIP_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
/// Max cumulative decompressed bytes read across all entries of a single ZIP/JAR archive.
pub const MAX_ZIP_TOTAL_BYTES: u64 = 512 * 1024 * 1024;

pub const MAX_IMAGE_DIM_STANDARD: u32 = 16_384;
pub const MAX_IMAGE_ALLOC_STANDARD: u64 = 256 * 1024 * 1024;
pub const MAX_IMAGE_DIM_TEXTURE: u32 = 4_096;
pub const MAX_IMAGE_ALLOC_TEXTURE: u64 = 64 * 1024 * 1024;
pub const MAX_IMAGE_DIM_SKIN: u32 = 1_024;
pub const MAX_IMAGE_ALLOC_SKIN: u64 = 16 * 1024 * 1024;

/// Max size of a local Minecraft client `.jar` read into memory for texture extraction (official client jars are ~25–35 MiB).
pub const MAX_MC_JAR_BYTES: u64 = 128 * 1024 * 1024;
/// Max size of an imported Minecraft mod `.jar` / `.zip` archive.
pub const MAX_MOD_JAR_BYTES: u64 = 128 * 1024 * 1024;
/// Max size of an imported Minecraft resource pack `.zip` / `.jar` archive.
pub const MAX_RESOURCE_PACK_BYTES: u64 = 128 * 1024 * 1024;

/// Read a local file with BOTH pre-open metadata size check AND bounded streaming read.
pub fn read_file_bounded(path: &Path, max_bytes: u64, label: &str) -> Result<Vec<u8>, String> {
    let meta = fs::metadata(path).map_err(|e| format!("{} metadata failed: {}", label, e))?;
    if meta.len() > max_bytes {
        return Err(format!(
            "{} size ({} bytes) exceeds maximum allowed size ({} MiB limit)",
            label,
            meta.len(),
            max_bytes / (1024 * 1024)
        ));
    }
    let f = fs::File::open(path).map_err(|e| format!("{} open failed: {}", label, e))?;
    read_bounded(f, max_bytes, label)
}

/// Read at most `max_bytes` from `reader`; returns `Err` immediately if the stream produces more.
pub fn read_bounded<R: Read>(reader: R, max_bytes: u64, label: &str) -> Result<Vec<u8>, String> {
    let cap = max_bytes.saturating_add(1);
    let mut out = Vec::new();
    reader
        .take(cap)
        .read_to_end(&mut out)
        .map_err(|e| format!("{} read/decompress failed: {}", label, e))?;
    if (out.len() as u64) > max_bytes {
        return Err(format!(
            "{} exceeded maximum allowed size ({} MiB limit); rejected to prevent decompression bomb/OOM",
            label,
            max_bytes / (1024 * 1024)
        ));
    }
    Ok(out)
}

/// Bounded gzip decompression (protects against gzip bombs such as 1 GiB zero-byte streams).
pub fn read_gzip_bounded(raw: &[u8], max_bytes: u64, label: &str) -> Result<Vec<u8>, String> {
    read_bounded(GzDecoder::new(raw), max_bytes, label)
}

/// Bounded zlib decompression.
pub fn read_zlib_bounded(raw: &[u8], max_bytes: u64, label: &str) -> Result<Vec<u8>, String> {
    read_bounded(ZlibDecoder::new(raw), max_bytes, label)
}

/// Bounded ZIP/JAR entry reader checking BOTH declared uncompressed size (`entry.size()`)
/// and actual inflated byte stream against per-entry & cumulative archive budgets.
pub fn read_zip_entry_bounded<R: Read>(
    entry: &mut zip::read::ZipFile<'_, R>,
    max_entry_bytes: u64,
    total_used: &mut u64,
    max_total_bytes: u64,
) -> Result<Vec<u8>, String> {
    let name = entry
        .name()
        .map_err(|e| format!("Invalid ZIP entry name: {e}"))?;
    let label = format!("ZIP entry '{name}'");
    let declared = entry.size();
    if declared > max_entry_bytes {
        return Err(format!(
            "{label} declared uncompressed size ({declared} bytes) exceeds per-entry limit ({max_entry_bytes} bytes)"
        ));
    }
    let remaining = max_total_bytes.saturating_sub(*total_used);
    if declared > remaining {
        return Err(format!(
            "{label} exceeds cumulative archive decompression budget ({} MiB)",
            max_total_bytes / (1024 * 1024)
        ));
    }
    let effective_limit = max_entry_bytes.min(remaining);
    let buf = read_bounded(entry, effective_limit, &label)?;
    *total_used = total_used.saturating_add(buf.len() as u64);
    Ok(buf)
}

/// Bounded UTF-8 ZIP/JAR entry reader.
pub fn read_zip_entry_string_bounded<R: Read>(
    entry: &mut zip::read::ZipFile<'_, R>,
    max_entry_bytes: u64,
    total_used: &mut u64,
    max_total_bytes: u64,
) -> Result<String, String> {
    let bytes = read_zip_entry_bounded(entry, max_entry_bytes, total_used, max_total_bytes)?;
    String::from_utf8(bytes).map_err(|e| format!("Invalid UTF-8 in ZIP entry: {}", e))
}

/// Decode an untrusted image with explicit width/height/allocation limits enforced BEFORE pixel allocation.
pub fn decode_image_bounded(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_alloc_bytes: u64,
) -> Result<DynamicImage, String> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("Image format detection failed: {}", e))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(max_width);
    limits.max_image_height = Some(max_height);
    limits.max_alloc = Some(max_alloc_bytes);
    reader.limits(limits);
    reader
        .decode()
        .map_err(|e| format!("Image decode rejected/failed: {}", e))
}

/// Decode user-uploaded mapart / heightmap / reference images (<= 16384×16384, <= 256 MiB alloc).
pub fn decode_image_standard(bytes: &[u8]) -> Result<DynamicImage, String> {
    decode_image_bounded(
        bytes,
        MAX_IMAGE_DIM_STANDARD,
        MAX_IMAGE_DIM_STANDARD,
        MAX_IMAGE_ALLOC_STANDARD,
    )
}

/// Decode Minecraft block/mod/resource-pack texture PNGs (<= 4096×4096, <= 64 MiB alloc).
pub fn decode_image_texture(bytes: &[u8]) -> Result<DynamicImage, String> {
    decode_image_bounded(
        bytes,
        MAX_IMAGE_DIM_TEXTURE,
        MAX_IMAGE_DIM_TEXTURE,
        MAX_IMAGE_ALLOC_TEXTURE,
    )
}

/// Decode Minecraft player head / skin PNGs (<= 1024×1024, <= 16 MiB alloc).
pub fn decode_image_skin(bytes: &[u8]) -> Result<DynamicImage, String> {
    decode_image_bounded(
        bytes,
        MAX_IMAGE_DIM_SKIN,
        MAX_IMAGE_DIM_SKIN,
        MAX_IMAGE_ALLOC_SKIN,
    )
}

/// Returns true if the filename's leading stem matches a Windows reserved DOS device name
/// (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`, including with extensions like `CON.txt`).
pub fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name
        .trim()
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Sanitize a user-supplied stem into a safe cross-platform filename stem (no traversal, no ADS, no reserved names).
pub fn sanitize_safe_stem(raw: &str, default_stem: &str) -> String {
    let mut s: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    s = s
        .trim_matches(|c| c == '.' || c == ' ' || c == '_')
        .to_string();
    if s.is_empty() {
        return default_stem.to_string();
    }
    if s.chars().count() > 96 {
        s = s.chars().take(96).collect();
    }
    if is_windows_reserved_name(&s) {
        s = format!("_{}", s);
    }
    s
}

/// Strictly validate an untrusted single filename segment (for HTTP download/asset routes).
/// Rejects path separators, `..`, NTFS ADS (`:`), control chars, trailing dots/spaces, and Windows reserved names.
pub fn validate_single_filename(raw: &str) -> Result<&str, String> {
    if raw.is_empty() || raw.len() > 240 {
        return Err("Invalid filename length".to_string());
    }
    if raw == "." || raw == ".." || raw.contains("..") {
        return Err("Path traversal sequence rejected".to_string());
    }
    if raw.starts_with(' ') || raw.ends_with(' ') || raw.ends_with('.') {
        return Err("Leading/trailing space or trailing dot rejected".to_string());
    }
    for ch in raw.chars() {
        if ch.is_control()
            || matches!(
                ch,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0'
            )
        {
            return Err(format!(
                "Forbidden path character '{}' rejected",
                ch.escape_default()
            ));
        }
    }
    if is_windows_reserved_name(raw) {
        return Err("Windows reserved device filename rejected".to_string());
    }
    Ok(raw)
}

/// Strip Windows verbatim prefix (`\\?\` / `\\?\UNC\`) so `starts_with` works uniformly after `canonicalize`.
pub fn strip_win_verbatim_prefix(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(unc_rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{}", unc_rest))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

/// Resolve an untrusted single filename strictly inside `root`:
/// 1. Validates filename (no `/`, `\`, `..`, `:`, control chars, trailing dot/space, Windows device names).
/// 2. Rejects symlinks via `symlink_metadata` (and requires a regular file).
/// 3. Canonicalizes both `root` and target, strips `\\?\`, and verifies `canon_target.starts_with(&canon_root)`.
pub fn resolve_confined_existing_file(
    root: &Path,
    untrusted_filename: &str,
) -> Result<PathBuf, String> {
    let clean = validate_single_filename(untrusted_filename)?;
    let candidate = root.join(clean);
    let meta = fs::symlink_metadata(&candidate).map_err(|_| "File not found".to_string())?;
    if meta.file_type().is_symlink() {
        return Err("Symlink access rejected".to_string());
    }
    if !meta.file_type().is_file() {
        return Err("Target is not a regular file".to_string());
    }
    let canon_root = strip_win_verbatim_prefix(
        &fs::canonicalize(root).map_err(|_| "Root directory unavailable".to_string())?,
    );
    let canon_cand = strip_win_verbatim_prefix(
        &fs::canonicalize(&candidate).map_err(|_| "Target path unavailable".to_string())?,
    );
    if !canon_cand.starts_with(&canon_root) || canon_cand == canon_root {
        return Err("Path escapes confined root directory".to_string());
    }
    Ok(canon_cand)
}

/// Resolve a user-supplied filesystem path according to the server's trust mode:
/// - Rejects empty paths, NUL/control chars, and leading `'-'` option-injection prefixes in ALL modes.
/// - When `allow_remote == true` (`--allow-remote`): strictly confines the canonical target inside
///   one of `allowed_roots` (rejecting symlinks and any path outside the workspace).
/// - When `allow_remote == false` (local desktop mode): permits explicit local paths while verifying
///   existence & expected file/directory kind and canonicalizing the target path.
pub fn resolve_user_path_for_mode(
    allow_remote: bool,
    allowed_roots: &[&Path],
    raw_path: &str,
    allow_dir: bool,
    allow_file: bool,
    label: &str,
) -> Result<PathBuf, String> {
    let clean = raw_path.trim().trim_matches('"').trim_matches('\'');
    if clean.is_empty() {
        return Err(format!("Empty {} path", label));
    }
    if clean.starts_with('-') {
        return Err(format!("Leading '-' rejected in {} path", label));
    }
    if clean.chars().any(|c| c.is_control() || c == '\0') {
        return Err(format!("Control characters rejected in {} path", label));
    }

    let raw_p = Path::new(clean);
    if !allow_remote {
        let meta =
            fs::metadata(raw_p).map_err(|_| format!("{} path not found: {}", label, clean))?;
        if meta.is_dir() && !allow_dir {
            return Err(format!(
                "Expected a file for {}, got directory: {}",
                label, clean
            ));
        }
        if meta.is_file() && !allow_file {
            return Err(format!(
                "Expected a directory for {}, got file: {}",
                label, clean
            ));
        }
        if !meta.is_file() && !meta.is_dir() {
            return Err(format!(
                "Unsupported filesystem object for {}: {}",
                label, clean
            ));
        }
        return fs::canonicalize(raw_p)
            .map(|p| strip_win_verbatim_prefix(&p))
            .map_err(|_| format!("{} path unavailable: {}", label, clean));
    }

    let canon_roots: Vec<PathBuf> = allowed_roots
        .iter()
        .filter_map(|r| {
            fs::canonicalize(r)
                .ok()
                .map(|p| strip_win_verbatim_prefix(&p))
        })
        .collect();
    if canon_roots.is_empty() {
        return Err(format!(
            "Remote mode (--allow-remote) forbids {} path '{}' outside confined workspace directories",
            label, clean
        ));
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if raw_p.is_absolute() {
        candidates.push(raw_p.to_path_buf());
    } else {
        for r in allowed_roots {
            candidates.push(r.join(raw_p));
        }
    }

    for cand in candidates {
        let Ok(meta) = fs::symlink_metadata(&cand) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            return Err(format!("Symlink rejected for {} in remote mode", label));
        }
        let is_dir = meta.file_type().is_dir();
        let is_file = meta.file_type().is_file();
        if (is_dir && !allow_dir) || (is_file && !allow_file) || (!is_dir && !is_file) {
            continue;
        }
        let Ok(canon) = fs::canonicalize(&cand).map(|p| strip_win_verbatim_prefix(&p)) else {
            continue;
        };
        if canon_roots
            .iter()
            .any(|root| canon.starts_with(root) && canon != *root)
        {
            return Ok(canon);
        }
    }

    Err(format!(
        "Remote mode (--allow-remote) forbids {} path '{}' outside confined workspace directories",
        label, clean
    ))
}

/// Sanitize a single-line Minecraft resource location / entity identifier (`minecraft:lantern`, `modid:path/item`),
/// allowing at most a single namespace `:` separator.
pub fn sanitize_mc_resource_id(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut seen_colon = false;
    for c in raw.trim().to_ascii_lowercase().chars() {
        if c == ':' {
            if !seen_colon && !out.is_empty() {
                seen_colon = true;
                out.push(':');
            }
        } else if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '.' | '/')
        {
            out.push(c);
        }
    }
    let trimmed = out.trim_end_matches(':');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Sanitize a Minecraft block state spec for `.mcfunction` `setblock`/`fill` commands
/// (forbids newlines, control chars, whitespace, quotes, or command-breaking payloads).
pub fn sanitize_mc_block_spec(raw: &str) -> String {
    let clean: String = raw
        .trim()
        .chars()
        .filter(|&c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '_' | '-' | '.' | '/' | ':' | '[' | ']' | '=' | ',')
        })
        .collect();
    if clean.is_empty() {
        "minecraft:air".to_string()
    } else {
        clean
    }
}

/// Escape an untrusted string for safe embedding inside a single-line SNBT quoted string
/// inside a `.mcfunction` file: flattens newlines/control chars to spaces so no extra command
/// line can EVER be injected, and escapes `\`, `"`, and `'`.
pub fn escape_snbt_single_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    for ch in raw.chars() {
        match ch {
            '\r' | '\n' | '\t' => out.push(' '),
            c if c.is_control() => {}
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\'' => out.push_str("\\'"),
            c => out.push(c),
        }
    }
    out
}

/// Strict 5-character HTML escaper (`&`, `<`, `>`, `"`, `'`).
pub fn escape_html_strict(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Sanitize a filename for safe inclusion in an HTTP `Content-Disposition: ... filename="..."` header.
pub fn sanitize_header_filename(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|&c| !c.is_control() && !matches!(c, '"' | '\\' | ';' | '/' | '\r' | '\n'))
        .collect();
    if clean.is_empty() {
        "download.bin".to_string()
    } else {
        clean
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    fn crc32_ieee(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                if (crc & 1) != 0 {
                    crc = (crc >> 1) ^ 0xEDB8_8320;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }

    fn push_png_chunk(out: &mut Vec<u8>, ctype: &[u8; 4], payload: &[u8]) {
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(ctype);
        out.extend_from_slice(payload);
        let crc = crc32_ieee(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }

    #[test]
    fn test_adversarial_gzip_bomb_rejected_without_oom() {
        // Compress 32 MiB of zeros into a tiny ~33 KiB gzip bomb and enforce a 4 MiB cap
        let mut enc = GzEncoder::new(Vec::new(), Compression::best());
        let block = vec![0u8; 64 * 1024];
        for _ in 0..512 {
            enc.write_all(&block).unwrap();
        }
        let bomb = enc.finish().unwrap();
        assert!(
            bomb.len() < 128 * 1024,
            "Expected high-ratio gzip bomb, got {} bytes",
            bomb.len()
        );

        let res = read_gzip_bounded(&bomb, 4 * 1024 * 1024, "gzip_bomb_test");
        assert!(
            res.is_err(),
            "Gzip bomb must be rejected before full decompression!"
        );
        assert!(res.unwrap_err().contains("exceeded maximum allowed size"));
    }

    #[test]
    fn test_zip_entry_budget_uses_decoded_name() {
        let name = "caf\u{e9}.txt";
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(name, SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"abc").unwrap();
        let mut archive = zip::ZipArchive::new(writer.finish().unwrap()).unwrap();
        let mut entry = archive.by_index(0).unwrap();
        let mut used = 1;

        let err = read_zip_entry_bounded(&mut entry, 3, &mut used, 3).unwrap_err();
        assert!(err.contains(name));
        assert_eq!(used, 1);
        assert_eq!(
            read_zip_entry_bounded(&mut entry, 3, &mut used, 4).unwrap(),
            b"abc"
        );
        assert_eq!(used, 4);
    }

    #[test]
    fn test_adversarial_zip_bomb_rejected() {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut buf);
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            zw.start_file("bomb.bin", opts).unwrap();
            let block = vec![0u8; 64 * 1024];
            for _ in 0..128 {
                // 8 MiB uncompressed zeros
                zw.write_all(&block).unwrap();
            }
            zw.finish().unwrap();
        }
        let zip_bytes = buf.into_inner();
        let mut za = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let mut entry = za.by_index(0).unwrap();
        let mut used = 0u64;
        let res = read_zip_entry_bounded(&mut entry, 2 * 1024 * 1024, &mut used, 4 * 1024 * 1024);
        assert!(res.is_err(), "Oversized ZIP entry must be rejected!");
    }

    #[test]
    fn test_adversarial_png_100k_x_100k_header_bomb_rejected() {
        // Craft a syntactically valid PNG claiming 100,000 × 100,000 pixels (~40 GB RGBA)
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&100_000u32.to_be_bytes());
        ihdr.extend_from_slice(&100_000u32.to_be_bytes());
        ihdr.push(8); // bit depth
        ihdr.push(6); // RGBA
        ihdr.push(0); // compression
        ihdr.push(0); // filter
        ihdr.push(0); // interlace
        push_png_chunk(&mut png, b"IHDR", &ihdr);
        push_png_chunk(
            &mut png,
            b"IDAT",
            &[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01],
        );
        push_png_chunk(&mut png, b"IEND", &[]);

        let res = decode_image_standard(&png);
        assert!(
            res.is_err(),
            "100k×100k PNG header bomb must be rejected by image::Limits!"
        );
    }

    #[test]
    fn test_adversarial_windows_path_traversal_ads_and_reserved_names() {
        for bad in [
            "",
            ".",
            "..",
            "..\\..\\Windows\\System32\\cmd.exe",
            "../../etc/passwd",
            "/etc/passwd",
            "C:\\Windows\\win.ini",
            "\\\\server\\share\\file.zip",
            "CON",
            "con.txt",
            "NUL.zip",
            "AUX",
            "PRN.png",
            "COM1.litematic",
            "lpt9.html",
            "file.png:ads",
            "file.png:$DATA",
            "trailing_dot.",
            "trailing_space ",
            " leading_space",
            "bad\0null.zip",
            "bad\ninject.zip",
        ] {
            assert!(
                validate_single_filename(bad).is_err(),
                "Expected '{}' to be rejected by validate_single_filename",
                bad
            );
        }

        assert!(validate_single_filename("My_Castle_v1.2.5.zip").is_ok());
        assert_eq!(sanitize_safe_stem("CON", "fallback"), "_CON");
        assert_eq!(sanitize_safe_stem("..\\..\\NUL:ads", "fallback"), "NUL_ads");
        assert!(!is_windows_reserved_name("console.zip"));
        assert!(is_windows_reserved_name("CON.zip"));

        // Confined file lookup accepts real file inside root and rejects traversal / missing
        let tmp = std::env::temp_dir().join(format!(
            "ouranix_ioguard_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&tmp);
        fs::write(tmp.join("ok_build.zip"), b"PK\x05\x06").unwrap();
        assert!(resolve_confined_existing_file(&tmp, "ok_build.zip").is_ok());
        assert!(resolve_confined_existing_file(&tmp, "..\\ok_build.zip").is_err());
        assert!(resolve_confined_existing_file(&tmp, "ok_build.zip:ads").is_err());
        assert!(resolve_confined_existing_file(&tmp, "CON").is_err());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_mcfunction_snbt_and_html_injection_neutralized() {
        let evil_text = "Sign Line\nop @a\r\nkill @e\"\\'";
        let safe_snbt = escape_snbt_single_line(evil_text);
        assert!(!safe_snbt.contains('\n') && !safe_snbt.contains('\r'));
        assert!(safe_snbt.contains("\\\""));
        assert!(safe_snbt.contains("\\\\"));

        let evil_block = "minecraft:stone\nop @a";
        let safe_blk = sanitize_mc_block_spec(evil_block);
        assert!(!safe_blk.contains('\n') && !safe_blk.contains(' '));

        let evil_html = "<img src=x onerror='alert(\"1\")'>&";
        let safe_html = escape_html_strict(evil_html);
        assert!(
            !safe_html.contains('<')
                && !safe_html.contains('>')
                && !safe_html.contains('\'')
                && !safe_html.contains('"')
        );

        // Resource ID single-colon edge cases
        assert_eq!(sanitize_mc_resource_id("a:b:c", "minecraft:stone"), "a:bc");
        assert_eq!(sanitize_mc_resource_id(":foo", "minecraft:stone"), "foo");
        assert_eq!(sanitize_mc_resource_id("foo:", "minecraft:stone"), "foo");
        assert_eq!(
            sanitize_mc_resource_id("", "minecraft:stone"),
            "minecraft:stone"
        );
    }

    #[test]
    fn test_resolve_user_path_for_mode_confines_remote_and_rejects_flag_injection() {
        let tmp = std::env::temp_dir().join(format!(
            "ouranix_mode_path_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = tmp.join("workspace");
        let outside = tmp.join("outside.bin");
        let _ = fs::create_dir_all(root.join("sub"));
        fs::write(root.join("inside.bin"), b"ok").unwrap();
        fs::write(root.join("sub").join("nested.bin"), b"ok").unwrap();
        fs::write(&outside, b"secret").unwrap();

        // Leading '-' rejected in BOTH local and remote modes (prevents ffmpeg flag injection)
        assert!(resolve_user_path_for_mode(false, &[&root], "-f", false, true, "bgm").is_err());
        assert!(
            resolve_user_path_for_mode(true, &[&root], "-i inside.bin", false, true, "bgm")
                .is_err()
        );

        // Local desktop mode accepts explicit existing paths outside root
        let out_str = outside.to_string_lossy().to_string();
        assert!(
            resolve_user_path_for_mode(false, &[&root], &out_str, false, true, "import").is_ok()
        );

        // Remote mode rejects out-of-workspace absolute & traversal paths, accepts inside-root paths
        let rem_abs = resolve_user_path_for_mode(true, &[&root], &out_str, false, true, "import");
        assert!(rem_abs.is_err());
        assert!(rem_abs.unwrap_err().contains("Remote mode"));
        assert!(
            resolve_user_path_for_mode(true, &[&root], "../outside.bin", false, true, "import")
                .is_err()
        );
        assert!(
            resolve_user_path_for_mode(true, &[&root], "sub/nested.bin", false, true, "import")
                .is_ok()
        );
        assert!(resolve_user_path_for_mode(true, &[&root], "sub", true, false, "dir").is_ok());
        assert!(
            resolve_user_path_for_mode(true, &[&root], "inside.bin", true, false, "dir").is_err()
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
