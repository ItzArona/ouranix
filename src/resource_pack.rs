use base64::Engine;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{ColorType, ImageEncoder, Rgba, RgbaImage};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Cursor, Write};
use std::time::{SystemTime, UNIX_EPOCH};
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourcePackInfo {
    pub filename: String,
    pub name: String,
    pub description: String,
    pub pack_format: i64,
    pub tile_px: u32,
    pub replaced_tiles: usize,
    pub total_vanilla_tiles: usize,
    pub matched_blocks: usize,
    pub has_grass_colormap: bool,
    pub has_foliage_colormap: bool,
    pub icon_data_url: String,
    pub loaded_at: u64,
}

#[derive(Debug, Clone)]
pub struct ResourcePackOverlay {
    pub info: ResourcePackInfo,
    pub tile_px: u32,
    /// Map from vanilla atlas tile index -> tight RGBA8 pixels (`tile_px * tile_px * 4`).
    pub tile_overrides: HashMap<u16, Vec<u8>>,
    /// Map from vanilla atlas tile index -> decoded `.png.mcmeta` animated sprite strip!
    pub animated_overrides: HashMap<u16, crate::anim_tex::RawAnimStrip>,
    /// Updated average RGB for overridden vanilla blocks (syncs OLOD/minimap/GI colors!).
    pub rgb_overrides: HashMap<String, [u8; 3]>,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn sanitize_rp_filename(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("resourcepack.zip")
        .trim();
    let mut clean: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    while clean.contains("..") {
        clean = clean.replace("..", "_");
    }
    clean = clean.trim_matches(|c| c == ' ' || c == '.').to_string();
    if clean.is_empty() || clean == ".zip" || clean == ".jar" {
        clean = "resourcepack.zip".to_string();
    }
    if crate::io_guard::is_windows_reserved_name(&clean) {
        clean = format!("_{}", clean);
    }
    let low = clean.to_lowercase();
    if !low.ends_with(".zip") && !low.ends_with(".jar") {
        clean.push_str(".zip");
    }
    clean
}

fn strip_mc_formatting(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '§' {
            let _ = chars.next();
        } else {
            out.push(c);
        }
    }
    out.trim().to_string()
}

fn extract_mcmeta_description(v: &Value) -> String {
    match v {
        Value::String(s) => strip_mc_formatting(s),
        Value::Object(m) => {
            let mut s = m
                .get("text")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if let Some(arr) = m.get("extra").and_then(|x| x.as_array()) {
                for it in arr {
                    s.push_str(&extract_mcmeta_description(it));
                }
            }
            strip_mc_formatting(&s)
        }
        Value::Array(arr) => arr
            .iter()
            .map(extract_mcmeta_description)
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// Crop top square frame of animated MC strip textures (e.g. water_still 16x512 -> 16x16)
/// and resample cleanly to `target_px x target_px`.
pub fn resample_tile_rgba(img: &RgbaImage, target_px: u32) -> Vec<u8> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return vec![0u8; (target_px * target_px * 4) as usize];
    }
    // Animated sprite strip in Minecraft: height is an integer multiple of width (e.g. 16x512, 32x64)
    let square: RgbaImage = if h > w && h % w == 0 {
        image::imageops::crop_imm(img, 0, 0, w, w).to_image()
    } else if w != h {
        let s = w.min(h);
        image::imageops::crop_imm(img, 0, 0, s, s).to_image()
    } else {
        img.clone()
    };
    let (sw, sh) = square.dimensions();
    if sw == target_px && sh == target_px {
        return square.into_raw();
    }
    let filter = if sw < target_px {
        FilterType::Nearest
    } else {
        FilterType::Triangle
    };
    image::imageops::resize(&square, target_px, target_px, filter).into_raw()
}

/// Nearest-neighbor upscale or downscale an arbitrary square RGBA tile buffer (`src_px -> dst_px`).
pub fn scale_rgba_tile(src: &[u8], src_px: u32, dst_px: u32) -> Vec<u8> {
    if src_px == dst_px && src.len() == (dst_px * dst_px * 4) as usize {
        return src.to_vec();
    }
    let mut dst = vec![0u8; (dst_px * dst_px * 4) as usize];
    if src_px == 0 || dst_px == 0 || src.len() < (src_px * src_px * 4) as usize {
        return dst;
    }
    for dy in 0..dst_px {
        let sy = ((dy * src_px) / dst_px).min(src_px - 1);
        for dx in 0..dst_px {
            let sx = ((dx * src_px) / dst_px).min(src_px - 1);
            let si = ((sy * src_px + sx) * 4) as usize;
            let di = ((dy * dst_px + dx) * 4) as usize;
            dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
        }
    }
    dst
}

fn avg_opaque_rgb(rgba: &[u8]) -> [u8; 3] {
    let mut r = 0u64;
    let mut g = 0u64;
    let mut b = 0u64;
    let mut n = 0u64;
    for px in rgba.as_chunks::<4>().0 {
        if px[3] >= 32 {
            r += px[0] as u64;
            g += px[1] as u64;
            b += px[2] as u64;
            n += 1;
        }
    }
    match (r.checked_div(n), g.checked_div(n), b.checked_div(n)) {
        (Some(rv), Some(gv), Some(bv)) => [rv as u8, gv as u8, bv as u8],
        _ => [140, 140, 140],
    }
}

fn is_nearly_grayscale(rgba: &[u8]) -> bool {
    let mut max_diff = 0i32;
    let mut n = 0usize;
    for px in rgba.as_chunks::<4>().0 {
        if px[3] >= 48 {
            let mx = px[0].max(px[1]).max(px[2]) as i32;
            let mn = px[0].min(px[1]).min(px[2]) as i32;
            max_diff = max_diff.max(mx - mn);
            n += 1;
        }
    }
    n > 0 && max_diff <= 26
}

fn apply_tint_rgba(rgba: &mut [u8], tint: [u8; 3]) {
    let tr = tint[0] as f32 / 255.0;
    let tg = tint[1] as f32 / 255.0;
    let tb = tint[2] as f32 / 255.0;
    for px in rgba.as_chunks_mut::<4>().0 {
        px[0] = ((px[0] as f32) * tr).clamp(0.0, 255.0) as u8;
        px[1] = ((px[1] as f32) * tg).clamp(0.0, 255.0) as u8;
        px[2] = ((px[2] as f32) * tb).clamp(0.0, 255.0) as u8;
    }
}

fn composite_overlay_rgba(base: &mut [u8], overlay: &[u8], overlay_tint: Option<[u8; 3]>) {
    let (tr, tg, tb) = overlay_tint
        .map(|t| {
            (
                t[0] as f32 / 255.0,
                t[1] as f32 / 255.0,
                t[2] as f32 / 255.0,
            )
        })
        .unwrap_or((1.0, 1.0, 1.0));
    for (bpx, opx) in base
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(overlay.as_chunks::<4>().0)
    {
        let a = opx[3] as f32 / 255.0;
        if a > 0.01 {
            let inv = 1.0 - a;
            bpx[0] = ((bpx[0] as f32) * inv + (opx[0] as f32 * tr) * a).clamp(0.0, 255.0) as u8;
            bpx[1] = ((bpx[1] as f32) * inv + (opx[1] as f32 * tg) * a).clamp(0.0, 255.0) as u8;
            bpx[2] = ((bpx[2] as f32) * inv + (opx[2] as f32 * tb) * a).clamp(0.0, 255.0) as u8;
            bpx[3] = bpx[3].max(opx[3]);
        }
    }
}

fn sample_colormap_temperate(png_bytes: &[u8]) -> Option<[u8; 3]> {
    let img = crate::io_guard::decode_image_texture(png_bytes)
        .ok()?
        .to_rgba8();
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    // Temperate plains / lush forest sample coordinate inside MC 256x256 triangular colormap
    let sx = ((w as f32) * 0.34).round().clamp(0.0, (w - 1) as f32) as u32;
    let sy = ((h as f32) * 0.62).round().clamp(0.0, (h - 1) as f32) as u32;
    let px = img.get_pixel(sx, sy);
    Some([px[0], px[1], px[2]])
}

/// Map legacy 1.12 resource pack texture stems to modern 1.13+ / 1.21.11 canonical stems.
fn canonicalize_legacy_tex_name(stem: &str) -> Option<&'static str> {
    match stem {
        "stonebrick" => Some("stone_bricks"),
        "stonebrick_mossy" => Some("mossy_stone_bricks"),
        "stonebrick_cracked" => Some("cracked_stone_bricks"),
        "stonebrick_carved" => Some("chiseled_stone_bricks"),
        "cobblestone_mossy" => Some("mossy_cobblestone"),
        "brick" => Some("bricks"),
        "planks_oak" => Some("oak_planks"),
        "planks_spruce" => Some("spruce_planks"),
        "planks_birch" => Some("birch_planks"),
        "planks_jungle" => Some("jungle_planks"),
        "planks_acacia" => Some("acacia_planks"),
        "planks_big_oak" => Some("dark_oak_planks"),
        "log_oak" => Some("oak_log"),
        "log_oak_top" => Some("oak_log_top"),
        "log_spruce" => Some("spruce_log"),
        "log_spruce_top" => Some("spruce_log_top"),
        "log_birch" => Some("birch_log"),
        "log_birch_top" => Some("birch_log_top"),
        "log_jungle" => Some("jungle_log"),
        "log_jungle_top" => Some("jungle_log_top"),
        "log_acacia" => Some("acacia_log"),
        "log_acacia_top" => Some("acacia_log_top"),
        "log_big_oak" => Some("dark_oak_log"),
        "log_big_oak_top" => Some("dark_oak_log_top"),
        "leaves_oak" => Some("oak_leaves"),
        "leaves_spruce" => Some("spruce_leaves"),
        "leaves_birch" => Some("birch_leaves"),
        "leaves_jungle" => Some("jungle_leaves"),
        "leaves_acacia" => Some("acacia_leaves"),
        "leaves_big_oak" => Some("dark_oak_leaves"),
        "grass_top" => Some("grass_block_top"),
        "grass_side" => Some("grass_block_side"),
        "grass_side_overlay" => Some("grass_block_side_overlay"),
        "stone_andesite" => Some("andesite"),
        "stone_andesite_smooth" => Some("polished_andesite"),
        "stone_diorite" => Some("diorite"),
        "stone_diorite_smooth" => Some("polished_diorite"),
        "stone_granite" => Some("granite"),
        "stone_granite_smooth" => Some("polished_granite"),
        "sandstone_normal" => Some("sandstone"),
        "sandstone_top" => Some("sandstone_top"),
        "sandstone_bottom" => Some("sandstone_bottom"),
        "sandstone_smooth" => Some("cut_sandstone"),
        "sandstone_carved" => Some("chiseled_sandstone"),
        "quartz_block_chiseled" => Some("chiseled_quartz_block"),
        "quartz_block_lines" => Some("quartz_pillar"),
        "quartz_block_lines_top" => Some("quartz_pillar_top"),
        "hardened_clay" => Some("terracotta"),
        "nether_brick" => Some("nether_bricks"),
        "red_nether_brick" => Some("red_nether_bricks"),
        "prismarine_rough" => Some("prismarine"),
        "prismarine_dark" => Some("dark_prismarine"),
        "end_bricks" => Some("end_stone_bricks"),
        "wool_colored_white" => Some("white_wool"),
        "wool_colored_red" => Some("red_wool"),
        "wool_colored_blue" => Some("blue_wool"),
        "wool_colored_green" => Some("green_wool"),
        "wool_colored_yellow" => Some("yellow_wool"),
        "wool_colored_black" => Some("black_wool"),
        _ => None,
    }
}

