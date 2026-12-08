use crate::export_mca::export_litematic;
use crate::import_world::{
    ImportOptions, import_schematic_bytes, transform_block_spec, transform_local_xz,
};
use crate::mods::ModRegistry;
use crate::projects::{now_unix, write_file_atomic};
use crate::raycast::render_camera_png;
use crate::world::World;
use image::{ImageBuffer, Rgba};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

/// Modular connection port on a reusable 3D asset (for walls, roads, corridors, roofs, pipes!).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssetSocket {
    pub name: String,
    pub pos: [i32; 3], // Local [x, y, z] inside [0..w, 0..h, 0..d]
    pub dir: String,   // "north" | "south" | "east" | "west" | "up" | "down"
    #[serde(default)]
    pub kind: String, // Optional compatibility class, e.g. "wall", "road", "corridor"
}

/// Persistent metadata stored in `<root>/library/<id>.meta.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetMeta {
    pub id: String,
    pub name: String,
    pub category: String,
    /// Optional multi-level tree path (e.g. `"buildings/east_asian/pagoda"`, `"props/cyberpunk/neon"`).
    /// Auto-defaults to `category` when empty for 100% backward compatibility!
    #[serde(default)]
    pub tree_path: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub description: String,
    pub size: [i32; 3], // [w, h, d]
    pub block_count: usize,
    pub block_entities_count: usize,
    pub display_entities_count: usize,
    pub anchor: [i32; 3], // Local ground/pivot point (default [w/2, 0, d/2])
    pub facing: String,   // "north" | "south" | "east" | "west"
    pub mc_version: String,
    #[serde(default)]
    pub required_mods: Vec<String>,
    #[serde(default)]
    pub palette_summary: Vec<String>,
    #[serde(default)]
    pub sockets: Vec<AssetSocket>,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default)]
    pub has_thumbnail: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SaveAssetParams {
    pub id: Option<String>,
    pub name: String,
    pub category: String,
    pub tree_path: Option<String>,
    pub tags: Vec<String>,
    pub description: String,
    pub anchor: Option<[i32; 3]>,
    pub facing: Option<String>,
    pub sockets: Vec<AssetSocket>,
    pub trim_air: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AssetSearchQuery {
    pub query: Option<String>,
    pub category: Option<String>,
    pub tree_path: Option<String>,
    pub tags: Vec<String>,
    pub max_size: Option<[i32; 3]>,
    pub min_size: Option<[i32; 3]>,
    pub vanilla_only: bool,
    pub has_sockets: bool,
    pub socket_kind: Option<String>,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone)]
pub struct PasteAssetOptions {
    pub rotate_y: i32,
    pub mirror_x: bool,
    pub mirror_z: bool,
    pub use_anchor: bool,
    pub auto_ground: bool,
    pub skip_air: bool,
    pub palette_remap: HashMap<String, String>,
    pub foundation_block: Option<String>,
    pub foundation_max_drop: i32,
}

impl Default for PasteAssetOptions {
    fn default() -> Self {
        Self {
            rotate_y: 0,
            mirror_x: false,
            mirror_z: false,
            use_anchor: true,
            auto_ground: false,
            skip_air: true,
            palette_remap: HashMap::new(),
            foundation_block: None,
            foundation_max_drop: 16,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WorldSocketInfo {
    pub name: String,
    pub kind: String,
    pub pos: [i32; 3],
    pub dir: String,
    pub next_attach_pos: [i32; 3],
    pub connected: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PasteAssetReport {
    pub asset_id: String,
    pub asset_name: String,
    pub instances: usize,
    pub blocks_placed: usize,
    pub block_entities_placed: usize,
    pub display_entities_placed: usize,
    pub foundations_placed: usize,
    pub missing_mods: Vec<String>,
    pub bounds: Option<[i32; 6]>,
    pub sockets_world: Vec<WorldSocketInfo>,
}

/// Persistent 3D Structure Asset Library backed by `<root>/library/`.
/// Every asset is stored as lossless `<id>.litematic` + `<id>.meta.json` + `<id>.png` isometric thumbnail.
pub struct AssetLibrary {
    pub library_dir: PathBuf,
    pub assets_dir: PathBuf,
    pub index: BTreeMap<String, AssetMeta>,
}

pub fn sanitize_asset_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else if (ch.is_whitespace() || ch == '.' || ch == '/' || ch == '\\' || ch == ':')
            && !out.ends_with('_')
        {
            out.push('_');
        }
    }
    let clean = out.trim_matches(|c| c == '_' || c == '-').to_string();
    if clean.is_empty() {
        format!("asset_{}", now_unix())
    } else {
        let mut trimmed: String = clean.chars().take(64).collect();
        if crate::io_guard::is_windows_reserved_name(&trimmed) {
            trimmed = format!("_{}", trimmed);
        }
        trimmed
    }
}

pub fn normalize_category(raw: &str) -> String {
    let c = raw.trim().to_lowercase();
    if c.is_empty() {
        "structure".to_string()
    } else {
        let s: String = c
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        let t = s.trim_matches('_').to_string();
        if t.is_empty() {
            "structure".to_string()
        } else {
            t
        }
    }
}

pub fn normalize_dir(raw: &str) -> String {
    match raw.trim().to_lowercase().as_str() {
        "n" | "north" | "-z" => "north".to_string(),
        "s" | "south" | "+z" => "south".to_string(),
        "e" | "east" | "+x" => "east".to_string(),
        "w" | "west" | "-x" => "west".to_string(),
        "u" | "up" | "+y" => "up".to_string(),
        "d" | "down" | "-y" => "down".to_string(),
        _ => "north".to_string(),
    }
}

pub fn dir_to_step(dir: &str) -> [i32; 3] {
    match dir {
        "north" => [0, 0, -1],
        "south" => [0, 0, 1],
        "east" => [1, 0, 0],
        "west" => [-1, 0, 0],
        "up" => [0, 1, 0],
        "down" => [0, -1, 0],
        _ => [0, 0, -1],
    }
}

pub fn opposite_dir(dir: &str) -> &'static str {
    match dir {
        "north" => "south",
        "south" => "north",
        "east" => "west",
        "west" => "east",
        "up" => "down",
        "down" => "up",
        _ => "south",
    }
}

pub fn transform_dir(dir: &str, turns_cw: i32, mirror_x: bool, mirror_z: bool) -> String {
    let mut cur = match dir {
        "east" if mirror_x => "west",
        "west" if mirror_x => "east",
        "north" if mirror_z => "south",
        "south" if mirror_z => "north",
        other => other,
    };
    let t = turns_cw.rem_euclid(4);
    for _ in 0..t {
        cur = match cur {
            "north" => "east",
            "east" => "south",
            "south" => "west",
            "west" => "north",
            other => other,
        };
    }
    cur.to_string()
}

fn dir_cw_index(dir: &str) -> Option<i32> {
    match dir {
        "north" => Some(0),
        "east" => Some(1),
        "south" => Some(2),
        "west" => Some(3),
        _ => None,
    }
}

/// Normalize a multi-level asset tree path (e.g. `"buildings/east_asian/pagoda"`), keeping backward-compatible categories.
pub fn normalize_tree_path(raw: &str, fallback_cat: &str) -> String {
    let segs: Vec<String> = raw
        .trim()
        .replace('\\', "/")
        .split('/')
        .map(|s| {
            s.trim()
                .to_lowercase()
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect::<String>()
                .trim_matches('_')
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .take(5)
        .collect();
    if segs.is_empty() {
        normalize_category(fallback_cat)
    } else {
        segs.join("/")
    }
}

/// Apply user/AI `palette_remap` rules to a block spec (preserving blockstate properties!).
/// Supports:
/// - Exact block mapping: `"oak_planks" -> "spruce_planks"` or `"minecraft:oak_planks" -> "minecraft:spruce_planks"`
/// - Wood family shortcut: `"wood:oak" -> "dark_oak"` or `"family:oak" -> "spruce"`
/// - Color family shortcut: `"color:white" -> "cyan"`
/// - Stone family shortcut: `"stone:stone_brick" -> "deepslate_brick"`
/// - Copper oxidation family shortcut: `"copper:copper" -> "oxidized"`, `"copper:exposed" -> "weathered"`, `"copper:cut_copper" -> "oxidized_cut_copper"`!
pub fn apply_palette_remap(spec: &str, remap: &HashMap<String, String>) -> String {
    if remap.is_empty() {
        return spec.to_string();
    }
    let (head, props) = match spec.find('[') {
        Some(idx) => (&spec[..idx], &spec[idx..]),
        None => (spec, ""),
    };
    let clean_base = head.strip_prefix("minecraft:").unwrap_or(head);

    // 1. Direct exact match (with or without minecraft: namespace)
    if let Some(dst) = remap.get(head).or_else(|| remap.get(clean_base)) {
        let d = dst.trim();
        if d.contains('[') {
            return if d.contains(':') {
                d.to_string()
            } else {
                format!("minecraft:{}", d)
            };
        }
        let d_full = if d.contains(':') {
            d.to_string()
        } else {
            format!("minecraft:{}", d)
        };
        return format!("{}{}", d_full, props);
    }

    // 2. Family / prefix shortcuts (`wood:oak -> spruce`, `copper:copper -> oxidized`, `color:red -> blue`, `stone:stone_brick -> deepslate_brick`)
    if head.starts_with("minecraft:") || !head.contains(':') {
        // 2a. Dedicated `copper:` oxidation-stage swap family!
        for (k, v) in remap {
            if let Some(src_c) = k.strip_prefix("copper:") {
                let dst_c = v.trim().strip_prefix("copper:").unwrap_or(v.trim());
                let norm_stage = |s: &str| -> &'static str {
                    let sl = s.trim().to_lowercase();
                    if sl.contains("oxidized") {
                        "oxidized"
                    } else if sl.contains("weathered") {
                        "weathered"
                    } else if sl.contains("exposed") {
                        "exposed"
                    } else {
                        "fresh"
                    }
                };
                let (no_wax, is_waxed) = match clean_base.strip_prefix("waxed_") {
                    Some(r) => (r, true),
                    None => (clean_base, false),
                };
                let (cur_stage, stem) = if let Some(r) = no_wax.strip_prefix("oxidized_") {
                    ("oxidized", r)
                } else if let Some(r) = no_wax.strip_prefix("weathered_") {
                    ("weathered", r)
                } else if let Some(r) = no_wax.strip_prefix("exposed_") {
                    ("exposed", r)
                } else {
                    ("fresh", no_wax)
                };
                let is_copper_family = (stem == "copper_block"
                    || stem == "copper"
                    || stem.contains("copper")
                    || stem == "lightning_rod")
                    && !stem.ends_with("_ore")
                    && !stem.starts_with("raw_")
                    && !stem.ends_with("_torch");
                if is_copper_family && cur_stage == norm_stage(src_c) {
                    let target_stage = norm_stage(dst_c);
                    if target_stage != cur_stage {
                        let wax_p = if is_waxed { "waxed_" } else { "" };
                        let out_base = match (stem, target_stage) {
                            ("copper_block", "fresh") => format!("{}copper_block", wax_p),
                            ("copper_block", st) => format!("{}{}_copper", wax_p, st),
                            ("copper", "fresh") => format!("{}copper_block", wax_p),
                            ("copper", st) => format!("{}{}_copper", wax_p, st),
                            (other, "fresh") => format!("{}{}", wax_p, other),
                            (other, st) => format!("{}{}_{}", wax_p, st, other),
                        };
                        return format!("minecraft:{}{}", out_base, props);
                    }
                }
            }
        }

        for (k, v) in remap {
            if let Some(src_fam) = k
                .strip_prefix("wood:")
                .or_else(|| k.strip_prefix("family:"))
                .or_else(|| k.strip_prefix("color:"))
                .or_else(|| k.strip_prefix("stone:"))
            {
                let dst_fam = v
                    .trim()
                    .strip_prefix("wood:")
                    .or_else(|| v.trim().strip_prefix("family:"))
                    .or_else(|| v.trim().strip_prefix("color:"))
                    .or_else(|| v.trim().strip_prefix("stone:"))
                    .unwrap_or(v.trim());
                if src_fam.is_empty() || dst_fam.is_empty() || src_fam == dst_fam {
                    continue;
                }
                if clean_base == src_fam {
                    return format!("minecraft:{}{}", dst_fam, props);
                }
                let stripped_prefix = format!("stripped_{}_", src_fam);
                if let Some(rest) = clean_base.strip_prefix(&stripped_prefix) {
                    return format!("minecraft:stripped_{}_{}{}", dst_fam, rest, props);
                }
                let direct_prefix = format!("{}_", src_fam);
                if let Some(rest) = clean_base.strip_prefix(&direct_prefix) {
                    return format!("minecraft:{}_{}{}", dst_fam, rest, props);
                }
                let plural_src = format!("{}s", src_fam);
                if clean_base == plural_src {
                    return format!("minecraft:{}s{}", dst_fam, props);
                }
            }
        }
    }

    spec.to_string()
}

/// Render a clean 256x256 3/4 isometric thumbnail PNG of a staged temp world.
fn render_asset_thumbnail(staging: &World) -> Vec<u8> {
    let bounds = staging.occupied_bounds().unwrap_or([0, 0, 0, 1, 1, 1]);
    let cx = (bounds[0] + bounds[3]) as f32 * 0.5 + 0.5;
    let cy = (bounds[1] + bounds[4]) as f32 * 0.5 + 0.5;
    let cz = (bounds[2] + bounds[5]) as f32 * 0.5 + 0.5;
    let sx = (bounds[3] - bounds[0] + 1).max(1) as f32;
    let sy = (bounds[4] - bounds[1] + 1).max(1) as f32;
    let sz = (bounds[5] - bounds[2] + 1).max(1) as f32;
    let radius = (sx * sx + sy * sy + sz * sz).sqrt() * 0.5;
    let dist = (radius * 2.25).max(5.5);
    let yaw = 42.0f32.to_radians();
    let pitch = 28.0f32.to_radians();
    let cam = [
        cx + dist * pitch.cos() * yaw.sin(),
        cy + dist * pitch.sin(),
        cz + dist * pitch.cos() * yaw.cos(),
    ];
    render_camera_png(
        staging,
        &crate::raycast::CameraView::new(
            cam,
            [cx, cy, cz],
            42.0,
            [256, 256],
            (dist * 3.0).max(96.0),
            "day",
            None,
        ),
    )
}

/// Minimal 5x7 pixel bitmap font for contact-sheet index badges (#1..#9) with zero font dependencies!
fn draw_digit_5x7(
    img: &mut ImageBuffer<Rgba<u8>, Vec<u8>>,
    x0: u32,
    y0: u32,
    ch: char,
    scale: u32,
    col: Rgba<u8>,
) {
    let rows: [u8; 7] = match ch {
        '#' => [
            0b01010, 0b11111, 0b01010, 0b01010, 0b11111, 0b01010, 0b00000,
        ],
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110,
        ],
        _ => [0; 7],
    };
    let (iw, ih) = img.dimensions();
    for (ry, bits) in rows.iter().enumerate() {
        for rx in 0..5u32 {
            if (bits >> (4 - rx)) & 1 != 0 {
                for sy in 0..scale {
                    for sx in 0..scale {
                        let px = x0 + rx * scale + sx;
                        let py = y0 + (ry as u32) * scale + sy;
                        if px < iw && py < ih {
                            img.put_pixel(px, py, col);
                        }
                    }
                }
            }
        }
    }
}

impl AssetLibrary {
    pub fn init(library_dir: PathBuf, assets_dir: PathBuf, mods: Option<&ModRegistry>) -> Self {
        let _ = fs::create_dir_all(&library_dir);
        let mut lib = Self {
            library_dir,
            assets_dir,
            index: BTreeMap::new(),
        };
        lib.rescan(mods);
        lib
    }

