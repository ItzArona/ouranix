use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use zip::ZipArchive;

/// Compact per-mod-block visual & blockstate metadata exposed to Palette, Ouranix Studio UI, and AI MCP search.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModBlockEntry {
    pub id: String, // Full canonical ID, e.g. "decocraft:armchair_black" or "create:brass_casing"
    pub namespace: String, // e.g. "decocraft"
    pub local_name: String, // e.g. "armchair_black"
    pub display_name_en: String, // From en_us.json or prettified local_name
    pub display_name_zh: String, // From zh_cn.json (empty if mod lacks Chinese lang)
    pub mod_id: String, // Source mod ID
    pub top_tile: u16,
    pub side_tile: u16,
    pub bottom_tile: u16,
    pub rgb: [u8; 3],
    pub transparent: bool,
    pub emissive: bool,
    pub shape_hint: String, // "full_cube" | "stairs" | "slab" | "wall" | "fence" | "door" | "trapdoor" | "lantern" | "cross_plant" | ...
    pub categories: Vec<String>, // Parsed from data/*/tags/block/*.json or mod tab metadata (e.g. "medieval", "lighting")
    pub properties: BTreeMap<String, Vec<String>>, // Exact valid blockstate property keys & allowed values from blockstates/*.json!
    #[serde(default)]
    pub has_cutout: bool,
    #[serde(default)]
    pub has_custom_model: bool,
    #[serde(default)]
    pub model_boxes: usize,
    #[serde(skip)]
    pub model_def: Option<Arc<crate::mod_models::ModBlockModelDef>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadedModInfo {
    pub mod_id: String,
    pub name: String,
    pub version: String,
    pub loader: String, // "fabric" | "quilt" | "neoforge" | "forge" | "resource"
    #[serde(default)]
    pub loaders: Vec<String>, // All loaders declared by this jar (e.g. ["neoforge","forge"] or ["fabric"])
    #[serde(default)]
    pub mc_version_range: String, // Raw declared MC version constraint (e.g. "[1.21.1,1.22)" or "1.21.11")
    #[serde(default)]
    pub compatible_mc_versions: Vec<String>, // Subset of ["1.20.1", "1.21.1", "1.21.11"]
    pub filename: String, // Stored .jar filename under <root>/mods/
    pub namespaces: Vec<String>,
    pub block_count: usize,
    pub texture_count: usize,
    pub loaded_at: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModImportReport {
    pub mod_info: LoadedModInfo,
    pub blocks_added: usize,
    pub textures_added: usize,
    pub custom_3d_models: usize,
    pub total_mods: usize,
    pub total_mod_blocks: usize,
    pub atlas_grid_cols: u32,
    pub atlas_px: u32,
    pub atlas_version: u64,
    pub elapsed_ms: u64,
    pub sample_blocks: Vec<Value>,
}

/// Registered custom AI-painted or imported decorative player head bound to dynamic atlas tiles!
#[derive(Debug, Clone)]
pub struct RegisteredCustomHead {
    pub def: crate::custom_heads::CustomHeadDef,
    pub face_tiles: [u16; 6],
    pub hat_tiles: Option<[u16; 6]>,
    pub hat_masks: Option<[u64; 6]>,
}

const MOD_CACHE_SCHEMA_VERSION: u32 = 2;
const MOD_CACHE_INDEX_FILE: &str = ".ouranix_mod_cache_v2.json";
const MOD_CACHE_TILES_FILE: &str = ".ouranix_mod_tiles_v2.bin";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ModJarFingerprint {
    filename: String,
    size: u64,
    mtime: u64,
    sha256: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ModDiagSummary {
    missing_textures: Vec<String>,
    missing_texture_count: usize,
    unsupported_model_syntax: Vec<String>,
    unsupported_model_count: usize,
    fallback_blocks: Vec<String>,
    fallback_block_count: usize,
}

impl ModDiagSummary {
    fn push_missing_tex(&mut self, item: String) {
        self.missing_texture_count += 1;
        if self.missing_textures.len() < crate::base_atlas::MAX_DIAGNOSTIC_SAMPLES
            && !self.missing_textures.contains(&item)
        {
            self.missing_textures.push(item);
        }
    }

    fn push_unsupported_model(&mut self, item: String) {
        self.unsupported_model_count += 1;
        if self.unsupported_model_syntax.len() < crate::base_atlas::MAX_DIAGNOSTIC_SAMPLES
            && !self.unsupported_model_syntax.contains(&item)
        {
            self.unsupported_model_syntax.push(item);
        }
    }

    fn push_fallback_block(&mut self, item: String) {
        self.fallback_block_count += 1;
        if self.fallback_blocks.len() < crate::base_atlas::MAX_DIAGNOSTIC_SAMPLES
            && !self.fallback_blocks.contains(&item)
        {
            self.fallback_blocks.push(item);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModDiskCacheIndex {
    version: u32,
    base_tile_count: usize,
    jar_fingerprints: Vec<ModJarFingerprint>,
    mod_tile_count: usize,
    tex_key_to_tile: HashMap<String, u16>,
    animated_mod_tiles: Vec<(u16, crate::anim_tex::RawAnimStrip)>,
    mods: Vec<LoadedModInfo>,
    blocks: BTreeMap<String, ModBlockEntry>,
    compiled_models: Vec<(String, crate::mod_models::ModBlockModelDef)>,
    mod_diagnostics: ModDiagSummary,
}

/// Shared runtime registry holding the vanilla base atlas + all dynamically imported Minecraft mod JARs
/// and persistent AI-painted custom player heads (`<root>/library/custom_heads/`)!
///
/// Invariant: Vanilla tiles ALWAYS keep their exact original indices `0..base_tiles.len()`.
/// When `grid_cols` grows (32 -> 64 -> 128 -> 256), every tile index stays valid in OCH2/OLOD & GPU shaders!
pub struct ModRegistry {
    pub assets_dir: PathBuf,
    pub mods_dir: PathBuf,
    pub resourcepacks_dir: PathBuf,
    pub library_dir: PathBuf,
    pub client_jars_dir: PathBuf,
    pub tile_px: u32,
    base_tiles: Vec<[u8; 1024]>,
    vanilla_block_tiles: HashMap<String, (u16, u16, u16, [u8; 3])>,
    pub(crate) base_meta_json: Value,
    // Dynamic live state (vanilla base + optional HD Resource Pack overlay + imported mod tiles + custom heads)
    pub(crate) tiles: Vec<[u8; 1024]>,
    tex_key_to_tile: HashMap<String, u16>,
    animated_mod_tiles: HashMap<u16, crate::anim_tex::RawAnimStrip>,
    pub active_resource_pack: Option<crate::resource_pack::ResourcePackOverlay>,
    pub grid_cols: u32,
    pub atlas_px: u32,
    pub atlas_rgba: Arc<Vec<u8>>,
    pub atlas_png_bytes: Vec<u8>,
    pub atlas_meta_bytes: Vec<u8>,
    pub atlas_version: u64,
    pub atlas_source: String,
    pub atlas_is_fallback: bool,
    pub atlas_loading: Arc<std::sync::atomic::AtomicBool>,
    pub allow_auto_mc_jar: bool,
    pub base_diagnostics: crate::base_atlas::AtlasDiagnostics,
    pub mod_cache_hit: bool,
    mod_diagnostics: ModDiagSummary,
    pub mods: Vec<LoadedModInfo>,
    pub blocks: BTreeMap<String, ModBlockEntry>,
    pub custom_heads: BTreeMap<String, RegisteredCustomHead>,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn prettify_id(local: &str) -> String {
    local
        .split('_')
        .filter(|s| !s.is_empty())
        .map(|w| {
            let mut ch = w.chars();
            match ch.next() {
                Some(first) => first.to_uppercase().collect::<String>() + ch.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn sanitize_jar_filename(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mod.jar");
    let clean: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.to_lowercase().ends_with(".jar") || clean.to_lowercase().ends_with(".zip") {
        clean
    } else {
        format!("{}.jar", clean)
    }
}

/// Decode arbitrary mod PNG texture bytes into a crisp 16×16 RGBA tile (crops animated strip top frame when `.mcmeta`
/// is present or 16px-wide strip; preserves non-animated `>=32px` UV sprite sheets for crisp sub-tile cropping!).
/// Returns `(tile_1024, avg_rgb, has_cutout, has_semi_trans, hi_res_img_opt)`.
type DecodedModTile = ([u8; 1024], [u8; 3], bool, bool, Option<image::RgbaImage>);

fn decode_mod_png_tile(bytes: &[u8], is_icon: bool, has_mcmeta: bool) -> Option<DecodedModTile> {
    let img = crate::io_guard::decode_image_texture(bytes)
        .ok()?
        .to_rgba8();
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    // Crop animated vertical strips ONLY when .mcmeta exists OR classic 16px-wide flipbook strip!
    let cropped = if !is_icon && h >= w * 2 && (h % w == 0) && (has_mcmeta || w == 16) {
        image::imageops::crop_imm(&img, 0, 0, w, w).to_image()
    } else {
        img
    };
    let (cw, ch) = cropped.dimensions();
    let hi_res = if !is_icon && (cw >= 32 || ch >= 32) && cw <= 1024 && ch <= 1024 {
        Some(cropped.clone())
    } else {
        None
    };
    let resized = if (cw, ch) == (16, 16) {
        cropped
    } else {
        let filt = if is_icon && cw >= 32 {
            image::imageops::FilterType::Triangle
        } else {
            image::imageops::FilterType::Nearest
        };
        image::imageops::resize(&cropped, 16, 16, filt)
    };
    let raw = resized.as_raw();
    let mut tile = [0u8; 1024];
    tile.copy_from_slice(&raw[..1024]);

    let (rgb, has_cutout, has_semi_trans) = analyze_tile_rgba(&tile);
    Some((tile, rgb, has_cutout, has_semi_trans, hi_res))
}

fn analyze_tile_rgba(tile: &[u8; 1024]) -> ([u8; 3], bool, bool) {
    let mut sr = 0u64;
    let mut sg = 0u64;
    let mut sb = 0u64;
    let mut opaque_cnt = 0u64;
    let mut low_alpha_cnt = 0u64;
    let mut semi_alpha_cnt = 0u64;
    for px in tile.as_chunks::<4>().0 {
        if px[3] >= 32 {
            sr += px[0] as u64;
            sg += px[1] as u64;
            sb += px[2] as u64;
            opaque_cnt += 1;
            if px[3] <= 235 {
                semi_alpha_cnt += 1;
            }
        } else {
            low_alpha_cnt += 1;
        }
    }
    let rgb = match (
        sr.checked_div(opaque_cnt),
        sg.checked_div(opaque_cnt),
        sb.checked_div(opaque_cnt),
    ) {
        (Some(r), Some(g), Some(b)) => [r as u8, g as u8, b as u8],
        _ => [160, 160, 160],
    };
    let has_cutout = low_alpha_cnt >= 8;
    let has_semi_trans = semi_alpha_cnt >= 16;
    (rgb, has_cutout, has_semi_trans)
}

/// Crop a sub-UV rectangle `[u_min, v_min, u_max, v_max]` (in `0..1`) out of a high-resolution (`>=32px`) mod PNG
/// into a crisp 16×16 RGBA tile so furniture/architectural UV sprite sheets stay razor sharp!
fn crop_hi_res_subtile(
    img: &image::RgbaImage,
    u_min: f32,
    v_min: f32,
    u_max: f32,
    v_max: f32,
) -> Option<([u8; 1024], bool, bool)> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let x0 = ((u_min.clamp(0.0, 1.0) * w as f32).floor() as u32).min(w.saturating_sub(1));
    let y0 = ((v_min.clamp(0.0, 1.0) * h as f32).floor() as u32).min(h.saturating_sub(1));
    let x1 = ((u_max.clamp(0.0, 1.0) * w as f32).ceil() as u32).clamp(x0 + 1, w);
    let y1 = ((v_max.clamp(0.0, 1.0) * h as f32).ceil() as u32).clamp(y0 + 1, h);
    let sub = image::imageops::crop_imm(img, x0, y0, x1 - x0, y1 - y0).to_image();
    let resized = if sub.dimensions() == (16, 16) {
        sub
    } else {
        image::imageops::resize(&sub, 16, 16, image::imageops::FilterType::Nearest)
    };
    let mut tile = [0u8; 1024];
    tile.copy_from_slice(&resized.as_raw()[..1024]);
    let (_, has_cutout, has_semi_trans) = analyze_tile_rgba(&tile);
    Some((tile, has_cutout, has_semi_trans))
}

/// Extract mod metadata, exact loader (`neoforge` vs `forge`, including 1.20.1 NeoForge inside `mods.toml`!),
/// and Minecraft `versionRange` from Forge/NeoForge `mods.toml` / `neoforge.mods.toml`.
fn parse_mods_toml_meta(
    toml_str: &str,
    is_neoforge_file: bool,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
) {
    let mut mod_id = None;
    let mut name = None;
    let mut ver = None;
    let mut mc_range = None;
    let mut detected_neoforge = is_neoforge_file;

    #[derive(PartialEq)]
    enum Sec {
        None,
        Mods,
        Dep,
    }
    let mut sec = Sec::None;
    let mut cur_dep_id = String::new();
    let mut cur_dep_range = String::new();

    let flush_dep = |dep_id: &str, dep_range: &str, nf: &mut bool, mcr: &mut Option<String>| {
        let low = dep_id.to_lowercase();
        if low == "neoforge" {
            *nf = true;
        }
        if low == "minecraft" && !dep_range.is_empty() && mcr.is_none() {
            *mcr = Some(dep_range.to_string());
        }
    };

    for raw_line in toml_str.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            if sec == Sec::Dep {
                flush_dep(
                    &cur_dep_id,
                    &cur_dep_range,
                    &mut detected_neoforge,
                    &mut mc_range,
                );
                cur_dep_id.clear();
                cur_dep_range.clear();
            }
            if line.starts_with("[[mods]]") {
                sec = Sec::Mods;
            } else if line.starts_with("[[dependencies") {
                sec = Sec::Dep;
            } else {
                sec = Sec::None;
            }
            continue;
        }
        if let Some(eq) = line.find('=') {
            let k = line[..eq].trim();
            let v = line[eq + 1..]
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .to_string();
            if v.is_empty() || v.starts_with("${") {
                continue;
            }
            match sec {
                Sec::Mods => match k {
                    "modId" if mod_id.is_none() => mod_id = Some(v),
                    "displayName" if name.is_none() => name = Some(v),
                    "version" if ver.is_none() => ver = Some(v),
                    _ => {}
                },
                Sec::Dep => match k {
                    "modId" => cur_dep_id = v,
                    "versionRange" => cur_dep_range = v,
                    _ => {}
                },
                Sec::None => {
                    if k == "modLoader" && v.to_lowercase().contains("neoforge") {
                        detected_neoforge = true;
                    }
                }
            }
        }
    }
    if sec == Sec::Dep {
        flush_dep(
            &cur_dep_id,
            &cur_dep_range,
            &mut detected_neoforge,
            &mut mc_range,
        );
    }
    let loader = if detected_neoforge {
        "neoforge".to_string()
    } else {
        "forge".to_string()
    };
    (mod_id, name, ver, loader, mc_range)
}

fn normalize_res_loc(raw: &str, default_ns: &str) -> (String, String) {
    let s = raw.trim();
    if let Some(colon) = s.find(':') {
        (s[..colon].to_lowercase(), s[colon + 1..].to_string())
    } else {
        (default_ns.to_lowercase(), s.to_string())
    }
}

/// Parse valid blockstate properties & default model reference from MC blockstate JSON.
type ParsedBlockstate = (BTreeMap<String, Vec<String>>, Option<(String, String)>);

fn parse_blockstate_json(val: &Value, default_ns: &str) -> ParsedBlockstate {
    let mut prop_sets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut first_model: Option<(String, String)> = None;

    let extract_model = |v: &Value| -> Option<(String, String)> {
        if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
            return Some(normalize_res_loc(m, default_ns));
        }
        if let Some(arr) = v.as_array() {
            for item in arr {
                if let Some(m) = item.get("model").and_then(|x| x.as_str()) {
                    return Some(normalize_res_loc(m, default_ns));
                }
            }
        }
        None
    };

    if let Some(vars) = val.get("variants").and_then(|v| v.as_object()) {
        // Prefer empty "" or "facing=north" default variant for visual model lookup
        if let Some(v0) = vars.get("") {
            first_model = extract_model(v0);
        }
        for (k, v) in vars {
            if (first_model.is_none()
                || k == "facing=north"
                || k.contains("half=bottom,shape=straight"))
                && let Some(m) = extract_model(v)
            {
                first_model = Some(m);
            }
            if !k.is_empty() {
                for kv in k.split(',') {
                    if let Some(eq) = kv.find('=') {
                        let pk = kv[..eq].trim();
                        let pv = kv[eq + 1..].trim();
                        if !pk.is_empty() && !pv.is_empty() {
                            prop_sets
                                .entry(pk.to_string())
                                .or_default()
                                .insert(pv.to_string());
                        }
                    }
                }
            }
        }
    }

    if let Some(mp) = val.get("multipart").and_then(|v| v.as_array()) {
        for part in mp {
            if first_model.is_none()
                && let Some(app) = part.get("apply")
            {
                first_model = extract_model(app);
            }
            if let Some(when) = part.get("when").and_then(|w| w.as_object()) {
                for (k, v) in when {
                    if k == "OR" || k == "AND" {
                        if let Some(arr) = v.as_array() {
                            for sub in arr {
                                if let Some(so) = sub.as_object() {
                                    for (sk, sv) in so {
                                        let s = match sv {
                                            Value::String(st) => st.clone(),
                                            Value::Bool(b) => b.to_string(),
                                            Value::Number(n) => n.to_string(),
                                            _ => continue,
                                        };
                                        for opt in s.split('|') {
                                            prop_sets
                                                .entry(sk.clone())
                                                .or_default()
                                                .insert(opt.trim().to_string());
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        let s = match v {
                            Value::String(st) => st.clone(),
                            Value::Bool(b) => b.to_string(),
                            Value::Number(n) => n.to_string(),
                            _ => continue,
                        };
                        for opt in s.split('|') {
                            prop_sets
                                .entry(k.clone())
                                .or_default()
                                .insert(opt.trim().to_string());
                        }
                    }
                }
            }
        }
    }

    // Multipart `when` clauses frequently only mention active states ("true", "low", "tall", "chain", "other_post").
    // Complete the implicit inactive state ("false" / "none") so downstream resolvers & AI know all legal values!
    for vals in prop_sets.values_mut() {
        let has_true = vals.contains("true");
        let has_false = vals.contains("false");
        if has_true && !has_false && vals.len() == 1 {
            vals.insert("false".to_string());
        } else if (vals.contains("low")
            || vals.contains("tall")
            || vals.contains("chain")
            || vals.contains("other_post"))
            && !vals.contains("none")
        {
            vals.insert("none".to_string());
        }
    }

    let props: BTreeMap<String, Vec<String>> = prop_sets
        .into_iter()
        .map(|(k, s)| (k, s.into_iter().collect()))
        .collect();
    (props, first_model)
}

fn infer_shape_hint(
    local: &str,
    parents: &[String],
    props: &BTreeMap<String, Vec<String>>,
    custom_3d_prop: bool,
) -> String {
    let all_p = parents.join(" ").to_lowercase();
    let has_4dir = props.contains_key("north")
        && props.contains_key("south")
        && props.contains_key("east")
        && props.contains_key("west");
    let has_wall_vals = props
        .get("north")
        .is_some_and(|v| v.iter().any(|s| s == "low" || s == "tall"));
    let has_stair_shape = props.contains_key("facing")
        && props.get("shape").is_some_and(|v| {
            v.iter().any(|s| s == "inner_left") && v.iter().any(|s| s == "outer_left")
        });

    if local.ends_with("_stairs")
        || all_p.contains("stairs")
        || (has_stair_shape && (local.contains("roof") || all_p.contains("roof")))
    {
        "stairs".into()
    } else if local.ends_with("_slab") || all_p.contains("slab") {
        "slab".into()
    } else if has_wall_vals || local.ends_with("_wall") || all_p.contains("template_wall") {
        "wall".into()
    } else if local.ends_with("_fence_gate")
        || all_p.contains("fence_gate")
        || local.ends_with("_gate")
    {
        "fence_gate".into()
    } else if local.ends_with("_fence")
        || local.ends_with("_hedge")
        || local.ends_with("_balcony")
        || local.ends_with("_railing")
        || local.ends_with("_balustrade")
        || local.ends_with("_palisade")
        || all_p.contains("fence")
    {
        "fence".into()
    } else if local.ends_with("_pane")
        || local.ends_with("_bars")
        || local.ends_with("_grate")
        || local.ends_with("_lattice")
        || all_p.contains("pane")
        || (has_4dir && (local.contains("window") || local.contains("glass")))
    {
        "pane".into()
    } else if local.ends_with("_door") || all_p.contains("block/door") {
        "door".into()
    } else if local.ends_with("_trapdoor") || all_p.contains("trapdoor") {
        "trapdoor".into()
    } else if local.ends_with("_lantern") || local.contains("chandelier") || local.contains("_lamp")
    {
        if custom_3d_prop {
            "cross_plant".into()
        } else {
            "lantern".into()
        }
    } else if local.ends_with("_chain") {
        "chain".into()
    } else if local.ends_with("_carpet") || local.ends_with("_rug") {
        "carpet".into()
    } else if local.ends_with("_torch") || local.ends_with("_candle") {
        "torch".into()
    } else if local.ends_with("_sign") {
        "sign".into()
    } else if local.ends_with("_banner") {
        "banner".into()
    } else if local.ends_with("_bed") && !custom_3d_prop {
        "bed".into()
    } else if all_p.contains("block/cross")
        || all_p.contains("tinted_cross")
        || local.ends_with("_sapling")
        || local.ends_with("_flower")
        || custom_3d_prop
    {
        "cross_plant".into()
    } else {
        "full_cube".into()
    }
}

fn color_bucket_matches(rgb: [u8; 3], bucket: &str) -> bool {
    let (r, g, b) = (rgb[0] as f32, rgb[1] as f32, rgb[2] as f32);
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let sat = if max_c > 1.0 {
        (max_c - min_c) / max_c
    } else {
        0.0
    };
    match bucket.trim().to_lowercase().as_str() {
        "white" | "light" | "pale" => lum >= 185.0 && sat < 0.25,
        "gray" | "grey" | "stone" => (75.0..185.0).contains(&lum) && sat < 0.22,
        "dark" | "black" => lum < 75.0,
        "red" | "crimson" => r > g * 1.25 && r > b * 1.25 && r >= 80.0,
        "orange" | "copper" => r > 130.0 && g >= 65.0 && g < r * 0.85 && b < g * 0.75,
        "yellow" | "gold" | "brass" => {
            r > 140.0 && g > 120.0 && b < g * 0.72 && (r - g).abs() < 65.0
        }
        "brown" | "wood" => r > g && g >= b && (45.0..155.0).contains(&lum) && sat >= 0.18,
        "green" => g > r * 1.1 && g > b * 1.1 && g >= 60.0,
        "cyan" | "teal" | "turquoise" => g > r * 1.15 && b > r * 1.15 && (g - b).abs() < 60.0,
        "blue" => b > r * 1.2 && b > g * 1.05 && b >= 70.0,
        "purple" | "magenta" | "pink" => r > g * 1.15 && b > g * 1.10,
        _ => true,
    }
}

impl ModRegistry {
    /// Load base atlas via clean-room procedural synthesis or local user Minecraft `.jar`/cache,
    /// then automatically reload every persisted `.jar` in `<mods_dir>/`!
    pub fn init(assets_dir: PathBuf, mods_dir: PathBuf) -> Self {
        let allow_auto = std::env::var("OURANIX_NO_AUTO_MC_JAR")
            .map(|v| v.trim() != "1" && !v.eq_ignore_ascii_case("true"))
            .unwrap_or(true);
        Self::init_with_auto_mc_jar(assets_dir, mods_dir, allow_auto)
    }

    /// Safe-mode initializer: uses clean-room/cached base atlas only and skips loading third-party
    /// mod JARs, custom resource packs, and persisted custom player heads so corrupted extensions
    /// can never prevent server boot.
    pub fn init_safe_mode(assets_dir: PathBuf, mods_dir: PathBuf) -> Self {
        Self::init_inner(assets_dir, mods_dir, false, true)
    }

    /// Explicit `allow_auto_mc_jar` initializer (allows deterministic unit tests without mutating env vars).
    pub fn init_with_auto_mc_jar(
        assets_dir: PathBuf,
        mods_dir: PathBuf,
        allow_auto_mc_jar: bool,
    ) -> Self {
        Self::init_inner(assets_dir, mods_dir, allow_auto_mc_jar, false)
    }

    fn init_inner(
        assets_dir: PathBuf,
        mods_dir: PathBuf,
        allow_auto_mc_jar: bool,
        skip_extensions: bool,
    ) -> Self {
        let _ = fs::create_dir_all(&mods_dir);
        let loaded =
            crate::base_atlas::load_or_synthesize_base_atlas_ex(&assets_dir, allow_auto_mc_jar);

        let root_parent = mods_dir.parent().unwrap_or_else(|| Path::new("."));
        let resourcepacks_dir = root_parent.join("resourcepacks");
        let library_dir = root_parent.join("library");
        let client_jars_dir = loaded.client_jars_dir.clone();
        let _ = fs::create_dir_all(&resourcepacks_dir);
        let _ = fs::create_dir_all(&client_jars_dir);

        let mut reg = Self {
            assets_dir,
            mods_dir: mods_dir.clone(),
            resourcepacks_dir: resourcepacks_dir.clone(),
            library_dir: library_dir.clone(),
            client_jars_dir,
            tile_px: loaded.tile_px,
            tiles: loaded.base_tiles.clone(),
            base_tiles: loaded.base_tiles,
            vanilla_block_tiles: loaded.vanilla_block_tiles,
            base_meta_json: loaded.base_meta_json,
            tex_key_to_tile: HashMap::new(),
            animated_mod_tiles: HashMap::new(),
            active_resource_pack: None,
            grid_cols: loaded.grid_cols,
            atlas_px: loaded.atlas_px,
            atlas_rgba: Arc::new(loaded.atlas_rgba),
            atlas_png_bytes: loaded.atlas_png_bytes,
            atlas_meta_bytes: loaded.meta_str.into_bytes(),
            atlas_version: 1,
            atlas_source: loaded.source_label,
            atlas_is_fallback: loaded.is_procedural_fallback,
            atlas_loading: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            allow_auto_mc_jar,
            base_diagnostics: loaded.diagnostics,
            mod_cache_hit: false,
            mod_diagnostics: ModDiagSummary::default(),
            mods: Vec::new(),
            blocks: BTreeMap::new(),
            custom_heads: BTreeMap::new(),
        };

        if skip_extensions {
            reg.refresh_anim_pack();
            return reg;
        }

        // Auto-load persisted mod .jar files from <root>/mods/ with size+mtime+SHA-256 disk cache!
        let mut any_loaded = false;
        let jar_fps = Self::collect_mod_jar_fingerprints(&mods_dir);
        if !jar_fps.is_empty() {
            if reg.try_load_mod_disk_cache(&jar_fps) {
                reg.mod_cache_hit = true;
                any_loaded = !reg.mods.is_empty() || !reg.blocks.is_empty();
            } else {
                for fp in &jar_fps {
                    if let Ok(resolved) =
                        crate::io_guard::resolve_confined_existing_file(&mods_dir, &fp.filename)
                        && let Ok(bytes) = crate::io_guard::read_file_bounded(
                            &resolved,
                            crate::io_guard::MAX_MOD_JAR_BYTES,
                            "persisted mod jar",
                        )
                        && reg.ingest_jar_internal(&bytes, &fp.filename).is_ok()
                    {
                        any_loaded = true;
                    }
                }
                reg.save_mod_disk_cache(&jar_fps);
            }
        }
        // Auto-restore last active Resource Pack if persisted in <root>/resourcepacks/active.txt!
        let active_marker = resourcepacks_dir.join("active.txt");
        if let Ok(act_fn) = fs::read_to_string(&active_marker) {
            let act_fn = act_fn.trim();
            if !act_fn.is_empty()
                && let Ok(zp) =
                    crate::io_guard::resolve_confined_existing_file(&resourcepacks_dir, act_fn)
                && let Ok(bytes) = crate::io_guard::read_file_bounded(
                    &zp,
                    crate::io_guard::MAX_RESOURCE_PACK_BYTES,
                    "active resource pack",
                )
            {
                let max_tpx = reg.max_safe_tile_px();
                if let Ok(ov) = crate::resource_pack::parse_resource_pack_zip(
                    &bytes,
                    act_fn,
                    &reg.vanilla_block_tiles,
                    reg.base_tiles.len(),
                    max_tpx,
                ) {
                    reg.active_resource_pack = Some(ov);
                    any_loaded = true;
                }
            }
        }
        // Auto-load persisted AI-painted custom player heads from <root>/library/custom_heads/*.json!
        for def in crate::custom_heads::load_persisted_custom_heads(&library_dir) {
            if reg.ingest_custom_head_tiles_internal(def).is_ok() {
                any_loaded = true;
            }
        }
        if any_loaded {
            reg.rebuild_packed_atlas();
        } else {
            reg.refresh_anim_pack();
        }
        reg
    }

    /// Explicit backend atlas mode: `"vanilla_jar"` or `"procedural_fallback"`.
    pub fn atlas_mode(&self) -> &'static str {
        if self.atlas_is_fallback && self.active_resource_pack.is_none() {
            "procedural_fallback"
        } else {
            "vanilla_jar"
        }
    }

    /// Merged structured diagnostics covering vanilla client `.jar` extraction, disk cache hits,
    /// missing textures, unsupported mod model syntax, and fallback block lists.
    pub fn atlas_diagnostics(&self) -> crate::base_atlas::AtlasDiagnostics {
        let mut d = self.base_diagnostics.clone();
        d.atlas_mode = self.atlas_mode().to_string();
        d.mod_cache_hit = self.mod_cache_hit;

        let cap = crate::base_atlas::MAX_DIAGNOSTIC_SAMPLES;
        let merge_with_mod_priority = |base_list: &mut Vec<String>, mod_list: &[String]| {
            if mod_list.is_empty() {
                return;
            }
            let mut merged = Vec::with_capacity(cap);
            for item in mod_list.iter().take(cap / 2) {
                if !merged.contains(item) {
                    merged.push(item.clone());
                }
            }
            for item in base_list.iter() {
                if merged.len() >= cap {
                    break;
                }
                if !merged.contains(item) {
                    merged.push(item.clone());
                }
            }
            *base_list = merged;
        };

        d.missing_texture_count = d
            .missing_texture_count
            .saturating_add(self.mod_diagnostics.missing_texture_count);
        merge_with_mod_priority(
            &mut d.missing_textures,
            &self.mod_diagnostics.missing_textures,
        );

        d.unsupported_model_count = d
            .unsupported_model_count
            .saturating_add(self.mod_diagnostics.unsupported_model_count);
        merge_with_mod_priority(
            &mut d.unsupported_model_syntax,
            &self.mod_diagnostics.unsupported_model_syntax,
        );

        d.fallback_block_count = d
            .fallback_block_count
            .saturating_add(self.mod_diagnostics.fallback_block_count);
        merge_with_mod_priority(
            &mut d.fallback_blocks,
            &self.mod_diagnostics.fallback_blocks,
        );

        d
    }

    fn collect_mod_jar_fingerprints(mods_dir: &Path) -> Vec<ModJarFingerprint> {
        let Ok(rd) = fs::read_dir(mods_dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
            .filter(|name| {
                Path::new(name)
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|e| matches!(e.to_ascii_lowercase().as_str(), "jar" | "zip"))
                    .unwrap_or(false)
            })
            .collect();
        names.sort();
        let mut out = Vec::with_capacity(names.len());
        for fname in names {
            if let Ok(resolved) = crate::io_guard::resolve_confined_existing_file(mods_dir, &fname)
                && let Some((size, mtime, sha256)) =
                    crate::base_atlas::file_size_mtime_sha256(&resolved)
            {
                out.push(ModJarFingerprint {
                    filename: fname,
                    size,
                    mtime,
                    sha256,
                });
            }
        }
        out
    }

    fn try_load_mod_disk_cache(&mut self, expected_fps: &[ModJarFingerprint]) -> bool {
        let idx_path = self.mods_dir.join(MOD_CACHE_INDEX_FILE);
        let tiles_path = self.mods_dir.join(MOD_CACHE_TILES_FILE);
        let Ok(idx_bytes) = fs::read(&idx_path) else {
            return false;
        };
        let Ok(cache) = serde_json::from_slice::<ModDiskCacheIndex>(&idx_bytes) else {
            return false;
        };
        if cache.version != MOD_CACHE_SCHEMA_VERSION
            || cache.base_tile_count != self.base_tiles.len()
            || cache.jar_fingerprints != expected_fps
        {
            return false;
        }
        let expected_tile_bytes = cache.mod_tile_count.saturating_mul(1024);
        let Ok(tile_bytes) = fs::read(&tiles_path) else {
            return false;
        };
        if tile_bytes.len() != expected_tile_bytes {
            return false;
        }
        let mut mod_tiles: Vec<[u8; 1024]> = Vec::with_capacity(cache.mod_tile_count);
        for chunk in tile_bytes.as_chunks::<1024>().0 {
            mod_tiles.push(*chunk);
        }

        self.tiles = self.base_tiles.clone();
        self.tiles.extend(mod_tiles);
        self.tex_key_to_tile = cache.tex_key_to_tile;
        self.animated_mod_tiles = cache.animated_mod_tiles.into_iter().collect();
        self.mods = cache.mods;
        let mut blocks = cache.blocks;
        for (id, mdef) in cache.compiled_models {
            if let Some(entry) = blocks.get_mut(&id) {
                entry.model_def = Some(Arc::new(mdef));
            }
        }
        self.blocks = blocks;
        self.mod_diagnostics = cache.mod_diagnostics;
        true
    }

    fn invalidate_mod_disk_cache(&self) {
        let _ = fs::remove_file(self.mods_dir.join(MOD_CACHE_INDEX_FILE));
        let _ = fs::remove_file(self.mods_dir.join(MOD_CACHE_TILES_FILE));
    }

    fn save_mod_disk_cache(&self, jar_fps: &[ModJarFingerprint]) {
        // Only write direct tile slice cache when custom heads are not interleaved into `self.tiles`.
        if !self.custom_heads.is_empty() {
            self.invalidate_mod_disk_cache();
            return;
        }
        if jar_fps.is_empty() {
            self.invalidate_mod_disk_cache();
            return;
        }
        let base_n = self.base_tiles.len();
        if self.tiles.len() < base_n {
            return;
        }
        let mod_tile_slice = &self.tiles[base_n..];
        let mut raw_tiles = Vec::with_capacity(mod_tile_slice.len() * 1024);
        for t in mod_tile_slice {
            raw_tiles.extend_from_slice(t);
        }
        let compiled_models: Vec<(String, crate::mod_models::ModBlockModelDef)> = self
            .blocks
            .iter()
            .filter_map(|(id, b)| b.model_def.as_ref().map(|m| (id.clone(), (**m).clone())))
            .collect();
        let cache = ModDiskCacheIndex {
            version: MOD_CACHE_SCHEMA_VERSION,
            base_tile_count: base_n,
            jar_fingerprints: jar_fps.to_vec(),
            mod_tile_count: mod_tile_slice.len(),
            tex_key_to_tile: self.tex_key_to_tile.clone(),
            animated_mod_tiles: self
                .animated_mod_tiles
                .iter()
                .map(|(&k, v)| (k, v.clone()))
                .collect(),
            mods: self.mods.clone(),
            blocks: self.blocks.clone(),
            compiled_models,
            mod_diagnostics: self.mod_diagnostics.clone(),
        };
        let Ok(idx_bytes) = serde_json::to_vec(&cache) else {
            return;
        };
        let _ = fs::create_dir_all(&self.mods_dir);
        let _ = crate::projects::write_file_atomic(
            &self.mods_dir.join(MOD_CACHE_TILES_FILE),
            &raw_tiles,
            false,
        );
        let _ = crate::projects::write_file_atomic(
            &self.mods_dir.join(MOD_CACHE_INDEX_FILE),
            &idx_bytes,
            false,
        );
    }

    /// Allocate or reuse 6 (+ optional 6 hat) 16×16 tiles inside `self.tiles` for a `CustomHeadDef`.
    fn ingest_custom_head_tiles_internal(
        &mut self,
        def: crate::custom_heads::CustomHeadDef,
    ) -> Result<RegisteredCustomHead, String> {
        let faces = def.decode_faces()?;
        let hats = def.decode_hat_faces();
        let existing_base = self.custom_heads.get(&def.id).map(|e| e.face_tiles);
        let existing_hat = self.custom_heads.get(&def.id).and_then(|e| e.hat_tiles);

        let mut face_tiles = [0u16; 6];
        for i in 0..6 {
            let tile16 = crate::custom_heads::face_8x8_to_tile_16x16(&faces[i]);
            if let Some(prev) = existing_base {
                let idx = prev[i] as usize;
                if idx < self.tiles.len() {
                    self.tiles[idx] = tile16;
                    face_tiles[i] = prev[i];
                    continue;
                }
            }
            if self.tiles.len() >= 65_000 {
                return Err("Dynamic atlas tile capacity reached (65000 tiles)".into());
            }
            let tid = self.tiles.len() as u16;
            self.tiles.push(tile16);
            face_tiles[i] = tid;
        }

        let (hat_tiles, hat_masks) = if let Some(ref hf) = hats {
            let mut ht = [0u16; 6];
            for i in 0..6 {
                let tile16 = crate::custom_heads::face_8x8_to_tile_16x16(&hf[i]);
                if let Some(prev) = existing_hat {
                    let idx = prev[i] as usize;
                    if idx < self.tiles.len() {
                        self.tiles[idx] = tile16;
                        ht[i] = prev[i];
                        continue;
                    }
                }
                if self.tiles.len() >= 65_000 {
                    return Err("Dynamic atlas tile capacity reached (65000 tiles)".into());
                }
                let tid = self.tiles.len() as u16;
                self.tiles.push(tile16);
                ht[i] = tid;
            }
            (Some(ht), Some(crate::custom_heads::compute_hat_masks(hf)))
        } else {
            (None, None)
        };

        let entry = RegisteredCustomHead {
            def,
            face_tiles,
            hat_tiles,
            hat_masks,
        };
        self.custom_heads
            .insert(entry.def.id.clone(), entry.clone());
        Ok(entry)
    }

    /// Register (or update) an AI-painted / preset / skin-imported custom player head!
    /// Saves official 64×64 Minecraft Skin PNG + JSON into `<root>/library/custom_heads/`,
    /// packs dynamic 16×16 atlas tiles, and reloads GPU Vulkan/DX12/Metal atlas immediately!
    pub fn register_custom_head(
        &mut self,
        mut def: crate::custom_heads::CustomHeadDef,
        persist: bool,
    ) -> Result<RegisteredCustomHead, String> {
        if persist {
            let _ = crate::custom_heads::save_custom_head_to_disk(&mut def, &self.library_dir)?;
        }
        let entry = self.ingest_custom_head_tiles_internal(def)?;
        self.rebuild_packed_atlas();
        crate::gpu::reload_gpu_atlas(
            &self.atlas_rgba,
            self.grid_cols,
            self.tile_px,
            self.atlas_px,
        );
        Ok(entry)
    }

    /// Batch-ensure any missing custom heads (e.g. embedded in a `.ouranix` world or rehydrated from disk/Mojang skin)
    /// are registered in the live atlas with a single packed atlas rebuild + GPU atlas upload.
    /// Returns `true` iff at least one custom head was newly loaded into the atlas.
    pub fn ensure_custom_heads_loaded(
        &mut self,
        defs: Vec<crate::custom_heads::CustomHeadDef>,
        persist: bool,
    ) -> bool {
        let mut added = false;
        for mut def in defs {
            if def.id.is_empty() || self.custom_heads.contains_key(&def.id) {
                continue;
            }
            if persist {
                let _ = crate::custom_heads::save_custom_head_to_disk(&mut def, &self.library_dir);
            }
            if self.ingest_custom_head_tiles_internal(def).is_ok() {
                added = true;
            }
        }
        if added {
            self.rebuild_packed_atlas();
            crate::gpu::reload_gpu_atlas(
                &self.atlas_rgba,
                self.grid_cols,
                self.tile_px,
                self.atlas_px,
            );
        }
        added
    }

    fn max_safe_tile_px(&self) -> u32 {
        let n = self.tiles.len().max(1);
        let mut g: u32 = 32;
        while (g as usize) * (g as usize) < n && g < 256 {
            g *= 2;
        }
        // Cap final atlas at <= 4096px so WebGL2 + Vulkan/DX12/Metal stay 100% universally safe!
        (4096 / g.max(1)).clamp(16, 64)
    }

    /// Hot-swap a Minecraft Java Resource Pack `.zip` into the live atlas (Ouranix Studio + GPU Render Studio + GLB + HTML)!
    pub fn apply_resource_pack_bytes(
        &mut self,
        bytes: &[u8],
        raw_filename: &str,
    ) -> Result<crate::resource_pack::ResourcePackInfo, String> {
        let safe_fn = crate::resource_pack::sanitize_rp_filename(raw_filename);
        let max_tpx = self.max_safe_tile_px();
        let overlay = crate::resource_pack::parse_resource_pack_zip(
            bytes,
            &safe_fn,
            &self.vanilla_block_tiles,
            self.base_tiles.len(),
            max_tpx,
        )?;
        let info = overlay.info.clone();

        let _ = fs::create_dir_all(&self.resourcepacks_dir);
        let _ = fs::write(self.resourcepacks_dir.join(&safe_fn), bytes);
        let _ = fs::write(self.resourcepacks_dir.join("active.txt"), &safe_fn);

        self.active_resource_pack = Some(overlay);
        self.rebuild_packed_atlas();
        crate::gpu::reload_gpu_atlas(
            &self.atlas_rgba,
            self.grid_cols,
            self.tile_px,
            self.atlas_px,
        );
        Ok(info)
    }

    /// [STRICTLY OPT-IN] Paint bespoke AI block textures into an exportable Minecraft Java Resource Pack `.zip`,
    /// incrementally merging with `<root>/resourcepacks/<pack_name>.zip` unless `replace_pack=true`,
    /// and hot-activate it immediately across Ouranix Studio WebGL2 + GPU Render Studio + GLB/HTML!
    pub fn paint_ai_resource_pack(
        &mut self,
        args: &Value,
        mc_version: &str,
    ) -> Result<
        (
            crate::resource_pack::ResourcePackInfo,
            crate::resource_pack::PaintResourcePackReport,
            String,
        ),
        String,
    > {
        let raw_name = args
            .get("pack_name")
            .or_else(|| args.get("filename"))
            .or_else(|| args.get("name"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("ouranix_ai_custom_pack");
        let safe_fn = crate::resource_pack::sanitize_rp_filename(raw_name);
        let zip_path = self.resourcepacks_dir.join(&safe_fn);
        let replace_pack = args
            .get("replace_pack")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let existing = if !replace_pack && zip_path.is_file() {
            fs::read(&zip_path).ok()
        } else {
            None
        };

        let (zip_bytes, report) = crate::resource_pack::paint_ai_resource_pack_zip(
            args,
            existing.as_deref(),
            mc_version,
        )?;
        let info = self.apply_resource_pack_bytes(&zip_bytes, &report.pack_filename)?;
        let saved_path = self
            .resourcepacks_dir
            .join(&report.pack_filename)
            .to_string_lossy()
            .to_string();
        Ok((info, report, saved_path))
    }

    /// Switch to a previously uploaded Resource Pack `.zip` in `<root>/resourcepacks/`, or pass `""` to restore Vanilla!
    pub fn activate_saved_resource_pack(
        &mut self,
        filename: &str,
    ) -> Result<Option<crate::resource_pack::ResourcePackInfo>, String> {
        let clean = filename.trim();
        let marker = self.resourcepacks_dir.join("active.txt");
        if clean.is_empty() || clean.eq_ignore_ascii_case("vanilla") {
            self.active_resource_pack = None;
            let _ = fs::remove_file(&marker);
            self.rebuild_packed_atlas();
            crate::gpu::reload_gpu_atlas(
                &self.atlas_rgba,
                self.grid_cols,
                self.tile_px,
                self.atlas_px,
            );
            return Ok(None);
        }
        let safe_fn = crate::resource_pack::sanitize_rp_filename(clean);
        let zp = self.resourcepacks_dir.join(&safe_fn);
        let bytes =
            fs::read(&zp).map_err(|e| format!("未找到已保存的资源包 {}: {}", safe_fn, e))?;
        let max_tpx = self.max_safe_tile_px();
        let overlay = crate::resource_pack::parse_resource_pack_zip(
            &bytes,
            &safe_fn,
            &self.vanilla_block_tiles,
            self.base_tiles.len(),
            max_tpx,
        )?;
        let info = overlay.info.clone();
        let _ = fs::write(&marker, &safe_fn);
        self.active_resource_pack = Some(overlay);
        self.rebuild_packed_atlas();
        crate::gpu::reload_gpu_atlas(
            &self.atlas_rgba,
            self.grid_cols,
            self.tile_px,
            self.atlas_px,
        );
        Ok(Some(info))
    }

    pub fn delete_saved_resource_pack(&mut self, filename: &str) -> Result<bool, String> {
        let safe_fn = crate::resource_pack::sanitize_rp_filename(filename);
        let zp = self.resourcepacks_dir.join(&safe_fn);
        if !zp.is_file() {
            return Ok(false);
        }
        let _ = fs::remove_file(&zp);
        let was_active = self
            .active_resource_pack
            .as_ref()
            .map(|rp| rp.info.filename.eq_ignore_ascii_case(&safe_fn))
            .unwrap_or(false);
        if was_active {
            let _ = self.activate_saved_resource_pack("");
        }
        Ok(true)
    }

    pub fn list_resource_packs(&self) -> Value {
        let mut saved: Vec<Value> = Vec::new();
        let active_fn = self
            .active_resource_pack
            .as_ref()
            .map(|rp| rp.info.filename.clone())
            .unwrap_or_default();
        if let Ok(rd) = fs::read_dir(&self.resourcepacks_dir) {
            let mut entries: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|s| s.to_str())
                            .map(|e| e.eq_ignore_ascii_case("zip") || e.eq_ignore_ascii_case("jar"))
                            .unwrap_or(false)
                })
                .collect();
            entries.sort();
            for p in entries {
                let fname = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                let size_kb = fs::metadata(&p).map(|m| m.len() / 1024).unwrap_or(0);
                let is_active = !active_fn.is_empty() && active_fn.eq_ignore_ascii_case(&fname);
                saved.push(json!({
                    "filename": fname,
                    "size_kb": size_kb,
                    "active": is_active,
                }));
            }
        }
        json!({
            "active": self.active_resource_pack.as_ref().map(|rp| &rp.info),
            "atlas_source": self.atlas_source,
            "packs": saved,
            "tile_px": self.tile_px,
            "atlas_px": self.atlas_px,
            "atlas_grid_cols": self.grid_cols,
            "atlas_version": self.atlas_version,
        })
    }

    /// Import a mod `.jar` from raw bytes (persisting to `<root>/mods/<filename>` so it survives restarts!).
    pub fn import_jar_bytes(
        &mut self,
        bytes: &[u8],
        raw_filename: &str,
    ) -> Result<ModImportReport, String> {
        let t0 = std::time::Instant::now();
        let safe_fn = sanitize_jar_filename(raw_filename);
        let (mod_info, blocks_added, textures_added, custom_3d_models, sample_blocks) =
            self.ingest_jar_internal(bytes, &safe_fn)?;

        // Persist jar inside portable <root>/mods/
        let _ = fs::create_dir_all(&self.mods_dir);
        let dst = self.mods_dir.join(&safe_fn);
        let _ = fs::write(&dst, bytes);

        let jar_fps = Self::collect_mod_jar_fingerprints(&self.mods_dir);
        self.save_mod_disk_cache(&jar_fps);
        self.mod_cache_hit = false;

        self.rebuild_packed_atlas();
        crate::gpu::reload_gpu_atlas(
            &self.atlas_rgba,
            self.grid_cols,
            self.tile_px,
            self.atlas_px,
        );

        Ok(ModImportReport {
            mod_info,
            blocks_added,
            textures_added,
            custom_3d_models,
            total_mods: self.mods.len(),
            total_mod_blocks: self.blocks.len(),
            atlas_grid_cols: self.grid_cols,
            atlas_px: self.atlas_px,
            atlas_version: self.atlas_version,
            elapsed_ms: t0.elapsed().as_millis() as u64,
            sample_blocks,
        })
    }

    /// Import a single `.jar`/`.zip` file confined strictly inside `<root>/mods/`,
    /// or pass `"."` / `"*"` / `"mods"` to rescan all non-symlink `.jar`/`.zip` files inside `<root>/mods/`.
    ///
    /// Arbitrary filesystem paths, traversal (`..`), path separators, symlinks, and non-archive extensions
    /// are unconditionally rejected via `crate::io_guard::resolve_confined_existing_file`.
    pub fn import_from_local_path(
        &mut self,
        raw_path: &str,
    ) -> Result<Vec<ModImportReport>, String> {
        let clean = raw_path.trim().trim_matches('"').trim_matches('\'').trim();
        if clean.is_empty() {
            return Err("路径不能为空".into());
        }
        let _ = fs::create_dir_all(&self.mods_dir);

        if clean == "." || clean == "*" || clean.eq_ignore_ascii_case("mods") {
            let mut names: Vec<String> = fs::read_dir(&self.mods_dir)
                .map_err(|e| format!("无法读取模组目录 {}: {}", self.mods_dir.display(), e))?
                .flatten()
                .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
                .filter(|name| {
                    Path::new(name)
                        .extension()
                        .and_then(|s| s.to_str())
                        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "jar" | "zip"))
                        .unwrap_or(false)
                })
                .collect();
            names.sort();
            if names.is_empty() {
                return Err(format!(
                    "mods/ 目录下未找到任何 .jar/.zip 模组文件: {}",
                    self.mods_dir.display()
                ));
            }
            let mut reports = Vec::new();
            let mut any_ok = false;
            for fname in names {
                let Ok(resolved) =
                    crate::io_guard::resolve_confined_existing_file(&self.mods_dir, &fname)
                else {
                    continue;
                };
                if let Ok(bytes) = crate::io_guard::read_file_bounded(
                    &resolved,
                    crate::io_guard::MAX_MOD_JAR_BYTES,
                    "mod jar",
                ) {
                    let safe_fn = sanitize_jar_filename(&fname);
                    let t0 = std::time::Instant::now();
                    if let Ok((
                        mod_info,
                        blocks_added,
                        textures_added,
                        custom_3d_models,
                        sample_blocks,
                    )) = self.ingest_jar_internal(&bytes, &safe_fn)
                    {
                        any_ok = true;
                        reports.push(ModImportReport {
                            mod_info,
                            blocks_added,
                            textures_added,
                            custom_3d_models,
                            total_mods: self.mods.len(),
                            total_mod_blocks: self.blocks.len(),
                            atlas_grid_cols: self.grid_cols,
                            atlas_px: self.atlas_px,
                            atlas_version: self.atlas_version,
                            elapsed_ms: t0.elapsed().as_millis() as u64,
                            sample_blocks,
                        });
                    }
                }
            }
            if !any_ok {
                return Err(format!(
                    "目录 {} 中的 .jar 未解析出任何可用方块资产（可能全是纯代码前置库）",
                    self.mods_dir.display()
                ));
            }
            let jar_fps = Self::collect_mod_jar_fingerprints(&self.mods_dir);
            self.save_mod_disk_cache(&jar_fps);
            self.mod_cache_hit = false;
            self.rebuild_packed_atlas();
            crate::gpu::reload_gpu_atlas(
                &self.atlas_rgba,
                self.grid_cols,
                self.tile_px,
                self.atlas_px,
            );
            for r in &mut reports {
                r.atlas_grid_cols = self.grid_cols;
                r.atlas_px = self.atlas_px;
                r.atlas_version = self.atlas_version;
                r.total_mods = self.mods.len();
                r.total_mod_blocks = self.blocks.len();
            }
            return Ok(reports);
        }

        let resolved = crate::io_guard::resolve_confined_existing_file(&self.mods_dir, clean).map_err(|e| {
            format!(
                "模组 local_path 仅允许读取 mods/ 目录内的单个 .jar/.zip 文件（或传入 \".\" 扫描 mods/）；已拒绝 '{}': {}（请先放入 {} 或改用 HTTP 上传/拖拽导入）",
                clean,
                e,
                self.mods_dir.display()
            )
        })?;
        let is_archive = resolved
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| matches!(e.to_ascii_lowercase().as_str(), "jar" | "zip"))
            .unwrap_or(false);
        if !is_archive {
            return Err(format!(
                "仅允许导入 .jar 或 .zip 模组文件，已拒绝: {}",
                clean
            ));
        }
        let bytes = crate::io_guard::read_file_bounded(
            &resolved,
            crate::io_guard::MAX_MOD_JAR_BYTES,
            "mod jar",
        )
        .map_err(|e| format!("无法读取模组文件 {}: {}", clean, e))?;
        let fname = resolved
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("mod.jar");
        Ok(vec![self.import_jar_bytes(&bytes, fname)?])
    }

    /// Import a single `.zip`/`.jar` resource pack confined strictly inside `<root>/resourcepacks/`.
    pub fn import_resource_pack_from_local_path(
        &mut self,
        raw_path: &str,
    ) -> Result<crate::resource_pack::ResourcePackInfo, String> {
        let clean = raw_path.trim().trim_matches('"').trim_matches('\'').trim();
        if clean.is_empty() {
            return Err("资源包文件名不能为空".into());
        }
        let _ = fs::create_dir_all(&self.resourcepacks_dir);
        let resolved = crate::io_guard::resolve_confined_existing_file(&self.resourcepacks_dir, clean).map_err(|e| {
            format!(
                "资源包 local_path 仅允许读取 resourcepacks/ 目录内的单个 .zip/.jar 文件；已拒绝 '{}': {}（请先放入 {} 或改用 HTTP 上传/拖拽导入）",
                clean,
                e,
                self.resourcepacks_dir.display()
            )
        })?;
        let is_archive = resolved
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| matches!(e.to_ascii_lowercase().as_str(), "zip" | "jar"))
            .unwrap_or(false);
        if !is_archive {
            return Err(format!(
                "仅允许加载 .zip 或 .jar 资源包文件，已拒绝: {}",
                clean
            ));
        }
        let bytes = crate::io_guard::read_file_bounded(
            &resolved,
            crate::io_guard::MAX_RESOURCE_PACK_BYTES,
            "resource pack",
        )
        .map_err(|e| format!("无法读取资源包 {}: {}", clean, e))?;
        let fname = resolved
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("resourcepack.zip");
        self.apply_resource_pack_bytes(&bytes, fname)
    }

    /// Remove a loaded mod by `mod_id` or `filename` and cleanly rebuild the composite atlas!
    pub fn remove_mod(&mut self, target: &str) -> Result<bool, String> {
        let t_low = target.trim().to_lowercase();
        let removed: Vec<LoadedModInfo> = self
            .mods
            .iter()
            .filter(|m| m.mod_id.to_lowercase() == t_low || m.filename.to_lowercase() == t_low)
            .cloned()
            .collect();
        if removed.is_empty() {
            return Ok(false);
        }
        for m in &removed {
            let p = self.mods_dir.join(&m.filename);
            let _ = fs::remove_file(p);
        }
        // Rebuild cleanly from vanilla base + remaining persisted jars + persisted custom heads
        self.tiles = self.base_tiles.clone();
        self.tex_key_to_tile.clear();
        self.animated_mod_tiles.clear();
        self.mods.clear();
        self.blocks.clear();
        self.mod_diagnostics = ModDiagSummary::default();
        self.mod_cache_hit = false;
        let prev_heads: Vec<crate::custom_heads::CustomHeadDef> =
            self.custom_heads.values().map(|e| e.def.clone()).collect();
        self.custom_heads.clear();

        let jar_fps = Self::collect_mod_jar_fingerprints(&self.mods_dir);
        for fp in &jar_fps {
            if let Ok(resolved) =
                crate::io_guard::resolve_confined_existing_file(&self.mods_dir, &fp.filename)
                && let Ok(bytes) = crate::io_guard::read_file_bounded(
                    &resolved,
                    crate::io_guard::MAX_MOD_JAR_BYTES,
                    "persisted mod jar",
                )
            {
                let _ = self.ingest_jar_internal(&bytes, &fp.filename);
            }
        }
        self.save_mod_disk_cache(&jar_fps);
        for def in prev_heads {
            let _ = self.ingest_custom_head_tiles_internal(def);
        }
        self.rebuild_packed_atlas();
        crate::gpu::reload_gpu_atlas(
            &self.atlas_rgba,
            self.grid_cols,
            self.tile_px,
            self.atlas_px,
        );
        Ok(true)
    }

    fn ingest_jar_internal(
        &mut self,
        bytes: &[u8],
        filename: &str,
    ) -> Result<(LoadedModInfo, usize, usize, usize, Vec<Value>), String> {
        let mut zf = ZipArchive::new(Cursor::new(bytes))
            .map_err(|e| format!("无效的 .jar/.zip 模组文件 ({}): {}", filename, e))?;

        let mut mod_id: Option<String> = None;
        let mut mod_name: Option<String> = None;
        let mut mod_ver: Option<String> = None;
        let mut loader = "resource".to_string();
        let mut loaders_seen: BTreeSet<String> = BTreeSet::new();
        let mut mc_ver_range = String::new();
        let mut nested_jars: Vec<(String, Vec<u8>)> = Vec::new();

        // Indexed mod assets (non-minecraft namespaces)
        let mut blockstate_files: Vec<(String, String, Vec<u8>)> = Vec::new(); // (ns, local_block, json_bytes)
        let mut model_files: HashMap<String, Value> = HashMap::new(); // "ns:block/foo" -> json
        let mut tex_files: HashMap<String, Vec<u8>> = HashMap::new(); // "ns:block/foo" or "ns:models/foo" -> png bytes
        let mut tex_mcmeta: HashMap<String, Vec<u8>> = HashMap::new(); // "ns:block/foo" -> raw .png.mcmeta bytes
        let mut lang_en: HashMap<String, String> = HashMap::new();
        let mut lang_zh: HashMap<String, String> = HashMap::new();
        let mut block_tags: HashMap<String, BTreeSet<String>> = HashMap::new(); // "ns:block" -> tags
        let mut block_emissive_hint: HashSet<String> = HashSet::new(); // "ns:block" -> light > 0
        let mut namespaces_seen: BTreeSet<String> = BTreeSet::new();
        let mut zip_total_bytes: u64 = 0;

        for i in 0..zf.len() {
            let mut file = match zf.by_index(i) {
                Ok(f) => f,
                Err(_) => continue,
            };
            if file.is_dir() {
                continue;
            }
            let Ok(name) = file.name() else { continue };
            let name = name.replace('\\', "/");

            // 1. Mod metadata discovery (Fabric / Quilt / NeoForge / Forge across MC 1.20.1, 1.21.1, 1.21.11!)
            if name == "fabric.mod.json" {
                if let Ok(s) = crate::io_guard::read_zip_entry_string_bounded(
                    &mut file,
                    4 * 1024 * 1024,
                    &mut zip_total_bytes,
                    crate::io_guard::MAX_ZIP_TOTAL_BYTES,
                ) && let Ok(v) = serde_json::from_str::<Value>(&s)
                {
                    loaders_seen.insert("fabric".into());
                    if loader == "resource" {
                        loader = "fabric".into();
                    }
                    if mod_id.is_none()
                        && let Some(id) = v.get("id").and_then(|x| x.as_str())
                    {
                        mod_id = Some(id.to_lowercase());
                    }
                    if mod_name.is_none()
                        && let Some(nm) = v.get("name").and_then(|x| x.as_str())
                    {
                        mod_name = Some(nm.to_string());
                    }
                    if mod_ver.is_none()
                        && let Some(vr) = v.get("version").and_then(|x| x.as_str())
                    {
                        mod_ver = Some(vr.to_string());
                    }
                    if mc_ver_range.is_empty()
                        && let Some(dep_mc) = v.get("depends").and_then(|d| d.get("minecraft"))
                    {
                        if let Some(ms) = dep_mc.as_str() {
                            mc_ver_range = ms.to_string();
                        } else if let Some(arr) = dep_mc.as_array() {
                            let joined: Vec<&str> = arr.iter().filter_map(|x| x.as_str()).collect();
                            mc_ver_range = joined.join(" ");
                        }
                    }
                }
                continue;
            }
            if name == "quilt.mod.json" {
                if let Ok(s) = crate::io_guard::read_zip_entry_string_bounded(
                    &mut file,
                    4 * 1024 * 1024,
                    &mut zip_total_bytes,
                    crate::io_guard::MAX_ZIP_TOTAL_BYTES,
                ) && let Ok(v) = serde_json::from_str::<Value>(&s)
                {
                    loaders_seen.insert("quilt".into());
                    if loader == "resource" {
                        loader = "quilt".into();
                    }
                    if let Some(ql) = v.get("quilt_loader") {
                        if mod_id.is_none() {
                            mod_id = ql
                                .get("id")
                                .and_then(|x| x.as_str())
                                .map(|x| x.to_lowercase());
                        }
                        if mod_ver.is_none() {
                            mod_ver = ql
                                .get("version")
                                .and_then(|x| x.as_str())
                                .map(|x| x.to_string());
                        }
                        if mod_name.is_none() {
                            mod_name = ql
                                .get("metadata")
                                .and_then(|m| m.get("name"))
                                .and_then(|x| x.as_str())
                                .map(|x| x.to_string());
                        }
                    }
                }
                continue;
            }
            if name == "META-INF/neoforge.mods.toml" || name == "META-INF/mods.toml" {
                if let Ok(s) = crate::io_guard::read_zip_entry_string_bounded(
                    &mut file,
                    4 * 1024 * 1024,
                    &mut zip_total_bytes,
                    crate::io_guard::MAX_ZIP_TOTAL_BYTES,
                ) {
                    let (id, nm, vr, ld, mcr) = parse_mods_toml_meta(&s, name.contains("neoforge"));
                    loaders_seen.insert(ld.clone());
                    if loader == "resource" || ld == "neoforge" {
                        loader = ld;
                    }
                    if mod_id.is_none() && id.is_some() {
                        mod_id = id.map(|x| x.to_lowercase());
                    }
                    if mod_name.is_none() && nm.is_some() {
                        mod_name = nm;
                    }
                    if mod_ver.is_none() && vr.is_some() {
                        mod_ver = vr;
                    }
                    if mc_ver_range.is_empty()
                        && let Some(r) = mcr
                    {
                        mc_ver_range = r;
                    }
                }
                continue;
            }
            // Capture small Jar-in-Jar candidates (Forge/NeoForge/Fabric multiloader wrappers) just in case top-level has 0 blockstates
            if (name.starts_with("META-INF/jars/") || name.starts_with("META-INF/jarjar/"))
                && name.ends_with(".jar")
            {
                if let Ok(buf) = crate::io_guard::read_zip_entry_bounded(
                    &mut file,
                    crate::io_guard::MAX_ZIP_ENTRY_BYTES,
                    &mut zip_total_bytes,
                    crate::io_guard::MAX_ZIP_TOTAL_BYTES,
                ) {
                    nested_jars.push((name, buf));
                }
                continue;
            }

            // 2. Standard Minecraft data tags (`data/<ns>/tags/block(s)/<tag>.json`)
            if name.starts_with("data/")
                && name.ends_with(".json")
                && (name.contains("/tags/block/") || name.contains("/tags/blocks/"))
            {
                let tag_name = Path::new(&name)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                if !tag_name.is_empty()
                    && let Ok(s) = crate::io_guard::read_zip_entry_string_bounded(
                        &mut file,
                        4 * 1024 * 1024,
                        &mut zip_total_bytes,
                        crate::io_guard::MAX_ZIP_TOTAL_BYTES,
                    )
                    && let Ok(v) = serde_json::from_str::<Value>(&s)
                    && let Some(arr) = v.get("values").and_then(|x| x.as_array())
                {
                    for item in arr {
                        let id_s = item
                            .as_str()
                            .or_else(|| item.get("id").and_then(|x| x.as_str()))
                            .unwrap_or("");
                        if id_s.contains(':')
                            && !id_s.starts_with('#')
                            && !id_s.starts_with("minecraft:")
                        {
                            block_tags
                                .entry(id_s.to_lowercase())
                                .or_default()
                                .insert(tag_name.clone());
                        }
                    }
                }
                continue;
            }

            if !name.starts_with("assets/") {
                continue;
            }
            let rest = &name["assets/".len()..];
            let slash = match rest.find('/') {
                Some(idx) => idx,
                None => continue,
            };
            let ns = &rest[..slash];
            if ns.is_empty() || ns == "minecraft" || ns == "realms" {
                continue;
            }
            let sub = &rest[slash + 1..];

            // 3. Language files (`lang/en_us.json`, `lang/zh_cn.json`)
            if sub == "lang/en_us.json" || sub == "lang/zh_cn.json" {
                if let Ok(s) = crate::io_guard::read_zip_entry_string_bounded(
                    &mut file,
                    16 * 1024 * 1024,
                    &mut zip_total_bytes,
                    crate::io_guard::MAX_ZIP_TOTAL_BYTES,
                ) && let Ok(map) = serde_json::from_str::<HashMap<String, Value>>(&s)
                {
                    let dst = if sub.ends_with("zh_cn.json") {
                        &mut lang_zh
                    } else {
                        &mut lang_en
                    };
                    for (k, v) in map {
                        if let Some(st) = v.as_str() {
                            dst.insert(k, st.to_string());
                        }
                    }
                }
                continue;
            }

            // 4. Blockstates (`assets/<ns>/blockstates/<block>.json`)
            if let Some(bs_rel) = sub
                .strip_prefix("blockstates/")
                .and_then(|s| s.strip_suffix(".json"))
            {
                if let Ok(buf) = crate::io_guard::read_zip_entry_bounded(
                    &mut file,
                    4 * 1024 * 1024,
                    &mut zip_total_bytes,
                    crate::io_guard::MAX_ZIP_TOTAL_BYTES,
                ) {
                    namespaces_seen.insert(ns.to_lowercase());
                    blockstate_files.push((ns.to_lowercase(), bs_rel.to_lowercase(), buf));
                }
                continue;
            }

            // 5. Block models (`assets/<ns>/models/<path>.json`)
            if let Some(m_rel) = sub
                .strip_prefix("models/")
                .and_then(|s| s.strip_suffix(".json"))
            {
                if let Ok(s) = crate::io_guard::read_zip_entry_string_bounded(
                    &mut file,
                    4 * 1024 * 1024,
                    &mut zip_total_bytes,
                    crate::io_guard::MAX_ZIP_TOTAL_BYTES,
                ) && let Ok(v) = serde_json::from_str::<Value>(&s)
                {
                    model_files
                        .insert(format!("{}:{}", ns.to_lowercase(), m_rel.to_lowercase()), v);
                }
                continue;
            }

            // 6. Block, item & custom-model PNG textures (`assets/<ns>/textures/<path>.png` + `.png.mcmeta`)
            if let Some(m_rel) = sub
                .strip_prefix("textures/")
                .and_then(|s| s.strip_suffix(".png.mcmeta"))
            {
                if let Ok(mbuf) = crate::io_guard::read_zip_entry_bounded(
                    &mut file,
                    1024 * 1024,
                    &mut zip_total_bytes,
                    crate::io_guard::MAX_ZIP_TOTAL_BYTES,
                ) {
                    tex_mcmeta.insert(
                        format!("{}:{}", ns.to_lowercase(), m_rel.to_lowercase()),
                        mbuf,
                    );
                }
                continue;
            }
            if let Some(t_rel) = sub
                .strip_prefix("textures/")
                .and_then(|s| s.strip_suffix(".png"))
            {
                let low = t_rel.to_lowercase();
                let skip = low.starts_with("gui/")
                    || low.starts_with("font/")
                    || low.starts_with("mob_effect/")
                    || low.starts_with("particle/")
                    || low.starts_with("colormap/")
                    || low.starts_with("environment/")
                    || low.starts_with("map/")
                    || low.starts_with("painting/")
                    || low.starts_with("trims/");
                if !skip
                    && let Ok(buf) = crate::io_guard::read_zip_entry_bounded(
                        &mut file,
                        8 * 1024 * 1024,
                        &mut zip_total_bytes,
                        crate::io_guard::MAX_ZIP_TOTAL_BYTES,
                    )
                {
                    tex_files.insert(format!("{}:{}", ns.to_lowercase(), low), buf);
                }
                continue;
            }

            // 7. Custom descriptor JSONs (e.g. Decocraft `lighting.json`, `medieval.json`, `shops.json`, `beds.json`)
            if !sub.contains('/')
                && sub.ends_with(".json")
                && sub != "groups.json"
                && sub != "bbs.json"
                && sub != "sounds.json"
                && let Ok(s) = crate::io_guard::read_zip_entry_string_bounded(
                    &mut file,
                    8 * 1024 * 1024,
                    &mut zip_total_bytes,
                    crate::io_guard::MAX_ZIP_TOTAL_BYTES,
                )
                && let Ok(v) = serde_json::from_str::<Value>(&s)
                && let Some(arr) = v.get("models").and_then(|x| x.as_array())
            {
                let file_cat = sub.trim_end_matches(".json").to_lowercase();
                for item in arr {
                    let ref_name = item
                        .get("decoref")
                        .or_else(|| item.get("model"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_lowercase();
                    if ref_name.is_empty() {
                        continue;
                    }
                    let full_id = format!("{}:{}", ns.to_lowercase(), ref_name);
                    let tabs = item
                        .get("tabs")
                        .and_then(|x| x.as_str())
                        .unwrap_or(&file_cat);
                    for tab in tabs.split([',', ' ']).filter(|x| !x.is_empty()) {
                        block_tags
                            .entry(full_id.clone())
                            .or_default()
                            .insert(tab.to_lowercase());
                    }
                    if item
                        .get("script")
                        .and_then(|sc| sc.get("light"))
                        .and_then(|l| l.as_i64())
                        .unwrap_or(0)
                        > 0
                    {
                        block_emissive_hint.insert(full_id);
                    }
                }
            }
        }

        if blockstate_files.is_empty() {
            // Fallback for Forge/NeoForge/Fabric Jar-in-Jar wrapper jars: inspect nested jars if present!
            for (nj_name, nj_bytes) in nested_jars {
                if let Ok(res) = self.ingest_jar_internal(&nj_bytes, &nj_name) {
                    return Ok(res);
                }
            }
            return Err(format!(
                "模组 {} 中未发现任何 `assets/<namespace>/blockstates/*.json` 方块定义（可能是纯客户端优化/前置库模组）",
                filename
            ));
        }

        // Deterministic sort so tile allocation & IDs stay 100% reproducible!
        blockstate_files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let final_mod_id = mod_id
            .or_else(|| namespaces_seen.iter().next().cloned())
            .unwrap_or_else(|| "custom_mod".to_string());
        let final_mod_name = mod_name.unwrap_or_else(|| prettify_id(&final_mod_id));
        let final_mod_ver = mod_ver.unwrap_or_else(|| "1.0".to_string());

        // Phase A: Resolve each block's properties, shape, 3D model geometry, and ALL referenced texture keys in parallel!
        struct ResolvedBlockPlan {
            full_id: String,
            ns: String,
            local: String,
            en_name: String,
            zh_name: String,
            shape_hint: String,
            categories: Vec<String>,
            properties: BTreeMap<String, Vec<String>>,
            top_tex: Option<String>,
            side_tex: Option<String>,
            bot_tex: Option<String>,
            is_icon_tex: bool,
            emissive_hint: bool,
            bs_plan: Option<crate::mod_models::RawBlockstatePlan>,
            raw_models: Vec<Option<crate::mod_models::RawModel>>,
            unsupported_syntax_notes: Vec<String>,
        }

        type ResolvedModelTex = (
            Option<String>,
            Option<String>,
            Option<String>,
            Vec<String>,
            bool,
            Option<String>,
        );
        let resolve_model_tex = |start_ns: &str, start_path: &str| -> ResolvedModelTex {
            let mut merged: HashMap<String, String> = HashMap::new();
            let mut parents: Vec<String> = Vec::new();
            let mut cur = format!("{}:{}", start_ns, start_path);
            let mut custom_loader = false;
            let mut unsupported_loader: Option<String> = None;
            let mut material_ref: Option<String> = None;

            for _ in 0..8 {
                let mval = match model_files.get(&cur) {
                    Some(v) => v,
                    None => break,
                };
                if let Some(ldr) = mval.get("loader").and_then(|x| x.as_str()) {
                    // Forge/NeoForge composite models carry sub-model textures inside `children`!
                    if ldr.contains("composite") {
                        if let Some(children) = mval.get("children").and_then(|x| x.as_object()) {
                            for child in children.values() {
                                if let Some(txs) = child.get("textures").and_then(|x| x.as_object())
                                {
                                    for (k, v) in txs {
                                        if let Some(vs) = v.as_str() {
                                            merged
                                                .entry(k.clone())
                                                .or_insert_with(|| vs.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        custom_loader = true;
                        if !ldr.eq_ignore_ascii_case("minecraft:elements")
                            && unsupported_loader.is_none()
                        {
                            unsupported_loader = Some(ldr.to_string());
                        }
                    }
                }
                if material_ref.is_none()
                    && let Some(mat) = mval.get("material").and_then(|x| x.as_str())
                {
                    let (mns, mp) = normalize_res_loc(mat, start_ns);
                    material_ref = Some(format!("{}:{}", mns, mp));
                }
                if let Some(txs) = mval.get("textures").and_then(|x| x.as_object()) {
                    for (k, v) in txs {
                        if let Some(vs) = v.as_str() {
                            merged.entry(k.clone()).or_insert_with(|| vs.to_string());
                        }
                    }
                }
                match mval.get("parent").and_then(|x| x.as_str()) {
                    Some(par) => {
                        parents.push(par.to_string());
                        let par_tr = par.trim();
                        let (pns, pp) = if par_tr.contains(':') {
                            normalize_res_loc(par_tr, start_ns)
                        } else {
                            let mod_cand = format!("{}:{}", start_ns, par_tr.to_lowercase());
                            if model_files.contains_key(&mod_cand) {
                                (start_ns.to_lowercase(), par_tr.to_lowercase())
                            } else {
                                ("minecraft".to_string(), par_tr.to_lowercase())
                            }
                        };
                        if pns == "minecraft" {
                            break;
                        }
                        cur = format!("{}:{}", pns, pp);
                    }
                    None => break,
                }
            }

            // Dereference "#alias" chains cleanly
            let deref = |key: &str| -> Option<String> {
                let mut cur_v = merged.get(key)?.clone();
                for _ in 0..6 {
                    if let Some(alias) = cur_v.strip_prefix('#') {
                        cur_v = merged.get(alias)?.clone();
                    } else {
                        break;
                    }
                }
                if cur_v.starts_with('#') {
                    return None;
                }
                let (tns, tp) = normalize_res_loc(&cur_v, start_ns);
                Some(format!("{}:{}", tns, tp))
            };

            if custom_loader {
                // For Decocraft / custom 3D prop loaders, `"material"` holds the real texture (NOT dummy texture0=dirt!)
                if let Some(mref) = material_ref {
                    return (
                        Some(mref.clone()),
                        Some(mref.clone()),
                        Some(mref),
                        parents,
                        true,
                        unsupported_loader,
                    );
                }
            }

            let pick = |keys: &[&str]| -> Option<String> {
                for &k in keys {
                    if let Some(r) = deref(k) {
                        return Some(r);
                    }
                }
                for k in merged.keys() {
                    if k != "particle"
                        && let Some(r) = deref(k)
                    {
                        return Some(r);
                    }
                }
                deref("particle")
            };

            let top = pick(&[
                "top", "end", "up", "all", "wall", "texture", "planks", "wool", "log", "cross",
                "plant",
            ]);
            let side = pick(&[
                "side", "front", "north", "all", "wall", "texture", "planks", "wool", "log",
                "cross", "plant",
            ]);
            let bot = pick(&[
                "bottom", "end", "down", "top", "all", "wall", "texture", "planks", "wool", "log",
                "cross", "plant",
            ]);
            (top, side, bot, parents, custom_loader, unsupported_loader)
        };

        let plans: Vec<ResolvedBlockPlan> = blockstate_files
            .par_iter()
            .map(|(ns, local, bs_bytes)| {
                let full_id = format!("{}:{}", ns, local);
                let mut unsupported_syntax_notes: Vec<String> = Vec::new();
                let bs_val = serde_json::from_slice::<Value>(bs_bytes).ok();
                if let Some(ref bv) = bs_val {
                    if bv.get("variants").is_none() && bv.get("multipart").is_none() {
                        unsupported_syntax_notes
                            .push(format!("{} (unsupported blockstate schema)", full_id));
                    }
                } else {
                    unsupported_syntax_notes.push(format!("{} (invalid blockstate JSON)", full_id));
                }
                let (mut props, mut model_ref) = bs_val
                    .as_ref()
                    .map(|v| parse_blockstate_json(v, ns))
                    .unwrap_or_default();
                let mut bs_plan = bs_val
                    .as_ref()
                    .and_then(|v| crate::mod_models::parse_blockstate_plan(v, ns));
                if let Some(ref mut plan) = bs_plan {
                    crate::mod_models::augment_dynamic_pipe_plan(
                        ns,
                        local,
                        &mut props,
                        plan,
                        &model_files,
                    );
                    if let Some(copycat_ref) = crate::mod_models::augment_copycat_plan(
                        ns,
                        local,
                        &mut props,
                        plan,
                        &model_files,
                    ) {
                        model_ref = Some(copycat_ref);
                    }
                }
                let raw_models: Vec<Option<crate::mod_models::RawModel>> = match &bs_plan {
                    Some(plan) => plan
                        .model_locs
                        .iter()
                        .map(|(mns, mp)| {
                            crate::mod_models::resolve_raw_model(mns, mp, &model_files)
                        })
                        .collect(),
                    None => Vec::new(),
                };

                let (mut top_t, mut side_t, mut bot_t, parents, custom_3d, unsupported_loader) =
                    match model_ref {
                        Some((mns, mp)) => resolve_model_tex(&mns, &mp),
                        None => (None, None, None, Vec::new(), false, None),
                    };
                if let Some(ldr) = unsupported_loader {
                    unsupported_syntax_notes.push(format!("{} (loader: {})", full_id, ldr));
                }

                // For custom 3D prop loaders (like Decocraft bbmodel), prefer crisp `textures/item/<local>.png` preview icon!
                let mut is_icon = false;
                let item_key = format!("{}:item/{}", ns, local);
                let blk_key = format!("{}:block/{}", ns, local);
                if custom_3d && tex_files.contains_key(&item_key) {
                    top_t = Some(item_key.clone());
                    side_t = Some(item_key.clone());
                    bot_t = Some(item_key);
                    is_icon = true;
                } else if side_t.is_none() {
                    if tex_files.contains_key(&blk_key) {
                        top_t = Some(blk_key.clone());
                        side_t = Some(blk_key.clone());
                        bot_t = Some(blk_key);
                    } else if tex_files.contains_key(&item_key) {
                        top_t = Some(item_key.clone());
                        side_t = Some(item_key.clone());
                        bot_t = Some(item_key);
                        is_icon = true;
                    }
                }

                let lang_key_b = format!("block.{}.{}", ns, local);
                let lang_key_i = format!("item.{}.{}", ns, local);
                let en_name = lang_en
                    .get(&lang_key_b)
                    .or_else(|| lang_en.get(&lang_key_i))
                    .cloned()
                    .unwrap_or_else(|| prettify_id(local));
                let zh_name = lang_zh
                    .get(&lang_key_b)
                    .or_else(|| lang_zh.get(&lang_key_i))
                    .cloned()
                    .unwrap_or_default();

                let shape_hint = infer_shape_hint(local, &parents, &props, custom_3d && is_icon);
                let mut cats: Vec<String> = block_tags
                    .get(&full_id)
                    .map(|s| s.iter().cloned().collect())
                    .unwrap_or_default();
                if custom_3d && !cats.iter().any(|c| c == "decor") {
                    cats.push("decor".into());
                }

                let emissive_hint = block_emissive_hint.contains(&full_id)
                    || local.contains("lamp")
                    || local.contains("lantern")
                    || local.contains("chandelier")
                    || local.contains("glow")
                    || local.contains("neon")
                    || local.contains("candle")
                    || local.contains("torch")
                    || local.contains("light")
                    || local.contains("fire")
                    || local.contains("magma");

                ResolvedBlockPlan {
                    full_id,
                    ns: ns.clone(),
                    local: local.clone(),
                    en_name,
                    zh_name,
                    shape_hint,
                    categories: cats,
                    properties: props,
                    top_tex: top_t,
                    side_tex: side_t,
                    bot_tex: bot_t,
                    is_icon_tex: is_icon,
                    emissive_hint,
                    bs_plan,
                    raw_models,
                    unsupported_syntax_notes,
                }
            })
            .collect();

        // Phase B: Collect ALL unique needed mod texture keys (top/side/bottom + EVERY 3D element face!) and decode in PARALLEL!
        let mut needed_tex: BTreeMap<String, bool> = BTreeMap::new(); // tex_key -> is_icon
        for p in &plans {
            for tk in [&p.top_tex, &p.side_tex, &p.bot_tex].into_iter().flatten() {
                if !tk.starts_with("minecraft:")
                    && !self.tex_key_to_tile.contains_key(tk)
                    && tex_files.contains_key(tk)
                {
                    needed_tex.entry(tk.clone()).or_insert(p.is_icon_tex);
                }
            }
            for rm in p.raw_models.iter().flatten() {
                for el in &rm.elements {
                    for f in el.faces.iter().flatten() {
                        if !f.tex_key.starts_with("minecraft:")
                            && !self.tex_key_to_tile.contains_key(&f.tex_key)
                            && tex_files.contains_key(&f.tex_key)
                        {
                            needed_tex.entry(f.tex_key.clone()).or_insert(false);
                        }
                    }
                }
            }
        }
        let needed_vec: Vec<(String, bool)> = needed_tex.into_iter().collect();
        let decoded: Vec<_> = needed_vec
            .par_iter()
            .filter_map(|(tk, is_icon)| {
                let raw = tex_files.get(tk)?;
                let mc_bytes = tex_mcmeta.get(tk).map(|v| v.as_slice());
                let has_mcmeta = mc_bytes.is_some();
                let (tile, rgb, cutout, semi_trans, hi_res) =
                    decode_mod_png_tile(raw, *is_icon, has_mcmeta)?;
                let anim_strip = if !*is_icon {
                    crate::anim_tex::parse_mcmeta_strip(raw, mc_bytes, 16, tk)
                } else {
                    None
                };
                Some((
                    tk.clone(),
                    tile,
                    rgb,
                    cutout,
                    semi_trans,
                    hi_res,
                    anim_strip,
                ))
            })
            .collect();

        // Phase C: Append decoded tiles deterministically to `self.tiles` (preserving all vanilla indices 0..base!)
        let mut textures_added = 0usize;
        let mut decoded_meta: HashMap<String, (u16, [u8; 3], bool, bool)> =
            HashMap::with_capacity(decoded.len());
        let mut hi_res_imgs: HashMap<String, image::RgbaImage> = HashMap::new();
        for (tk, tile, rgb, cutout, semi_trans, hi_res, anim_strip) in decoded {
            if self.tiles.len() >= 65_530 {
                break; // Hard u16 tile index cap
            }
            let tidx = self.tiles.len() as u16;
            self.tiles.push(tile);
            self.tex_key_to_tile.insert(tk.clone(), tidx);
            if let Some(strip) = anim_strip {
                self.animated_mod_tiles.insert(tidx, strip);
            }
            decoded_meta.insert(tk.clone(), (tidx, rgb, cutout, semi_trans));
            if let Some(img) = hi_res {
                hi_res_imgs.insert(tk, img);
            }
            textures_added += 1;
        }

        // Lookup helper for vanilla or mod texture ref -> (tile_idx, rgb, has_cutout, has_semi_trans)
        let fallback_tile = self
            .vanilla_block_tiles
            .get("stone_bricks")
            .copied()
            .unwrap_or((1, 1, 1, [145, 145, 145]));

        let mut tile_rgb_cache: HashMap<u16, [u8; 3]> = HashMap::new();
        for &(tidx, rgb, _, _) in decoded_meta.values() {
            tile_rgb_cache.insert(tidx, rgb);
        }

        let resolve_vanilla_tex = |vanilla_tiles: &HashMap<String, (u16, u16, u16, [u8; 3])>,
                                   mc_rest: &str|
         -> Option<(u16, [u8; 3], bool, bool)> {
            let short = mc_rest
                .strip_prefix("block/")
                .or_else(|| mc_rest.strip_prefix("blocks/"))
                .unwrap_or(mc_rest);
            let is_semi =
                short.contains("glass") || short.contains("ice") || short.contains("water");
            let is_cut = short.contains("leaves")
                || short.contains("bars")
                || short.contains("grate")
                || short.contains("vine")
                || short.contains("flower")
                || short.contains("sapling")
                || short.contains("rail")
                || short.contains("torch")
                || short == "grass"
                || short == "short_grass";
            if let Some(&(t, s, _, rgb)) = vanilla_tiles.get(short) {
                return Some((s.max(t), rgb, is_cut, is_semi));
            }
            if let Some(stem) = short
                .strip_suffix("_top")
                .or_else(|| short.strip_suffix("_end"))
                && let Some(&(t, _, _, rgb)) = vanilla_tiles.get(stem)
            {
                return Some((t, rgb, is_cut, is_semi));
            }
            if let Some(stem) = short.strip_suffix("_bottom")
                && let Some(&(_, _, b, rgb)) = vanilla_tiles.get(stem)
            {
                return Some((b, rgb, is_cut, is_semi));
            }
            if let Some(stem) = short
                .strip_suffix("_side")
                .or_else(|| short.strip_suffix("_front"))
                .or_else(|| short.strip_suffix("_on"))
                .or_else(|| short.strip_suffix("_off"))
                && let Some(&(_, s, _, rgb)) = vanilla_tiles.get(stem)
            {
                return Some((s, rgb, is_cut, is_semi));
            }
            // Common MC 1.20.1 / sub-part vanilla texture aliases referenced by Create, Yuushya, etc.
            let alias: Option<&str> = match short {
                "grass" => Some("short_grass"),
                "glass_pane_top" => Some("glass"),
                "redstone_torch_off" => Some("redstone_torch"),
                "campfire_fire" | "campfire_log_lit" => Some("campfire"),
                "piston_side" | "piston_bottom" | "piston_inner" => Some("cobblestone"),
                "piston_top" | "piston_top_sticky" => Some("oak_planks"),
                "stonecutter_bottom" | "stonecutter_side" | "stonecutter_top"
                | "stonecutter_saw" => Some("smooth_stone"),
                "rail" | "powered_rail" | "powered_rail_on" | "activator_rail"
                | "activator_rail_on" | "detector_rail" | "detector_rail_on" => Some("iron_bars"),
                "anvil_top" => Some("anvil"),
                s if s.starts_with("wheat_stage") => Some("hay_block"),
                s if s.ends_with("_stained_glass_pane_top") => s.strip_suffix("_pane_top"),
                s if s.starts_with("campfire_") => Some("oak_log"),
                _ => None,
            };
            if let Some(al) = alias
                && let Some(&(t, s, _, rgb)) = vanilla_tiles.get(al)
            {
                return Some((s.max(t), rgb, is_cut, is_semi));
            }
            None
        };

        // Deduplicated high-res (>=32px) UV sprite-sheet sub-tile crop cache (capped safely to avoid atlas bloat!)
        type SubtileCropKey = (String, u16, u16, u16, u16);
        let mut subtile_cache: HashMap<SubtileCropKey, (u16, bool, bool)> = HashMap::new();
        let mut subtile_crops_added = 0usize;

        // Phase D: Compile 3D models (with hi-res UV sub-tile cropping) & register all ModBlockEntry records!
        let mut blocks_added = 0usize;
        let mut custom_3d_models = 0usize;
        let mut sample_blocks = Vec::new();
        for p in plans {
            for note in &p.unsupported_syntax_notes {
                self.mod_diagnostics.push_unsupported_model(note.clone());
            }

            let resolve_single = |tref: &Option<String>,
                                  tex_map: &HashMap<String, u16>,
                                  vanilla_tiles: &HashMap<String, (u16, u16, u16, [u8; 3])>|
             -> (u16, [u8; 3], bool, bool, bool) {
                if let Some(tk) = tref {
                    if let Some(&(tidx, rgb, cutout, semi)) = decoded_meta.get(tk) {
                        return (tidx, rgb, cutout, semi, false);
                    }
                    if let Some(&tidx) = tex_map.get(tk) {
                        let rgb = tile_rgb_cache
                            .get(&tidx)
                            .copied()
                            .unwrap_or([150, 150, 150]);
                        return (tidx, rgb, false, false, false);
                    }
                    if let Some(mc_rest) = tk.strip_prefix("minecraft:")
                        && let Some((t, rgb, cut, semi)) =
                            resolve_vanilla_tex(vanilla_tiles, mc_rest)
                    {
                        return (t, rgb, cut, semi, false);
                    }
                    // Unprefixed vanilla texture refs inside mod JSONs (e.g. `"block/iron_bars"`, `"block/red_concrete"`)
                    // get normalized with the mod's namespace when the mod JAR doesn't override them: fall back to vanilla!
                    if let Some((_, mod_rest)) = tk.split_once(':')
                        && (mod_rest.starts_with("block/") || mod_rest.starts_with("blocks/"))
                        && let Some((t, rgb, cut, semi)) =
                            resolve_vanilla_tex(vanilla_tiles, mod_rest)
                    {
                        return (t, rgb, cut, semi, false);
                    }
                }
                (fallback_tile.1, fallback_tile.3, false, false, true)
            };

            let (top_tile, _, top_cut, top_semi, top_fb) =
                resolve_single(&p.top_tex, &self.tex_key_to_tile, &self.vanilla_block_tiles);
            let (side_tile, rgb, side_cut, side_semi, side_fb) = resolve_single(
                &p.side_tex,
                &self.tex_key_to_tile,
                &self.vanilla_block_tiles,
            );
            let (bottom_tile, _, bot_cut, bot_semi, bot_fb) =
                resolve_single(&p.bot_tex, &self.tex_key_to_tile, &self.vanilla_block_tiles);
            for (tref, is_fb) in [
                (&p.top_tex, top_fb),
                (&p.side_tex, side_fb),
                (&p.bot_tex, bot_fb),
            ] {
                if is_fb && let Some(tk) = tref {
                    self.mod_diagnostics.push_missing_tex(tk.clone());
                }
            }
            if side_fb && top_fb && bot_fb {
                self.mod_diagnostics.push_fallback_block(p.full_id.clone());
            }

            let mut any_cutout = top_cut || side_cut || bot_cut;
            let mut any_semi_trans = top_semi || side_semi || bot_semi;

            // Compile full 3D model definitions (`elements[]`, `variants` + `multipart`, `x/y` rotations, hi-res UV cropping!)
            let model_def: Option<Arc<crate::mod_models::ModBlockModelDef>> = if let Some(bs_plan) =
                p.bs_plan
            {
                let mut compiled_models: Vec<crate::mod_models::CompiledModel> =
                    Vec::with_capacity(p.raw_models.len());
                let mut any_valid_model = false;
                for rm_opt in &p.raw_models {
                    if let Some(rm) = rm_opt {
                        any_valid_model = true;
                        let mut c_els = Vec::with_capacity(rm.elements.len());
                        for el in &rm.elements {
                            let mut c_faces: [Option<crate::mod_models::CompiledFace>; 6] =
                                [None; 6];
                            for (fi, rf_opt) in el.faces.iter().enumerate() {
                                let Some(rf) = rf_opt else { continue };
                                let tk_opt = Some(rf.tex_key.clone());
                                let (mut tile, _, mut f_cut, mut f_semi, f_fb) = resolve_single(
                                    &tk_opt,
                                    &self.tex_key_to_tile,
                                    &self.vanilla_block_tiles,
                                );
                                if f_fb {
                                    self.mod_diagnostics.push_missing_tex(rf.tex_key.clone());
                                }
                                let mut uv = rf.uv;

                                // High-res (>=32px) UV sprite-sheet sub-tile cropping for ultra-crisp furniture/decor UVs!
                                if let Some(hi_img) = hi_res_imgs.get(&rf.tex_key) {
                                    let u_min = uv[0].min(uv[2]);
                                    let u_max = uv[0].max(uv[2]);
                                    let v_min = uv[1].min(uv[3]);
                                    let v_max = uv[1].max(uv[3]);
                                    let du = u_max - u_min;
                                    let dv = v_max - v_min;
                                    if du * dv <= 0.55 && du >= 0.05 && dv >= 0.05 {
                                        let qk = (
                                            rf.tex_key.clone(),
                                            (u_min * 64.0).round() as u16,
                                            (v_min * 64.0).round() as u16,
                                            (u_max * 64.0).round() as u16,
                                            (v_max * 64.0).round() as u16,
                                        );
                                        let cropped_hit =
                                            if let Some(&cached) = subtile_cache.get(&qk) {
                                                Some(cached)
                                            } else if subtile_crops_added < 4096
                                                && self.tiles.len() < 32_768
                                            {
                                                if let Some((ctile, c_cut, c_semi)) =
                                                    crop_hi_res_subtile(
                                                        hi_img, u_min, v_min, u_max, v_max,
                                                    )
                                                {
                                                    let nt = self.tiles.len() as u16;
                                                    self.tiles.push(ctile);
                                                    subtile_crops_added += 1;
                                                    textures_added += 1;
                                                    subtile_cache.insert(qk, (nt, c_cut, c_semi));
                                                    Some((nt, c_cut, c_semi))
                                                } else {
                                                    None
                                                }
                                            } else {
                                                None
                                            };
                                        if let Some((ct, cc, cs)) = cropped_hit {
                                            tile = ct;
                                            f_cut = cc;
                                            f_semi = cs;
                                            uv = [
                                                if uv[0] <= uv[2] { 0.0 } else { 1.0 },
                                                if uv[1] <= uv[3] { 0.0 } else { 1.0 },
                                                if uv[0] <= uv[2] { 1.0 } else { 0.0 },
                                                if uv[1] <= uv[3] { 1.0 } else { 0.0 },
                                            ];
                                        }
                                    }
                                }

                                any_cutout |= f_cut;
                                any_semi_trans |= f_semi;
                                c_faces[fi] = Some(crate::mod_models::CompiledFace {
                                    tile,
                                    uv,
                                    uv_rot: rf.uv_rot,
                                    tint: rf.tint,
                                    cullface: rf.cullface.unwrap_or(255),
                                });
                            }
                            c_els.push(crate::mod_models::CompiledElement {
                                from: el.from,
                                to: el.to,
                                rot: el.rot,
                                faces: c_faces,
                            });
                        }
                        let is_uniform = crate::mod_models::check_uniform_full_cube(&c_els);
                        compiled_models.push(crate::mod_models::CompiledModel {
                            elements: c_els,
                            is_uniform_full_cube: is_uniform,
                        });
                    } else {
                        compiled_models.push(crate::mod_models::CompiledModel {
                            elements: Vec::new(),
                            is_uniform_full_cube: false,
                        });
                    }
                }
                if any_valid_model {
                    let is_mp = matches!(
                        bs_plan.rule,
                        crate::mod_models::BlockstateRule::Multipart(_)
                    );
                    let has_rot_var = match &bs_plan.rule {
                        crate::mod_models::BlockstateRule::Variants(v) => {
                            v.iter().any(|(_, mr)| mr.rot_x != 0 || mr.rot_y != 0)
                        }
                        crate::mod_models::BlockstateRule::Multipart(_) => true,
                    };
                    let has_custom_geometry = is_mp
                        || has_rot_var
                        || compiled_models
                            .iter()
                            .any(|m| !m.elements.is_empty() && !m.is_uniform_full_cube);
                    if has_custom_geometry {
                        let tmp = crate::mod_models::ModBlockModelDef {
                            models: compiled_models,
                            rule: bs_plan.rule,
                            default_box_count: 0,
                        };
                        let def_boxes = tmp
                            .bake_for_spec(
                                &p.full_id,
                                &p.properties,
                                false,
                                p.emissive_hint,
                                any_cutout,
                            )
                            .map(|b| b.boxes.len())
                            .unwrap_or(0);
                        Some(Arc::new(crate::mod_models::ModBlockModelDef {
                            default_box_count: def_boxes,
                            ..tmp
                        }))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let has_custom_model = model_def.is_some();
            let model_boxes = model_def.as_ref().map(|d| d.default_box_count).unwrap_or(0);
            if has_custom_model {
                custom_3d_models += 1;
            }

            // Refine `shape_hint` from compiled 3D model geometry so non-cube chairs/stools/columns/pipes/girders
            // NEVER masquerade as `"full_cube"` in `ouranix_list_mod_blocks` or CIELAB color gradient solvers!
            let mut refined_shape = p.shape_hint;
            if refined_shape == "full_cube"
                && let Some(ref mdef) = model_def
            {
                let default_baked = mdef.bake_for_spec(
                    &p.full_id,
                    &p.properties,
                    false,
                    p.emissive_hint,
                    any_cutout,
                );
                let is_true_cube = match &default_baked {
                    None => mdef.models.iter().any(|m| m.is_uniform_full_cube),
                    Some(bm) => {
                        if bm.is_opaque_full_cube {
                            true
                        } else {
                            let mut vol = 0.0f32;
                            let mut full_span = false;
                            for b in &bm.boxes {
                                let x0 = b.bmin[0].clamp(0.0, 1.0);
                                let y0 = b.bmin[1].clamp(0.0, 1.0);
                                let z0 = b.bmin[2].clamp(0.0, 1.0);
                                let x1 = b.bmax[0].clamp(0.0, 1.0);
                                let y1 = b.bmax[1].clamp(0.0, 1.0);
                                let z1 = b.bmax[2].clamp(0.0, 1.0);
                                let v =
                                    (x1 - x0).max(0.0) * (y1 - y0).max(0.0) * (z1 - z0).max(0.0);
                                vol += v;
                                if x0 <= 0.01
                                    && y0 <= 0.01
                                    && z0 <= 0.01
                                    && x1 >= 0.99
                                    && y1 >= 0.99
                                    && z1 >= 0.99
                                {
                                    full_span = true;
                                }
                            }
                            full_span && vol >= 0.90
                        }
                    }
                };
                if !is_true_cube {
                    let loc = p.local.as_str();
                    refined_shape = if loc.contains("pipe")
                        || loc.contains("tube")
                        || loc.contains("duct")
                        || loc.contains("conduit")
                        || loc.contains("cable")
                    {
                        "pipe".into()
                    } else if loc.contains("girder")
                        || loc.contains("beam")
                        || loc.starts_with("column_")
                        || loc.starts_with("horizontal_column_")
                        || loc.starts_with("pole_")
                        || loc.starts_with("horizontal_pole_")
                        || loc.starts_with("post_")
                        || loc.starts_with("horizontal_post_")
                        || loc.starts_with("stick_")
                        || loc.starts_with("horizontal_stick_")
                        || loc.ends_with("_pillar")
                        || loc.ends_with("_post")
                        || loc.ends_with("_pole")
                        || loc.ends_with("_rod")
                        || loc.contains("vertical_compact")
                    {
                        "beam".into()
                    } else if loc.contains("chair")
                        || loc.contains("seat")
                        || loc.contains("stool")
                        || loc.contains("sofa")
                        || loc.contains("couch")
                        || loc.contains("bench")
                        || loc.contains("table")
                        || loc.contains("desk")
                        || loc.contains("cabinet")
                        || loc.contains("bookshelf")
                        || loc.contains("shelf")
                        || loc.contains("drawer")
                        || loc.contains("counter")
                        || loc.contains("refrigerator")
                        || loc.contains("wardrobe")
                    {
                        "furniture".into()
                    } else if loc.contains("ladder")
                        || loc.contains("scaffolding")
                        || loc.contains("handrail")
                        || loc.contains("railing")
                        || loc.contains("board_")
                        || loc.contains("frame_")
                        || loc.contains("window")
                        || loc.contains("curtain")
                        || loc.contains("awning")
                        || loc.contains("track")
                        || loc.contains("rail")
                        || loc.contains("shutter")
                        || loc.contains("sail")
                    {
                        "panel".into()
                    } else {
                        "decor".into()
                    };
                }
            }

            // Distinguish true translucent materials (glass/ice/water/semi-alpha) from crisp cutout opaque geometry!
            let transparent = any_semi_trans
                || p.local.contains("glass")
                || p.local.contains("ice")
                || p.local.contains("water")
                || p.local.contains("translucent")
                || p.local.contains("stained")
                || (!has_custom_model
                    && (p.local.contains("pane")
                        || p.local.contains("bars")
                        || p.local.contains("grate")
                        || p.local.contains("window")));

            let entry = ModBlockEntry {
                id: p.full_id.clone(),
                namespace: p.ns,
                local_name: p.local,
                display_name_en: p.en_name,
                display_name_zh: p.zh_name,
                mod_id: final_mod_id.clone(),
                top_tile,
                side_tile,
                bottom_tile,
                rgb,
                transparent,
                emissive: p.emissive_hint,
                shape_hint: refined_shape,
                categories: p.categories,
                properties: p.properties,
                has_cutout: any_cutout,
                has_custom_model,
                model_boxes,
                model_def,
            };

            if sample_blocks.len() < 16 {
                sample_blocks.push(json!({
                    "id": entry.id,
                    "name": if entry.display_name_zh.is_empty() { entry.display_name_en.clone() } else { format!("{} ({})", entry.display_name_zh, entry.display_name_en) },
                    "shape": entry.shape_hint,
                    "rgb": entry.rgb,
                    "emissive": entry.emissive,
                    "custom_3d_model": entry.has_custom_model,
                    "model_boxes": entry.model_boxes,
                }));
            }

            self.blocks.insert(p.full_id, entry);
            blocks_added += 1;
        }

        // Replace existing LoadedModInfo entry if re-importing same mod_id/filename
        self.mods
            .retain(|m| m.mod_id != final_mod_id && m.filename != filename);
        if loaders_seen.is_empty() {
            loaders_seen.insert(loader.clone());
        }
        let compatible_mc_versions =
            crate::mc_version::McVersion::match_mod_versions(&mc_ver_range, filename);
        let mod_info = LoadedModInfo {
            mod_id: final_mod_id,
            name: final_mod_name,
            version: final_mod_ver,
            loader,
            loaders: loaders_seen.into_iter().collect(),
            mc_version_range: mc_ver_range,
            compatible_mc_versions,
            filename: filename.to_string(),
            namespaces: namespaces_seen.into_iter().collect(),
            block_count: blocks_added,
            texture_count: textures_added,
            loaded_at: now_unix(),
        };
        self.mods.push(mod_info.clone());

        Ok((
            mod_info,
            blocks_added,
            textures_added,
            custom_3d_models,
            sample_blocks,
        ))
    }

    /// Repack all live tiles (`0..tiles.len()`) into a crisp power-of-2 square RGBA atlas + PNG buffer!
    /// Automatically supports HD 32× / 64× Resource Pack overlays alongside 16× vanilla/mod tiles!
    fn rebuild_packed_atlas(&mut self) {
        let n = self.tiles.len().max(1);
        let mut g: u32 = 32;
        while (g as usize) * (g as usize) < n && g < 256 {
            g *= 2;
        }
        let max_tpx = (4096 / g.max(1)).clamp(16, 64);
        let eff_tile_px: u32 = self
            .active_resource_pack
            .as_ref()
            .map(|rp| rp.tile_px.min(max_tpx).max(16))
            .unwrap_or(16);
        let apx = g * eff_tile_px;
        let row_bytes = (eff_tile_px * 4) as usize;
        let mut rgba = vec![0u8; (apx as usize) * (apx as usize) * 4];

        for (tidx, tile16) in self.tiles.iter().enumerate() {
            let tx = (tidx as u32) % g;
            let ty = (tidx as u32) / g;
            let rp_hit = self.active_resource_pack.as_ref().and_then(|rp| {
                rp.tile_overrides
                    .get(&(tidx as u16))
                    .map(|pix| (rp.tile_px, pix))
            });

            if let Some((rp_px, pix)) = rp_hit {
                let scaled_opt = if rp_px != eff_tile_px {
                    Some(crate::resource_pack::scale_rgba_tile(
                        pix,
                        rp_px,
                        eff_tile_px,
                    ))
                } else {
                    None
                };
                let src_buf: &[u8] = scaled_opt.as_deref().unwrap_or(pix.as_slice());
                for py in 0..eff_tile_px {
                    let dst_off = (((ty * eff_tile_px + py) * apx + tx * eff_tile_px) * 4) as usize;
                    let src_off = (py as usize) * row_bytes;
                    if dst_off + row_bytes <= rgba.len() && src_off + row_bytes <= src_buf.len() {
                        rgba[dst_off..dst_off + row_bytes]
                            .copy_from_slice(&src_buf[src_off..src_off + row_bytes]);
                    }
                }
            } else if eff_tile_px == 16 {
                for py in 0..16u32 {
                    let dst_off = (((ty * 16 + py) * apx + tx * 16) * 4) as usize;
                    let src_off = (py * 16 * 4) as usize;
                    if dst_off + 64 <= rgba.len() {
                        rgba[dst_off..dst_off + 64].copy_from_slice(&tile16[src_off..src_off + 64]);
                    }
                }
            } else {
                // Crisp integer nearest-neighbor upscale of 16x16 base/mod tile into eff_tile_px!
                for py in 0..eff_tile_px {
                    let sy = ((py * 16) / eff_tile_px).min(15);
                    let dst_row = (((ty * eff_tile_px + py) * apx + tx * eff_tile_px) * 4) as usize;
                    for px in 0..eff_tile_px {
                        let sx = ((px * 16) / eff_tile_px).min(15);
                        let si = ((sy * 16 + sx) * 4) as usize;
                        let di = dst_row + (px * 4) as usize;
                        if di + 4 <= rgba.len() {
                            rgba[di..di + 4].copy_from_slice(&tile16[si..si + 4]);
                        }
                    }
                }
            }
        }

        let mut png_buf = Vec::with_capacity((apx as usize) * (apx as usize) / 2);
        let enc = PngEncoder::new_with_quality(
            &mut png_buf,
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::Sub,
        );
        let _ = enc.write_image(&rgba, apx, apx, ColorType::Rgba8.into());

        self.tile_px = eff_tile_px;
        self.grid_cols = g;
        self.atlas_px = apx;
        self.atlas_rgba = Arc::new(rgba);
        self.atlas_png_bytes = png_buf;
        self.atlas_version = self.atlas_version.wrapping_add(1);

        // Update lightweight served atlas_meta.json (grid_cols, tile_px, atlas_px, tile_count, atlas_version, mod_count, resource_pack!)
        let mut meta = self.base_meta_json.clone();
        meta["tile_px"] = json!(self.tile_px);
        meta["grid_cols"] = json!(self.grid_cols);
        meta["atlas_px"] = json!(self.atlas_px);
        meta["tile_count"] = json!(self.tiles.len());
        meta["atlas_version"] = json!(self.atlas_version);
        meta["mod_count"] = json!(self.mods.len());
        meta["mod_block_count"] = json!(self.blocks.len());
        meta["custom_head_count"] = json!(self.custom_heads.len());
        meta["resource_pack"] = json!(self.active_resource_pack.as_ref().map(|rp| &rp.info));
        self.atlas_meta_bytes = serde_json::to_vec(&meta).unwrap_or_default();
        self.refresh_anim_pack();
    }

    /// Apply a pre-extracted `LoadedBaseAtlas` (e.g. from async startup extraction) without
    /// blocking any locks while reading/decoding the `.jar` file.
    pub fn apply_loaded_base_atlas(
        &mut self,
        loaded: crate::base_atlas::LoadedBaseAtlas,
    ) -> (bool, String, u32, u64) {
        let base_n = loaded.base_tiles.len();
        self.base_tiles = loaded.base_tiles;
        for i in 0..base_n.min(self.tiles.len()) {
            self.tiles[i] = self.base_tiles[i];
        }
        self.atlas_source = loaded.source_label.clone();
        self.atlas_is_fallback = loaded.is_procedural_fallback;
        self.allow_auto_mc_jar = true;
        self.base_diagnostics = loaded.diagnostics;
        self.rebuild_packed_atlas();
        crate::gpu::reload_gpu_atlas(
            &self.atlas_rgba,
            self.grid_cols,
            self.tile_px,
            self.atlas_px,
        );
        (
            self.atlas_is_fallback,
            self.atlas_source.clone(),
            self.grid_cols,
            self.atlas_version,
        )
    }

    /// Hot-reload the vanilla base texture atlas from `client_jars/` (or local MC launchers),
    /// updating live WebGL2 & GPU textures in-place without restarting Ouranix!
    pub fn reload_base_atlas_from_client_jars(
        &mut self,
    ) -> Result<(bool, String, u32, u64), String> {
        let _ = fs::create_dir_all(&self.client_jars_dir);
        let loaded = crate::base_atlas::load_or_synthesize_base_atlas_ex(
            &self.assets_dir,
            self.allow_auto_mc_jar,
        );
        Ok(self.apply_loaded_base_atlas(loaded))
    }

    /// Validate and store a user-supplied Minecraft Java client `.jar` inside `<root>/client_jars/`
    /// and immediately hot-reload vanilla block textures!
    pub fn import_client_jar_bytes(
        &mut self,
        bytes: &[u8],
        raw_filename: &str,
    ) -> Result<(String, String, bool, u32, u64), String> {
        if bytes.is_empty() || (bytes.len() as u64) > crate::io_guard::MAX_MC_JAR_BYTES {
            return Err(format!(
                "客户端 .jar 体积无效或超过上限（最大 {} MiB）",
                crate::io_guard::MAX_MC_JAR_BYTES / (1024 * 1024)
            ));
        }
        if !crate::base_atlas::jar_bytes_contain_vanilla_block_textures(bytes) {
            return Err(
                "该文件不是有效的 Minecraft Java 客户端 .jar（未找到 assets/minecraft/textures/block/stone.png）；请选择游戏版本目录下的客户端 .jar（如 1.21.11.jar）".to_string(),
            );
        }
        let _ = fs::create_dir_all(&self.client_jars_dir);
        let stem_raw = Path::new(raw_filename)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("minecraft-client");
        // Preserve single version dots (e.g. `1.21.11`) while neutralizing traversal/special chars & reserved names
        let mut clean_stem = String::with_capacity(stem_raw.len().min(96));
        let mut prev_dot = false;
        for c in stem_raw.trim().chars() {
            if clean_stem.chars().count() >= 96 {
                break;
            }
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                clean_stem.push(c);
                prev_dot = false;
            } else if c == '.' && !prev_dot && !clean_stem.is_empty() {
                clean_stem.push('.');
                prev_dot = true;
            } else {
                clean_stem.push('_');
                prev_dot = false;
            }
        }
        let clean_stem = clean_stem.trim_matches(|c| c == '.' || c == ' ' || c == '_');
        let candidate = if clean_stem.is_empty() {
            "minecraft-client.jar".to_string()
        } else {
            format!("{}.jar", clean_stem)
        };
        let safe_name = if crate::io_guard::validate_single_filename(&candidate).is_ok() {
            candidate
        } else {
            format!(
                "{}.jar",
                crate::io_guard::sanitize_safe_stem(stem_raw, "minecraft-client")
            )
        };
        let dst = self.client_jars_dir.join(&safe_name);
        crate::projects::write_file_atomic(&dst, bytes, false)?;
        let (is_fallback, source, grid_cols, atlas_version) =
            self.reload_base_atlas_from_client_jars()?;
        if is_fallback {
            let _ = fs::remove_file(&dst);
            return Err("客户端 .jar 贴图数量不足（需 >= 64 张原版方块贴图），请确认选择的是完整 Minecraft 客户端 .jar".to_string());
        }
        Ok((safe_name, source, is_fallback, grid_cols, atlas_version))
    }

    /// Rebuild and publish the live `.png.mcmeta` + built-in vanilla animated atlas pack for WebGL2 & GPU MP4!
    pub fn refresh_anim_pack(&self) {
        let mut combined: Vec<crate::anim_tex::AnimatedTile> = Vec::new();
        let mut claimed: HashSet<u16> = HashSet::new();

        // 1. Active Resource Pack `.png.mcmeta` animations (highest priority for vanilla slots)
        if let Some(ref rp) = self.active_resource_pack {
            for (&tile_idx, raw) in &rp.animated_overrides {
                let total_ticks = raw.schedule.iter().map(|s| s.duration_ticks).sum();
                combined.push(crate::anim_tex::AnimatedTile {
                    tile_idx,
                    name: raw.name.clone(),
                    tile_px: raw.src_tile_px,
                    interpolate: raw.interpolate,
                    total_ticks,
                    schedule: raw.schedule.clone(),
                    frames_rgba: raw.frames_rgba.clone(),
                });
                claimed.insert(tile_idx);
            }
        }

        // 2. Imported Mod JAR `.png.mcmeta` & vertical strip animations
        for (&tile_idx, raw) in &self.animated_mod_tiles {
            if claimed.insert(tile_idx) {
                let total_ticks = raw.schedule.iter().map(|s| s.duration_ticks).sum();
                combined.push(crate::anim_tex::AnimatedTile {
                    tile_idx,
                    name: raw.name.clone(),
                    tile_px: raw.src_tile_px,
                    interpolate: raw.interpolate,
                    total_ticks,
                    schedule: raw.schedule.clone(),
                    frames_rgba: raw.frames_rgba.clone(),
                });
            }
        }

        // 3. Built-in vanilla animated strips (water, lava, sea_lantern, prismarine, magma, campfire, portal)
        let vanilla_anims = crate::anim_tex::build_builtin_vanilla_animations(
            &self.atlas_rgba,
            self.grid_cols,
            self.tile_px,
            &self.vanilla_block_tiles,
            &claimed,
        );
        combined.extend(vanilla_anims);

        let pack = crate::anim_tex::build_anim_atlas_pack(
            self.atlas_version,
            self.grid_cols,
            self.tile_px,
            self.atlas_px,
            combined,
        );
        crate::anim_tex::set_active_anim_pack(pack);
    }

    /// Rich searchable mod block catalog for AI MCP (`ouranix_list_mod_blocks`) & Ouranix Studio Mod Drawer!
    pub fn search_blocks(
        &self,
        namespace: Option<&str>,
        query: Option<&str>,
        shape: Option<&str>,
        color: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Value {
        let ns_f = namespace
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());
        let q_tokens: Vec<String> = query
            .unwrap_or("")
            .trim()
            .to_lowercase()
            .split_whitespace()
            .map(|s| s.to_string())
            .collect();
        let shape_f = shape
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());
        let color_f = color
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());

        let mut matched: Vec<&ModBlockEntry> = Vec::new();
        for b in self.blocks.values() {
            if let Some(ref ns) = ns_f
                && &b.namespace != ns
                && &b.mod_id != ns
            {
                continue;
            }
            if let Some(ref sf) = shape_f {
                let ok = match sf.as_str() {
                    "emissive" | "light" => b.emissive,
                    "transparent" | "glass" => b.transparent,
                    "plant" | "prop" | "decor" => {
                        matches!(
                            b.shape_hint.as_str(),
                            "cross_plant" | "decor" | "furniture" | "panel" | "beam" | "pipe"
                        ) || b.categories.iter().any(|c| c == "decor")
                    }
                    other => b.shape_hint == other,
                };
                if !ok {
                    continue;
                }
            }
            if let Some(ref cf) = color_f
                && !color_bucket_matches(b.rgb, cf)
            {
                continue;
            }
            if !q_tokens.is_empty() {
                let hay = format!(
                    "{} {} {} {}",
                    b.id,
                    b.display_name_en.to_lowercase(),
                    b.display_name_zh.to_lowercase(),
                    b.categories.join(" ")
                );
                if !q_tokens.iter().all(|tok| hay.contains(tok)) {
                    continue;
                }
            }
            matched.push(b);
        }

        // Relevance-rank matched mod blocks so exact names and true architectural full cubes surface BEFORE
        // template prop variants (e.g. `yuushya:red_bricks` ranks #1 ahead of `yuushya:audio_large_red_bricks`)!
        let q_joined_under = q_tokens.join("_");
        let prefer_structural = shape_f.is_none() || shape_f.as_deref() == Some("full_cube");
        matched.sort_by(|a, b| {
            let score = |e: &ModBlockEntry| -> (u8, u8, usize) {
                let exact_rank = if !q_joined_under.is_empty() {
                    if e.local_name == q_joined_under || e.id == q_joined_under {
                        0
                    } else if e.local_name.starts_with(&q_joined_under)
                        || e.local_name.ends_with(&format!("_{}", q_joined_under))
                    {
                        1
                    } else {
                        2
                    }
                } else {
                    1
                };
                let shape_rank = if prefer_structural {
                    match e.shape_hint.as_str() {
                        "full_cube" if !e.has_custom_model => 0,
                        "full_cube" => 1,
                        "stairs" | "slab" | "wall" | "fence" | "pane" | "door" | "trapdoor" => 2,
                        "beam" | "pipe" | "panel" => 3,
                        "furniture" | "decor" | "cross_plant" => 4,
                        _ => 3,
                    }
                } else {
                    0
                };
                (exact_rank, shape_rank, e.local_name.len())
            };
            score(a).cmp(&score(b)).then_with(|| a.id.cmp(&b.id))
        });

        let total_matched = matched.len();
        let lim = limit.clamp(1, 200);
        let page: Vec<Value> = matched
            .into_iter()
            .skip(offset)
            .take(lim)
            .map(|b| {
                let (hex, luma, roughness, bbox, hollow_pct, visual) =
                    self.compute_block_visual_summary(b);
                json!({
                    "id": b.id,
                    "name_en": b.display_name_en,
                    "name_zh": b.display_name_zh,
                    "shape": b.shape_hint,
                    "side_tile": b.side_tile,
                    "rgb": b.rgb,
                    "hex": hex,
                    "luma": luma,
                    "roughness": roughness,
                    "bbox": bbox,
                    "hollow_pct": hollow_pct,
                    "visual": visual,
                    "emissive": b.emissive,
                    "transparent": b.transparent,
                    "has_custom_model": b.has_custom_model,
                    "model_boxes": b.model_boxes,
                    "categories": b.categories,
                    "properties": b.properties,
                })
            })
            .collect();

        json!({
            "total_mod_blocks": self.blocks.len(),
            "total_matched": total_matched,
            "offset": offset,
            "returned": page.len(),
            "atlas_grid_cols": self.grid_cols,
            "atlas_version": self.atlas_version,
            "blocks": page
        })
    }

    /// Compute compact, zero-vision-friendly visual summary metadata directly from live tile RGBA
    /// and optional 3D `ModBlockModelDef` boxes: `(hex, luma_0_100, roughness, bbox_whd, hollow_pct, one_line_visual)`.
    fn compute_block_visual_summary(
        &self,
        b: &ModBlockEntry,
    ) -> (String, u8, &'static str, [f32; 3], u8, String) {
        let rgb_f = [
            b.rgb[0] as f32 / 255.0,
            b.rgb[1] as f32 / 255.0,
            b.rgb[2] as f32 / 255.0,
        ];
        let hex = crate::color_gradient::rgb_to_hex(rgb_f);
        let lab = crate::color_gradient::rgb_to_lab(rgb_f);
        let luma = lab[0].round().clamp(0.0, 100.0) as u8;

        // Analyze live 16x16 side tile for luminance texture roughness + alpha cutout coverage
        let (roughness, opaque_tex_frac) = if let Some(tile) = self.tiles.get(b.side_tile as usize)
        {
            let mut sum_y = 0.0f32;
            let mut sum_y2 = 0.0f32;
            let mut opaque_n = 0u32;
            for px in tile.as_chunks::<4>().0 {
                if px[3] >= 128 {
                    let y = 0.299 * px[0] as f32 + 0.587 * px[1] as f32 + 0.114 * px[2] as f32;
                    sum_y += y;
                    sum_y2 += y * y;
                    opaque_n += 1;
                }
            }
            let frac = opaque_n as f32 / 256.0;
            let r_label = if opaque_n >= 4 {
                let mean = sum_y / opaque_n as f32;
                let var = (sum_y2 / opaque_n as f32 - mean * mean).max(0.0);
                let std = var.sqrt();
                if std < 10.0 {
                    "smooth"
                } else if std < 26.0 {
                    "textured"
                } else {
                    "noisy"
                }
            } else {
                "smooth"
            };
            (r_label, frac)
        } else {
            ("textured", 1.0f32)
        };

        // Compute 3D bounding dimensions & solid fill fraction from custom 3D model boxes or shape hint
        let (raw_bbox, geom_fill) = if let Some(ref mdef) = b.model_def {
            if let Some(cm) = mdef.models.iter().find(|m| !m.elements.is_empty()) {
                let mut bmin = [f32::INFINITY; 3];
                let mut bmax = [f32::NEG_INFINITY; 3];
                let mut vol_sum = 0.0f32;
                for el in &cm.elements {
                    for a in 0..3 {
                        let lo = el.from[a].min(el.to[a]);
                        let hi = el.from[a].max(el.to[a]);
                        bmin[a] = bmin[a].min(lo);
                        bmax[a] = bmax[a].max(hi);
                    }
                    let vx = (el.to[0].clamp(0.0, 1.0) - el.from[0].clamp(0.0, 1.0)).abs();
                    let vy = (el.to[1].clamp(0.0, 1.0) - el.from[1].clamp(0.0, 1.0)).abs();
                    let vz = (el.to[2].clamp(0.0, 1.0) - el.from[2].clamp(0.0, 1.0)).abs();
                    vol_sum += vx * vy * vz;
                }
                let dx = (bmax[0] - bmin[0]).clamp(0.05, 4.0);
                let dy = (bmax[1] - bmin[1]).clamp(0.05, 4.0);
                let dz = (bmax[2] - bmin[2]).clamp(0.05, 4.0);
                ([dx, dy, dz], vol_sum.clamp(0.02, 1.0))
            } else {
                ([1.0, 1.0, 1.0], 1.0)
            }
        } else {
            match b.shape_hint.as_str() {
                "full_cube" => ([1.0, 1.0, 1.0], 1.0),
                "slab" => ([1.0, 0.5, 1.0], 0.50),
                "stairs" => ([1.0, 1.0, 1.0], 0.75),
                "wall" => ([0.5, 1.0, 0.5], 0.30),
                "fence" | "fence_gate" => ([0.25, 1.0, 0.25], 0.16),
                "pane" | "bars" => ([1.0, 1.0, 0.15], 0.12),
                "door" => ([1.0, 1.0, 0.2], 0.19),
                "trapdoor" => ([1.0, 0.2, 1.0], 0.19),
                "lantern" => ([0.4, 0.55, 0.4], 0.15),
                "carpet" | "pressure_plate" => ([1.0, 0.05, 1.0], 0.06),
                "cross_plant" | "torch" | "chain" | "rod" => ([0.4, 0.8, 0.4], 0.08),
                _ => ([1.0, 1.0, 1.0], 0.85),
            }
        };

        let round05 = |v: f32| ((v * 20.0).round() / 20.0).max(0.05);
        let bbox = [
            round05(raw_bbox[0]),
            round05(raw_bbox[1]),
            round05(raw_bbox[2]),
        ];
        let tex_factor = if b.has_cutout || b.transparent {
            opaque_tex_frac.clamp(0.05, 1.0)
        } else {
            1.0
        };
        let solid_frac = (geom_fill * tex_factor).clamp(0.0, 1.0);
        let hollow_pct = ((1.0 - solid_frac) * 100.0).round().clamp(0.0, 100.0) as u8;

        let mut tags = String::new();
        if b.emissive {
            tags.push_str(" emissive");
        }
        if b.transparent {
            tags.push_str(" transparent");
        }
        let visual = format!(
            "{} L{} {} {:.2}x{:.2}x{:.2} hollow:{}%{}",
            hex, luma, roughness, bbox[0], bbox[1], bbox[2], hollow_pct, tags
        );
        (hex, luma, roughness, bbox, hollow_pct, visual)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    fn make_solid_png(r: u8, g: u8, b: u8, a: u8) -> Vec<u8> {
        let mut rgba = vec![0u8; 16 * 16 * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[0] = r;
            px[1] = g;
            px[2] = b;
            px[3] = a;
        }
        let mut out = Vec::new();
        PngEncoder::new(&mut out)
            .write_image(&rgba, 16, 16, ColorType::Rgba8.into())
            .unwrap();
        out
    }

    #[test]
    fn test_mod_jar_parser_synthetic_and_decocraft() {
        let assets = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets");
        let tmp_mods = std::env::temp_dir().join(format!("ouranix_mod_test_{}", now_unix()));
        let _ = fs::remove_dir_all(&tmp_mods);

        let mut reg = ModRegistry::init(assets, tmp_mods.clone());
        let base_n = reg.tiles.len();

        // 1. Build a synthetic NeoForge architectural mod JAR in memory
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut cursor);
            let opt = SimpleFileOptions::default();
            zw.start_file("META-INF/neoforge.mods.toml", opt).unwrap();
            zw.write_all(b"[[mods]]\nmodId=\"aetherarch\"\ndisplayName=\"Aether Architecture\"\nversion=\"1.2.0\"\n[[dependencies.aetherarch]]\nmodId=\"minecraft\"\nversionRange=\"[1.21.1,1.22)\"\n").unwrap();
            zw.start_file("assets/aetherarch/lang/zh_cn.json", opt)
                .unwrap();
            zw.write_all(r#"{"block.aetherarch.gilded_pillar":"鎏金柱","block.aetherarch.azure_lantern":"苍蓝宫灯"}"#.as_bytes()).unwrap();
            zw.start_file("assets/aetherarch/blockstates/gilded_pillar.json", opt)
                .unwrap();
            zw.write_all(br#"{"variants":{"axis=y":{"model":"aetherarch:block/gilded_pillar"},"axis=x":{"model":"aetherarch:block/gilded_pillar","x":90}}}"#).unwrap();
            zw.start_file("assets/aetherarch/blockstates/azure_lantern.json", opt)
                .unwrap();
            zw.write_all(br#"{"variants":{"hanging=false":{"model":"aetherarch:block/azure_lantern"},"hanging=true":{"model":"aetherarch:block/azure_lantern"}}}"#).unwrap();
            zw.start_file("assets/aetherarch/models/block/gilded_pillar.json", opt)
                .unwrap();
            zw.write_all(br#"{"parent":"minecraft:block/cube_column","textures":{"end":"aetherarch:block/gilded_top","side":"aetherarch:block/gilded_side"}}"#).unwrap();
            zw.start_file("assets/aetherarch/models/block/azure_lantern.json", opt)
                .unwrap();
            zw.write_all(br#"{"parent":"minecraft:block/template_lantern","textures":{"lantern":"aetherarch:block/azure_lantern"}}"#).unwrap();
            zw.start_file("assets/aetherarch/textures/block/gilded_top.png", opt)
                .unwrap();
            zw.write_all(&make_solid_png(235, 195, 70, 255)).unwrap();
            zw.start_file("assets/aetherarch/textures/block/gilded_side.png", opt)
                .unwrap();
            zw.write_all(&make_solid_png(210, 170, 50, 255)).unwrap();
            zw.start_file("assets/aetherarch/textures/block/azure_lantern.png", opt)
                .unwrap();
            zw.write_all(&make_solid_png(60, 200, 245, 255)).unwrap();
            zw.finish().unwrap();
        }
        let rep = reg
            .import_jar_bytes(&cursor.into_inner(), "aetherarch-1.2.0.jar")
            .unwrap();
        assert_eq!(rep.mod_info.mod_id, "aetherarch");
        assert_eq!(rep.mod_info.loader, "neoforge");
        assert!(
            rep.mod_info
                .compatible_mc_versions
                .contains(&"1.21.1".to_string())
        );
        assert_eq!(rep.blocks_added, 2);

        // 1b. Build a synthetic MC 1.20.1 Forge composite-model mod JAR!
        let mut cursor_f = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut cursor_f);
            let opt = SimpleFileOptions::default();
            zw.start_file("META-INF/mods.toml", opt).unwrap();
            zw.write_all(b"[[mods]]\nmodId=\"oldforge\"\ndisplayName=\"Old Forge Decor\"\nversion=\"1.0.0\"\n[[dependencies.oldforge]]\nmodId=\"forge\"\nversionRange=\"[47,)\"\n[[dependencies.oldforge]]\nmodId=\"minecraft\"\nversionRange=\"[1.20.1,1.21)\"\n").unwrap();
            zw.start_file("data/oldforge/tags/blocks/mineable/pickaxe.json", opt)
                .unwrap();
            zw.write_all(br#"{"values":["oldforge:bronze_arch"]}"#)
                .unwrap();
            zw.start_file("assets/oldforge/blockstates/bronze_arch.json", opt)
                .unwrap();
            zw.write_all(
                br#"{"variants":{"facing=north":{"model":"oldforge:block/bronze_arch"}}}"#,
            )
            .unwrap();
            zw.start_file("assets/oldforge/models/block/bronze_arch.json", opt)
                .unwrap();
            zw.write_all(br#"{"loader":"forge:composite","children":{"base":{"textures":{"all":"oldforge:block/bronze_arch"}}}}"#).unwrap();
            zw.start_file("assets/oldforge/textures/block/bronze_arch.png", opt)
                .unwrap();
            zw.write_all(&make_solid_png(170, 122, 66, 255)).unwrap();
            zw.finish().unwrap();
        }
        let frep = reg
            .import_jar_bytes(&cursor_f.into_inner(), "oldforge-1.20.1-forge.jar")
            .unwrap();
        assert_eq!(frep.mod_info.loader, "forge");
        assert_eq!(
            frep.mod_info.compatible_mc_versions,
            vec!["1.20.1".to_string()]
        );
        assert!(reg.blocks.contains_key("oldforge:bronze_arch"));
        let ba = reg.blocks.get("oldforge:bronze_arch").unwrap();
        assert_eq!(ba.rgb, [170, 122, 66]);
        assert!(ba.categories.contains(&"pickaxe".to_string()));
        assert_eq!(rep.textures_added, 3);
        assert_eq!(frep.textures_added, 1);
        assert_eq!(reg.tiles.len(), base_n + 4);

        let gp = reg.blocks.get("aetherarch:gilded_pillar").unwrap();
        assert_eq!(gp.display_name_zh, "鎏金柱");
        assert_ne!(gp.top_tile, gp.side_tile);
        assert!(gp.properties.contains_key("axis"));

        let al = reg.blocks.get("aetherarch:azure_lantern").unwrap();
        assert!(al.emissive);
        assert_eq!(al.shape_hint, "lantern");

        let sr = reg.search_blocks(Some("aetherarch"), Some("鎏金"), None, Some("gold"), 20, 0);
        assert_eq!(sr["total_matched"].as_u64().unwrap(), 1);
        let gp_res = &sr["blocks"][0];
        assert!(gp_res["hex"].as_str().unwrap().starts_with('#'));
        assert!(gp_res["luma"].as_u64().unwrap() > 50);
        assert_eq!(gp_res["roughness"].as_str().unwrap(), "smooth");
        assert_eq!(gp_res["hollow_pct"].as_u64().unwrap(), 0);
        assert!(gp_res["visual"].as_str().unwrap().contains("hollow:0%"));

        let sr_lantern = reg.search_blocks(Some("aetherarch"), Some("lantern"), None, None, 10, 0);
        let al_res = &sr_lantern["blocks"][0];
        assert!(al_res["hollow_pct"].as_u64().unwrap() >= 50);
        assert!(al_res["visual"].as_str().unwrap().contains("emissive"));

        // 2. If user's real decocraft-3.0.9-1.21.11-fabric.jar is present on disk, stress-test it!
        let deco_path =
            Path::new(r"D:\Server\Others\Minecraft\Reference\decocraft-3.0.9-1.21.11-fabric.jar");
        if deco_path.is_file() {
            let deco_bytes = fs::read(deco_path).unwrap();
            let drep = reg
                .import_jar_bytes(&deco_bytes, "decocraft-3.0.9-1.21.11-fabric.jar")
                .unwrap();
            assert_eq!(drep.mod_info.mod_id, "decocraft");
            assert_eq!(drep.mod_info.loader, "fabric");
            assert!(
                drep.blocks_added > 3000,
                "Expected >3000 Decocraft blocks, got {}",
                drep.blocks_added
            );
            assert!(
                drep.textures_added > 2000,
                "Expected >2000 Decocraft textures, got {}",
                drep.textures_added
            );
            assert!(
                drep.atlas_grid_cols >= 64,
                "Atlas should dynamically expand for Decocraft!"
            );
            let ch = reg.blocks.get("decocraft:chandelier_medieval").unwrap();
            assert!(
                ch.emissive,
                "Decocraft medieval chandelier should be detected as emissive!"
            );
            assert!(ch.properties.contains_key("facing"));
            println!(
                "REAL DECOCRAFT TEST PASS: {} blocks, {} textures, atlas={}x{} ({}px) in {}ms!",
                drep.blocks_added,
                drep.textures_added,
                drep.atlas_grid_cols,
                drep.atlas_grid_cols,
                drep.atlas_px,
                drep.elapsed_ms
            );
        }

        let _ = fs::remove_dir_all(&tmp_mods);
    }

    #[test]
    fn test_local_path_import_strictly_confined_with_io_guard() {
        let assets = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets");
        let tmp_root = std::env::temp_dir().join(format!(
            "ouranix_mod_confinement_{}_{}",
            std::process::id(),
            now_unix()
        ));
        let _ = fs::remove_dir_all(&tmp_root);
        let mods_dir = tmp_root.join("mods");
        let outside_dir = tmp_root.join("outside");
        fs::create_dir_all(&outside_dir).unwrap();

        let mut reg = ModRegistry::init_with_auto_mc_jar(assets, mods_dir.clone(), false);

        // Build a minimal valid synthetic mod JAR
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut cursor);
            let opt = SimpleFileOptions::default();
            zw.start_file("META-INF/neoforge.mods.toml", opt).unwrap();
            zw.write_all(b"[[mods]]\nmodId=\"confinedmod\"\ndisplayName=\"Confined Mod\"\nversion=\"1.0.0\"\n")
                .unwrap();
            zw.start_file("assets/confinedmod/blockstates/jade_tile.json", opt)
                .unwrap();
            zw.write_all(br#"{"variants":{"":{"model":"confinedmod:block/jade_tile"}}}"#)
                .unwrap();
            zw.start_file("assets/confinedmod/models/block/jade_tile.json", opt)
                .unwrap();
            zw.write_all(br#"{"parent":"minecraft:block/cube_all","textures":{"all":"confinedmod:block/jade_tile"}}"#)
                .unwrap();
            zw.start_file("assets/confinedmod/textures/block/jade_tile.png", opt)
                .unwrap();
            zw.write_all(&make_solid_png(70, 185, 130, 255)).unwrap();
            zw.finish().unwrap();
        }
        let jar_bytes = cursor.into_inner();

        // 1. Place identical JAR outside mods_dir -> MUST be rejected by absolute path & traversal
        let outside_jar = outside_dir.join("escape.jar");
        fs::write(&outside_jar, &jar_bytes).unwrap();
        assert!(
            reg.import_from_local_path(&outside_jar.to_string_lossy())
                .is_err(),
            "Absolute path outside mods/ must be rejected"
        );
        assert!(
            reg.import_from_local_path("../outside/escape.jar").is_err(),
            "Relative traversal ../ must be rejected"
        );
        assert!(
            reg.import_from_local_path("..\\outside\\escape.jar")
                .is_err(),
            "Windows backslash traversal must be rejected"
        );
        assert!(
            reg.import_from_local_path("CON.jar").is_err(),
            "Windows reserved device name must be rejected"
        );

        // 2. Non-archive file inside mods/ must be rejected
        fs::write(mods_dir.join("secret.txt"), b"not a jar").unwrap();
        assert!(
            reg.import_from_local_path("secret.txt").is_err(),
            "Non-.jar/.zip file inside mods/ must be rejected"
        );

        // 3. Valid single filename inside mods/ succeeds
        fs::write(mods_dir.join("confinedmod.jar"), &jar_bytes).unwrap();
        let reps = reg.import_from_local_path("confinedmod.jar").unwrap();
        assert_eq!(reps.len(), 1);
        assert_eq!(reps[0].mod_info.mod_id, "confinedmod");
        assert!(reg.blocks.contains_key("confinedmod:jade_tile"));

        // 4. "." rescans confined mods/ directory safely
        let reps_all = reg.import_from_local_path(".").unwrap();
        assert_eq!(reps_all.len(), 1);

        // 5. Resource pack local_path confinement
        let mut rp_cur = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut rp_cur);
            let opt = SimpleFileOptions::default();
            zw.start_file("pack.mcmeta", opt).unwrap();
            zw.write_all(br#"{"pack":{"pack_format":34,"description":"Confined RP"}}"#)
                .unwrap();
            zw.start_file("assets/minecraft/textures/block/stone.png", opt)
                .unwrap();
            zw.write_all(&make_solid_png(120, 125, 130, 255)).unwrap();
            zw.finish().unwrap();
        }
        let rp_bytes = rp_cur.into_inner();
        let outside_rp = outside_dir.join("escape_rp.zip");
        fs::write(&outside_rp, &rp_bytes).unwrap();
        assert!(
            reg.import_resource_pack_from_local_path(&outside_rp.to_string_lossy())
                .is_err(),
            "Absolute path outside resourcepacks/ must be rejected"
        );
        assert!(
            reg.import_resource_pack_from_local_path("../outside/escape_rp.zip")
                .is_err(),
            "Traversal outside resourcepacks/ must be rejected"
        );
        fs::write(reg.resourcepacks_dir.join("notes.txt"), b"nope").unwrap();
        assert!(
            reg.import_resource_pack_from_local_path("notes.txt")
                .is_err(),
            "Non-.zip/.jar file inside resourcepacks/ must be rejected"
        );
        fs::write(reg.resourcepacks_dir.join("confined_rp.zip"), &rp_bytes).unwrap();
        let rp_info = reg
            .import_resource_pack_from_local_path("confined_rp.zip")
            .unwrap();
        assert_eq!(rp_info.filename, "confined_rp.zip");

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn test_mod_jar_disk_cache_sha256_invalidation_and_diagnostics() {
        let src_meta = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets")
            .join("atlas_meta.json");
        let tmp_root = std::env::temp_dir().join(format!(
            "ouranix_mod_cache_diag_{}_{}",
            std::process::id(),
            now_unix()
        ));
        let _ = fs::remove_dir_all(&tmp_root);
        let assets_dir = tmp_root.join("assets");
        let mods_dir = tmp_root.join("mods");
        fs::create_dir_all(&assets_dir).unwrap();
        fs::create_dir_all(&mods_dir).unwrap();
        fs::copy(&src_meta, assets_dir.join("atlas_meta.json")).unwrap();

        let write_diag_jar = |path: &Path, tex_rgb: [u8; 3]| {
            let f = fs::File::create(path).unwrap();
            let mut zw = ZipWriter::new(f);
            let opt = SimpleFileOptions::default();
            zw.start_file("META-INF/neoforge.mods.toml", opt).unwrap();
            zw.write_all(
                b"[[mods]]\nmodId=\"diagmod\"\ndisplayName=\"Diag Mod\"\nversion=\"1.0.0\"\n",
            )
            .unwrap();
            // Block 1: healthy textured block
            zw.start_file("assets/diagmod/blockstates/ok_tile.json", opt)
                .unwrap();
            zw.write_all(br#"{"variants":{"":{"model":"diagmod:block/ok_tile"}}}"#)
                .unwrap();
            zw.start_file("assets/diagmod/models/block/ok_tile.json", opt)
                .unwrap();
            zw.write_all(br#"{"parent":"minecraft:block/cube_all","textures":{"all":"diagmod:block/ok_tile"}}"#).unwrap();
            zw.start_file("assets/diagmod/textures/block/ok_tile.png", opt)
                .unwrap();
            zw.write_all(&make_solid_png(tex_rgb[0], tex_rgb[1], tex_rgb[2], 255))
                .unwrap();
            // Block 2: missing texture + unsupported custom OBJ loader
            zw.start_file("assets/diagmod/blockstates/broken_obj.json", opt)
                .unwrap();
            zw.write_all(br#"{"variants":{"":{"model":"diagmod:block/broken_obj"}}}"#)
                .unwrap();
            zw.start_file("assets/diagmod/models/block/broken_obj.json", opt)
                .unwrap();
            zw.write_all(
                br#"{"loader":"neoforge:obj","textures":{"all":"diagmod:block/nonexistent_tex"}}"#,
            )
            .unwrap();
            zw.finish().unwrap();
        };

        let jar_path = mods_dir.join("diagmod.jar");
        write_diag_jar(&jar_path, [40, 180, 110]);

        // Cold load: parses JAR, writes disk cache, reports structured diagnostics
        let reg1 = ModRegistry::init_with_auto_mc_jar(assets_dir.clone(), mods_dir.clone(), false);
        assert!(!reg1.mod_cache_hit, "first cold load must be a cache miss");
        assert_eq!(reg1.atlas_mode(), "procedural_fallback");
        let d1 = reg1.atlas_diagnostics();
        assert_eq!(d1.atlas_mode, "procedural_fallback");
        assert!(!d1.mod_cache_hit);
        assert!(
            d1.unsupported_model_syntax
                .iter()
                .any(|s| s.contains("neoforge:obj")),
            "diagnostics must flag unsupported custom model loader: {:?}",
            d1.unsupported_model_syntax
        );
        assert!(
            d1.missing_textures
                .iter()
                .any(|s| s.contains("diagmod:block/nonexistent_tex"))
                || d1.missing_texture_count > d1.total_vanilla_blocks,
            "diagnostics must record missing mod texture"
        );
        assert!(
            d1.fallback_blocks.iter().any(|s| s == "diagmod:broken_obj")
                || d1.fallback_block_count > d1.total_vanilla_blocks,
            "diagnostics must record mod fallback block"
        );
        assert_eq!(
            reg1.blocks.get("diagmod:ok_tile").unwrap().rgb,
            [40, 180, 110]
        );
        assert!(mods_dir.join(MOD_CACHE_INDEX_FILE).is_file());
        assert!(mods_dir.join(MOD_CACHE_TILES_FILE).is_file());

        // Second cold start with unchanged JAR: MUST hit mod disk cache!
        let reg2 = ModRegistry::init_with_auto_mc_jar(assets_dir.clone(), mods_dir.clone(), false);
        assert!(reg2.mod_cache_hit, "unchanged mod JAR must hit disk cache");
        let d2 = reg2.atlas_diagnostics();
        assert!(d2.mod_cache_hit);
        assert_eq!(d2.unsupported_model_count, d1.unsupported_model_count);
        assert_eq!(
            reg2.blocks.get("diagmod:ok_tile").unwrap().rgb,
            [40, 180, 110]
        );

        // Mutate JAR contents (new color, same filename/approximate size/same second) -> SHA-256 invalidates cache!
        write_diag_jar(&jar_path, [220, 75, 45]);
        let reg3 = ModRegistry::init_with_auto_mc_jar(assets_dir, mods_dir, false);
        assert!(
            !reg3.mod_cache_hit,
            "modified mod JAR must invalidate cache via SHA-256"
        );
        assert_eq!(
            reg3.blocks.get("diagmod:ok_tile").unwrap().rgb,
            [220, 75, 45]
        );

        let _ = fs::remove_dir_all(&tmp_root);
    }
}