/// Candidate texture stems for `(top, side, bottom)` faces of any vanilla Minecraft block.
fn face_texture_candidates(block: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut top: Vec<String> = Vec::new();
    let mut side: Vec<String> = Vec::new();
    let mut bot: Vec<String> = Vec::new();

    match block {
        "grass_block" => {
            top.push("grass_block_top".into());
            side.push("grass_block_side".into());
            bot.push("dirt".into());
        }
        "podzol" => {
            top.push("podzol_top".into());
            side.push("podzol_side".into());
            bot.push("dirt".into());
        }
        "mycelium" => {
            top.push("mycelium_top".into());
            side.push("mycelium_side".into());
            bot.push("dirt".into());
        }
        "dirt_path" => {
            top.push("dirt_path_top".into());
            side.push("dirt_path_side".into());
            bot.push("dirt".into());
        }
        "snow_block" | "snow" => {
            top.push("snow".into());
            side.push("snow".into());
            bot.push("snow".into());
        }
        "water" => {
            top.push("water_still".into());
            side.push("water_still".into());
            bot.push("water_still".into());
        }
        "lava" => {
            top.push("lava_still".into());
            side.push("lava_still".into());
            bot.push("lava_still".into());
        }
        "magma_block" => {
            top.push("magma".into());
            side.push("magma".into());
            bot.push("magma".into());
        }
        "bookshelf" => {
            top.push("oak_planks".into());
            side.push("bookshelf".into());
            bot.push("oak_planks".into());
        }
        "smooth_sandstone" => {
            top.push("sandstone_top".into());
            side.push("sandstone_top".into());
            bot.push("sandstone_top".into());
        }
        "smooth_red_sandstone" => {
            top.push("red_sandstone_top".into());
            side.push("red_sandstone_top".into());
            bot.push("red_sandstone_top".into());
        }
        "smooth_quartz" => {
            top.push("quartz_block_bottom".into());
            side.push("quartz_block_bottom".into());
            bot.push("quartz_block_bottom".into());
        }
        "smooth_stone_slab" => {
            top.push("smooth_stone".into());
            side.push("smooth_stone_slab_side".into());
            side.push("smooth_stone".into());
            bot.push("smooth_stone".into());
        }
        "crafting_table" => {
            top.push("crafting_table_top".into());
            side.push("crafting_table_front".into());
            side.push("crafting_table_side".into());
            bot.push("oak_planks".into());
        }
        "furnace" | "smoker" | "blast_furnace" => {
            top.push(format!("{}_top", block));
            side.push(format!("{}_front", block));
            side.push(format!("{}_side", block));
            bot.push(format!("{}_top", block));
        }
        "barrel" => {
            top.push("barrel_top".into());
            side.push("barrel_side".into());
            bot.push("barrel_bottom".into());
        }
        "beehive" => {
            top.push("beehive_end".into());
            side.push("beehive_front".into());
            side.push("beehive_side".into());
            bot.push("beehive_end".into());
        }
        "dried_kelp_block" => {
            top.push("dried_kelp_top".into());
            side.push("dried_kelp_side".into());
            bot.push("dried_kelp_bottom".into());
        }
        "melon" => {
            top.push("melon_top".into());
            side.push("melon_side".into());
            bot.push("melon_top".into());
        }
        "pumpkin" => {
            top.push("pumpkin_top".into());
            side.push("pumpkin_side".into());
            bot.push("pumpkin_top".into());
        }
        "carved_pumpkin" => {
            top.push("pumpkin_top".into());
            side.push("carved_pumpkin".into());
            bot.push("pumpkin_top".into());
        }
        "jack_o_lantern" => {
            top.push("pumpkin_top".into());
            side.push("jack_o_lantern".into());
            bot.push("pumpkin_top".into());
        }
        "bamboo_block" | "stripped_bamboo_block" => {
            top.push(format!("{}_top", block));
            side.push(block.into());
            bot.push(format!("{}_top", block));
        }
        "quartz_block" => {
            top.push("quartz_block_top".into());
            side.push("quartz_block_side".into());
            bot.push("quartz_block_bottom".into());
        }
        "crimson_hyphae" | "stripped_crimson_hyphae" => {
            let stem = block.replace("_hyphae", "_stem");
            top.push(stem.clone());
            side.push(stem.clone());
            bot.push(stem);
        }
        "warped_hyphae" | "stripped_warped_hyphae" => {
            let stem = block.replace("_hyphae", "_stem");
            top.push(stem.clone());
            side.push(stem.clone());
            bot.push(stem);
        }
        _ if block.ends_with("_wood") => {
            let log = block.replace("_wood", "_log");
            top.push(log.clone());
            side.push(log.clone());
            bot.push(log);
        }
        _ => {
            top.push(format!("{}_top", block));
            top.push(format!("{}_end", block));
            top.push(block.into());

            side.push(format!("{}_side", block));
            side.push(format!("{}_front", block));
            side.push(block.into());

            bot.push(format!("{}_bottom", block));
            bot.push(format!("{}_top", block));
            bot.push(format!("{}_end", block));
            bot.push(block.into());
        }
    }
    (top, side, bot)
}

fn should_tint_leaves(block: &str) -> bool {
    matches!(
        block,
        "oak_leaves"
            | "spruce_leaves"
            | "birch_leaves"
            | "dark_oak_leaves"
            | "jungle_leaves"
            | "acacia_leaves"
            | "mangrove_leaves"
    )
}

fn should_tint_grass_plant(block: &str) -> bool {
    matches!(
        block,
        "short_grass"
            | "tall_grass"
            | "fern"
            | "large_fern"
            | "bush"
            | "vine"
            | "lily_pad"
            | "sugar_cane"
            | "potted_fern"
    )
}