    pub fn litematic_path(&self, id: &str) -> PathBuf {
        self.library_dir.join(format!("{}.litematic", id))
    }

    pub fn meta_path(&self, id: &str) -> PathBuf {
        self.library_dir.join(format!("{}.meta.json", id))
    }

    pub fn thumb_path(&self, id: &str) -> PathBuf {
        self.library_dir.join(format!("{}.png", id))
    }

    pub fn rescan(&mut self, mods: Option<&ModRegistry>) {
        self.index.clear();
        let Ok(rd) = fs::read_dir(&self.library_dir) else {
            return;
        };
        let mut bare_schematics: Vec<PathBuf> = Vec::new();
        for ent in rd.flatten() {
            let p = ent.path();
            if !p.is_file() {
                continue;
            }
            let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if fname.ends_with(".meta.json") {
                if let Ok(txt) = fs::read_to_string(&p)
                    && let Ok(mut meta) = serde_json::from_str::<AssetMeta>(&txt)
                    && self.litematic_path(&meta.id).is_file()
                {
                    meta.has_thumbnail = self.thumb_path(&meta.id).is_file();
                    if meta.tree_path.trim().is_empty() {
                        meta.tree_path = normalize_tree_path(&meta.category, "general");
                    }
                    self.index.insert(meta.id.clone(), meta);
                }
            } else if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
                let ext_l = ext.to_lowercase();
                if matches!(ext_l.as_str(), "litematic" | "schem" | "schematic" | "nbt") {
                    bare_schematics.push(p);
                }
            }
        }
        // Auto-index any manually dropped schematic files that don't have a .meta.json yet!
        for sp in bare_schematics {
            let stem = sp.file_stem().and_then(|s| s.to_str()).unwrap_or("asset");
            let id = sanitize_asset_id(stem);
            if self.index.contains_key(&id) {
                continue;
            }
            if let Ok(raw) = fs::read(&sp) {
                let params = SaveAssetParams {
                    id: Some(id),
                    name: stem.to_string(),
                    category: "imported".to_string(),
                    tree_path: Some("imported".to_string()),
                    tags: vec!["imported".to_string()],
                    description: format!(
                        "Auto-indexed from {}",
                        sp.file_name().and_then(|s| s.to_str()).unwrap_or("")
                    ),
                    anchor: None,
                    facing: Some("north".to_string()),
                    sockets: Vec::new(),
                    trim_air: true,
                };
                let _ = self.import_schematic_bytes_as_asset(&raw, stem, params, mods);
            }
        }
    }