/// Parse ANY standard Minecraft Java Resource Pack `.zip` (Faithful 32x/64x, Mizuno's 16 Craft,
/// Conquest, Patrix, Vanilla Tweaks, 国风古建材质包, etc.) into an HD hot-swap tile overlay!
pub fn parse_resource_pack_zip(
    bytes: &[u8],
    raw_filename: &str,
    vanilla_block_tiles: &HashMap<String, (u16, u16, u16, [u8; 3])>,
    total_vanilla_tiles: usize,
    max_tile_px: u32,
) -> Result<ResourcePackOverlay, String> {
    let mut zf = ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| format!("无效的资源包 .zip 文件 ({}): {}", raw_filename, e))?;

    // Detect optional single top-level wrapper folder (e.g. "Faithful_32x/pack.mcmeta")
    let mut names: Vec<String> = Vec::with_capacity(zf.len());
    for i in 0..zf.len() {
        if let Ok(f) = zf.by_index(i)
            && let Ok(name) = f.name()
        {
            names.push(name.replace('\\', "/"));
        }
    }
    let prefix = {
        let mut roots: Vec<&str> = names
            .iter()
            .filter_map(|n| n.split('/').next())
            .filter(|s| !s.is_empty() && *s != "__MACOSX")
            .collect();
        roots.sort();
        roots.dedup();
        if roots.len() == 1
            && !names
                .iter()
                .any(|n| n == "pack.mcmeta" || n.starts_with("assets/"))
        {
            format!("{}/", roots[0])
        } else {
            String::new()
        }
    };

    let mut mcmeta_bytes: Option<Vec<u8>> = None;
    let mut icon_bytes: Option<Vec<u8>> = None;
    let mut grass_cmap_bytes: Option<Vec<u8>> = None;
    let mut foliage_cmap_bytes: Option<Vec<u8>> = None;
    let mut raw_block_pngs: Vec<(String, Vec<u8>)> = Vec::new();
    let mut raw_block_mcmetas: HashMap<String, Vec<u8>> = HashMap::new();

    let mut zip_total_bytes: u64 = 0;
    for i in 0..zf.len() {
        let Ok(mut f) = zf.by_index(i) else { continue };
        if f.is_dir() {
            continue;
        }
        let Ok(name) = f.name() else { continue };
        let full = name.replace('\\', "/");
        if full.starts_with("__MACOSX/") {
            continue;
        }
        let rel = full.strip_prefix(&prefix).unwrap_or(&full);
        let low = rel.to_lowercase();

        if low == "pack.mcmeta" {
            if let Ok(b) = crate::io_guard::read_zip_entry_bounded(
                &mut f,
                2 * 1024 * 1024,
                &mut zip_total_bytes,
                crate::io_guard::MAX_ZIP_TOTAL_BYTES,
            ) {
                mcmeta_bytes = Some(b);
            }
        } else if low == "pack.png" {
            if let Ok(b) = crate::io_guard::read_zip_entry_bounded(
                &mut f,
                16 * 1024 * 1024,
                &mut zip_total_bytes,
                crate::io_guard::MAX_ZIP_TOTAL_BYTES,
            ) {
                icon_bytes = Some(b);
            }
        } else if low == "assets/minecraft/textures/colormap/grass.png" {
            if let Ok(b) = crate::io_guard::read_zip_entry_bounded(
                &mut f,
                8 * 1024 * 1024,
                &mut zip_total_bytes,
                crate::io_guard::MAX_ZIP_TOTAL_BYTES,
            ) {
                grass_cmap_bytes = Some(b);
            }
        } else if low == "assets/minecraft/textures/colormap/foliage.png" {
            if let Ok(b) = crate::io_guard::read_zip_entry_bounded(
                &mut f,
                8 * 1024 * 1024,
                &mut zip_total_bytes,
                crate::io_guard::MAX_ZIP_TOTAL_BYTES,
            ) {
                foliage_cmap_bytes = Some(b);
            }
        } else if (low.starts_with("assets/minecraft/textures/block/")
            || low.starts_with("assets/minecraft/textures/blocks/"))
            && low.ends_with(".png.mcmeta")
        {
            let rest = low
                .strip_prefix("assets/minecraft/textures/block/")
                .or_else(|| low.strip_prefix("assets/minecraft/textures/blocks/"))
                .unwrap_or("");
            let stem = rest.strip_suffix(".png.mcmeta").unwrap_or(rest);
            if !stem.is_empty()
                && !stem.contains('/')
                && let Ok(b) = crate::io_guard::read_zip_entry_bounded(
                    &mut f,
                    1024 * 1024,
                    &mut zip_total_bytes,
                    crate::io_guard::MAX_ZIP_TOTAL_BYTES,
                )
                && !b.is_empty()
            {
                raw_block_mcmetas.insert(stem.to_string(), b);
            }
        } else if (low.starts_with("assets/minecraft/textures/block/")
            || low.starts_with("assets/minecraft/textures/blocks/"))
            && low.ends_with(".png")
        {
            let rest = low
                .strip_prefix("assets/minecraft/textures/block/")
                .or_else(|| low.strip_prefix("assets/minecraft/textures/blocks/"))
                .unwrap_or("");
            // Skip normal/specular PBR helper maps (_n.png, _s.png) used by LabPBR shaders!
            let stem = rest.strip_suffix(".png").unwrap_or(rest);
            if stem.is_empty()
                || stem.contains('/')
                || stem.ends_with("_n")
                || stem.ends_with("_s")
                || stem.ends_with("_e")
            {
                continue;
            }
            if let Ok(b) = crate::io_guard::read_zip_entry_bounded(
                &mut f,
                16 * 1024 * 1024,
                &mut zip_total_bytes,
                crate::io_guard::MAX_ZIP_TOTAL_BYTES,
            ) && b.len() >= 16
            {
                raw_block_pngs.push((stem.to_string(), b));
            }
        }
    }

    if raw_block_pngs.is_empty() {
        return Err(
            "该 .zip 中未找到 assets/minecraft/textures/block/*.png 方块贴图（请确认是标准 Minecraft 资源包）"
                .to_string(),
        );
    }

    // Parse pack.mcmeta metadata
    let mut description = String::new();
    let mut pack_format = 0i64;
    if let Some(mb) = mcmeta_bytes
        && let Ok(txt) = String::from_utf8(mb)
        && let Ok(v) = serde_json::from_str::<Value>(txt.trim_start_matches('\u{feff}'))
        && let Some(p) = v.get("pack")
    {
        if let Some(d) = p.get("description") {
            description = extract_mcmeta_description(d);
        }
        pack_format = p
            .get("pack_format")
            .and_then(|x| x.as_i64())
            .or_else(|| p.get("min_format").and_then(|x| x.as_i64()))
            .unwrap_or(0);
    }

    // Encode crisp 48x48 pack icon thumbnail for Ouranix Studio UI
    let icon_data_url = icon_bytes
        .and_then(|ib| crate::io_guard::decode_image_texture(&ib).ok())
        .map(|im| {
            let thumb = image::imageops::resize(&im.to_rgba8(), 48, 48, FilterType::Triangle);
            let mut png = Vec::new();
            let enc = PngEncoder::new(&mut png);
            let _ = enc.write_image(thumb.as_raw(), 48, 48, ColorType::Rgba8.into());
            format!(
                "data:image/png;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(&png)
            )
        })
        .unwrap_or_default();

    let grass_tint = grass_cmap_bytes
        .as_deref()
        .and_then(sample_colormap_temperate)
        .unwrap_or([124, 189, 107]);
    let foliage_tint = foliage_cmap_bytes
        .as_deref()
        .and_then(sample_colormap_temperate)
        .unwrap_or([106, 174, 85]);
    let has_grass_colormap = grass_cmap_bytes.is_some();
    let has_foliage_colormap = foliage_cmap_bytes.is_some();

    // Decode all candidate block PNGs in parallel using Rayon!
    let decoded: Vec<(String, RgbaImage)> = raw_block_pngs
        .par_iter()
        .filter_map(|(stem, data)| {
            let img = crate::io_guard::decode_image_texture(data).ok()?.to_rgba8();
            let (w, h) = img.dimensions();
            if w == 0 || h == 0 {
                return None;
            }
            Some((stem.clone(), img))
        })
        .collect();

    if decoded.is_empty() {
        return Err("资源包中的贴图 PNG 解码失败".to_string());
    }

    // Detect dominant native tile resolution (16 / 32 / 64) cleanly capped by max_tile_px
    let mut hist_16 = 0usize;
    let mut hist_32 = 0usize;
    let mut hist_64 = 0usize;
    for (_, im) in &decoded {
        let w = im.width();
        if w >= 48 {
            hist_64 += 1;
        } else if w >= 24 {
            hist_32 += 1;
        } else {
            hist_16 += 1;
        }
    }
    let detected_px: u32 = if hist_64 > hist_32 && hist_64 > hist_16 {
        64
    } else if hist_32 >= hist_16 && hist_32 > 0 {
        32
    } else {
        16
    };
    let target_px = detected_px.min(max_tile_px.max(16));

    // Build stem -> RgbaImage lookup (including legacy 1.12 aliases!)
    let mut tex_map: HashMap<String, RgbaImage> = HashMap::with_capacity(decoded.len() * 2);
    for (stem, img) in decoded {
        if let Some(modern) = canonicalize_legacy_tex_name(&stem) {
            tex_map
                .entry(modern.to_string())
                .or_insert_with(|| img.clone());
        }
        tex_map.insert(stem, img);
    }

    // Parse `.png.mcmeta` / vertical animated sprite strips for any animated textures in this resource pack!
    let mut anim_by_stem: HashMap<String, crate::anim_tex::RawAnimStrip> = HashMap::new();
    for (stem, raw_png) in &raw_block_pngs {
        let mc_opt = raw_block_mcmetas.get(stem).map(|v| v.as_slice());
        if let Some(strip) = crate::anim_tex::parse_mcmeta_strip(
            raw_png,
            mc_opt,
            target_px,
            &format!("minecraft:{}", stem),
        ) {
            if let Some(modern) = canonicalize_legacy_tex_name(stem) {
                anim_by_stem
                    .entry(modern.to_string())
                    .or_insert_with(|| strip.clone());
            }
            anim_by_stem.insert(stem.clone(), strip);
        }
    }

    let grass_side_overlay = tex_map
        .get("grass_block_side_overlay")
        .map(|im| resample_tile_rgba(im, target_px));

    let mut tile_overrides: HashMap<u16, Vec<u8>> = HashMap::new();
    let mut animated_overrides: HashMap<u16, crate::anim_tex::RawAnimStrip> = HashMap::new();
    let mut rgb_overrides: HashMap<String, [u8; 3]> = HashMap::new();
    let mut matched_blocks = 0usize;

    // Prioritize primary base blocks (tier 0) before same-material derived shapes (tier 1) and
    // distinct-texture thin blocks that share a fallback tile with base blocks (tier 2, e.g.
    // `*_door` sharing `*_planks` or `*_stained_glass_pane` sharing `*_stained_glass`).
    let block_tile_priority = |b: &str| -> u8 {
        if b.ends_with("_door") || b.ends_with("_pane") {
            2
        } else if b.ends_with("_slab")
            || b.ends_with("_stairs")
            || b.ends_with("_wall")
            || b.ends_with("_fence")
            || b.ends_with("_fence_gate")
            || b.ends_with("_button")
            || b.ends_with("_pressure_plate")
            || b.ends_with("_carpet")
            || b.ends_with("_sign")
            || b.ends_with("_banner")
            || b.ends_with("_bed")
        {
            1
        } else {
            0
        }
    };
    let mut primary_owned_tiles: HashSet<u16> = HashSet::new();
    for (k, &(top_t, side_t, bot_t, _)) in vanilla_block_tiles {
        if block_tile_priority(k) == 0 {
            primary_owned_tiles.insert(top_t);
            primary_owned_tiles.insert(side_t);
            primary_owned_tiles.insert(bot_t);
        }
    }

    let mut block_keys: Vec<_> = vanilla_block_tiles.iter().collect();
    block_keys.sort_by_key(|(k, _)| (block_tile_priority(k), k.len(), k.as_str()));

    for (block, &(top_t, side_t, bot_t, _orig_rgb)) in block_keys {
        let is_secondary_thin = block_tile_priority(block) == 2;
        let allow_top = !(is_secondary_thin && primary_owned_tiles.contains(&top_t));
        let allow_side = !(is_secondary_thin && primary_owned_tiles.contains(&side_t));
        let allow_bot = !(is_secondary_thin && primary_owned_tiles.contains(&bot_t));
        if !allow_top && !allow_side && !allow_bot {
            continue;
        }
        let (top_c, side_c, bot_c) = face_texture_candidates(block);
        let find_tex =
            |cands: &[String]| -> Option<(Vec<u8>, Option<crate::anim_tex::RawAnimStrip>)> {
                for c in cands {
                    if let Some(im) = tex_map.get(c) {
                        return Some((
                            resample_tile_rgba(im, target_px),
                            anim_by_stem.get(c).cloned(),
                        ));
                    }
                }
                None
            };
        let tint_strip = |strip_opt: Option<crate::anim_tex::RawAnimStrip>,
                          tint: Option<[u8; 3]>|
         -> Option<crate::anim_tex::RawAnimStrip> {
            let mut st = strip_opt?;
            if let Some(tc) = tint {
                for fr in &mut st.frames_rgba {
                    if is_nearly_grayscale(fr) {
                        apply_tint_rgba(fr, tc);
                    }
                }
            }
            Some(st)
        };

        let mut any_hit = false;
        let mut side_rgb: Option<[u8; 3]> = None;

        if allow_top && let Some((mut rgba, anim_opt)) = find_tex(&top_c) {
            let mut applied_tint = None;
            if (block == "grass_block" || should_tint_grass_plant(block))
                && is_nearly_grayscale(&rgba)
            {
                apply_tint_rgba(&mut rgba, grass_tint);
                applied_tint = Some(grass_tint);
            } else if should_tint_leaves(block) && is_nearly_grayscale(&rgba) {
                apply_tint_rgba(&mut rgba, foliage_tint);
                applied_tint = Some(foliage_tint);
            } else if block == "water" && is_nearly_grayscale(&rgba) {
                apply_tint_rgba(&mut rgba, [63, 118, 228]);
                applied_tint = Some([63, 118, 228]);
            }
            side_rgb = Some(avg_opaque_rgb(&rgba));
            tile_overrides.entry(top_t).or_insert(rgba);
            if let Some(st) = tint_strip(anim_opt, applied_tint) {
                animated_overrides.entry(top_t).or_insert(st);
            }
            any_hit = true;
        }
        if allow_side && let Some((mut rgba, anim_opt)) = find_tex(&side_c) {
            let mut applied_tint = None;
            if block == "grass_block" {
                if let Some(ref ov) = grass_side_overlay {
                    composite_overlay_rgba(&mut rgba, ov, Some(grass_tint));
                }
            } else if should_tint_grass_plant(block) && is_nearly_grayscale(&rgba) {
                apply_tint_rgba(&mut rgba, grass_tint);
                applied_tint = Some(grass_tint);
            } else if should_tint_leaves(block) && is_nearly_grayscale(&rgba) {
                apply_tint_rgba(&mut rgba, foliage_tint);
                applied_tint = Some(foliage_tint);
            } else if block == "water" && is_nearly_grayscale(&rgba) {
                apply_tint_rgba(&mut rgba, [63, 118, 228]);
                applied_tint = Some([63, 118, 228]);
            }
            side_rgb = Some(avg_opaque_rgb(&rgba));
            tile_overrides.entry(side_t).or_insert(rgba);
            if let Some(st) = tint_strip(anim_opt, applied_tint) {
                animated_overrides.entry(side_t).or_insert(st);
            }
            any_hit = true;
        }
        if allow_bot && let Some((mut rgba, anim_opt)) = find_tex(&bot_c) {
            let mut applied_tint = None;
            if should_tint_grass_plant(block) && is_nearly_grayscale(&rgba) {
                apply_tint_rgba(&mut rgba, grass_tint);
                applied_tint = Some(grass_tint);
            } else if should_tint_leaves(block) && is_nearly_grayscale(&rgba) {
                apply_tint_rgba(&mut rgba, foliage_tint);
                applied_tint = Some(foliage_tint);
            } else if block == "water" && is_nearly_grayscale(&rgba) {
                apply_tint_rgba(&mut rgba, [63, 118, 228]);
                applied_tint = Some([63, 118, 228]);
            }
            tile_overrides.entry(bot_t).or_insert(rgba);
            if let Some(st) = tint_strip(anim_opt, applied_tint) {
                animated_overrides.entry(bot_t).or_insert(st);
            }
            any_hit = true;
        }

        if any_hit {
            matched_blocks += 1;
            if let Some(rgb) = side_rgb {
                rgb_overrides.insert(block.clone(), rgb);
            }
        }
    }

    if tile_overrides.is_empty() {
        return Err("未能将资源包贴图匹配到原版方块图集（请检查资源包结构）".to_string());
    }

    let safe_fn = sanitize_rp_filename(raw_filename);
    let display_name = safe_fn
        .strip_suffix(".zip")
        .or_else(|| safe_fn.strip_suffix(".ZIP"))
        .unwrap_or(&safe_fn)
        .replace('_', " ");

    let info = ResourcePackInfo {
        filename: safe_fn,
        name: display_name,
        description: if description.is_empty() {
            format!("{}×{} Minecraft 资源包", target_px, target_px)
        } else {
            description
        },
        pack_format,
        tile_px: target_px,
        replaced_tiles: tile_overrides.len(),
        total_vanilla_tiles,
        matched_blocks,
        has_grass_colormap,
        has_foliage_colormap,
        icon_data_url,
        loaded_at: now_unix(),
    };

    Ok(ResourcePackOverlay {
        info,
        tile_px: target_px,
        tile_overrides,
        animated_overrides,
        rgb_overrides,
    })
}