    pub fn list_all(&self) -> Vec<AssetMeta> {
        let mut out: Vec<AssetMeta> = self.index.values().cloned().collect();
        out.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    pub fn categories(&self) -> BTreeMap<String, usize> {
        let mut map = BTreeMap::new();
        for a in self.index.values() {
            *map.entry(a.category.clone()).or_insert(0) += 1;
        }
        map
    }

    /// Build a universal multi-level hierarchical directory TOC (`tree_path`, e.g. `"buildings/east_asian/pagoda"`)
    /// with recursive counts over all assets in the persistent Level-3 library!
    pub fn build_asset_tree(&self, prefix: &str, max_depth: usize) -> Vec<serde_json::Value> {
        let norm_prefix = prefix.trim().trim_matches('/').to_lowercase();
        let mut tree_counts: BTreeMap<String, usize> = BTreeMap::new();
        for a in self.index.values() {
            let eff_tp = if a.tree_path.trim().is_empty() {
                normalize_tree_path(&a.category, "general")
            } else {
                a.tree_path.trim().trim_matches('/').to_lowercase()
            };
            let mut cur = String::new();
            for seg in eff_tp.split('/').filter(|s| !s.is_empty()) {
                if !cur.is_empty() {
                    cur.push('/');
                }
                cur.push_str(seg);
                *tree_counts.entry(cur.clone()).or_insert(0) += 1;
            }
        }
        fn asset_taxonomy_label(path: &str) -> (&'static str, &'static str) {
            match path {
                "buildings" => ("建筑单体与整栋楼阁", "Buildings & Structures"),
                "buildings/east_asian" => ("东亚古建（中式/日式）", "East Asian Buildings"),
                "buildings/medieval" => ("中世纪 / 哥特 / 欧式建筑", "Medieval & Gothic Buildings"),
                "buildings/modern" => ("现代 / 极简 / 商业建筑", "Modern & Contemporary Buildings"),
                "buildings/cyber_scifi" => ("赛博朋克 / 科幻设施", "Cyberpunk & Sci-Fi Buildings"),
                "buildings/desert_byzantine" => {
                    ("荒漠 / 拜占庭 / 绿洲建筑", "Desert & Byzantine Buildings")
                }
                "buildings/fantasy" => ("奇幻 / 精灵 / 魔法建筑", "Fantasy & Elven Buildings"),
                "trees_nature" | "trees" => (
                    "定制古树 / 园林植物与自然景石",
                    "Custom Trees, Gardens & Rocks",
                ),
                "props_street" | "props" => {
                    ("街景小品 / 道具与市场陈设", "Street Props & Furnishings")
                }
                "modular_kits" | "modular" => {
                    ("模块化标准墙段 / 拱廊组件包", "Modular Architectural Kits")
                }
                "vehicles" | "ships" => ("载具 / 车船 / 列车与飞艇", "Vehicles, Ships & Aircraft"),
                "interiors" | "interior" => ("室内成套房间与家具组", "Interior Rooms & Furniture"),
                "custom_heads" => ("自定义 3D 装饰头颅", "Custom Decorative Player Heads"),
                "imported" => ("外部导入投影资产", "Imported Schematic Assets"),
                "general" => ("通用综合资产", "General Assets"),
                _ => ("资产目录分支", "Asset Tree Branch"),
            }
        }
        fn recurse(
            counts: &BTreeMap<String, usize>,
            pref: &str,
            rem_depth: usize,
        ) -> Vec<serde_json::Value> {
            let base_d = if pref.is_empty() {
                0
            } else {
                pref.split('/').filter(|s| !s.is_empty()).count()
            };
            let mut out = Vec::new();
            for (path, &cnt) in counts {
                if !pref.is_empty()
                    && (!path.starts_with(pref)
                        || path.len() <= pref.len()
                        || path.as_bytes()[pref.len()] != b'/')
                {
                    continue;
                }
                let d = path.split('/').filter(|s| !s.is_empty()).count();
                if d == base_d + 1 {
                    let seg = path.rsplit('/').next().unwrap_or(path);
                    let (lzh, len) = asset_taxonomy_label(path);
                    let mut node = serde_json::json!({
                        "path": path,
                        "name": seg,
                        "label_zh": lzh,
                        "label_en": len,
                        "count": cnt,
                    });
                    if rem_depth > 1 {
                        let ch = recurse(counts, path, rem_depth - 1);
                        if !ch.is_empty() {
                            node["children"] = serde_json::json!(ch);
                        }
                    }
                    out.push(node);
                }
            }
            out
        }
        recurse(&tree_counts, &norm_prefix, max_depth.clamp(1, 5))
    }

    /// Resolve a fuzzy/abbreviated Level-3 `tree_path` against all known asset tree prefixes.
    pub fn resolve_asset_tree_path(&self, raw: &str) -> (String, bool) {
        let norm = raw.trim().trim_matches('/').to_lowercase();
        if norm.is_empty() {
            return (norm, false);
        }
        let mut keys: BTreeSet<String> = BTreeSet::new();
        for a in self.index.values() {
            let eff_tp = if a.tree_path.trim().is_empty() {
                normalize_tree_path(&a.category, "general")
            } else {
                a.tree_path.trim().trim_matches('/').to_lowercase()
            };
            let mut cur = String::new();
            for seg in eff_tp.split('/').filter(|s| !s.is_empty()) {
                if !cur.is_empty() {
                    cur.push('/');
                }
                cur.push_str(seg);
                keys.insert(cur.clone());
            }
        }
        if keys.contains(&norm) {
            return (norm, false);
        }
        let raw_tail = norm.rsplit('/').next().unwrap_or(&norm);
        let mut best: Option<(i32, String)> = None;
        for k in &keys {
            let k_tail = k.rsplit('/').next().unwrap_or(k);
            let sc = if k_tail == norm || k_tail == raw_tail {
                10
            } else if k.ends_with(&norm) || k_tail.contains(raw_tail) || raw_tail.contains(k_tail) {
                100 + (k_tail.chars().count() as i32 - raw_tail.chars().count() as i32).abs()
            } else {
                let d = crate::affordance::levenshtein_dist(raw_tail, k_tail);
                if d <= 2 {
                    200 + (d as i32) * 10
                } else {
                    continue;
                }
            };
            if best.as_ref().is_none_or(|(bs, _)| sc < *bs) {
                best = Some((sc, k.clone()));
            }
        }
        match best {
            Some((_, k)) => (k, true),
            None => (norm, false),
        }
    }

    pub fn search(&self, q: &AssetSearchQuery) -> Vec<AssetMeta> {
        let needle = q
            .query
            .as_ref()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());
        let cat = q
            .category
            .as_ref()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty() && s != "all");
        let tp_f = q
            .tree_path
            .as_ref()
            .map(|s| s.trim().trim_matches('/').to_lowercase())
            .filter(|s| !s.is_empty() && s != "all");
        let sk_need = q
            .socket_kind
            .as_ref()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());
        let tag_needs: Vec<String> = q
            .tags
            .iter()
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();

        let mut matched: Vec<AssetMeta> = self
            .index
            .values()
            .filter(|a| {
                if let Some(ref c) = cat {
                    let eff_tp = if a.tree_path.is_empty() {
                        a.category.to_lowercase()
                    } else {
                        a.tree_path.to_lowercase()
                    };
                    if a.category.to_lowercase() != *c
                        && !(eff_tp == *c || eff_tp.starts_with(&format!("{}/", c)))
                    {
                        return false;
                    }
                }
                if let Some(ref tp) = tp_f {
                    let eff_tp = if a.tree_path.is_empty() {
                        a.category.to_lowercase()
                    } else {
                        a.tree_path.to_lowercase()
                    };
                    if !(eff_tp == *tp || eff_tp.starts_with(&format!("{}/", tp))) {
                        return false;
                    }
                }
                if q.vanilla_only && !a.required_mods.is_empty() {
                    return false;
                }
                if q.has_sockets && a.sockets.is_empty() {
                    return false;
                }
                if let Some(ref sk) = sk_need
                    && !a.sockets.iter().any(|s| s.kind.to_lowercase() == *sk)
                {
                    return false;
                }
                if let Some([mx, my, mz]) = q.max_size
                    && ((mx > 0 && a.size[0] > mx)
                        || (my > 0 && a.size[1] > my)
                        || (mz > 0 && a.size[2] > mz))
                {
                    return false;
                }
                if let Some([mnx, mny, mnz]) = q.min_size
                    && (a.size[0] < mnx || a.size[1] < mny || a.size[2] < mnz)
                {
                    return false;
                }
                for tn in &tag_needs {
                    if !a
                        .tags
                        .iter()
                        .any(|t| t.to_lowercase() == *tn || t.to_lowercase().contains(tn))
                    {
                        return false;
                    }
                }
                if let Some(ref n) = needle {
                    let in_id = a.id.to_lowercase().contains(n);
                    let in_name = a.name.to_lowercase().contains(n);
                    let in_desc = a.description.to_lowercase().contains(n);
                    let in_cat = a.category.to_lowercase().contains(n);
                    let in_tp = a.tree_path.to_lowercase().contains(n);
                    let in_tags = a.tags.iter().any(|t| t.to_lowercase().contains(n));
                    let in_pal = a
                        .palette_summary
                        .iter()
                        .any(|p| p.to_lowercase().contains(n));
                    if !(in_id || in_name || in_desc || in_cat || in_tp || in_tags || in_pal) {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect();

        matched.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let lim = if q.limit == 0 { 40 } else { q.limit.min(200) };
        matched.into_iter().skip(q.offset).take(lim).collect()
    }

    pub fn get(&self, id_or_name: &str) -> Option<&AssetMeta> {
        let trimmed = id_or_name.trim();
        if let Some(m) = self.index.get(trimmed) {
            return Some(m);
        }
        let sid = sanitize_asset_id(trimmed);
        if let Some(m) = self.index.get(&sid) {
            return Some(m);
        }
        let low = trimmed.to_lowercase();
        self.index.values().find(|m| m.name.to_lowercase() == low)
    }

    pub fn delete(&mut self, id: &str) -> Result<bool, String> {
        let Some(meta) = self.get(id).cloned() else {
            return Ok(false);
        };
        let _ = fs::remove_file(self.litematic_path(&meta.id));
        let _ = fs::remove_file(self.meta_path(&meta.id));
        let _ = fs::remove_file(self.thumb_path(&meta.id));
        self.index.remove(&meta.id);
        Ok(true)
    }

    /// Persist a staged World (normalized to origin `[0, 0, 0]`) as a complete library asset:
    /// `<id>.litematic` + `<id>.meta.json` + `<id>.png` isometric thumbnail.
    pub fn persist_staged_world(
        &mut self,
        staging: &World,
        params: SaveAssetParams,
    ) -> Result<AssetMeta, String> {
        let occ = staging
            .occupied_bounds()
            .ok_or_else(|| "Cannot save empty asset (zero non-air blocks)".to_string())?;
        let [x0, y0, z0, x1, y1, z1] = occ;
        let sw = (x1 - x0 + 1).max(1);
        let sh = (y1 - y0 + 1).max(1);
        let sd = (z1 - z0 + 1).max(1);

        // Collect palette frequency & required mod namespaces
        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut mod_ns: BTreeSet<String> = BTreeSet::new();
        let mut block_count = 0usize;
        for col in staging.chunks.values() {
            for sec in col.sections.values() {
                if sec.non_air == 0 {
                    continue;
                }
                for &id in sec.blocks.iter() {
                    if id == 0 {
                        continue;
                    }
                    block_count += 1;
                    let vis = staging.palette.vis(id);
                    let head = vis.full_spec.split('[').next().unwrap_or(&vis.full_spec);
                    if let Some((ns, _)) = head.split_once(':')
                        && ns != "minecraft"
                    {
                        mod_ns.insert(ns.to_string());
                    }
                    let key = if head.starts_with("minecraft:") {
                        vis.base_name.clone()
                    } else {
                        head.to_string()
                    };
                    *counts.entry(key).or_insert(0) += 1;
                }
            }
        }
        for de in &staging.display_entities {
            if de.kind == "block_display" && !de.block_spec.is_empty() {
                let head = de.block_spec.split('[').next().unwrap_or(&de.block_spec);
                if let Some((ns, _)) = head.split_once(':')
                    && ns != "minecraft"
                {
                    mod_ns.insert(ns.to_string());
                }
            }
        }
        let mut pal_vec: Vec<(String, usize)> = counts.into_iter().collect();
        pal_vec.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let palette_summary: Vec<String> = pal_vec.into_iter().take(12).map(|(k, _)| k).collect();

        let id = match params.id {
            Some(ref s) if !s.trim().is_empty() => sanitize_asset_id(s),
            _ => sanitize_asset_id(&params.name),
        };
        let name = if params.name.trim().is_empty() {
            id.clone()
        } else {
            params.name.trim().to_string()
        };
        let category = normalize_category(&params.category);
        let tree_path = match params.tree_path.as_deref() {
            Some(tp) if !tp.trim().is_empty() => normalize_tree_path(tp, &category),
            _ => {
                if params.category.contains('/') {
                    normalize_tree_path(&params.category, &category)
                } else {
                    category.clone()
                }
            }
        };
        let mut tags: Vec<String> = params
            .tags
            .into_iter()
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        tags.sort();
        tags.dedup();

        let anchor = params.anchor.unwrap_or([sw / 2, 0, sd / 2]);
        let facing = normalize_dir(params.facing.as_deref().unwrap_or("north"));
        let sockets: Vec<AssetSocket> = params
            .sockets
            .into_iter()
            .map(|s| AssetSocket {
                name: if s.name.trim().is_empty() {
                    format!("port_{}", normalize_dir(&s.dir))
                } else {
                    s.name.trim().to_string()
                },
                pos: s.pos,
                dir: normalize_dir(&s.dir),
                kind: s.kind.trim().to_lowercase(),
            })
            .collect();

        // Export lossless .litematic to a temp dir then atomically move/write into library/<id>.litematic
        let tmp_dir = self.library_dir.join("_tmp_export");
        fs::create_dir_all(&tmp_dir)
            .map_err(|e| format!("Create temp library dir failed: {}", e))?;
        let lit_res = export_litematic(
            staging,
            Some([x0, y0, z0, x1, y1, z1]),
            &tmp_dir,
            Some(&id),
            None,
        )?;
        let lit_bytes =
            fs::read(&lit_res.path).map_err(|e| format!("Read staged litematic failed: {}", e))?;
        let _ = fs::remove_file(&lit_res.path);
        let _ = fs::remove_dir(&tmp_dir);
        write_file_atomic(&self.litematic_path(&id), &lit_bytes, false)?;

        // Render and atomically write crisp 256x256 isometric thumbnail PNG
        let thumb_png = render_asset_thumbnail(staging);
        let has_thumb = !thumb_png.is_empty()
            && write_file_atomic(&self.thumb_path(&id), &thumb_png, false).is_ok();

        let now = now_unix();
        let prev_created = self.index.get(&id).map(|m| m.created_at).unwrap_or(now);
        let meta = AssetMeta {
            id: id.clone(),
            name,
            category,
            tree_path,
            tags,
            description: params.description.trim().to_string(),
            size: [sw, sh, sd],
            block_count,
            block_entities_count: staging.block_entities.len(),
            display_entities_count: staging.display_entities.len(),
            anchor,
            facing,
            mc_version: staging.mc_version.as_str().to_string(),
            required_mods: mod_ns.into_iter().collect(),
            palette_summary,
            sockets,
            created_at: prev_created,
            updated_at: now,
            has_thumbnail: has_thumb,
        };
        let meta_json = serde_json::to_string_pretty(&meta).map_err(|e| e.to_string())?;
        write_file_atomic(&self.meta_path(&id), meta_json.as_bytes(), false)?;
        self.index.insert(id, meta.clone());
        Ok(meta)
    }

    /// Extract a 3D bounding box `[x0, y0, z0, x1, y1, z1]` from a live `World` into a self-contained
    /// staged `World` WITHOUT acquiring any `AssetLibrary` lock! Callers can then drop `world.read()`
    /// before taking `library.write()` and calling `persist_staged_world(...)` — eliminating ABBA deadlocks
    /// and keeping disk/thumbnail I/O completely off the world lock.
    pub fn extract_staged_from_world(
        assets_dir: &Path,
        world: &World,
        bounds: [i32; 6],
        mut params: SaveAssetParams,
        mods: Option<&ModRegistry>,
    ) -> Result<(World, SaveAssetParams), String> {
        let xa = bounds[0].min(bounds[3]);
        let xb = bounds[0].max(bounds[3]);
        let ya = bounds[1].min(bounds[4]);
        let yb = bounds[1].max(bounds[4]);
        let za = bounds[2].min(bounds[5]);
        let zb = bounds[2].max(bounds[5]);
        let vol = ((xb as i64) - (xa as i64) + 1)
            .saturating_mul((yb as i64) - (ya as i64) + 1)
            .saturating_mul((zb as i64) - (za as i64) + 1);
        if vol <= 0 || vol > 4_000_000 {
            return Err(format!(
                "Asset selection volume invalid or too large ({} voxels; max 4M)",
                vol
            ));
        }

        // Compute tight occupied sub-box if trim_air is enabled
        let (tx0, ty0, tz0, tx1, ty1, tz1) = if params.trim_air {
            let mut mnx = i32::MAX;
            let mut mny = i32::MAX;
            let mut mnz = i32::MAX;
            let mut mxx = i32::MIN;
            let mut mxy = i32::MIN;
            let mut mxz = i32::MIN;
            for y in ya..=yb {
                for z in za..=zb {
                    for x in xa..=xb {
                        if world.get_id(x, y, z) != 0 {
                            mnx = mnx.min(x);
                            mny = mny.min(y);
                            mnz = mnz.min(z);
                            mxx = mxx.max(x);
                            mxy = mxy.max(y);
                            mxz = mxz.max(z);
                        }
                    }
                }
            }
            if mnx > mxx {
                return Err("No non-air blocks found in the specified bounds".to_string());
            }
            (mnx, mny, mnz, mxx, mxy, mxz)
        } else {
            (xa, ya, za, xb, yb, zb)
        };

        // Shift user-specified local anchor/sockets if trimming moved the origin
        let dx_trim = tx0 - xa;
        let dy_trim = ty0 - ya;
        let dz_trim = tz0 - za;
        if let Some(ref mut anc) = params.anchor {
            anc[0] = (anc[0] - dx_trim).clamp(0, tx1 - tx0);
            anc[1] = (anc[1] - dy_trim).clamp(0, ty1 - ty0);
            anc[2] = (anc[2] - dz_trim).clamp(0, tz1 - tz0);
        }
        for s in &mut params.sockets {
            s.pos[0] -= dx_trim;
            s.pos[1] -= dy_trim;
            s.pos[2] -= dz_trim;
        }

        let mut staging = World::new(assets_dir);
        staging.mc_version = world.mc_version;
        staging.palette.target_version = world.mc_version;
        staging.mod_loader = world.mod_loader.clone();
        if let Some(reg) = mods {
            staging.palette.sync_from_mods(reg);
        }
        let mut id_cache: HashMap<u16, u16> = HashMap::new();
        for y in ty0..=ty1 {
            for z in tz0..=tz1 {
                for x in tx0..=tx1 {
                    let old_id = world.get_id(x, y, z);
                    if old_id == 0 {
                        continue;
                    }
                    let sid = *id_cache.entry(old_id).or_insert_with(|| {
                        let spec = &world.palette.vis(old_id).full_spec;
                        staging.palette.get_or_insert(spec)
                    });
                    staging.set_id(x - tx0, y - ty0, z - tz0, sid);
                }
            }
        }
        for (&(bx, by, bz), be) in &world.block_entities {
            if bx >= tx0 && bx <= tx1 && by >= ty0 && by <= ty1 && bz >= tz0 && bz <= tz1 {
                staging.set_block_entity(bx - tx0, by - ty0, bz - tz0, be.clone());
            }
        }
        for de in &world.display_entities {
            if de.pos[0] >= tx0 as f64 - 0.5
                && de.pos[0] <= tx1 as f64 + 1.5
                && de.pos[1] >= ty0 as f64 - 0.5
                && de.pos[1] <= ty1 as f64 + 1.5
                && de.pos[2] >= tz0 as f64 - 0.5
                && de.pos[2] <= tz1 as f64 + 1.5
            {
                let mut rel = de.clone();
                rel.pos = [
                    de.pos[0] - tx0 as f64,
                    de.pos[1] - ty0 as f64,
                    de.pos[2] - tz0 as f64,
                ];
                if rel.kind == "block_display" && !rel.block_spec.is_empty() {
                    let _ = staging.palette.get_or_insert(&rel.block_spec);
                }
                staging.display_entities.push(rel);
            }
        }

        Ok((staging, params))
    }

    /// Save a 3D bounding box `[x0, y0, z0, x1, y1, z1]` directly from a live `World` into the persistent library!
    pub fn save_from_world(
        &mut self,
        world: &World,
        bounds: [i32; 6],
        params: SaveAssetParams,
        mods: Option<&ModRegistry>,
    ) -> Result<AssetMeta, String> {
        let (staging, staged_params) =
            Self::extract_staged_from_world(&self.assets_dir, world, bounds, params, mods)?;
        self.persist_staged_world(&staging, staged_params)
    }

    /// Import raw schematic bytes (`.litematic` / `.schem` / `.schematic` / `.nbt`) into the persistent asset library!
    pub fn import_schematic_bytes_as_asset(
        &mut self,
        raw_bytes: &[u8],
        source_name: &str,
        mut params: SaveAssetParams,
        mods: Option<&ModRegistry>,
    ) -> Result<AssetMeta, String> {
        let mut staging = World::new(&self.assets_dir);
        if let Some(reg) = mods {
            staging.palette.sync_from_mods(reg);
        }
        let opts = ImportOptions {
            offset: [0, 0, 0],
            rotate_y: 0,
            mirror_x: false,
            mirror_z: false,
            skip_air: true,
            clear_first: false,
            crop: None,
            region: None,
        };
        import_schematic_bytes(&mut staging, raw_bytes, source_name, &opts)?;
        if params.name.trim().is_empty() {
            params.name = Path::new(source_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("asset")
                .to_string();
        }
        self.persist_staged_world(&staging, params)
    }

    /// Import a single schematic file OR recursively import a directory of schematics into the library!
    pub fn import_from_path(
        &mut self,
        src_path: &Path,
        base_params: SaveAssetParams,
        mods: Option<&ModRegistry>,
    ) -> Result<Vec<AssetMeta>, String> {
        if !src_path.exists() {
            return Err(format!(
                "Asset source path does not exist: {}",
                src_path.display()
            ));
        }
        if src_path.is_file() {
            let ext = src_path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_lowercase();
            let raw = fs::read(src_path).map_err(|e| format!("Read file failed: {}", e))?;
            if ext == "zip" {
                return self.import_pack_zip(&raw, mods);
            }
            let fname = src_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("asset.litematic");
            let meta = self.import_schematic_bytes_as_asset(&raw, fname, base_params, mods)?;
            return Ok(vec![meta]);
        }

        // Directory recursive scan — folder hierarchy acts as multi-level `tree_path` when base_params.tree_path is omitted!
        let mut imported = Vec::new();
        let base_tp = base_params
            .tree_path
            .as_deref()
            .map(|s| normalize_tree_path(s, ""))
            .filter(|s| !s.is_empty());
        let mut stack = vec![(
            src_path.to_path_buf(),
            base_params.category.clone(),
            base_tp,
        )];
        while let Some((dir, cat_hint, tp_hint)) = stack.pop() {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_dir() {
                    let folder = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("imported")
                        .to_string();
                    let sub_cat = if cat_hint.is_empty() {
                        folder.clone()
                    } else {
                        cat_hint.clone()
                    };
                    let sub_tp = match &tp_hint {
                        Some(base) => Some(normalize_tree_path(
                            &format!("{}/{}", base, folder),
                            "imported",
                        )),
                        None => Some(normalize_tree_path(&folder, "imported")),
                    };
                    stack.push((p, sub_cat, sub_tp));
                } else if p.is_file() {
                    let ext = p
                        .extension()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_lowercase();
                    if matches!(ext.as_str(), "litematic" | "schem" | "schematic" | "nbt")
                        && let Ok(raw) = fs::read(&p)
                    {
                        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("asset");
                        let fname = p
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("asset.litematic");
                        let mut pr = SaveAssetParams {
                            id: None,
                            name: stem.to_string(),
                            category: if cat_hint.is_empty() {
                                "imported".to_string()
                            } else {
                                cat_hint.clone()
                            },
                            tree_path: tp_hint.clone(),
                            tags: base_params.tags.clone(),
                            description: base_params.description.clone(),
                            anchor: None,
                            facing: base_params.facing.clone(),
                            sockets: Vec::new(),
                            trim_air: true,
                        };
                        if !pr.category.is_empty() {
                            pr.tags.push(pr.category.clone());
                        }
                        if let Ok(m) = self.import_schematic_bytes_as_asset(&raw, fname, pr, mods) {
                            imported.push(m);
                        }
                    }
                }
            }
        }
        if imported.is_empty() {
            return Err(format!(
                "No .litematic/.schem/.schematic/.nbt files found under {}",
                src_path.display()
            ));
        }
        Ok(imported)
    }

    /// Generate a numbered 2x2 or 3x3 visual Contact Sheet PNG of up to 9 assets so multimodal AI can pick visually!
    pub fn render_contact_sheet(&self, ids: &[String]) -> Result<(Vec<u8>, Vec<Value>), String> {
        let mut chosen: Vec<&AssetMeta> = Vec::new();
        for id in ids.iter().take(9) {
            if let Some(m) = self.get(id) {
                chosen.push(m);
            }
        }
        if chosen.is_empty() {
            return Err("No matching assets found for preview contact sheet".to_string());
        }
        let cols: u32 = if chosen.len() <= 1 {
            1
        } else if chosen.len() <= 4 {
            2
        } else {
            3
        };
        let rows: u32 = (chosen.len() as u32).div_ceil(cols);
        let cell: u32 = 256;
        let pad: u32 = 8;
        let out_w = cols * cell + (cols + 1) * pad;
        let out_h = rows * cell + (rows + 1) * pad;
        let mut canvas: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(out_w, out_h, Rgba([16, 19, 24, 255]));
        let mut legend = Vec::new();

        for (i, meta) in chosen.iter().enumerate() {
            let gx = (i as u32) % cols;
            let gy = (i as u32) / cols;
            let ox = pad + gx * (cell + pad);
            let oy = pad + gy * (cell + pad);

            if let Ok(png_bytes) = fs::read(self.thumb_path(&meta.id))
                && let Ok(dyn_im) = crate::io_guard::decode_image_texture(&png_bytes)
            {
                let rgba = dyn_im
                    .resize_exact(cell, cell, image::imageops::FilterType::Triangle)
                    .to_rgba8();
                for py in 0..cell {
                    for px in 0..cell {
                        canvas.put_pixel(ox + px, oy + py, *rgba.get_pixel(px, py));
                    }
                }
            }
            // Draw crisp high-contrast corner index badge (#1..#9)
            for by in 6..34u32 {
                for bx in 6..52u32 {
                    canvas.put_pixel(ox + bx, oy + by, Rgba([10, 12, 16, 225]));
                }
            }
            let num_ch = char::from_digit((i + 1) as u32, 10).unwrap_or('?');
            draw_digit_5x7(
                &mut canvas,
                ox + 12,
                oy + 11,
                '#',
                2,
                Rgba([56, 189, 248, 255]),
            );
            draw_digit_5x7(
                &mut canvas,
                ox + 28,
                oy + 11,
                num_ch,
                2,
                Rgba([255, 255, 255, 255]),
            );

            legend.push(json!({
                "index": i + 1,
                "id": meta.id,
                "name": meta.name,
                "category": meta.category,
                "size": meta.size,
                "tags": meta.tags,
                "sockets": meta.sockets.len(),
                "required_mods": meta.required_mods,
            }));
        }

        let mut out = Cursor::new(Vec::new());
        canvas
            .write_to(&mut out, image::ImageFormat::Png)
            .map_err(|e| format!("Encode contact sheet failed: {}", e))?;
        Ok((out.into_inner(), legend))
    }

    /// Load a library asset into a compact staged `World` for pasting/snapping/scattering.
    fn load_asset_staging(&self, meta: &AssetMeta) -> Result<World, String> {
        let bytes = fs::read(self.litematic_path(&meta.id))
            .map_err(|e| format!("Failed to read asset '{}' payload: {}", meta.id, e))?;
        let mut staging = World::new(&self.assets_dir);
        let opts = ImportOptions {
            offset: [0, 0, 0],
            rotate_y: 0,
            mirror_x: false,
            mirror_z: false,
            skip_air: true,
            clear_first: false,
            crop: None,
            region: None,
        };
        import_schematic_bytes(&mut staging, &bytes, &meta.id, &opts)?;
        Ok(staging)
    }

    /// Paste a persistent library asset into `world` at one or more `targets: [(x, y, z, rotate_y_deg)]`,
    /// with full blockstate rotate+mirror, Block Entities, Display Entities, Palette Remap, Anchor ground-snap,
    /// automatic hillside foundation columns, cross-MC-version adaptation, and ONE atomic Undo/Redo transaction!
    pub fn paste_asset_into_world(
        &self,
        world: &mut World,
        id_or_name: &str,
        targets: &[(i32, i32, i32, i32)],
        opts: &PasteAssetOptions,
        loaded_mod_namespaces: Option<&HashSet<String>>,
        connected_socket_name: Option<&str>,
    ) -> Result<(PasteAssetReport, HashSet<(i32, i32)>), String> {
        let meta = self
            .get(id_or_name)
            .cloned()
            .ok_or_else(|| format!("Library asset '{}' not found", id_or_name))?;
        if targets.is_empty() {
            return Err("No target placement coordinates specified".to_string());
        }
        let staging = self.load_asset_staging(&meta)?;
        let [sw, sh, sd] = meta.size;

        // Collect all non-air voxels, block entities, and display entities from staging
        let mut voxels: Vec<(i32, i32, i32, String)> = Vec::with_capacity(meta.block_count.max(16));
        for (&(cx, cz), col) in &staging.chunks {
            let bx0 = cx * 16;
            let bz0 = cz * 16;
            for (&sy, sec) in &col.sections {
                if sec.non_air == 0 {
                    continue;
                }
                let by0 = sy * 16;
                for ly in 0..16 {
                    for lz in 0..16 {
                        for lx in 0..16 {
                            let id = sec.get(lx, ly, lz);
                            if id == 0 && opts.skip_air {
                                continue;
                            }
                            let spec = staging.palette.vis(id).full_spec.clone();
                            voxels.push((bx0 + lx as i32, by0 + ly as i32, bz0 + lz as i32, spec));
                        }
                    }
                }
            }
        }

        let mut missing_mods: Vec<String> = Vec::new();
        if let Some(avail_ns) = loaded_mod_namespaces {
            for req in &meta.required_mods {
                if !avail_ns.contains(req) {
                    missing_mods.push(req.clone());
                }
            }
        }

        let total_est = voxels.len().saturating_mul(targets.len());
        world.begin_tx(&format!("asset_paste({})", meta.id), total_est > 60_000);

        let foundation_id = opts
            .foundation_block
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| world.palette.get_or_insert(s));

        let mut blocks_placed = 0usize;
        let mut be_placed = 0usize;
        let mut de_placed = 0usize;
        let mut foundations_placed = 0usize;
        let mut bmin = [i32::MAX; 3];
        let mut bmax = [i32::MIN; 3];
        let mut last_sockets_world: Vec<WorldSocketInfo> = Vec::new();

        // Cache transformed+remapped+version-adapted block IDs per (turns, raw_spec)
        let mut spec_caches: [HashMap<String, u16>; 4] = [
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        ];

        let ts = now_unix();
        for (inst_i, &(tx, ty_in, tz, rot_deg)) in targets.iter().enumerate() {
            let turns = (rot_deg / 90).rem_euclid(4);
            let (anc_tx, anc_tz) = if opts.use_anchor {
                transform_local_xz(
                    meta.anchor[0],
                    meta.anchor[2],
                    sw,
                    sd,
                    turns,
                    opts.mirror_x,
                    opts.mirror_z,
                )
            } else {
                (0, 0)
            };
            let anc_y = if opts.use_anchor { meta.anchor[1] } else { 0 };
            let ground_y = if opts.auto_ground {
                let sy = world.surface_y(tx, tz, None);
                if sy > world.min_y_limit {
                    sy + 1
                } else {
                    ty_in
                }
            } else {
                ty_in
            };
            let ox = tx - anc_tx;
            let oy = ground_y - anc_y;
            let oz = tz - anc_tz;

            // Ensure Y bounds
            let top_y = oy + sh - 1;
            if top_y > world.max_y_limit {
                let span = (((top_y + 16) - world.min_y_limit + 15) / 16) * 16;
                world.max_y_limit = world.min_y_limit + span - 1;
            }
            if oy < world.min_y_limit {
                world.min_y_limit = oy.div_euclid(16) * 16;
            }

            // Track lowest local Y per world (wx, wz) for optional hillside foundation columns
            let mut lowest_cols: HashMap<(i32, i32), i32> = HashMap::new();
            let cache = &mut spec_caches[turns as usize];

            for (lx, ly, lz, raw_spec) in &voxels {
                let bid = if let Some(&cached) = cache.get(raw_spec) {
                    cached
                } else {
                    let remapped = apply_palette_remap(raw_spec, &opts.palette_remap);
                    let transformed =
                        transform_block_spec(&remapped, turns, opts.mirror_x, opts.mirror_z);
                    let nid = world.palette.get_or_insert(&transformed);
                    cache.insert(raw_spec.clone(), nid);
                    nid
                };
                if opts.skip_air && bid == 0 {
                    continue;
                }
                let (fx, fz) =
                    transform_local_xz(*lx, *lz, sw, sd, turns, opts.mirror_x, opts.mirror_z);
                let wx = ox + fx;
                let wy = oy + *ly;
                let wz = oz + fz;
                world.set_id(wx, wy, wz, bid);
                blocks_placed += 1;
                bmin[0] = bmin[0].min(wx);
                bmin[1] = bmin[1].min(wy);
                bmin[2] = bmin[2].min(wz);
                bmax[0] = bmax[0].max(wx);
                bmax[1] = bmax[1].max(wy);
                bmax[2] = bmax[2].max(wz);

                if foundation_id.is_some() {
                    lowest_cols
                        .entry((wx, wz))
                        .and_modify(|cur| *cur = (*cur).min(wy))
                        .or_insert(wy);
                }
            }

            // Build automatic slope foundations beneath lowest footprint blocks if requested
            if let Some(fid) = foundation_id {
                let max_drop = opts.foundation_max_drop.clamp(1, 64);
                let water_id = world.palette.get_or_insert("water");
                for ((wx, wz), min_wy) in lowest_cols {
                    let y_stop = (min_wy - max_drop).max(world.min_y_limit);
                    for py in (y_stop..min_wy).rev() {
                        let cur = world.get_id(wx, py, wz);
                        if cur != 0 && cur != water_id {
                            break;
                        }
                        world.set_id(wx, py, wz, fid);
                        foundations_placed += 1;
                    }
                }
            }

            // Paste Block Entities (signs, banners, chests, barrels, bookshelves) at exact transformed coords
            for (&(bx, by, bz), be) in &staging.block_entities {
                let (fx, fz) =
                    transform_local_xz(bx, bz, sw, sd, turns, opts.mirror_x, opts.mirror_z);
                world.set_block_entity(ox + fx, oy + by, oz + fz, be.clone());
                be_placed += 1;
            }

            // Paste Display Entities with rotated/mirrored world coordinates, yaw & remapped block_spec!
            for (di, de) in staging.display_entities.iter().enumerate() {
                let mut mx = if opts.mirror_x {
                    sw as f64 - de.pos[0]
                } else {
                    de.pos[0]
                };
                let mut mz = if opts.mirror_z {
                    sd as f64 - de.pos[2]
                } else {
                    de.pos[2]
                };
                let (fx, fz) = match turns {
                    1 => (sd as f64 - mz, mx),
                    2 => (sw as f64 - mx, sd as f64 - mz),
                    3 => (mz, sw as f64 - mx),
                    _ => (mx, mz),
                };
                let _ = (&mut mx, &mut mz);
                let mut new_de = de.clone();
                new_de.id = format!("lib-{}-{}-{}-{}", meta.id, ts, inst_i, di);
                new_de.pos = [ox as f64 + fx, oy as f64 + de.pos[1], oz as f64 + fz];
                let mut yaw = new_de.yaw;
                if opts.mirror_x {
                    yaw = -yaw;
                }
                if opts.mirror_z {
                    yaw = 180.0 - yaw;
                }
                new_de.yaw = (yaw - (turns as f32) * 90.0).rem_euclid(360.0);
                if new_de.kind == "block_display" && !new_de.block_spec.is_empty() {
                    let remapped = apply_palette_remap(&new_de.block_spec, &opts.palette_remap);
                    let transformed =
                        transform_block_spec(&remapped, turns, opts.mirror_x, opts.mirror_z);
                    let (norm, _) = world.palette.normalize_spec(&transformed);
                    let _ = world.palette.get_or_insert(&norm);
                    new_de.block_spec = norm;
                }
                world.push_display_entity(new_de);
                de_placed += 1;
            }

            // Compute transformed world socket coordinates for the last placed instance
            last_sockets_world = meta
                .sockets
                .iter()
                .map(|s| {
                    let (fx, fz) = transform_local_xz(
                        s.pos[0],
                        s.pos[2],
                        sw,
                        sd,
                        turns,
                        opts.mirror_x,
                        opts.mirror_z,
                    );
                    let wpos = [ox + fx, oy + s.pos[1], oz + fz];
                    let wdir = transform_dir(&s.dir, turns, opts.mirror_x, opts.mirror_z);
                    let step = dir_to_step(&wdir);
                    WorldSocketInfo {
                        name: s.name.clone(),
                        kind: s.kind.clone(),
                        pos: wpos,
                        dir: wdir,
                        next_attach_pos: [wpos[0] + step[0], wpos[1] + step[1], wpos[2] + step[2]],
                        connected: connected_socket_name.is_some_and(|cn| cn == s.name),
                    }
                })
                .collect();
        }

        let dirty = world.commit_tx();
        let bounds = if bmin[0] <= bmax[0] {
            Some([bmin[0], bmin[1], bmin[2], bmax[0], bmax[1], bmax[2]])
        } else {
            None
        };
        Ok((
            PasteAssetReport {
                asset_id: meta.id,
                asset_name: meta.name,
                instances: targets.len(),
                blocks_placed,
                block_entities_placed: be_placed,
                display_entities_placed: de_placed,
                foundations_placed,
                missing_mods,
                bounds,
                sockets_world: last_sockets_world,
            },
            dirty,
        ))
    }
}

pub struct SnapSocketTarget<'a> {
    pub pos: [i32; 3],
    pub dir_raw: &'a str,
    pub socket_name: Option<&'a str>,
    pub socket_kind: Option<&'a str>,
}

pub struct ScatterAssetsOpts<'a> {
    pub region: [i32; 4], // [x0, z0, x1, z1]
    pub min_spacing: i32,
    pub max_count: usize,
    pub random_rotate: bool,
    pub random_mirror: bool,
    pub max_slope: i32,
    pub exclude_water: bool,
    pub allowed_biomes: &'a [String],
    pub base_opts: &'a PasteAssetOptions,
    pub seed: u64,
}

impl AssetLibrary {
    /// Modular Socket Snapping: automatically rotates & positions `asset_id` so its chosen socket
    /// mates flush face-to-face against `(target_pos, target_dir)`!
    pub fn snap_asset_to_socket(
        &self,
        world: &mut World,
        id_or_name: &str,
        target: SnapSocketTarget<'_>,
        mut opts: PasteAssetOptions,
        loaded_mod_namespaces: Option<&HashSet<String>>,
    ) -> Result<(PasteAssetReport, HashSet<(i32, i32)>), String> {
        let SnapSocketTarget {
            pos: target_pos,
            dir_raw: target_dir_raw,
            socket_name,
            socket_kind,
        } = target;
        let meta = self
            .get(id_or_name)
            .cloned()
            .ok_or_else(|| format!("Library asset '{}' not found", id_or_name))?;
        if meta.sockets.is_empty() {
            return Err(format!("Asset '{}' defines no modular sockets", meta.id));
        }
        let target_dir = normalize_dir(target_dir_raw);
        let want_dir = opposite_dir(&target_dir);

        // Pick socket: explicit name > matching kind > first compatible horizontal/vertical socket
        let chosen = if let Some(sn) = socket_name.filter(|s| !s.trim().is_empty()) {
            meta.sockets
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(sn.trim()))
                .ok_or_else(|| format!("Socket '{}' not found on asset '{}'", sn, meta.id))?
        } else if let Some(sk) = socket_kind.filter(|s| !s.trim().is_empty()) {
            meta.sockets
                .iter()
                .find(|s| s.kind.eq_ignore_ascii_case(sk.trim()))
                .or_else(|| meta.sockets.first())
                .ok_or_else(|| format!("Asset '{}' has no sockets", meta.id))?
        } else {
            meta.sockets
                .iter()
                .find(|s| dir_cw_index(&s.dir).is_some() == dir_cw_index(want_dir).is_some())
                .or_else(|| meta.sockets.first())
                .ok_or_else(|| format!("Asset '{}' has no sockets", meta.id))?
        };