// ============================================================================
// STRICTLY OPT-IN AI-PAINTABLE RESOURCE PACK BLOCK TEXTURE STUDIO (v1.0.10!)
// ============================================================================
// Allows AI (ONLY when explicitly permitted by the user!) to paint bespoke
// 16×16 / 32×32 / 64×64 Minecraft block textures (ASCII pixel art, hex grids,
// procedural PNGs, multi-face top/side/bottom overrides, or animated `.png.mcmeta`
// strips), compile an authentic exportable Minecraft Java Edition `.zip` resource
// pack (`pack.mcmeta` + `pack.png` + `assets/minecraft/textures/block/*.png`),
// incrementally merge into existing packs, and hot-swap live across Ouranix Studio
// WebGL2 + GPU Render Studio + GLB/HTML!

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaintBlockResult {
    pub block: String,
    pub stems_written: Vec<String>,
    pub resolution: u32,
    pub animated_frames: usize,
    pub avg_rgb: [u8; 3],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaintResourcePackReport {
    pub pack_filename: String,
    pub pack_name: String,
    pub description: String,
    pub resolution: u32,
    pub mc_version: String,
    pub pack_format: i64,
    pub painted_blocks: Vec<PaintBlockResult>,
    pub total_pack_textures: usize,
    pub merged_existing_pack: bool,
}

fn parse_rgba_hex_rp(raw: &str) -> Option<[u8; 4]> {
    let s = raw.trim().to_lowercase();
    if s.is_empty() || matches!(s.as_str(), "transparent" | "none" | "air" | "clear") {
        return Some([0, 0, 0, 0]);
    }
    let hex = s.strip_prefix('#').unwrap_or(&s);
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            Some([r, g, b, 255])
        }
        4 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            let a = u8::from_str_radix(&hex[3..4], 16).ok()? * 17;
            Some([r, g, b, a])
        }
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some([r, g, b, 255])
        }
        8 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
            Some([r, g, b, a])
        }
        _ => None,
    }
}