        let turns_cw = if let (Some(src_i), Some(dst_i)) =
            (dir_cw_index(&chosen.dir), dir_cw_index(want_dir))
        {
            (dst_i - src_i).rem_euclid(4)
        } else {
            (opts.rotate_y / 90).rem_euclid(4)
        };
        let rot_deg = turns_cw * 90;
        let [sw, _sh, sd] = meta.size;
        let (sx, sz) =
            transform_local_xz(chosen.pos[0], chosen.pos[2], sw, sd, turns_cw, false, false);
        let step = dir_to_step(&target_dir);
        let attach_x = target_pos[0] + step[0];
        let attach_y = target_pos[1] + step[1];
        let attach_z = target_pos[2] + step[2];

        let ox = attach_x - sx;
        let oy = attach_y - chosen.pos[1];
        let oz = attach_z - sz;

        opts.rotate_y = rot_deg;
        opts.mirror_x = false;
        opts.mirror_z = false;
        opts.use_anchor = false;
        opts.auto_ground = false;

        self.paste_asset_into_world(
            world,
            &meta.id,
            &[(ox, oy, oz, rot_deg)],
            &opts,
            loaded_mod_namespaces,
            Some(&chosen.name),
        )
    }

    /// Multi-variant Poisson-disk natural scattering across a terrain region in ONE atomic Undo/Redo transaction!
    pub fn scatter_assets_in_world(
        &self,
        world: &mut World,
        asset_ids: &[String],
        opts: &ScatterAssetsOpts<'_>,
        loaded_mod_namespaces: Option<&HashSet<String>>,
    ) -> Result<(Value, HashSet<(i32, i32)>), String> {
        let ScatterAssetsOpts {
            region,
            min_spacing,
            max_count,
            random_rotate,
            random_mirror,
            max_slope,
            exclude_water,
            allowed_biomes,
            base_opts,
            seed,
        } = *opts;
        let mut metas: Vec<AssetMeta> = Vec::new();
        for id in asset_ids {
            if let Some(m) = self.get(id) {
                metas.push(m.clone());
            }
        }
        if metas.is_empty() {
            return Err("No valid library assets provided for scatter".to_string());
        }
        let xa = region[0].min(region[2]);
        let xb = region[0].max(region[2]);
        let za = region[1].min(region[3]);
        let zb = region[1].max(region[3]);
        let span_x = (xb - xa + 1).max(1) as u64;
        let span_z = (zb - za + 1).max(1) as u64;
        let spacing = min_spacing.max(2) as i64;
        let spacing2 = spacing * spacing;
        let target_n = max_count.clamp(1, 500);
        let water_id = world.palette.get_or_insert("water");

        // Deterministic splitmix64 PRNG
        let mut rng_state = seed ^ 0x9E37_79B9_7F4A_7C15;
        let mut next_u64 = || -> u64 {
            rng_state = rng_state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = rng_state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        let biome_filter: Vec<String> = allowed_biomes
            .iter()
            .map(|b| {
                let s = b.trim().to_lowercase();
                if s.contains(':') {
                    s
                } else {
                    format!("minecraft:{}", s)
                }
            })
            .collect();

        // Poisson-disk candidate selection
        let mut accepted: Vec<(i32, i32, i32, usize, i32, bool)> = Vec::new();
        let max_attempts = (target_n * 24).clamp(200, 12_000);
        for _ in 0..max_attempts {
            if accepted.len() >= target_n {
                break;
            }
            let px = xa + (next_u64() % span_x) as i32;
            let pz = za + (next_u64() % span_z) as i32;
            if accepted.iter().any(|&(ax, _, az, _, _, _)| {
                let dx = (px - ax) as i64;
                let dz = (pz - az) as i64;
                dx * dx + dz * dz < spacing2
            }) {
                continue;
            }
            let sy = world.surface_y(px, pz, None);
            let top_id = world.get_id(px, sy, pz);
            if top_id == 0 {
                continue;
            }
            if exclude_water && top_id == water_id {
                continue;
            }
            if !biome_filter.is_empty() {
                let cx = px.div_euclid(16);
                let cz = pz.div_euclid(16);
                let bname = world
                    .chunks
                    .get(&(cx, cz))
                    .map(|c| {
                        world.biome_name(c.get_biome_local(
                            px.rem_euclid(16) as usize,
                            pz.rem_euclid(16) as usize,
                        ))
                    })
                    .unwrap_or("minecraft:plains");
                if !biome_filter.iter().any(|b| b == bname) {
                    continue;
                }
            }
            // Check local slope across +/-2 blocks
            let mut smin = sy;
            let mut smax = sy;
            for &(dx, dz) in &[(-2, 0), (2, 0), (0, -2), (0, 2)] {
                let ny = world.surface_y(px + dx, pz + dz, None);
                if world.get_id(px + dx, ny, pz + dz) != 0 {
                    smin = smin.min(ny);
                    smax = smax.max(ny);
                }
            }
            if smax - smin > max_slope.max(0) {
                continue;
            }
            let var_idx = (next_u64() as usize) % metas.len();
            let rot = if random_rotate {
                ((next_u64() % 4) as i32) * 90
            } else {
                0
            };
            let mir = random_mirror && (next_u64() & 1 == 1);
            accepted.push((px, sy + 1, pz, var_idx, rot, mir));
        }

        if accepted.is_empty() {
            return Ok((
                json!({
                    "ok": true,
                    "placed_instances": 0,
                    "blocks_placed": 0,
                    "message": "No terrain positions satisfied spacing/slope/biome constraints"
                }),
                HashSet::new(),
            ));
        }

        // Pre-load each variant once
        let mut staged_list: Vec<World> = Vec::with_capacity(metas.len());
        for m in &metas {
            staged_list.push(self.load_asset_staging(m)?);
        }

        // Single atomic transaction for all scattered instances!
        world.begin_tx(&format!("asset_scatter({}x)", accepted.len()), true);
        let foundation_id = base_opts
            .foundation_block
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| world.palette.get_or_insert(s));
        let mut total_blocks = 0usize;
        let mut total_be = 0usize;
        let mut total_de = 0usize;
        let mut per_asset_counts: BTreeMap<String, usize> = BTreeMap::new();
        let ts = now_unix();

        for (idx, &(px, py, pz, vi, rot_deg, mir_x)) in accepted.iter().enumerate() {
            let meta = &metas[vi];
            let staging = &staged_list[vi];
            let [sw, sh, sd] = meta.size;
            let turns = (rot_deg / 90).rem_euclid(4);
            let (anc_tx, anc_tz) =
                transform_local_xz(meta.anchor[0], meta.anchor[2], sw, sd, turns, mir_x, false);
            let ox = px - anc_tx;
            let oy = py - meta.anchor[1];
            let oz = pz - anc_tz;
            let top_y = oy + sh - 1;
            if top_y > world.max_y_limit {
                let span = (((top_y + 16) - world.min_y_limit + 15) / 16) * 16;
                world.max_y_limit = world.min_y_limit + span - 1;
            }
            let mut local_cache: HashMap<u16, u16> = HashMap::new();
            let mut lowest_cols: HashMap<(i32, i32), i32> = HashMap::new();

            for (&(cx, cz), col) in &staging.chunks {
                let bx0 = cx * 16;
                let bz0 = cz * 16;
                for (&sy, sec) in &col.sections {
                    if sec.non_air == 0 {
                        continue;
                    }
                    let by0 = sy * 16;
                    for ly in 0..16 {
                        for lz in 0..16 {
                            for lx in 0..16 {
                                let sid = sec.get(lx, ly, lz);
                                if sid == 0 {
                                    continue;
                                }
                                let bid = *local_cache.entry(sid).or_insert_with(|| {
                                    let raw_spec = &staging.palette.vis(sid).full_spec;
                                    let remapped =
                                        apply_palette_remap(raw_spec, &base_opts.palette_remap);
                                    let transformed =
                                        transform_block_spec(&remapped, turns, mir_x, false);
                                    world.palette.get_or_insert(&transformed)
                                });
                                let (fx, fz) = transform_local_xz(
                                    bx0 + lx as i32,
                                    bz0 + lz as i32,
                                    sw,
                                    sd,
                                    turns,
                                    mir_x,
                                    false,
                                );
                                let wx = ox + fx;
                                let wy = oy + by0 + ly as i32;
                                let wz = oz + fz;
                                world.set_id(wx, wy, wz, bid);
                                total_blocks += 1;
                                if foundation_id.is_some() {
                                    lowest_cols
                                        .entry((wx, wz))
                                        .and_modify(|cur| *cur = (*cur).min(wy))
                                        .or_insert(wy);
                                }
                            }
                        }
                    }
                }
            }
            if let Some(fid) = foundation_id {
                let max_drop = base_opts.foundation_max_drop.clamp(1, 64);
                for ((wx, wz), min_wy) in lowest_cols {
                    let y_stop = (min_wy - max_drop).max(world.min_y_limit);
                    for py_f in (y_stop..min_wy).rev() {
                        let cur = world.get_id(wx, py_f, wz);
                        if cur != 0 && cur != water_id {
                            break;
                        }
                        world.set_id(wx, py_f, wz, fid);
                    }
                }
            }
            for (&(bx, by, bz), be) in &staging.block_entities {
                let (fx, fz) = transform_local_xz(bx, bz, sw, sd, turns, mir_x, false);
                world.set_block_entity(ox + fx, oy + by, oz + fz, be.clone());
                total_be += 1;
            }
            for (di, de) in staging.display_entities.iter().enumerate() {
                let mx = if mir_x {
                    sw as f64 - de.pos[0]
                } else {
                    de.pos[0]
                };
                let mz = de.pos[2];
                let (fx, fz) = match turns {
                    1 => (sd as f64 - mz, mx),
                    2 => (sw as f64 - mx, sd as f64 - mz),
                    3 => (mz, sw as f64 - mx),
                    _ => (mx, mz),
                };
                let mut new_de = de.clone();
                new_de.id = format!("scat-{}-{}-{}-{}", meta.id, ts, idx, di);
                new_de.pos = [ox as f64 + fx, oy as f64 + de.pos[1], oz as f64 + fz];
                let yaw = if mir_x { -new_de.yaw } else { new_de.yaw };
                new_de.yaw = (yaw - (turns as f32) * 90.0).rem_euclid(360.0);
                if new_de.kind == "block_display" && !new_de.block_spec.is_empty() {
                    let remapped =
                        apply_palette_remap(&new_de.block_spec, &base_opts.palette_remap);
                    let transformed = transform_block_spec(&remapped, turns, mir_x, false);
                    let (norm, _) = world.palette.normalize_spec(&transformed);
                    let _ = world.palette.get_or_insert(&norm);
                    new_de.block_spec = norm;
                }
                world.push_display_entity(new_de);
                total_de += 1;
            }
            *per_asset_counts.entry(meta.id.clone()).or_insert(0) += 1;
        }

        let dirty = world.commit_tx();
        let mut missing_mods: BTreeSet<String> = BTreeSet::new();
        if let Some(avail) = loaded_mod_namespaces {
            for m in &metas {
                for req in &m.required_mods {
                    if !avail.contains(req) {
                        missing_mods.insert(req.clone());
                    }
                }
            }
        }
        Ok((
            json!({
                "ok": true,
                "placed_instances": accepted.len(),
                "blocks_placed": total_blocks,
                "block_entities_placed": total_be,
                "display_entities_placed": total_de,
                "per_asset": per_asset_counts,
                "missing_mods": missing_mods.into_iter().collect::<Vec<_>>(),
                "dirty_chunks": dirty.len(),
            }),
            dirty,
        ))
    }

    /// Export selected category / asset IDs (or entire library) as a portable `.zip` Asset Pack!
    pub fn export_pack_zip(
        &self,
        pack_name: &str,
        category_opt: Option<&str>,
        ids_opt: Option<&[String]>,
        out_dir: &Path,
    ) -> Result<(String, PathBuf, usize), String> {
        let mut selected: Vec<&AssetMeta> = if let Some(ids) = ids_opt {
            ids.iter().filter_map(|id| self.get(id)).collect()
        } else if let Some(cat) =
            category_opt.filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("all"))
        {
            let c_low = cat.trim().trim_matches('/').to_lowercase();
            let pref = format!("{}/", c_low);
            self.index
                .values()
                .filter(|m| {
                    let eff_tp = if m.tree_path.trim().is_empty() {
                        normalize_tree_path(&m.category, "general")
                    } else {
                        m.tree_path.trim().trim_matches('/').to_lowercase()
                    };
                    m.category.to_lowercase() == c_low
                        || eff_tp == c_low
                        || eff_tp.starts_with(&pref)
                })
                .collect()
        } else {
            self.index.values().collect()
        };
        selected.sort_by(|a, b| a.id.cmp(&b.id));
        if selected.is_empty() {
            return Err("No matching assets in library to export".to_string());
        }
        fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
        let safe_pack = sanitize_asset_id(pack_name);
        let filename = format!("{}_asset_pack.zip", safe_pack);
        let zip_path = out_dir.join(&filename);
        let f =
            fs::File::create(&zip_path).map_err(|e| format!("Create pack zip failed: {}", e))?;
        let mut zw = ZipWriter::new(f);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

        let manifest = json!({
            "format": "ouranix_asset_pack_v1",
            "ouranix_version": env!("CARGO_PKG_VERSION"),
            "pack_name": pack_name,
            "exported_at": now_unix(),
            "asset_count": selected.len(),
            "assets": selected.iter().map(|m| &m.id).collect::<Vec<_>>(),
        });
        zw.start_file("manifest.json", opts)
            .map_err(|e| e.to_string())?;
        zw.write_all(
            serde_json::to_string_pretty(&manifest)
                .unwrap_or_default()
                .as_bytes(),
        )
        .map_err(|e| e.to_string())?;

        for m in &selected {
            let lp = self.litematic_path(&m.id);
            if let Ok(b) = fs::read(&lp) {
                zw.start_file(format!("{}.litematic", m.id), opts)
                    .map_err(|e| e.to_string())?;
                zw.write_all(&b).map_err(|e| e.to_string())?;
            }
            let mp = self.meta_path(&m.id);
            if let Ok(b) = fs::read(&mp) {
                zw.start_file(format!("{}.meta.json", m.id), opts)
                    .map_err(|e| e.to_string())?;
                zw.write_all(&b).map_err(|e| e.to_string())?;
            }
            let tp = self.thumb_path(&m.id);
            if let Ok(b) = fs::read(&tp) {
                zw.start_file(format!("{}.png", m.id), opts)
                    .map_err(|e| e.to_string())?;
                zw.write_all(&b).map_err(|e| e.to_string())?;
            }
        }
        zw.finish().map_err(|e| e.to_string())?;
        Ok((filename, zip_path, selected.len()))
    }

    /// Import an Ouranix `.zip` Asset Pack (or ANY `.zip` containing `.litematic`/`.schem`/`.schematic`/`.nbt` files!)
    pub fn import_pack_zip(
        &mut self,
        zip_bytes: &[u8],
        mods: Option<&ModRegistry>,
    ) -> Result<Vec<AssetMeta>, String> {
        let mut za = ZipArchive::new(Cursor::new(zip_bytes))
            .map_err(|e| format!("Invalid asset pack zip: {}", e))?;

        let mut meta_map: HashMap<String, AssetMeta> = HashMap::new();
        let mut thumb_map: HashMap<String, Vec<u8>> = HashMap::new();
        let mut schem_entries: Vec<(String, String, Vec<u8>)> = Vec::new(); // (id_hint, file_name, bytes)

        let mut zip_total_bytes: u64 = 0;
        for i in 0..za.len() {
            let Ok(mut f) = za.by_index(i) else { continue };
            if f.is_dir() {
                continue;
            }
            let Ok(name) = f.name() else { continue };
            let name = name.replace('\\', "/");
            if name.contains("..") {
                continue;
            }
            let fname = Path::new(&name)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            let Ok(buf) = crate::io_guard::read_zip_entry_bounded(
                &mut f,
                crate::io_guard::MAX_ZIP_ENTRY_BYTES,
                &mut zip_total_bytes,
                crate::io_guard::MAX_ZIP_TOTAL_BYTES,
            ) else {
                continue;
            };
            if let Some(id_raw) = fname.strip_suffix(".meta.json") {
                if let Ok(m) = serde_json::from_slice::<AssetMeta>(&buf) {
                    meta_map.insert(sanitize_asset_id(id_raw), m);
                }
            } else if let Some(id_raw) = fname.strip_suffix(".png") {
                thumb_map.insert(sanitize_asset_id(id_raw), buf);
            } else if let Some(ext) = Path::new(&fname).extension().and_then(|s| s.to_str()) {
                let ext_l = ext.to_lowercase();
                if matches!(ext_l.as_str(), "litematic" | "schem" | "schematic" | "nbt") {
                    let stem = Path::new(&fname)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("asset");
                    schem_entries.push((sanitize_asset_id(stem), name, buf));
                }
            }
        }

        let mut imported = Vec::new();
        for (id_hint, arc_name, raw) in schem_entries {
            if let Some(mut meta) = meta_map.remove(&id_hint) {
                let id = sanitize_asset_id(&meta.id);
                meta.id = id.clone();
                if arc_name.to_lowercase().ends_with(".litematic") {
                    write_file_atomic(&self.litematic_path(&id), &raw, false)?;
                    if let Some(png) = thumb_map.remove(&id_hint) {
                        meta.has_thumbnail =
                            write_file_atomic(&self.thumb_path(&id), &png, false).is_ok();
                    } else if let Ok(staging) = self.load_asset_staging(&meta) {
                        let png = render_asset_thumbnail(&staging);
                        meta.has_thumbnail =
                            write_file_atomic(&self.thumb_path(&id), &png, false).is_ok();
                    }
                    meta.updated_at = now_unix();
                    let m_str = serde_json::to_string_pretty(&meta).unwrap_or_default();
                    write_file_atomic(&self.meta_path(&id), m_str.as_bytes(), false)?;
                    self.index.insert(id, meta.clone());
                    imported.push(meta);
                    continue;
                }
            }
            // Fallback: raw schematic inside a plain zip -> auto-index & render thumbnail!
            let folder_cat = Path::new(&arc_name)
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("pack")
                .to_string();
            let params = SaveAssetParams {
                id: Some(id_hint.clone()),
                name: id_hint,
                category: normalize_category(&folder_cat),
                tree_path: Some(normalize_tree_path(&folder_cat, "pack")),
                tags: vec!["pack".to_string()],
                description: format!("Imported from zip ({})", arc_name),
                anchor: None,
                facing: Some("north".to_string()),
                sockets: Vec::new(),
                trim_air: true,
            };
            if let Ok(m) = self.import_schematic_bytes_as_asset(&raw, &arc_name, params, mods) {
                imported.push(m);
            }
        }
        if imported.is_empty() {
            return Err("No valid assets found inside zip pack".to_string());
        }
        Ok(imported)
    }

    /// Install the built-in v1.1.0 6-style Morphogen starter seed assets into Level-3 `<root>/library/`
    /// with 3-level `tree_path`s, complementary `sockets`, and rendered thumbnails (eliminating empty-library cold starts!).
    pub fn install_starter_seeds(
        &mut self,
        mods: Option<&ModRegistry>,
        overwrite: bool,
    ) -> Result<Vec<AssetMeta>, String> {
        let mut installed = Vec::new();
        let assets_dir_owned = self.assets_dir.clone();
        let make_staging = |mods_opt: Option<&ModRegistry>| -> World {
            let mut w = World::new(&assets_dir_owned);
            if let Some(m) = mods_opt {
                w.palette.sync_from_mods(m);
            }
            w
        };
        let put_b = |w: &mut World, x: i32, y: i32, z: i32, spec: &str| {
            let (canon, _) = w.palette.normalize_spec(spec);
            let id = w.palette.get_or_insert(&canon);
            w.set_id(x, y, z, id);
        };

        // 1. Jiangnan Waterfront Pavilion (`buildings/jiangnan/waterfront_pavilion`)
        if overwrite || !self.index.contains_key("starter_jiangnan_pavilion") {
            let mut w = make_staging(mods);
            for z in 0..=6 {
                for x in 0..=6 {
                    let edge = x == 0 || x == 6 || z == 0 || z == 6;
                    put_b(
                        &mut w,
                        x,
                        0,
                        z,
                        if edge {
                            "mossy_stone_bricks"
                        } else {
                            "andesite"
                        },
                    );
                    if edge && !((x == 3 && (z == 0 || z == 6)) || (z == 3 && (x == 0 || x == 6))) {
                        put_b(&mut w, x, 1, z, "spruce_stairs[facing=north,half=bottom]");
                    }
                }
            }
            for &(cx, cz) in &[(0, 0), (6, 0), (0, 6), (6, 6)] {
                for y in 1..=4 {
                    put_b(&mut w, cx, y, cz, "dark_oak_log[axis=y]");
                }
            }
            for x in 1..=5 {
                put_b(&mut w, x, 4, 0, "oak_trapdoor[facing=north,open=true]");
                put_b(&mut w, x, 4, 6, "oak_trapdoor[facing=south,open=true]");
            }
            for z in 1..=5 {
                put_b(&mut w, 0, 4, z, "oak_trapdoor[facing=west,open=true]");
                put_b(&mut w, 6, 4, z, "oak_trapdoor[facing=east,open=true]");
            }
            // Layered slate-tile hipped pavilion roof with subtle upturned eaves
            for layer in 0..=3i32 {
                let lo = -1 + layer;
                let hi = 7 - layer;
                for z in lo..=hi {
                    for x in lo..=hi {
                        if x == lo || x == hi || z == lo || z == hi || layer == 3 {
                            let corner = (x == lo || x == hi) && (z == lo || z == hi);
                            put_b(
                                &mut w,
                                x,
                                5 + layer + i32::from(corner && layer == 0),
                                z,
                                if layer == 3 {
                                    "deepslate_tile_slab[type=bottom]"
                                } else {
                                    "deepslate_tiles"
                                },
                            );
                        }
                    }
                }
            }
            put_b(&mut w, 3, 9, 3, "deepslate_tile_wall");
            put_b(&mut w, 3, 4, 3, "lantern[hanging=true]");
            let params = SaveAssetParams {
                id: Some("starter_jiangnan_pavilion".into()),
                name: "江南临水四角亭".into(),
                category: "buildings".into(),
                tree_path: Some("buildings/jiangnan/waterfront_pavilion".into()),
                tags: vec![
                    "starter".into(),
                    "jiangnan".into(),
                    "chinese".into(),
                    "pavilion".into(),
                    "waterfront".into(),
                ],
                description: "Morphogen 江南粉墙黛瓦临水四角亭原型，带四向廊道接口与美人靠坐凳。"
                    .into(),
                anchor: Some([4, 0, 4]),
                facing: Some("south".into()),
                sockets: vec![
                    AssetSocket {
                        name: "north_corridor".into(),
                        pos: [4, 1, 0],
                        dir: "north".into(),
                        kind: "corridor".into(),
                    },
                    AssetSocket {
                        name: "south_corridor".into(),
                        pos: [4, 1, 8],
                        dir: "south".into(),
                        kind: "corridor".into(),
                    },
                ],
                trim_air: true,
            };
            if let Ok(m) = self.save_from_world(&w, [-1, 0, -1, 7, 9, 7], params, mods) {
                installed.push(m);
            }
        }

        // 2. Mediterranean Courtyard Loggia (`buildings/mediterranean/courtyard_loggia`)
        if overwrite || !self.index.contains_key("starter_med_loggia_bay") {
            let mut w = make_staging(mods);
            for z in 0..=4 {
                for x in 0..=6 {
                    put_b(
                        &mut w,
                        x,
                        0,
                        z,
                        if (x + z) % 2 == 0 {
                            "smooth_sandstone"
                        } else {
                            "terracotta"
                        },
                    );
                }
            }
            for &px in &[0, 6] {
                put_b(&mut w, px, 1, 0, "cut_sandstone");
                put_b(&mut w, px, 2, 0, "smooth_sandstone");
                put_b(&mut w, px, 3, 0, "smooth_sandstone");
                put_b(&mut w, px, 4, 0, "chiseled_sandstone");
            }
            put_b(
                &mut w,
                1,
                4,
                0,
                "smooth_sandstone_stairs[facing=west,half=top]",
            );
            put_b(
                &mut w,
                5,
                4,
                0,
                "smooth_sandstone_stairs[facing=east,half=top]",
            );
            for x in 0..=6 {
                put_b(&mut w, x, 5, 0, "calcite");
                for z in 0..=4 {
                    put_b(
                        &mut w,
                        x,
                        5,
                        z,
                        if z == 0 {
                            "calcite"
                        } else {
                            "spruce_slab[type=top]"
                        },
                    );
                    let ry = 6 + (z / 2);
                    put_b(&mut w, x, ry, z, "brick_stairs[facing=south,half=bottom]");
                }
                for y in 1..=5 {
                    put_b(&mut w, x, y, 4, "calcite");
                }
            }
            put_b(&mut w, 3, 2, 4, "light_blue_stained_glass_pane");
            put_b(&mut w, 3, 3, 4, "light_blue_stained_glass_pane");
            put_b(&mut w, 3, 4, 1, "lantern[hanging=true]");
            let params = SaveAssetParams {
                id: Some("starter_med_loggia_bay".into()),
                name: "地中海白灰拱廊单间".into(),
                category: "buildings".into(),
                tree_path: Some("buildings/mediterranean/courtyard_loggia".into()),
                tags: vec![
                    "starter".into(),
                    "mediterranean".into(),
                    "loggia".into(),
                    "arch".into(),
                ],
                description:
                    "地中海暖砂岩半圆拱廊模块化标准间，支持左右无缝拼接（loggia_bay 接口）。".into(),
                anchor: Some([3, 0, 2]),
                facing: Some("north".into()),
                sockets: vec![
                    AssetSocket {
                        name: "west_bay".into(),
                        pos: [0, 1, 2],
                        dir: "west".into(),
                        kind: "loggia_bay".into(),
                    },
                    AssetSocket {
                        name: "east_bay".into(),
                        pos: [6, 1, 2],
                        dir: "east".into(),
                        kind: "loggia_bay".into(),
                    },
                ],
                trim_air: true,
            };
            if let Ok(m) = self.save_from_world(&w, [0, 0, 0, 6, 8, 4], params, mods) {
                installed.push(m);
            }
        }

        // 3. Nordic Steep-Gable Snow Porch (`buildings/nordic/steep_gable_porch`)
        if overwrite || !self.index.contains_key("starter_nordic_porch") {
            let mut w = make_staging(mods);
            for z in 0..=4 {
                for x in 0..=4 {
                    put_b(&mut w, x, 0, z, "cobbled_deepslate");
                }
            }
            for &(cx, cz) in &[(0, 0), (4, 0), (0, 4), (4, 4)] {
                for y in 1..=3 {
                    put_b(&mut w, cx, y, cz, "spruce_log[axis=y]");
                }
            }
            for z in 0..=4 {
                put_b(
                    &mut w,
                    0,
                    4,
                    z,
                    "deepslate_tile_stairs[facing=east,half=bottom]",
                );
                put_b(
                    &mut w,
                    4,
                    4,
                    z,
                    "deepslate_tile_stairs[facing=west,half=bottom]",
                );
                put_b(
                    &mut w,
                    1,
                    5,
                    z,
                    "deepslate_tile_stairs[facing=east,half=bottom]",
                );
                put_b(
                    &mut w,
                    3,
                    5,
                    z,
                    "deepslate_tile_stairs[facing=west,half=bottom]",
                );
                put_b(&mut w, 2, 6, z, "deepslate_tile_slab[type=bottom]");
            }
            put_b(&mut w, 2, 7, 0, "spruce_fence");
            put_b(&mut w, 2, 3, 1, "lantern[hanging=true]");
            put_b(&mut w, 1, 1, 0, "spruce_fence");
            put_b(&mut w, 3, 1, 0, "spruce_fence");
            let params = SaveAssetParams {
                id: Some("starter_nordic_porch".into()),
                name: "北欧陡坡防雪木门廊".into(),
                category: "buildings".into(),
                tree_path: Some("buildings/nordic/steep_gable_porch".into()),
                tags: vec![
                    "starter".into(),
                    "nordic".into(),
                    "alpine".into(),
                    "porch".into(),
                ],
                description: "寒带 55° 陡坡抗雪板岩门廊，含尺度锚点入口与深木框架。".into(),
                anchor: Some([2, 0, 2]),
                facing: Some("north".into()),
                sockets: vec![AssetSocket {
                    name: "rear_facade".into(),
                    pos: [2, 1, 4],
                    dir: "south".into(),
                    kind: "facade_entry".into(),
                }],
                trim_air: true,
            };
            if let Ok(m) = self.save_from_world(&w, [0, 0, 0, 4, 7, 4], params, mods) {
                installed.push(m);
            }
        }

        // 4. Classical Baroque Arch Bay (`buildings/classical/baroque_arch_bay`)
        if overwrite || !self.index.contains_key("starter_baroque_bay") {
            let mut w = make_staging(mods);
            for x in 0..=6 {
                for z in 0..=2 {
                    put_b(&mut w, x, 0, z, "polished_tuff");
                }
            }
            for &px in &[0, 1, 5, 6] {
                for y in 1..=5 {
                    put_b(&mut w, px, y, 0, "quartz_pillar");
                }
                put_b(&mut w, px, 6, 0, "chiseled_resin_bricks");
            }
            for x in 0..=6 {
                put_b(&mut w, x, 7, 0, "smooth_sandstone");
                put_b(&mut w, x, 8, 0, "smooth_sandstone_slab[type=bottom]");
                for y in 1..=7 {
                    put_b(&mut w, x, y, 2, "smooth_sandstone");
                }
            }
            for y in 1..=4 {
                for x in 2..=4 {
                    put_b(&mut w, x, y, 2, "gray_stained_glass_pane");
                }
            }
            put_b(
                &mut w,
                2,
                5,
                1,
                "smooth_sandstone_stairs[facing=west,half=top]",
            );
            put_b(
                &mut w,
                4,
                5,
                1,
                "smooth_sandstone_stairs[facing=east,half=top]",
            );
            put_b(&mut w, 3, 5, 1, "chiseled_resin_bricks");
            let params = SaveAssetParams {
                id: Some("starter_baroque_bay".into()),
                name: "巴洛克双联柱拱券标准间".into(),
                category: "buildings".into(),
                tree_path: Some("buildings/classical/baroque_arch_bay".into()),
                tags: vec![
                    "starter".into(),
                    "baroque".into(),
                    "classical".into(),
                    "facade".into(),
                ],
                description: "3 格深景深巴洛克双联柱与鎏金拱心石标准立面单元，支持横向拼接。"
                    .into(),
                anchor: Some([3, 0, 1]),
                facing: Some("north".into()),
                sockets: vec![
                    AssetSocket {
                        name: "west_bay".into(),
                        pos: [0, 1, 1],
                        dir: "west".into(),
                        kind: "facade_bay".into(),
                    },
                    AssetSocket {
                        name: "east_bay".into(),
                        pos: [6, 1, 1],
                        dir: "east".into(),
                        kind: "facade_bay".into(),
                    },
                ],
                trim_air: true,
            };
            if let Ok(m) = self.save_from_world(&w, [0, 0, 0, 6, 8, 2], params, mods) {
                installed.push(m);
            }
        }

        // 5. Prospect-Refuge Framed Garden Gate (`landscape/pragmatic/framed_prospect_gate`)
        if overwrite || !self.index.contains_key("starter_prospect_gate") {
            let mut w = make_staging(mods);
            for x in 0..=6 {
                put_b(&mut w, x, 0, 1, "stone_bricks");
            }
            for y in 1..=3 {
                put_b(&mut w, 0, y, 1, "stone_bricks");
                put_b(&mut w, 1, y, 1, "stone_brick_wall");
                put_b(&mut w, 5, y, 1, "stone_brick_wall");
                put_b(&mut w, 6, y, 1, "stone_bricks");
            }
            for x in 0..=6 {
                put_b(&mut w, x, 4, 0, "spruce_slab[type=top]");
                put_b(&mut w, x, 4, 1, "spruce_planks");
                put_b(&mut w, x, 4, 2, "spruce_slab[type=top]");
            }
            put_b(&mut w, 3, 3, 1, "lantern[hanging=true]");
            put_b(&mut w, 0, 1, 0, "azalea_leaves[persistent=true]");
            put_b(&mut w, 0, 2, 0, "flowering_azalea_leaves[persistent=true]");
            put_b(&mut w, 6, 1, 0, "azalea_leaves[persistent=true]");
            let params = SaveAssetParams {
                id: Some("starter_prospect_gate".into()),
                name: "瞭望-庇护前景框景门".into(),
                category: "landscape".into(),
                tree_path: Some("landscape/pragmatic/framed_prospect_gate".into()),
                tags: vec![
                    "starter".into(),
                    "pragmatic".into(),
                    "prospect_refuge".into(),
                    "gate".into(),
                    "garden".into(),
                ],
                description:
                    "Morphogen 语用学前景半遮蔽框景门：顶棚庇护+两侧花篱+中央通透视线引导至地标。"
                        .into(),
                anchor: Some([3, 0, 1]),
                facing: Some("north".into()),
                sockets: vec![
                    AssetSocket {
                        name: "entry_path".into(),
                        pos: [3, 0, 0],
                        dir: "north".into(),
                        kind: "path".into(),
                    },
                    AssetSocket {
                        name: "exit_path".into(),
                        pos: [3, 0, 2],
                        dir: "south".into(),
                        kind: "path".into(),
                    },
                ],
                trim_air: true,
            };
            if let Ok(m) = self.save_from_world(&w, [0, 0, 0, 6, 4, 2], params, mods) {
                installed.push(m);
            }
        }

        // 6. Rossi Monumental Landmark Obelisk & Node Plaza (`landscape/lynch/landmark_node_plaza`)
        if overwrite || !self.index.contains_key("starter_lynch_node_landmark") {
            let mut w = make_staging(mods);
            for z in 0i32..=6 {
                for x in 0i32..=6 {
                    let ring = (x - 3).abs().max((z - 3).abs());
                    put_b(
                        &mut w,
                        x,
                        0,
                        z,
                        match ring {
                            0 | 1 => "polished_andesite",
                            2 => "smooth_sandstone",
                            _ => "stone_bricks",
                        },
                    );
                }
            }
            for z in 2..=4 {
                for x in 2..=4 {
                    put_b(&mut w, x, 1, z, "polished_tuff");
                }
            }
            for y in 2..=7 {
                put_b(
                    &mut w,
                    3,
                    y,
                    3,
                    if y <= 4 {
                        "smooth_sandstone"
                    } else {
                        "sandstone_wall"
                    },
                );
            }
            put_b(&mut w, 3, 8, 3, "gold_block");
            put_b(&mut w, 3, 9, 3, "lightning_rod");
            for &(lx, lz) in &[(0, 0), (6, 0), (0, 6), (6, 6)] {
                put_b(&mut w, lx, 1, lz, "stone_brick_wall");
                put_b(&mut w, lx, 2, lz, "lantern");
            }
            let params = SaveAssetParams {
                id: Some("starter_lynch_node_landmark".into()),
                name: "林奇节点广场与地标方尖碑".into(),
                category: "landscape".into(),
                tree_path: Some("landscape/lynch/landmark_node_plaza".into()),
                tags: vec![
                    "starter".into(),
                    "lynch".into(),
                    "landmark".into(),
                    "node".into(),
                    "plaza".into(),
                ],
                description: "Lynch 认知地图节点+标志物锚点：用于街道交汇处重建空间可读性。".into(),
                anchor: Some([3, 0, 3]),
                facing: Some("north".into()),
                sockets: vec![
                    AssetSocket {
                        name: "north_path".into(),
                        pos: [3, 0, 0],
                        dir: "north".into(),
                        kind: "path".into(),
                    },
                    AssetSocket {
                        name: "south_path".into(),
                        pos: [3, 0, 6],
                        dir: "south".into(),
                        kind: "path".into(),
                    },
                    AssetSocket {
                        name: "east_path".into(),
                        pos: [6, 0, 3],
                        dir: "east".into(),
                        kind: "path".into(),
                    },
                    AssetSocket {
                        name: "west_path".into(),
                        pos: [0, 0, 3],
                        dir: "west".into(),
                        kind: "path".into(),
                    },
                ],
                trim_air: true,
            };
            if let Ok(m) = self.save_from_world(&w, [0, 0, 0, 6, 9, 6], params, mods) {
                installed.push(m);
            }
        }

        Ok(installed)
    }

    /// v1.1.1 Level-3 One-to-Many Reference Cluster Study (`action="study_library_cluster"`).
    /// Returns a maximally diverse set of 2..=8 saved assets' ABSTRACT metadata with induced
    /// `shared_invariants` and `variation_axes`, omitting raw voxel data so the agent learns
    /// family grammar & variation freedom instead of copy-pasting whole library structures!
    pub fn study_library_cluster(
        &self,
        query: &AssetSearchQuery,
        target_count: usize,
    ) -> (Vec<String>, Value) {
        let mut q = query.clone();
        q.limit = 64;
        q.offset = 0;
        let matches = self.search(&q);
        let total = matches.len();
        if matches.is_empty() {
            return (
                Vec::new(),
                json!({
                    "mode": "study_library_cluster",
                    "paradigm": "one_to_many_invariant_induction",
                    "pool_matched": 0,
                    "cluster_size": 0,
                    "specimens": [],
                    "tip": "No saved library assets matched; run `action='seed_starter_library'` or broaden `tree_path`/`query`."
                }),
            );
        }

        let k = target_count.clamp(2, 8).min(matches.len());
        let asset_dist = |a: &AssetMeta, b: &AssetMeta| -> f32 {
            let mut s = 0.0f32;
            if a.tree_path != b.tree_path {
                s += 0.30;
            }
            let ar_a = (a.size[1].max(1) as f32) / (a.size[0].max(a.size[2]).max(1) as f32);
            let ar_b = (b.size[1].max(1) as f32) / (b.size[0].max(b.size[2]).max(1) as f32);
            s += 0.25 * ((ar_a - ar_b).abs() / (ar_a.max(ar_b) + 0.5)).min(1.0);

            let pa: HashSet<&str> = a.palette_summary.iter().map(|x| x.as_str()).collect();
            let pb: HashSet<&str> = b.palette_summary.iter().map(|x| x.as_str()).collect();
            let p_dist = if pa.is_empty() && pb.is_empty() {
                0.0
            } else {
                1.0 - (pa.intersection(&pb).count() as f32 / pa.union(&pb).count().max(1) as f32)
            };
            s += 0.25 * p_dist;

            let ta: HashSet<&str> = a.tags.iter().map(|x| x.as_str()).collect();
            let tb: HashSet<&str> = b.tags.iter().map(|x| x.as_str()).collect();
            let t_dist = if ta.is_empty() && tb.is_empty() {
                0.0
            } else {
                1.0 - (ta.intersection(&tb).count() as f32 / ta.union(&tb).count().max(1) as f32)
            };
            s += 0.20 * t_dist;
            s.clamp(0.0, 1.0)
        };

        let mut selected: Vec<AssetMeta> = Vec::with_capacity(k);
        let mut used = vec![false; matches.len()];
        selected.push(matches[0].clone());
        used[0] = true;
        while selected.len() < k {
            let mut best_i = None;
            let mut best_d = -1.0f32;
            for i in 0..matches.len() {
                if used[i] {
                    continue;
                }
                let md = selected
                    .iter()
                    .map(|s| asset_dist(s, &matches[i]))
                    .fold(1.0f32, f32::min);
                if md > best_d {
                    best_d = md;
                    best_i = Some(i);
                }
            }
            if let Some(bi) = best_i {
                used[bi] = true;
                selected.push(matches[bi].clone());
            } else {
                break;
            }
        }

        let n = selected.len() as f32;
        let mut pal_freq: HashMap<String, usize> = HashMap::new();
        let mut tag_freq: HashMap<String, usize> = HashMap::new();
        let mut sock_freq: HashMap<String, usize> = HashMap::new();
        let mut tp_set: BTreeSet<String> = BTreeSet::new();
        let (mut w_min, mut w_max) = (i32::MAX, i32::MIN);
        let (mut h_min, mut h_max) = (i32::MAX, i32::MIN);
        let (mut d_min, mut d_max) = (i32::MAX, i32::MIN);

        let mut ids = Vec::with_capacity(selected.len());
        let mut specs = Vec::with_capacity(selected.len());
        for m in &selected {
            ids.push(m.id.clone());
            tp_set.insert(m.tree_path.clone());
            for p in &m.palette_summary {
                *pal_freq.entry(p.clone()).or_insert(0) += 1;
            }
            for t in &m.tags {
                *tag_freq.entry(t.clone()).or_insert(0) += 1;
            }
            for sk in &m.sockets {
                *sock_freq
                    .entry(format!("{}:{}", sk.kind, sk.dir))
                    .or_insert(0) += 1;
            }
            w_min = w_min.min(m.size[0]);
            w_max = w_max.max(m.size[0]);
            h_min = h_min.min(m.size[1]);
            h_max = h_max.max(m.size[1]);
            d_min = d_min.min(m.size[2]);
            d_max = d_max.max(m.size[2]);

            specs.push(json!({
                "id": m.id,
                "name": m.name,
                "tree_path": m.tree_path,
                "category": m.category,
                "size": m.size,
                "block_count": m.block_count,
                "tags": m.tags,
                "palette_summary": m.palette_summary,
                "sockets": m.sockets.iter().map(|s| json!({"name": s.name, "dir": s.dir, "kind": s.kind})).collect::<Vec<_>>(),
                "description": m.description
            }));
        }

        let split_freq =
            |map: &HashMap<String, usize>, thresh: f32| -> (Vec<String>, Vec<String>) {
                let mut common = Vec::new();
                let mut var = Vec::new();
                let mut pairs: Vec<(&String, &usize)> = map.iter().collect();
                pairs.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
                for (k_s, &c) in pairs {
                    if (c as f32) / n >= thresh {
                        common.push(k_s.clone());
                    } else {
                        var.push(k_s.clone());
                    }
                }
                (common, var)
            };
        let (shared_pal, accent_pal) = split_freq(&pal_freq, 0.5);
        let (shared_tags, variant_tags) = split_freq(&tag_freq, 0.5);
        let (shared_socks, variant_socks) = split_freq(&sock_freq, 0.5);

        let rep = json!({
            "mode": "study_library_cluster",
            "paradigm": "one_to_many_invariant_induction",
            "pool_matched": total,
            "cluster_size": selected.len(),
            "do_not_copy_protocol": "Read-only comparative study! Do NOT clone any single library asset as a hero building — synthesize a fresh design sharing the induced invariants while exploring the variation axes.",
            "shared_invariants": {
                "shared_palette_blocks": shared_pal,
                "shared_tags": shared_tags,
                "shared_sockets": shared_socks,
                "size_envelope": {
                    "width_range": [w_min, w_max],
                    "height_range": [h_min, h_max],
                    "depth_range": [d_min, d_max]
                }
            },
            "variation_axes": {
                "distinct_tree_paths": tp_set.into_iter().collect::<Vec<_>>(),
                "accent_palette_variants": accent_pal,
                "optional_tags": variant_tags,
                "socket_topology_variants": variant_socks
            },
            "specimens": specs
        });
        (ids, rep)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::{BlockEntityData, DisplayEntity};

    #[test]
    fn test_asset_library_full_workshop_workflow() {
        let assets_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let tmp = std::env::temp_dir().join("ouranix_test_v010_library");
        let _ = fs::remove_dir_all(&tmp);
        let lib_dir = tmp.join("library");
        let exp_dir = tmp.join("exports");
        fs::create_dir_all(&lib_dir).unwrap();
        fs::create_dir_all(&exp_dir).unwrap();

        let mut lib = AssetLibrary::init(lib_dir.clone(), assets_dir.clone(), None);

        // 1. Build a modular 5x3x3 wall segment with oak stairs, sign BlockEntity & text DisplayEntity!
        let mut w = World::new(&assets_dir);
        let oak = w.palette.get_or_insert("oak_planks");
        let stair = w
            .palette
            .get_or_insert("oak_stairs[facing=north,half=bottom]");
        let sign = w.palette.get_or_insert("oak_sign[rotation=4]");
        for x in 10..=14 {
            w.set_id(x, 64, 10, oak);
            w.set_id(x, 65, 10, oak);
            w.set_id(x, 66, 10, stair);
        }
        w.set_id(12, 65, 11, sign);
        w.set_block_entity(
            12,
            65,
            11,
            BlockEntityData {
                kind: "sign".into(),
                front_lines: vec!["Wall".into(), "Mod".into(), String::new(), String::new()],
                back_lines: vec![String::new(); 4],
                text_color: "black".into(),
                glowing: false,
                patterns: Vec::new(),
                items: Vec::new(),
                custom_name: None,
                skull: None,
                align_items_to_bottom: false,
                copycat: None,
            },
        );
        w.push_display_entity(DisplayEntity {
            id: "de-wall-1".into(),
            kind: "block_display".into(),
            pos: [12.5, 67.0, 10.5],
            scale: [0.5, 0.5, 0.5],
            yaw: 0.0,
            pitch: 0.0,
            roll: 0.0,
            translation: [0.0, 0.0, 0.0],
            block_spec: "minecraft:oak_planks".into(),
            item_id: String::new(),
            text: String::new(),
            text_color: "white".into(),
            bold: false,
            background: 0x40000000,
            billboard: "fixed".into(),
            bright: true,
            view_range: 2.0,
            glow_color: None,
            tag: "mod".into(),
        });

        let saved = lib
            .save_from_world(
                &w,
                [10, 64, 10, 14, 66, 11],
                SaveAssetParams {
                    id: Some("wall_seg".into()),
                    name: "Oak Wall Segment".into(),
                    category: "modular".into(),
                    tree_path: Some("modular_kits/medieval_walls".into()),
                    tags: vec!["medieval".into(), "wall".into()],
                    description: "5-wide modular wall".into(),
                    anchor: Some([2, 0, 0]),
                    facing: Some("north".into()),
                    sockets: vec![
                        AssetSocket {
                            name: "west".into(),
                            pos: [0, 0, 0],
                            dir: "west".into(),
                            kind: "wall".into(),
                        },
                        AssetSocket {
                            name: "east".into(),
                            pos: [4, 0, 0],
                            dir: "east".into(),
                            kind: "wall".into(),
                        },
                    ],
                    trim_air: true,
                },
                None,
            )
            .unwrap();
        assert_eq!(saved.id, "wall_seg");
        assert_eq!(saved.size, [5, 3, 2]);
        assert_eq!(saved.block_entities_count, 1);
        assert_eq!(saved.display_entities_count, 1);
        assert!(saved.has_thumbnail && lib.thumb_path("wall_seg").is_file());

        // 2. Search + visual Contact Sheet PNG
        let found = lib.search(&AssetSearchQuery {
            category: Some("modular".into()),
            tags: vec!["wall".into()],
            has_sockets: true,
            ..Default::default()
        });
        assert_eq!(found.len(), 1);
        let (sheet_png, legend) = lib.render_contact_sheet(&["wall_seg".into()]).unwrap();
        assert_eq!(&sheet_png[..4], b"\x89PNG");
        assert_eq!(legend.len(), 1);

        // 3. Paste into fresh world with Wood Family Palette Remap (oak -> spruce), mirror_x, foundation & Undo!
        let mut dst = World::new(&assets_dir);
        let grass = dst.palette.get_or_insert("grass_block");
        for z in -10..=20 {
            for x in -10..=30 {
                dst.set_id(x, 60, z, grass);
            }
        }
        let mut remap = HashMap::new();
        remap.insert("wood:oak".into(), "spruce".into());
        let paste_opts = PasteAssetOptions {
            rotate_y: 0,
            mirror_x: true,
            mirror_z: false,
            use_anchor: true,
            auto_ground: false,
            skip_air: true,
            palette_remap: remap.clone(),
            foundation_block: Some("stone_bricks".into()),
            foundation_max_drop: 8,
        };
        let (rep, _) = lib
            .paste_asset_into_world(
                &mut dst,
                "wall_seg",
                &[(2, 64, 0, 0)],
                &paste_opts,
                None,
                None,
            )
            .unwrap();
        assert_eq!(rep.blocks_placed, 16);
        assert_eq!(rep.block_entities_placed, 1);
        assert_eq!(rep.display_entities_placed, 1);
        assert!(
            rep.foundations_placed > 0,
            "Expected hillside foundation down to y=60"
        );
        assert_eq!(
            dst.palette.vis(dst.get_id(0, 64, 0)).base_name,
            "spruce_planks"
        );
        assert_eq!(
            dst.palette.vis(dst.get_id(0, 66, 0)).base_name,
            "spruce_stairs"
        );
        assert_eq!(
            dst.display_entities[0].block_spec,
            "minecraft:spruce_planks"
        );
        // Full-state Undo MUST remove blocks, BE, DE, AND foundations cleanly!
        assert!(dst.undo().is_some());
        assert_eq!(dst.get_id(0, 64, 0), 0);
        assert!(dst.block_entities.is_empty());
        assert!(dst.display_entities.is_empty());

        // 4. Modular Socket Snapping: place segment #1 at (0, 64, 0) unanchored, then snap segment #2 onto its east socket!
        let base_opts = PasteAssetOptions {
            use_anchor: false,
            palette_remap: remap.clone(),
            ..Default::default()
        };
        let (seg1, _) = lib
            .paste_asset_into_world(
                &mut dst,
                "wall_seg",
                &[(0, 64, 0, 0)],
                &base_opts,
                None,
                None,
            )
            .unwrap();
        let east_sock = seg1
            .sockets_world
            .iter()
            .find(|s| s.name == "east")
            .unwrap();
        assert_eq!(east_sock.pos, [4, 64, 0]);
        assert_eq!(east_sock.dir, "east");
        let (seg2, _) = lib
            .snap_asset_to_socket(
                &mut dst,
                "wall_seg",
                SnapSocketTarget {
                    pos: east_sock.pos,
                    dir_raw: &east_sock.dir,
                    socket_name: Some("west"),
                    socket_kind: None,
                },
                base_opts,
                None,
            )
            .unwrap();
        assert_eq!(
            seg2.bounds.unwrap()[0],
            5,
            "Snapped module must start flush at x=5"
        );
        assert_eq!(seg2.bounds.unwrap()[3], 9, "Snapped module must end at x=9");

        // 5. Multi-variant Poisson-disk natural scatter!
        let (scat_rep, _) = lib
            .scatter_assets_in_world(
                &mut dst,
                &["wall_seg".into()],
                &ScatterAssetsOpts {
                    region: [-8, -8, 25, 18],
                    min_spacing: 6,
                    max_count: 5,
                    random_rotate: true,
                    random_mirror: false,
                    max_slope: 4,
                    exclude_water: true,
                    allowed_biomes: &[],
                    base_opts: &PasteAssetOptions::default(),
                    seed: 42,
                },
                None,
            )
            .unwrap();
        assert!(scat_rep["placed_instances"].as_u64().unwrap() >= 2);

        // 6. Export .zip Asset Pack & re-import into a brand-new empty library!
        let (_fname, zip_path, cnt) = lib
            .export_pack_zip("medieval_kit", Some("modular"), None, &exp_dir)
            .unwrap();
        assert_eq!(cnt, 1);
        let zip_bytes = fs::read(&zip_path).unwrap();
        let lib2_dir = tmp.join("library_reimp");
        let mut lib2 = AssetLibrary::init(lib2_dir, assets_dir, None);
        let reimp = lib2.import_pack_zip(&zip_bytes, None).unwrap();
        assert_eq!(reimp.len(), 1);
        assert_eq!(reimp[0].id, "wall_seg");
        assert_eq!(reimp[0].sockets.len(), 2);
        assert!(reimp[0].has_thumbnail);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v111_l3_study_library_cluster_induces_invariants() {
        let tmp = std::env::temp_dir().join(format!("ouranix_v111_study_lib_{}", now_unix()));
        let lib_dir = tmp.join("library");
        let assets_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets");
        let mut lib = AssetLibrary::init(lib_dir, assets_dir, None);
        let seeded = lib.install_starter_seeds(None, true).unwrap();
        assert!(seeded.len() >= 6);

        let (ids, rep) = lib.study_library_cluster(&AssetSearchQuery::default(), 4);
        assert_eq!(ids.len(), 4);
        assert_eq!(rep["paradigm"], "one_to_many_invariant_induction");
        assert!(
            rep["do_not_copy_protocol"]
                .as_str()
                .unwrap_or("")
                .contains("Do NOT clone")
        );
        assert!(
            rep["variation_axes"]["distinct_tree_paths"]
                .as_array()
                .unwrap()
                .len()
                >= 3
        );
        assert_eq!(rep["specimens"].as_array().unwrap().len(), 4);

        let _ = fs::remove_dir_all(&tmp);
    }
}