fn sanitize_tex_stem(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .to_lowercase()
        .split('[')
        .next()
        .unwrap_or("")
        .to_string();
    let stripped = trimmed
        .strip_prefix("minecraft:")
        .unwrap_or(&trimmed)
        .strip_prefix("block/")
        .unwrap_or(trimmed.strip_prefix("minecraft:").unwrap_or(&trimmed))
        .strip_suffix(".png")
        .unwrap_or(
            trimmed
                .strip_prefix("minecraft:")
                .unwrap_or(&trimmed)
                .strip_prefix("block/")
                .unwrap_or(trimmed.strip_prefix("minecraft:").unwrap_or(&trimmed)),
        );
    stripped
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

/// Resolve canonical Minecraft Java Edition `assets/minecraft/textures/block/<stem>.png`
/// stems `(top, side, bottom)` for any vanilla block ID (including derived stairs/slabs/walls/fences!).
pub fn canonical_block_face_stems(raw_block: &str) -> (String, String, String) {
    let mut b = sanitize_tex_stem(raw_block);
    if b.is_empty() {
        return ("stone".into(), "stone".into(), "stone".into());
    }
    if let Some(unwaxed) = b.strip_prefix("waxed_") {
        b = unwaxed.to_string();
    }

    // Direct explicit texture stem override (e.g. "oak_log_top", "grass_block_side", "water_still")
    if b.ends_with("_top")
        || b.ends_with("_bottom")
        || b.ends_with("_side")
        || b.ends_with("_front")
        || b.ends_with("_end")
        || b.ends_with("_still")
        || b.ends_with("_flow")
        || b.ends_with("_overlay")
    {
        return (b.clone(), b.clone(), b);
    }

    // Map derived stairs / slab / wall / fence / fence_gate / button / pressure_plate to their REAL vanilla MC base texture!
    for suffix in [
        "_stairs",
        "_slab",
        "_wall",
        "_fence_gate",
        "_fence",
        "_button",
        "_pressure_plate",
    ] {
        if let Some(stem) = b.strip_suffix(suffix) {
            if matches!(
                stem,
                "oak"
                    | "spruce"
                    | "birch"
                    | "jungle"
                    | "acacia"
                    | "dark_oak"
                    | "mangrove"
                    | "cherry"
                    | "crimson"
                    | "warped"
                    | "pale_oak"
            ) {
                let p = format!("{}_planks", stem);
                return (p.clone(), p.clone(), p);
            }
            if stem == "bamboo" {
                return (
                    "bamboo_planks".into(),
                    "bamboo_planks".into(),
                    "bamboo_planks".into(),
                );
            }
            if stem == "brick" {
                return ("bricks".into(), "bricks".into(), "bricks".into());
            }
            if stem == "quartz" {
                return (
                    "quartz_block_top".into(),
                    "quartz_block_side".into(),
                    "quartz_block_bottom".into(),
                );
            }
            if stem == "smooth_quartz" {
                return (
                    "quartz_block_bottom".into(),
                    "quartz_block_bottom".into(),
                    "quartz_block_bottom".into(),
                );
            }
            if stem == "smooth_sandstone" {
                return (
                    "sandstone_top".into(),
                    "sandstone_top".into(),
                    "sandstone_top".into(),
                );
            }
            if stem == "smooth_red_sandstone" {
                return (
                    "red_sandstone_top".into(),
                    "red_sandstone_top".into(),
                    "red_sandstone_top".into(),
                );
            }
            if stem == "smooth_stone" && suffix == "_slab" {
                return (
                    "smooth_stone".into(),
                    "smooth_stone_slab_side".into(),
                    "smooth_stone".into(),
                );
            }
            if stem.ends_with("_brick") {
                let p = format!("{}s", stem);
                return (p.clone(), p.clone(), p);
            }
            if stem.ends_with("_tile") {
                let p = format!("{}s", stem);
                return (p.clone(), p.clone(), p);
            }
            b = stem.to_string();
            break;
        }
    }

    match b.as_str() {
        "grass_block" => (
            "grass_block_top".into(),
            "grass_block_side".into(),
            "dirt".into(),
        ),
        "podzol" => ("podzol_top".into(), "podzol_side".into(), "dirt".into()),
        "mycelium" => ("mycelium_top".into(), "mycelium_side".into(), "dirt".into()),
        "dirt_path" => (
            "dirt_path_top".into(),
            "dirt_path_side".into(),
            "dirt".into(),
        ),
        "snow_block" | "snow" => ("snow".into(), "snow".into(), "snow".into()),
        "water" => (
            "water_still".into(),
            "water_still".into(),
            "water_still".into(),
        ),
        "lava" => (
            "lava_still".into(),
            "lava_still".into(),
            "lava_still".into(),
        ),
        "magma_block" => ("magma".into(), "magma".into(), "magma".into()),
        "bookshelf" => ("oak_planks".into(), "bookshelf".into(), "oak_planks".into()),
        "smooth_sandstone" => (
            "sandstone_top".into(),
            "sandstone_top".into(),
            "sandstone_top".into(),
        ),
        "smooth_red_sandstone" => (
            "red_sandstone_top".into(),
            "red_sandstone_top".into(),
            "red_sandstone_top".into(),
        ),
        "smooth_quartz" => (
            "quartz_block_bottom".into(),
            "quartz_block_bottom".into(),
            "quartz_block_bottom".into(),
        ),
        "quartz_block" => (
            "quartz_block_top".into(),
            "quartz_block_side".into(),
            "quartz_block_bottom".into(),
        ),
        "sandstone" => (
            "sandstone_top".into(),
            "sandstone".into(),
            "sandstone_bottom".into(),
        ),
        "red_sandstone" => (
            "red_sandstone_top".into(),
            "red_sandstone".into(),
            "red_sandstone_bottom".into(),
        ),
        "chiseled_quartz_block" => (
            "chiseled_quartz_block_top".into(),
            "chiseled_quartz_block".into(),
            "chiseled_quartz_block_top".into(),
        ),
        "quartz_pillar" => (
            "quartz_pillar_top".into(),
            "quartz_pillar".into(),
            "quartz_pillar_top".into(),
        ),
        "purpur_pillar" => (
            "purpur_pillar_top".into(),
            "purpur_pillar".into(),
            "purpur_pillar_top".into(),
        ),
        "basalt" | "polished_basalt" => (
            format!("{}_top", b),
            format!("{}_side", b),
            format!("{}_top", b),
        ),
        "barrel" => (
            "barrel_top".into(),
            "barrel_side".into(),
            "barrel_bottom".into(),
        ),
        "crafting_table" => (
            "crafting_table_top".into(),
            "crafting_table_front".into(),
            "oak_planks".into(),
        ),
        "furnace" | "smoker" | "blast_furnace" => (
            format!("{}_top", b),
            format!("{}_front", b),
            format!("{}_top", b),
        ),
        "beehive" => (
            "beehive_end".into(),
            "beehive_front".into(),
            "beehive_end".into(),
        ),
        "melon" => ("melon_top".into(), "melon_side".into(), "melon_top".into()),
        "pumpkin" => (
            "pumpkin_top".into(),
            "pumpkin_side".into(),
            "pumpkin_top".into(),
        ),
        "carved_pumpkin" => (
            "pumpkin_top".into(),
            "carved_pumpkin".into(),
            "pumpkin_top".into(),
        ),
        "jack_o_lantern" => (
            "pumpkin_top".into(),
            "jack_o_lantern".into(),
            "pumpkin_top".into(),
        ),
        "dried_kelp_block" => (
            "dried_kelp_top".into(),
            "dried_kelp_side".into(),
            "dried_kelp_bottom".into(),
        ),
        "bamboo_block" | "stripped_bamboo_block" => {
            (format!("{}_top", b), b.clone(), format!("{}_top", b))
        }
        "hay_block" => (
            "hay_block_top".into(),
            "hay_block_side".into(),
            "hay_block_top".into(),
        ),
        "bone_block" => (
            "bone_block_top".into(),
            "bone_block_side".into(),
            "bone_block_top".into(),
        ),
        "deepslate" => (
            "deepslate_top".into(),
            "deepslate".into(),
            "deepslate_top".into(),
        ),
        "muddy_mangrove_roots" => (
            "muddy_mangrove_roots_top".into(),
            "muddy_mangrove_roots_side".into(),
            "muddy_mangrove_roots_top".into(),
        ),
        "crimson_hyphae"
        | "stripped_crimson_hyphae"
        | "warped_hyphae"
        | "stripped_warped_hyphae" => {
            let stem = b.replace("_hyphae", "_stem");
            (stem.clone(), stem.clone(), stem)
        }
        _ if b.ends_with("_log") || b.ends_with("_stem") => {
            (format!("{}_top", b), b.clone(), format!("{}_top", b))
        }
        _ if b.ends_with("_wood") => {
            let log = b.replace("_wood", "_log");
            (log.clone(), log.clone(), log)
        }
        _ => (b.clone(), b.clone(), b),
    }
}

fn rp_hash_noise(seed: u64, x: u32, y: u32) -> f32 {
    let mut h = seed
        .wrapping_add((x as u64).wrapping_mul(0x9E3779B97F4A7C15))
        .wrapping_add((y as u64).wrapping_mul(0xBF58476D1CE4E5B9));
    h ^= h >> 30;
    h = h.wrapping_mul(0xBF58476D1CE4E5B9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94D049BB133111EB);
    h ^= h >> 31;
    let u = (h & 0xFFFF) as f32 / 65535.0;
    u * 2.0 - 1.0
}

fn rp_hue_shift_px(px: [u8; 4], dl: f32) -> [u8; 4] {
    if px[3] < 16 || dl.abs() < 1e-4 {
        return px;
    }
    let r = px[0] as f32 / 255.0;
    let g = px[1] as f32 / 255.0;
    let b = px[2] as f32 / 255.0;
    let (dr, dg, db) = if dl > 0.0 {
        // Warm sky-lit highlight
        (dl * 1.06, dl * 1.01, dl * 0.88)
    } else {
        // Cool ambient shadow
        (dl * 1.08, dl * 0.99, dl * 0.84)
    };
    let nr = (r + dr).clamp(0.0, 1.0);
    let ng = (g + dg).clamp(0.0, 1.0);
    let nb = (b + db).clamp(0.0, 1.0);
    [
        (nr * 255.0).round() as u8,
        (ng * 255.0).round() as u8,
        (nb * 255.0).round() as u8,
        px[3],
    ]
}

/// Apply a 100% seamless tileable craft micro-shading pass to an AI-painted block texture.
/// Preserves alpha cutouts (`a < 128`) and wraps seamlessly at `(x % w, y % h)` across block edges!
pub fn apply_tileable_block_craft_shading(
    img: &mut RgbaImage,
    material: &str,
    intensity: f32,
    seed_str: &str,
) {
    if intensity <= 0.01 || matches!(material, "none" | "raw" | "flat") {
        return;
    }
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return;
    }
    let mut seed: u64 = 0xcbf29ce484222325;
    for &b in seed_str.as_bytes() {
        seed ^= b as u64;
        seed = seed.wrapping_mul(0x100000001b3);
    }
    let orig = img.clone();
    let lum = |p: [u8; 4]| -> f32 {
        (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32) / 255.0
    };

    for y in 0..h {
        for x in 0..w {
            let p = orig.get_pixel(x, y).0;
            if p[3] < 128 {
                continue;
            }
            let n = rp_hash_noise(seed, x, y);
            // Tileable micro-relief bevel derived from wrapped vertical luminance contrast
            let up = orig.get_pixel(x, (y + h - 1) % h).0;
            let dn = orig.get_pixel(x, (y + 1) % h).0;
            let l_here = lum(p);
            let l_up = if up[3] >= 128 { lum(up) } else { l_here - 0.18 };
            let l_dn = if dn[3] >= 128 { lum(dn) } else { l_here - 0.18 };
            let bevel = ((l_here - l_up).clamp(-0.25, 0.25) * 0.09
                - (l_here - l_dn).clamp(-0.25, 0.25) * 0.06)
                .clamp(-0.045, 0.045);

            let grain = match material {
                "stone" | "brick" | "terracotta" | "masonry" => n * 0.045 + bevel,
                "wood" | "planks" | "log" => {
                    let streak = rp_hash_noise(seed ^ 0x55AA, x / 2, y);
                    streak * 0.048 + n * 0.015 + bevel * 0.7
                }
                "metal" | "copper" | "gold" | "iron" | "brass" => {
                    let diag = ((x + y) % w.max(8)) as f32 / (w.max(8) as f32);
                    let sheen = (diag * std::f32::consts::TAU).sin() * 0.036;
                    sheen + n * 0.016 + bevel
                }
                "ceramic" | "glazed" | "porcelain" | "jade" => {
                    let wave = (((x as f32 / w as f32) + (y as f32 / h as f32))
                        * std::f32::consts::PI)
                        .sin();
                    wave * 0.032 + n * 0.012 + bevel * 0.8
                }
                "fabric" | "wool" | "cloth" => {
                    let weave = if (x ^ y) & 1 == 0 { 0.024 } else { -0.024 };
                    weave + n * 0.014
                }
                "foliage" | "leaves" | "moss" => n * 0.050 + bevel * 0.5,
                "glass" | "crystal" => {
                    if (x as i32 - y as i32).abs() <= 1 && x < w / 2 {
                        0.055
                    } else {
                        n * 0.010
                    }
                }
                "emissive" | "lantern" => n * 0.014,
                _ => n * 0.028 + bevel * 0.75,
            };
            let out_px = rp_hue_shift_px(p, grain * intensity);
            img.put_pixel(x, y, Rgba(out_px));
        }
    }
}

fn parse_texture_source_to_rgba(
    val: &Value,
    palette: &HashMap<char, [u8; 4]>,
    target_px: u32,
) -> Result<(RgbaImage, bool), String> {
    // 1. Object form: { png_base64 | png_path | pixels | color }
    if let Some(obj) = val.as_object() {
        if let Some(b64) = obj
            .get("png_base64")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            let clean = b64.trim().split(',').next_back().unwrap_or(b64.trim());
            let raw = base64::engine::general_purpose::STANDARD
                .decode(clean)
                .map_err(|e| format!("无效的 png_base64: {}", e))?;
            let im = crate::io_guard::decode_image_texture(&raw)
                .map_err(|e| format!("无法解码 png_base64: {}", e))?
                .to_rgba8();
            let resized = if im.width() == target_px && im.height() == target_px {
                im
            } else {
                image::imageops::resize(&im, target_px, target_px, FilterType::Nearest)
            };
            return Ok((resized, false));
        }
        if let Some(p) = obj
            .get("png_path")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            let raw = std::fs::read(p).map_err(|e| format!("无法读取 png_path '{}': {}", p, e))?;
            let im = crate::io_guard::decode_image_texture(&raw)
                .map_err(|e| format!("无法解码 PNG '{}': {}", p, e))?
                .to_rgba8();
            let resized = if im.width() == target_px && im.height() == target_px {
                im
            } else {
                image::imageops::resize(&im, target_px, target_px, FilterType::Nearest)
            };
            return Ok((resized, false));
        }
        if let Some(px_v) = obj.get("pixels") {
            return parse_texture_source_to_rgba(px_v, palette, target_px);
        }
        if let Some(col_v) = obj.get("color") {
            return parse_texture_source_to_rgba(col_v, palette, target_px);
        }
    }

    // 2. Solid hex string ("#aabbcc" / "#aabbccdd")
    if let Some(hex_s) = val.as_str() {
        let rgba =
            parse_rgba_hex_rp(hex_s).ok_or_else(|| format!("无效的颜色十六进制 '{}'", hex_s))?;
        let mut img = RgbaImage::new(target_px, target_px);
        for p in img.pixels_mut() {
            *p = Rgba(rgba);
        }
        return Ok((img, true));
    }

    // 3. Array of ASCII rows OR 2D array of hex strings (any W×H resampled via Nearest to target_px×target_px!)
    let arr = val
        .as_array()
        .ok_or("贴图数据必须是 16×16/32×32 字符串像素矩阵、二维 Hex 数组、Hex 纯色或 {png_base64|png_path}")?;
    if arr.is_empty() {
        return Err("贴图像素数组不能为空".into());
    }
    let mut rows: Vec<Vec<[u8; 4]>> = Vec::with_capacity(arr.len());
    for row_v in arr {
        if let Some(s) = row_v.as_str() {
            let chars: Vec<char> = s.chars().filter(|c| !c.is_whitespace()).collect();
            if chars.is_empty() {
                continue;
            }
            let mut row = Vec::with_capacity(chars.len());
            for ch in chars {
                let col = palette.get(&ch).copied().unwrap_or({
                    if ch == '.' || ch == '_' {
                        [0, 0, 0, 0]
                    } else {
                        [160, 160, 160, 255]
                    }
                });
                row.push(col);
            }
            rows.push(row);
        } else if let Some(cells) = row_v.as_array() {
            let mut row = Vec::with_capacity(cells.len());
            for c in cells {
                let cs = c.as_str().unwrap_or("");
                let col = if cs.chars().count() == 1 {
                    let ch = cs.chars().next().unwrap();
                    palette.get(&ch).copied().unwrap_or([0, 0, 0, 0])
                } else {
                    parse_rgba_hex_rp(cs).unwrap_or([160, 160, 160, 255])
                };
                row.push(col);
            }
            if !row.is_empty() {
                rows.push(row);
            }
        }
    }
    if rows.is_empty() {
        return Err("贴图未包含任何有效像素行".into());
    }
    let src_h = rows.len() as u32;
    let mut img = RgbaImage::new(target_px, target_px);
    for dy in 0..target_px {
        let sy = ((dy * src_h) / target_px).min(src_h - 1) as usize;
        let row = &rows[sy];
        let src_w = row.len().max(1) as u32;
        for dx in 0..target_px {
            let sx = ((dx * src_w) / target_px).min(src_w - 1) as usize;
            img.put_pixel(dx, dy, Rgba(row[sx]));
        }
    }
    Ok((img, true))
}

fn encode_rgba_png(img: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let enc = PngEncoder::new(&mut out);
    enc.write_image(
        img.as_raw(),
        img.width(),
        img.height(),
        ColorType::Rgba8.into(),
    )
    .map_err(|e| format!("PNG 编码失败: {}", e))?;
    Ok(out)
}

fn mc_version_to_pack_format(ver: &str) -> i64 {
    match ver.trim() {
        "1.20.1" => 15,
        "1.21.1" => 34,
        "26.3" => 64,
        _ => 64, // MC 1.21.11+
    }
}

/// Compile (or incrementally merge into) an authentic Minecraft Java Edition Resource Pack `.zip`
/// containing AI-painted block textures (16×16 / 32×32 / 64×64, multi-face, optional animated `.png.mcmeta`)!
pub fn paint_ai_resource_pack_zip(
    args: &Value,
    existing_zip: Option<&[u8]>,
    target_mc_ver: &str,
) -> Result<(Vec<u8>, PaintResourcePackReport), String> {
    let raw_name = args
        .get("pack_name")
        .or_else(|| args.get("filename"))
        .or_else(|| args.get("name"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("ouranix_ai_custom_pack");
    let pack_filename = sanitize_rp_filename(raw_name);
    let pack_display = pack_filename
        .strip_suffix(".zip")
        .or_else(|| pack_filename.strip_suffix(".ZIP"))
        .unwrap_or(&pack_filename)
        .replace('_', " ");

    let description = args
        .get("description")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("Ouranix AI 自绘方块材质包 · {}", pack_display));

    let raw_res = args
        .get("resolution")
        .and_then(|v| v.as_u64())
        .unwrap_or(16) as u32;
    let resolution: u32 = if raw_res >= 48 {
        64
    } else if raw_res >= 24 {
        32
    } else {
        16
    };
    let replace_pack = args
        .get("replace_pack")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // Load existing zip files if merging incrementally into the same resource pack!
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut merged_existing_pack = false;
    if !replace_pack
        && let Some(ex_bytes) = existing_zip
        && let Ok(mut zf) = ZipArchive::new(Cursor::new(ex_bytes))
    {
        let mut zip_total_bytes: u64 = 0;
        for i in 0..zf.len() {
            if let Ok(mut f) = zf.by_index(i) {
                if f.is_dir() {
                    continue;
                }
                let Ok(name) = f.name() else { continue };
                let name = name.replace('\\', "/");
                if name.starts_with("__MACOSX/") || name.contains("..") {
                    continue;
                }
                if let Ok(buf) = crate::io_guard::read_zip_entry_bounded(
                    &mut f,
                    16 * 1024 * 1024,
                    &mut zip_total_bytes,
                    crate::io_guard::MAX_ZIP_TOTAL_BYTES,
                ) {
                    files.insert(name, buf);
                }
            }
        }
        if !files.is_empty() {
            merged_existing_pack = true;
        }
    }

    // Parse optional top-level shared palette
    let mut root_palette: HashMap<char, [u8; 4]> = HashMap::new();
    if let Some(pobj) = args.get("palette").and_then(|v| v.as_object()) {
        for (k, v) in pobj {
            if let (Some(ch), Some(vs)) = (k.chars().next(), v.as_str())
                && let Some(rgba) = parse_rgba_hex_rp(vs)
            {
                root_palette.insert(ch, rgba);
            }
        }
    }

    // Gather block paint entries: either `blocks: [...]` / `textures: [...]` OR single top-level entry!
    let mut entries: Vec<&Value> = Vec::new();
    if let Some(arr) = args
        .get("blocks")
        .or_else(|| args.get("textures"))
        .and_then(|v| v.as_array())
    {
        for it in arr {
            entries.push(it);
        }
    } else if args.get("block").is_some() || args.get("texture_stem").is_some() {
        entries.push(args);
    }

    if entries.is_empty() {
        return Err(
            "缺少待绘制的方块贴图参数：请传入 `blocks: [{ block, palette, pixels|faces|png_base64|png_path|frames, material, shading }]` 或单条 `{ block, palette, pixels|faces }`"
                .into(),
        );
    }

    let mut painted_blocks: Vec<PaintBlockResult> = Vec::new();
    let mut icon_samples: Vec<RgbaImage> = Vec::new();

    for entry in entries {
        let raw_block = entry
            .get("texture_stem")
            .or_else(|| entry.get("block"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .ok_or("每条绘制项必须指定 `block`（如 'stone_bricks'、'oak_log'）或 `texture_stem`")?;
        let is_explicit_stem = entry
            .get("texture_stem")
            .and_then(|v| v.as_str())
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);

        let mut pal = root_palette.clone();
        if let Some(pobj) = entry.get("palette").and_then(|v| v.as_object()) {
            for (k, v) in pobj {
                if let (Some(ch), Some(vs)) = (k.chars().next(), v.as_str())
                    && let Some(rgba) = parse_rgba_hex_rp(vs)
                {
                    pal.insert(ch, rgba);
                }
            }
        }

        let material = entry
            .get("material")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "auto".to_string());
        let shading_override = entry
            .get("shading")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_lowercase());
        let shading_intensity = |is_grid: bool| -> f32 {
            let mode = shading_override
                .as_deref()
                .unwrap_or(if is_grid { "craft" } else { "raw" });
            match mode {
                "raw" | "none" | "off" | "flat" => 0.0,
                "subtle" | "soft" | "light" => 0.55,
                "strong" | "deep" => 1.25,
                _ => 1.0,
            }
        };

        let (top_stem, side_stem, bot_stem) = if is_explicit_stem {
            let s = sanitize_tex_stem(raw_block);
            (s.clone(), s.clone(), s)
        } else {
            canonical_block_face_stems(raw_block)
        };

        let mut stems_written: Vec<String> = Vec::new();
        let mut animated_frames = 0usize;
        let mut sample_img: Option<RgbaImage> = None;

        // Case 1: Animated vertical sprite strip (`frames: [...]` + `.png.mcmeta`)
        if let Some(frames_arr) = entry
            .get("frames")
            .and_then(|v| v.as_array())
            .filter(|a| !a.is_empty())
        {
            let mut decoded_frames: Vec<RgbaImage> = Vec::with_capacity(frames_arr.len());
            for (fi, fv) in frames_arr.iter().enumerate() {
                let (mut fim, is_grid) = parse_texture_source_to_rgba(fv, &pal, resolution)?;
                let si = shading_intensity(is_grid);
                if si > 0.0 {
                    apply_tileable_block_craft_shading(
                        &mut fim,
                        &material,
                        si,
                        &format!("{}:f{}", raw_block, fi),
                    );
                }
                decoded_frames.push(fim);
            }
            animated_frames = decoded_frames.len();
            if let Some(first) = decoded_frames.first() {
                sample_img = Some(first.clone());
            }
            let mut strip = RgbaImage::new(resolution, resolution * (decoded_frames.len() as u32));
            for (fi, fim) in decoded_frames.iter().enumerate() {
                for y in 0..resolution {
                    for x in 0..resolution {
                        strip.put_pixel(x, (fi as u32) * resolution + y, *fim.get_pixel(x, y));
                    }
                }
            }
            let png_bytes = encode_rgba_png(&strip)?;
            let frametime = entry
                .get("frametime")
                .and_then(|v| v.as_u64())
                .unwrap_or(4)
                .clamp(1, 200);
            let interpolate = entry
                .get("interpolate")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mcmeta = json!({
                "animation": {
                    "frametime": frametime,
                    "interpolate": interpolate,
                }
            });
            let mcmeta_bytes = serde_json::to_vec_pretty(&mcmeta).unwrap_or_default();

            let mut target_stems = vec![side_stem.clone()];
            if top_stem != side_stem {
                target_stems.push(top_stem.clone());
            }
            if bot_stem != side_stem && bot_stem != top_stem {
                target_stems.push(bot_stem.clone());
            }
            for st in target_stems {
                files.insert(
                    format!("assets/minecraft/textures/block/{}.png", st),
                    png_bytes.clone(),
                );
                files.insert(
                    format!("assets/minecraft/textures/block/{}.png.mcmeta", st),
                    mcmeta_bytes.clone(),
                );
                stems_written.push(st);
            }
        } else if let Some(fobj) = entry.get("faces").and_then(|v| v.as_object()) {
            // Case 2: Multi-face painting (`faces: { all?, top?, side?, bottom?, front? }`)
            let mut stem_imgs: BTreeMap<String, RgbaImage> = BTreeMap::new();
            let decode_face = |fv: &Value, salt: &str| -> Result<RgbaImage, String> {
                let (mut im, is_grid) = parse_texture_source_to_rgba(fv, &pal, resolution)?;
                let si = shading_intensity(is_grid);
                if si > 0.0 {
                    apply_tileable_block_craft_shading(
                        &mut im,
                        &material,
                        si,
                        &format!("{}:{}", raw_block, salt),
                    );
                }
                Ok(im)
            };
            if let Some(all_v) = fobj.get("all") {
                let im = decode_face(all_v, "all")?;
                stem_imgs.insert(top_stem.clone(), im.clone());
                stem_imgs.insert(side_stem.clone(), im.clone());
                stem_imgs.insert(bot_stem.clone(), im);
            }
            if let Some(top_v) = fobj.get("top").or_else(|| fobj.get("end")) {
                stem_imgs.insert(top_stem.clone(), decode_face(top_v, "top")?);
            }
            if let Some(side_v) = fobj.get("side").or_else(|| fobj.get("sides")) {
                stem_imgs.insert(side_stem.clone(), decode_face(side_v, "side")?);
            }
            if let Some(front_v) = fobj.get("front") {
                let front_stem = if side_stem.ends_with("_side") {
                    side_stem.replace("_side", "_front")
                } else {
                    side_stem.clone()
                };
                stem_imgs.insert(front_stem, decode_face(front_v, "front")?);
            }
            if let Some(bot_v) = fobj.get("bottom") {
                stem_imgs.insert(bot_stem.clone(), decode_face(bot_v, "bottom")?);
            }
            if stem_imgs.is_empty() {
                return Err(format!(
                    "方块 '{}' 的 `faces` 中未提供 top/side/bottom/front/all 贴图",
                    raw_block
                ));
            }
            for (st, im) in stem_imgs {
                if sample_img.is_none() || st == side_stem {
                    sample_img = Some(im.clone());
                }
                let png_bytes = encode_rgba_png(&im)?;
                files.insert(
                    format!("assets/minecraft/textures/block/{}.png", st),
                    png_bytes,
                );
                files.remove(&format!(
                    "assets/minecraft/textures/block/{}.png.mcmeta",
                    st
                ));
                stems_written.push(st);
            }
        } else {
            // Case 3: Single texture (`pixels` / `png_base64` / `png_path` / `color`) applied to block's canonical faces!
            let src_val = entry
                .get("pixels")
                .or_else(|| entry.get("color"))
                .unwrap_or(entry);
            let (mut im, is_grid) = parse_texture_source_to_rgba(src_val, &pal, resolution)?;
            let si = shading_intensity(is_grid);
            if si > 0.0 {
                apply_tileable_block_craft_shading(&mut im, &material, si, raw_block);
            }
            sample_img = Some(im.clone());
            let png_bytes = encode_rgba_png(&im)?;
            let mut target_stems = vec![side_stem.clone()];
            if top_stem != side_stem {
                target_stems.push(top_stem.clone());
            }
            if bot_stem != side_stem && bot_stem != top_stem {
                target_stems.push(bot_stem.clone());
            }
            for st in target_stems {
                files.insert(
                    format!("assets/minecraft/textures/block/{}.png", st),
                    png_bytes.clone(),
                );
                files.remove(&format!(
                    "assets/minecraft/textures/block/{}.png.mcmeta",
                    st
                ));
                stems_written.push(st);
            }
        }

        let avg_rgb = sample_img
            .as_ref()
            .map(|im| avg_opaque_rgb(im.as_raw()))
            .unwrap_or([160, 160, 160]);
        if let Some(im) = sample_img
            && icon_samples.len() < 4
        {
            icon_samples.push(im);
        }

        painted_blocks.push(PaintBlockResult {
            block: raw_block.to_string(),
            stems_written,
            resolution,
            animated_frames,
            avg_rgb,
        });
    }

    // Write authentic cross-version `pack.mcmeta`
    let pack_format = mc_version_to_pack_format(target_mc_ver);
    let mcmeta = json!({
        "pack": {
            "pack_format": pack_format,
            "supported_formats": { "min_inclusive": 15, "max_inclusive": 99 },
            "min_format": 15,
            "max_format": 99,
            "description": description,
        }
    });
    files.insert(
        "pack.mcmeta".to_string(),
        serde_json::to_vec_pretty(&mcmeta).unwrap_or_default(),
    );

    // Optional explicit `pack_icon_base64`, OR crisp 64×64 2×2 mosaic `pack.png` from painted textures!
    if let Some(ib64) = args
        .get("pack_icon_base64")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        let clean = ib64.trim().split(',').next_back().unwrap_or(ib64.trim());
        if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(clean) {
            files.insert("pack.png".to_string(), raw);
        }
    } else if !files.contains_key("pack.png") && !icon_samples.is_empty() {
        let mut icon = RgbaImage::new(64, 64);
        if icon_samples.len() == 1 {
            icon = image::imageops::resize(&icon_samples[0], 64, 64, FilterType::Nearest);
        } else {
            for q in 0..4usize {
                let src = &icon_samples[q % icon_samples.len()];
                let tile32 = image::imageops::resize(src, 32, 32, FilterType::Nearest);
                let ox = ((q & 1) as u32) * 32;
                let oy = (((q >> 1) & 1) as u32) * 32;
                for y in 0..32u32 {
                    for x in 0..32u32 {
                        icon.put_pixel(ox + x, oy + y, *tile32.get_pixel(x, y));
                    }
                }
            }
        }
        if let Ok(icon_png) = encode_rgba_png(&icon) {
            files.insert("pack.png".to_string(), icon_png);
        }
    }

    let total_pack_textures = files
        .keys()
        .filter(|k| k.starts_with("assets/minecraft/textures/block/") && k.ends_with(".png"))
        .count();

    let mut zbuf = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut zbuf);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (path, data) in &files {
            zw.start_file(path, opts)
                .map_err(|e| format!("写入资源包条目 {} 失败: {}", path, e))?;
            zw.write_all(data)
                .map_err(|e| format!("写入资源包内容 {} 失败: {}", path, e))?;
        }
        zw.finish()
            .map_err(|e| format!("完成资源包 .zip 打包失败: {}", e))?;
    }

    let report = PaintResourcePackReport {
        pack_filename,
        pack_name: pack_display,
        description,
        resolution,
        mc_version: target_mc_ver.to_string(),
        pack_format,
        painted_blocks,
        total_pack_textures,
        merged_existing_pack,
    };

    Ok((zbuf.into_inner(), report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn make_solid_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let mut img = RgbaImage::new(w, h);
        for p in img.pixels_mut() {
            *p = image::Rgba(rgba);
        }
        let mut buf = Vec::new();
        let enc = PngEncoder::new(&mut buf);
        enc.write_image(img.as_raw(), w, h, ColorType::Rgba8.into())
            .unwrap();
        buf
    }

    #[test]
    fn test_resource_pack_zip_hd_32x_override_and_restore() {
        // Build a synthetic 32x32 HD Resource Pack zip wrapped inside a top-level folder
        let mut zbuf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut zbuf);
            let opts = SimpleFileOptions::default();
            zw.start_file("FaithfulDemo32x/pack.mcmeta", opts).unwrap();
            zw.write_all(
                r#"{"pack":{"pack_format":46,"description":"§6Faithful 32x Test Pack"}}"#
                    .as_bytes(),
            )
            .unwrap();
            zw.start_file("FaithfulDemo32x/pack.png", opts).unwrap();
            zw.write_all(&make_solid_png(32, 32, [40, 120, 220, 255]))
                .unwrap();
            zw.start_file(
                "FaithfulDemo32x/assets/minecraft/textures/colormap/grass.png",
                opts,
            )
            .unwrap();
            zw.write_all(&make_solid_png(64, 64, [210, 140, 50, 255]))
                .unwrap(); // autumn amber grass!
            zw.start_file(
                "FaithfulDemo32x/assets/minecraft/textures/block/stone_bricks.png",
                opts,
            )
            .unwrap();
            zw.write_all(&make_solid_png(32, 32, [200, 60, 40, 255]))
                .unwrap(); // terracotta-red stone bricks!
            zw.start_file(
                "FaithfulDemo32x/assets/minecraft/textures/block/grass_block_top.png",
                opts,
            )
            .unwrap();
            zw.write_all(&make_solid_png(32, 32, [220, 220, 220, 255]))
                .unwrap(); // grayscale -> tinted by colormap!
            zw.start_file(
                "FaithfulDemo32x/assets/minecraft/textures/block/water_still.png",
                opts,
            )
            .unwrap();
            zw.write_all(&make_solid_png(32, 64, [30, 190, 220, 200]))
                .unwrap(); // animated strip 32x64!
            zw.finish().unwrap();
        }
        let zip_bytes = zbuf.into_inner();

        let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let tmp = std::env::temp_dir().join("ouranix_test_rp_32x");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let mut reg = crate::mods::ModRegistry::init(assets.clone(), tmp.join("mods"));
        assert_eq!(reg.tile_px, 16);
        assert_eq!(reg.atlas_px, 512);

        let info = reg
            .apply_resource_pack_bytes(&zip_bytes, "FaithfulDemo32x.zip")
            .unwrap();
        assert_eq!(info.tile_px, 32);
        assert_eq!(info.description, "Faithful 32x Test Pack");
        assert!(info.has_grass_colormap);
        assert!(info.icon_data_url.starts_with("data:image/png;base64,"));
        assert!(info.replaced_tiles >= 3);
        assert_eq!(reg.tile_px, 32);
        assert_eq!(reg.atlas_px, reg.grid_cols * 32);

        // Verify World::palette syncs HD tile_px & atlas_px and samples the exact red stone_bricks color!
        let mut w = crate::world::World::new(&assets);
        w.palette.sync_from_mods(&reg);
        assert_eq!(w.palette.tile_px, 32);
        assert_eq!(w.palette.atlas_px, reg.atlas_px);
        let sb_id = w.palette.get_or_insert("stone_bricks");
        let sb_vis = &w.palette.id_to_vis[sb_id as usize];
        let sample = w.palette.sample_tile(sb_vis.side_tile, 0.5, 0.5);
        assert!(
            sample[0] > 185 && sample[1] < 75 && sample[2] < 55,
            "Expected overridden red stone_bricks, got {:?}",
            sample
        );

        // Restore vanilla -> cleanly returns to 16px!
        let cleared = reg.activate_saved_resource_pack("").unwrap();
        assert!(cleared.is_none());
        assert_eq!(reg.tile_px, 16);
        assert_eq!(reg.atlas_px, reg.grid_cols * 16);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_ai_paint_resource_pack_blocks_merge_hd_anim_and_hot_reload() {
        let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let tmp = std::env::temp_dir().join("ouranix_test_ai_paint_rp");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let mut reg = crate::mods::ModRegistry::init(assets.clone(), tmp.join("mods"));
        assert_eq!(reg.tile_px, 16);

        // Pass 1: AI paints 32×32 HD Song-dynasty jade stone_bricks + multi-face oak_log + animated sea_lantern
        let batch1 = json!({
            "pack_name": "ai_song_architecture",
            "description": "AI 自绘宋式建筑材质包",
            "resolution": 32,
            "blocks": [
                {
                    "block": "stone_bricks",
                    "material": "ceramic",
                    "shading": "raw",
                    "palette": { "J": "#2c8c78", "G": "#e3b846" },
                    "pixels": [
                        "GGGGGGGG",
                        "GJJJJJJG",
                        "GJJJJJJG",
                        "GJJJJJJG",
                        "GJJJJJJG",
                        "GJJJJJJG",
                        "GJJJJJJG",
                        "GGGGGGGG"
                    ]
                },
                {
                    "block": "oak_log",
                    "shading": "raw",
                    "faces": {
                        "top": "#e0b868",
                        "side": "#941e1e"
                    }
                },
                {
                    "block": "sea_lantern",
                    "shading": "raw",
                    "frametime": 5,
                    "interpolate": true,
                    "frames": ["#ffe066", "#ff9933"]
                }
            ]
        });
        let (info1, rep1, saved_path) = reg.paint_ai_resource_pack(&batch1, "1.21.11").unwrap();
        assert_eq!(info1.tile_px, 32);
        assert_eq!(rep1.pack_filename, "ai_song_architecture.zip");
        assert!(!rep1.merged_existing_pack);
        assert!(Path::new(&saved_path).is_file());
        assert_eq!(rep1.painted_blocks.len(), 3);
        assert_eq!(rep1.painted_blocks[2].animated_frames, 2);

        // Pass 2: Incremental merge — paint red_terracotta into the SAME zip without losing Pass 1 blocks!
        let batch2 = json!({
            "pack_name": "ai_song_architecture",
            "resolution": 32,
            "block": "red_terracotta",
            "shading": "raw",
            "color": "#b8242c"
        });
        let (info2, rep2, _) = reg.paint_ai_resource_pack(&batch2, "1.21.11").unwrap();
        assert!(
            rep2.merged_existing_pack,
            "second paint call must merge into existing pack zip"
        );
        assert!(
            rep2.total_pack_textures >= 5,
            "must keep stone_bricks + oak_log + oak_log_top + sea_lantern + red_terracotta"
        );
        assert!(info2.replaced_tiles >= 5);

        // Verify World::palette samples exact painted colors on BOTH base blocks AND derived stairs!
        let mut w = crate::world::World::new(&assets);
        w.palette.sync_from_mods(&reg);
        let sb_stairs = w.palette.get_or_insert("stone_brick_stairs[facing=north]");
        let sb_rgb = w
            .palette
            .sample_tile(w.palette.vis(sb_stairs).side_tile, 0.5, 0.5);
        assert!(
            sb_rgb[1] > 120 && sb_rgb[0] < 70,
            "stone_brick_stairs must inherit AI-painted jade stone_bricks, got {:?}",
            sb_rgb
        );

        let log_id = w.palette.get_or_insert("oak_log");
        let log_top = w
            .palette
            .sample_tile(w.palette.vis(log_id).top_tile, 0.5, 0.5);
        let log_side = w
            .palette
            .sample_tile(w.palette.vis(log_id).side_tile, 0.5, 0.5);
        assert!(
            log_top[0] > 200 && log_top[1] > 160,
            "oak_log top must be golden wood, got {:?}",
            log_top
        );
        assert!(
            log_side[0] > 130 && log_side[1] < 50,
            "oak_log side must be vermilion pillar, got {:?}",
            log_side
        );

        let rt_id = w.palette.get_or_insert("red_terracotta");
        let rt_rgb = w
            .palette
            .sample_tile(w.palette.vis(rt_id).side_tile, 0.5, 0.5);
        assert!(
            rt_rgb[0] > 165 && rt_rgb[1] < 60,
            "red_terracotta must be newly merged crimson, got {:?}",
            rt_rgb
        );

        // Clean restore to vanilla 16x
        assert!(reg.activate_saved_resource_pack("").unwrap().is_none());
        assert_eq!(reg.tile_px, 16);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_shared_planks_and_glass_tiles_not_hijacked_by_door_or_pane_textures() {
        let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let meta_str = std::fs::read_to_string(assets.join("atlas_meta.json")).unwrap();
        let meta_json: Value = serde_json::from_str(&meta_str).unwrap();
        let tile_count = meta_json["tile_count"].as_u64().unwrap() as usize;
        let mut vanilla_block_tiles = HashMap::new();
        for (k, v) in meta_json["blocks"].as_object().unwrap() {
            vanilla_block_tiles.insert(
                k.clone(),
                (
                    v["top"].as_u64().unwrap() as u16,
                    v["side"].as_u64().unwrap() as u16,
                    v["bottom"].as_u64().unwrap() as u16,
                    [
                        v["rgb"][0].as_u64().unwrap() as u8,
                        v["rgb"][1].as_u64().unwrap() as u8,
                        v["rgb"][2].as_u64().unwrap() as u8,
                    ],
                ),
            );
        }

        let make_solid_png = |rgba: [u8; 4]| -> Vec<u8> {
            let mut img = RgbaImage::new(16, 16);
            for p in img.pixels_mut() {
                *p = Rgba(rgba);
            }
            let mut out = Vec::new();
            PngEncoder::new(&mut out)
                .write_image(img.as_raw(), 16, 16, ColorType::Rgba8.into())
                .unwrap();
            out
        };

        // Case 1: Full JAR/pack with both `*_door_top` / `*_pane_top` AND base `*_planks` / `*_stained_glass`
        let mut zbuf = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut zbuf);
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            for (path, rgba) in [
                (
                    "assets/minecraft/textures/block/dark_oak_door_top.png",
                    [255, 220, 0, 255],
                ),
                (
                    "assets/minecraft/textures/block/dark_oak_planks.png",
                    [72, 46, 22, 255],
                ),
                (
                    "assets/minecraft/textures/block/oak_door_top.png",
                    [255, 0, 255, 255],
                ),
                (
                    "assets/minecraft/textures/block/oak_planks.png",
                    [164, 132, 80, 255],
                ),
                (
                    "assets/minecraft/textures/block/dark_oak_trapdoor.png",
                    [30, 180, 60, 255],
                ),
                (
                    "assets/minecraft/textures/block/black_stained_glass_pane_top.png",
                    [255, 0, 0, 255],
                ),
                (
                    "assets/minecraft/textures/block/black_stained_glass.png",
                    [25, 25, 30, 180],
                ),
            ] {
                zw.start_file(path, opts).unwrap();
                zw.write_all(&make_solid_png(rgba)).unwrap();
            }
            zw.finish().unwrap();
        }
        let ov = parse_resource_pack_zip(
            &zbuf.into_inner(),
            "client-sim.jar",
            &vanilla_block_tiles,
            tile_count,
            16,
        )
        .unwrap();

        let dark_oak_tile = vanilla_block_tiles["dark_oak_planks"].1;
        let oak_tile = vanilla_block_tiles["oak_planks"].1;
        let trapdoor_tile = vanilla_block_tiles["dark_oak_trapdoor"].1;
        let glass_tile = vanilla_block_tiles["black_stained_glass"].1;

        assert_eq!(&ov.tile_overrides[&dark_oak_tile][0..4], &[72, 46, 22, 255]);
        assert_eq!(&ov.tile_overrides[&oak_tile][0..4], &[164, 132, 80, 255]);
        assert_eq!(
            &ov.tile_overrides[&trapdoor_tile][0..4],
            &[30, 180, 60, 255]
        );
        assert_eq!(&ov.tile_overrides[&glass_tile][0..4], &[25, 25, 30, 180]);

        // Case 2: Partial resource pack containing ONLY `dark_oak_door_top.png` (no `dark_oak_planks.png`)
        // must NOT clobber the shared `dark_oak_planks` tile!
        let mut zbuf2 = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut zbuf2);
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zw.start_file(
                "assets/minecraft/textures/block/dark_oak_door_top.png",
                opts,
            )
            .unwrap();
            zw.write_all(&make_solid_png([255, 220, 0, 255])).unwrap();
            zw.start_file("assets/minecraft/textures/block/stone.png", opts)
                .unwrap();
            zw.write_all(&make_solid_png([128, 128, 128, 255])).unwrap();
            zw.finish().unwrap();
        }
        let ov2 = parse_resource_pack_zip(
            &zbuf2.into_inner(),
            "partial-doors.zip",
            &vanilla_block_tiles,
            tile_count,
            16,
        )
        .unwrap();
        assert!(
            !ov2.tile_overrides.contains_key(&dark_oak_tile),
            "partial pack with only dark_oak_door_top must not hijack shared dark_oak_planks tile"
        );
    }
}
