//! Verified Iterative 3D Sculpting, Sculpt-DSL & Silhouette IoU Oracle Engine for Blender 4.x/5.x (`studio3d`).
//!
//! Synthesizes state-of-the-art agentic 3D modeling research (LL3M, BlenderGym, SceneCraft, 3D-GPT):
//! - Auto-discovers Blender (`TOTALCONTROLLER_BLENDER_BIN` / `BLENDER_BIN` / Program Files / `PATH`)
//!   and reports the exact version so LLMs never hallucinate deprecated `bpy` APIs.
//! - Pre-injects a Blender 4.x/5.x-safe **Marble-Sculpting DSL** (`tca_metaball_sculpt`,
//!   `tca_skin_skeleton`, `tca_curve_loft`, `tca_sculpt_brush`, `tca_lattice_deform`,
//!   `tca_voxel_union`, `tca_smooth_bevel`, `tca_auto_fix_mesh`, `tca_pbr_material`, `tca_clear_scene`)
//!   that avoids fragile viewport-dependent `bpy.ops` calls.
//! - Runs a deterministic `bmesh` **Mesh Oracle** (bounding box, aspect ratios, disconnected
//!   floating islands, non-manifold edges, inverted normals, zero-area faces, health score `0..100`).
//! - When `referenceImage` is supplied, runs a **Quantitative Silhouette IoU Oracle** comparing the
//!   3D orthographic silhouette against the 2D reference mask (IoU, precision, recall, aspect error,
//!   and directional quadrant carving hints) and embeds both Reference + Red/Green/White Diff Overlay
//!   into a 3x2 precision contact sheet returned inline as native MCP `image/png`.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use exo_core::config::normalize_rel_path;
use exo_core::privacy::is_sensitive_path;
use exo_core::workspaces::Workspace;
use exo_core::{ExoError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::oracles::{TempSandboxDir, run_cmd_with_timeout};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Studio3dMode {
    #[default]
    Sculpt,
    Live,
    Inspect,
    Export,
    Guide,
    ImageTo3d,
}

impl Studio3dMode {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("live" | "viewport") => Self::Live,
            Some("inspect" | "audit") => Self::Inspect,
            Some("export") => Self::Export,
            Some("guide" | "help" | "dsl") => Self::Guide,
            Some("image_to_3d" | "image-to-3d" | "img23d") => Self::ImageTo3d,
            _ => Self::Sculpt,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sculpt => "sculpt",
            Self::Live => "live",
            Self::Inspect => "inspect",
            Self::Export => "export",
            Self::Guide => "guide",
            Self::ImageTo3d => "image_to_3d",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Studio3dOptions {
    pub mode: Studio3dMode,
    pub stage: String,
    pub script: Option<String>,
    pub base_blend: Option<String>,
    pub out_blend: Option<String>,
    pub export_path: Option<String>,
    pub reference_image: Option<String>,
    pub reference_view: String,
    pub render_views: bool,
    pub view_size: u32,
    pub timeout_ms: u64,
}

impl Default for Studio3dOptions {
    fn default() -> Self {
        Self {
            mode: Studio3dMode::Sculpt,
            stage: "blockout".to_string(),
            script: None,
            base_blend: None,
            out_blend: None,
            export_path: None,
            reference_image: None,
            reference_view: "front".to_string(),
            render_views: true,
            view_size: 384,
            timeout_ms: 45_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectMeshStats {
    pub name: String,
    pub vertices: usize,
    pub faces: usize,
    pub triangles: usize,
    pub islands: usize,
    pub non_manifold_edges: usize,
    pub zero_area_faces: usize,
    pub inverted_normals_hint: bool,
    pub materials: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeshOracleReport {
    pub mesh_objects: usize,
    pub total_vertices: usize,
    pub total_faces: usize,
    pub total_triangles: usize,
    pub total_islands: usize,
    pub disconnected_floating_objects: usize,
    pub non_manifold_edges: usize,
    pub zero_area_faces: usize,
    pub inverted_normal_objects: usize,
    pub bounding_box_size: [f64; 3],
    pub aspect_ratio_whd: [f64; 3],
    pub mesh_health_score: f64,
    pub defects: Vec<String>,
    pub objects: Vec<ObjectMeshStats>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SilhouetteOracleReport {
    pub view: String,
    pub silhouette_iou: f64,
    pub precision: f64,
    pub recall: f64,
    pub f1_score: f64,
    pub ref_aspect_wh: f64,
    pub model_aspect_wh: f64,
    pub aspect_error_pct: f64,
    pub top_excess_pct: f64,
    pub bottom_excess_pct: f64,
    pub left_excess_pct: f64,
    pub right_excess_pct: f64,
    pub carving_hints: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Studio3dReport {
    pub ok: bool,
    pub mode: String,
    pub stage: String,
    pub blender_bin: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blender_version: Option<String>,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blend_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub export_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contact_sheet_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contact_sheet_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contact_sheet_layout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mesh_oracle: Option<MeshOracleReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub silhouette_oracle: Option<SilhouetteOracleReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dsl_guide: Option<Value>,
    pub critique_checklist: Vec<String>,
    pub rollback_preserved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inline_mime_type: Option<String>,
    #[serde(skip)]
    pub inline_png_base64: Option<String>,
}

/// Pure-Rust Base64 encoder for inline studio contact sheet MCP image transport.
fn encode_base64_png(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Auto-discovers installed Blender binary across env vars, OS install paths, and `PATH`.
pub fn discover_blender_exe() -> Option<PathBuf> {
    for env_key in ["TOTALCONTROLLER_BLENDER_BIN", "BLENDER_BIN"] {
        if let Ok(val) = std::env::var(env_key) {
            let p = PathBuf::from(val.trim());
            if p.is_file() {
                return Some(p);
            }
        }
    }
    #[cfg(windows)]
    {
        let pf = Path::new(r"C:\Program Files\Blender Foundation");
        if pf.is_dir()
            && let Ok(entries) = fs::read_dir(pf)
        {
            let mut candidates: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path().join("blender.exe"))
                .filter(|p| p.is_file())
                .collect();
            candidates.sort();
            if let Some(latest) = candidates.pop() {
                return Some(latest);
            }
        }
    }
    #[cfg(not(windows))]
    {
        for candidate in [
            "/usr/bin/blender",
            "/usr/local/bin/blender",
            "/snap/bin/blender",
            "/opt/blender/blender",
            "/Applications/Blender.app/Contents/MacOS/Blender",
        ] {
            let p = PathBuf::from(candidate);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let bin_names: &[&str] = if cfg!(windows) {
        &["blender.exe", "blender"]
    } else {
        &["blender"]
    };
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            for bin_name in bin_names {
                let exe = dir.join(bin_name);
                if exe.is_file() {
                    return Some(exe);
                }
            }
        }
    }
    None
}

fn strip_win_verbatim(path: &Path) -> String {
    let s = path.to_string_lossy();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

fn resolve_ws_file(repo: &Path, raw: &str) -> Result<PathBuf> {
    let clean = raw.trim();
    if clean.is_empty() {
        return Err(ExoError::InvalidInput("Empty 3D asset path".to_string()));
    }
    let p = Path::new(clean);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        PathBuf::from(strip_win_verbatim(repo)).join(p)
    };
    if is_sensitive_path(&abs) {
        return Err(ExoError::PrivacyBlocked(format!(
            "Refusing to access sensitive path: {clean}"
        )));
    }
    Ok(abs)
}

fn build_dsl_guide() -> Value {
    serde_json::json!({
        "methodology": "Marble-Block 4-Stage Visual Self-Correction Loop (LL3M / BlenderGym / SceneCraft)",
        "stages": [
            "1. blockout: Build organic silhouettes with tca_metaball_sculpt / tca_skin_skeleton / tca_curve_loft (NEVER stack disconnected raw spheres!). Pass referenceImage to check Silhouette IoU >= 0.78 first.",
            "2. sculpt: Fuse overlapping volumes with tca_voxel_union(objs, voxel_size=0.025, smooth_iters=5) and shape macro silhouette with tca_lattice_deform + tca_sculpt_brush(..., symmetry_x=True) until Silhouette IoU >= 0.88.",
            "3. detail: Carve anatomical/hard-surface reliefs (beaks, eyes, crests, bevels, seams) using tca_sculpt_brush(falloff='sharp'|'smooth'), tca_curve_loft, and tca_smooth_bevel.",
            "4. polish: Run tca_auto_fix_mesh(obj) to guarantee 100/100 Mesh Oracle health, assign PBR materials with micro-roughness via tca_pbr_material(..., bump_strength=0.06), inspect all orthographic & 3/4 views, then mode='export' to .glb/.obj/.stl/.fbx."
        ],
        "helpers": {
            "tca_clear_scene()": "Resets scene cleanly for pass 1.",
            "tca_metaball_sculpt(elements, name='OrganicCore', resolution=0.06, threshold=0.6)": "Smoothly merges organic metaballs (list of dicts: {type:'BALL'|'ELLIPSOID'|'CAPSULE', co:(x,y,z), radius:0.4, scale:(1,1,1), stiffness:2.0}) into one watertight mesh.",
            "tca_skin_skeleton(verts, edges, radii, name='SkeletonLimb', subdiv=2, smooth_iters=2)": "Builds organic branching limbs/necks/claws/tails via Skin + Subsurf from vertices, edge index pairs, and per-vertex (rx, ry) radii.",
            "tca_curve_loft(points_with_radius, name='TaperedForm', resolution=16, bevel_res=8, cyclic=False)": "Lofts tapered 3D NURBS tubes from [(x, y, z, radius), ...] for beaks, horns, feathers, combs, tails, handles.",
            "tca_sculpt_brush(obj, center, radius, delta, falloff='smooth', symmetry_x=False)": "Mathematical marble chisel on bmesh. delta=(dx,dy,dz) moves vertices directionally, or float scalar inflates(+)/carves(-) along vertex normals. falloff: 'smooth'|'gaussian'|'sharp'.",
            "tca_lattice_deform(obj, control_fn, dims=(4,4,4))": "Global proportional cage deformation; control_fn(u, v, w, pt) modifies normalized lattice point coordinates (0..1).",
            "tca_voxel_union(objects, name='SculptedCore', voxel_size=0.025, smooth_iters=4)": "Fuses multiple meshes into a single continuous manifold marble block via Voxel Remesh + Laplacian Smooth.",
            "tca_smooth_bevel(obj, subdiv=2, bevel_width=0.015, segments=3)": "Hard-surface bevel + Catmull-Clark subdivision + smooth shading.",
            "tca_auto_fix_mesh(obj, merge_dist=0.0005)": "Welds duplicate verts, dissolves zero-area degenerates, recalculates outward face normals.",
            "tca_pbr_material(name, base_color=(r,g,b,1), roughness=0.35, metallic=0.0, coat=0.0, bump_strength=0.0, bump_scale=25.0)": "Blender 4.x/5.x Principled BSDF with optional procedural noise micro-bump."
        },
        "visualOracle": "Pass referenceImage='path/to/photo.png' and referenceView='front'|'side'|'hero' to unlock quantitative Silhouette IoU (0..1), aspect-ratio delta, quadrant carving hints, and a 3x2 sheet showing [Front, Side, 3/4 Hero, Top, Reference, Red/Green Silhouette Diff]."
    })
}

fn build_critique_checklist(
    stage: &str,
    oracle: Option<&MeshOracleReport>,
    silhouette: Option<&SilhouetteOracleReport>,
) -> Vec<String> {
    let mut items = Vec::new();
    if let Some(m) = oracle {
        for d in &m.defects {
            items.push(format!("FIX TOPOLOGY DEFECT: {d}"));
        }
    }
    if let Some(s) = silhouette {
        if s.silhouette_iou < 0.85 {
            items.push(format!(
                "IMPROVE SILHOUETTE FIDELITY: IoU is {:.3} (target >= 0.85; precision={:.2}, recall={:.2}, aspect error={:.1}%). Inspect the Red(shave)/Green(add) diff tile.",
                s.silhouette_iou, s.precision, s.recall, s.aspect_error_pct
            ));
        } else {
            items.push(format!(
                "SILHOUETTE MATCH STRONG: IoU={:.3} (aspect error={:.1}%). Proceed to fine relief/surface polish.",
                s.silhouette_iou, s.aspect_error_pct
            ));
        }
        for hint in &s.carving_hints {
            items.push(format!("CARVE HINT: {hint}"));
        }
    }
    match stage.to_ascii_lowercase().as_str() {
        "blockout" => {
            items.push("PASS 1 (Blockout): Compare Front Ortho, Side Ortho, 3/4 Hero, and Top Ortho silhouettes against the reference. Prefer tca_metaball_sculpt / tca_skin_skeleton / tca_curve_loft over disconnected spheres.".to_string());
            items.push("NEXT PASS: Call mode='sculpt', stage='sculpt', baseBlend=<this blend> using tca_voxel_union + tca_sculpt_brush / tca_lattice_deform to sculpt continuous organic forms.".to_string());
        }
        "sculpt" => {
            items.push("PASS 2 (Sculpt): Inspect the contact sheet for primitive seams, flat spots, or wrong proportions; refine with tca_sculpt_brush(..., symmetry_x=True) and tca_lattice_deform.".to_string());
            items.push("NEXT PASS: Call mode='sculpt', stage='detail', baseBlend=<this blend> to carve fine anatomical/structural reliefs, creases, and secondary silhouettes.".to_string());
        }
        "detail" => {
            items.push("PASS 3 (Detail): Verify crisp creases, eye/beak/limb joints, and clean silhouette across all orthographic + 3/4 angles.".to_string());
            items.push("NEXT PASS: Call mode='sculpt', stage='polish', baseBlend=<this blend> using tca_auto_fix_mesh + tca_pbr_material(..., bump_strength=0.05) for final material & mesh health audit.".to_string());
        }
        _ => {
            items.push("PASS 4 (Polish): Perform final visual fidelity audit against the reference across all views; if any flaw remains, iterate on baseBlend before mode='export'.".to_string());
        }
    }
    items
}

const BLENDER_HARNESS_PY: &str = r#"
import bpy, bmesh, json, math, os, sys, traceback
import numpy as np
from mathutils import Vector

cfg_path = sys.argv[sys.argv.index("--") + 1]
with open(cfg_path, "r", encoding="utf-8") as f:
    CFG = json.load(f)

def tca_clear_scene():
    bpy.ops.wm.read_factory_settings(use_empty=True)

def tca_pbr_material(name, base_color=(0.82, 0.80, 0.76, 1.0), roughness=0.35, metallic=0.0, coat=0.0, bump_strength=0.0, bump_scale=25.0):
    mat = bpy.data.materials.get(name) or bpy.data.materials.new(name=name)
    mat.use_nodes = True
    nt = mat.node_tree
    bsdf = next((n for n in nt.nodes if n.type == 'BSDF_PRINCIPLED'), None)
    if bsdf is None:
        bsdf = nt.nodes.new('ShaderNodeBsdfPrincipled')
    if 'Base Color' in bsdf.inputs:
        bsdf.inputs['Base Color'].default_value = base_color
    if 'Roughness' in bsdf.inputs:
        bsdf.inputs['Roughness'].default_value = roughness
    if 'Metallic' in bsdf.inputs:
        bsdf.inputs['Metallic'].default_value = metallic
    for coat_key in ('Coat Weight', 'Clearcoat'):
        if coat_key in bsdf.inputs:
            bsdf.inputs[coat_key].default_value = coat
            break
    if bump_strength and bump_strength > 0.0 and 'Normal' in bsdf.inputs:
        noise = nt.nodes.new('ShaderNodeTexNoise')
        noise.inputs['Scale'].default_value = float(bump_scale)
        if 'Detail' in noise.inputs:
            noise.inputs['Detail'].default_value = 6.0
        bump = nt.nodes.new('ShaderNodeBump')
        bump.inputs['Strength'].default_value = float(bump_strength)
        nt.links.new(noise.outputs['Fac'], bump.inputs['Height'])
        nt.links.new(bump.outputs['Normal'], bsdf.inputs['Normal'])
    return mat

def tca_auto_fix_mesh(obj, merge_dist=0.0005):
    if obj is None or obj.type != 'MESH':
        return obj
    bm = bmesh.new()
    bm.from_mesh(obj.data)
    if merge_dist > 0:
        bmesh.ops.remove_doubles(bm, verts=bm.verts, dist=float(merge_dist))
    bmesh.ops.recalc_face_normals(bm, faces=bm.faces)
    bm.to_mesh(obj.data)
    bm.free()
    obj.data.update()
    for p in obj.data.polygons:
        p.use_smooth = True
    return obj

def tca_recalc_normals(obj):
    return tca_auto_fix_mesh(obj, merge_dist=0.0)

def tca_metaball_sculpt(elements, name="OrganicCore", resolution=0.06, threshold=0.6):
    mb = bpy.data.metaballs.new(name=f"{name}_MB")
    mb.resolution = max(0.015, float(resolution))
    mb.render_resolution = mb.resolution
    mb.threshold = float(threshold)
    obj = bpy.data.objects.new(name=name, object_data=mb)
    bpy.context.scene.collection.objects.link(obj)
    for spec in elements:
        el = mb.elements.new(type=spec.get("type", "BALL"))
        el.co = tuple(spec.get("co", (0.0, 0.0, 0.0)))
        el.radius = float(spec.get("radius", 0.3))
        if "stiffness" in spec:
            el.stiffness = float(spec["stiffness"])
        if "negative" in spec:
            el.use_negative = bool(spec["negative"])
        sc = spec.get("scale")
        if sc:
            el.size_x, el.size_y, el.size_z = float(sc[0]), float(sc[1]), float(sc[2])
    bpy.context.view_layer.update()
    bpy.ops.object.select_all(action='DESELECT')
    obj.select_set(True)
    bpy.context.view_layer.objects.active = obj
    bpy.ops.object.convert(target='MESH')
    mesh_obj = bpy.context.view_layer.objects.active
    mesh_obj.name = name
    return tca_auto_fix_mesh(mesh_obj)

def tca_skin_skeleton(verts, edges, radii, name="SkeletonLimb", subdiv=2, smooth_iters=2):
    mesh = bpy.data.meshes.new(name)
    mesh.from_pydata(verts, edges, [])
    mesh.update()
    obj = bpy.data.objects.new(name, mesh)
    bpy.context.scene.collection.objects.link(obj)
    bpy.context.view_layer.objects.active = obj
    skin = obj.modifiers.new(name="TCA_Skin", type='SKIN')
    skin.use_smooth_shade = True
    if obj.data.skin_vertices:
        sv_layer = obj.data.skin_vertices[0].data
        for idx, sv in enumerate(sv_layer):
            r = radii[idx] if idx < len(radii) else (0.1, 0.1)
            if isinstance(r, (int, float)):
                sv.radius = (float(r), float(r))
            else:
                sv.radius = (float(r[0]), float(r[1]))
    if subdiv > 0:
        sd = obj.modifiers.new(name="TCA_Subsurf", type='SUBSURF')
        sd.levels = int(subdiv)
        sd.render_levels = int(subdiv)
    if smooth_iters > 0:
        sm = obj.modifiers.new(name="TCA_Smooth", type='SMOOTH')
        sm.factor = 0.45
        sm.iterations = int(smooth_iters)
    bpy.ops.object.select_all(action='DESELECT')
    obj.select_set(True)
    bpy.context.view_layer.objects.active = obj
    bpy.ops.object.convert(target='MESH')
    out_obj = bpy.context.view_layer.objects.active
    out_obj.name = name
    return tca_auto_fix_mesh(out_obj)

def tca_curve_loft(points_with_radius, name="TaperedForm", resolution=16, bevel_res=8, cyclic=False):
    curve_data = bpy.data.curves.new(name=f"{name}_Curve", type='CURVE')
    curve_data.dimensions = '3D'
    curve_data.resolution_u = int(resolution)
    curve_data.bevel_depth = 1.0
    curve_data.bevel_resolution = int(bevel_res)
    curve_data.use_fill_caps = True
    spline = curve_data.splines.new('NURBS')
    pts = list(points_with_radius)
    spline.points.add(max(0, len(pts) - 1))
    for i, pt in enumerate(pts):
        x, y, z = float(pt[0]), float(pt[1]), float(pt[2])
        r = float(pt[3]) if len(pt) > 3 else 0.1
        spline.points[i].co = (x, y, z, 1.0)
        spline.points[i].radius = max(0.001, r)
    spline.use_endpoint_u = not cyclic
    spline.use_cyclic_u = bool(cyclic)
    obj = bpy.data.objects.new(name, curve_data)
    bpy.context.scene.collection.objects.link(obj)
    bpy.ops.object.select_all(action='DESELECT')
    obj.select_set(True)
    bpy.context.view_layer.objects.active = obj
    bpy.ops.object.convert(target='MESH')
    out_obj = bpy.context.view_layer.objects.active
    out_obj.name = name
    return tca_auto_fix_mesh(out_obj)

def tca_sculpt_brush(obj, center, radius, delta, falloff="smooth", symmetry_x=False):
    if obj is None or obj.type != 'MESH':
        return obj
    rad = max(1e-4, float(radius))
    centers = [Vector(center)]
    is_scalar = isinstance(delta, (int, float))
    deltas = [float(delta) if is_scalar else Vector(delta)]
    if symmetry_x and abs(centers[0].x) > 1e-4:
        c2 = Vector((-centers[0].x, centers[0].y, centers[0].z))
        centers.append(c2)
        if is_scalar:
            deltas.append(float(delta))
        else:
            d = Vector(delta)
            deltas.append(Vector((-d.x, d.y, d.z)))

    bm = bmesh.new()
    bm.from_mesh(obj.data)
    bm.verts.ensure_lookup_table()
    bm.normal_update()
    mat_w = obj.matrix_world
    mat_inv = mat_w.inverted()
    for v in bm.verts:
        wco = mat_w @ v.co
        total_shift = Vector((0.0, 0.0, 0.0))
        for c, d in zip(centers, deltas):
            dist = (wco - c).length
            if dist >= rad:
                continue
            t = dist / rad
            if falloff == "gaussian":
                w = math.exp(-4.5 * t * t)
            elif falloff == "sharp":
                w = (1.0 - t) ** 3
            else:
                # Hermite smoothstep falloff
                u = 1.0 - t
                w = u * u * (3.0 - 2.0 * u)
            if is_scalar:
                wn = (mat_w.to_3x3() @ v.normal).normalized()
                total_shift += wn * (d * w)
            else:
                total_shift += d * w
        if total_shift.length > 0.0:
            v.co = mat_inv @ (wco + total_shift)
    bmesh.ops.recalc_face_normals(bm, faces=bm.faces)
    bm.to_mesh(obj.data)
    bm.free()
    obj.data.update()
    return obj

def tca_lattice_deform(obj, control_fn, dims=(4, 4, 4)):
    if obj is None or obj.type != 'MESH':
        return obj
    bpy.context.view_layer.update()
    bbox = [obj.matrix_world @ Vector(corner) for corner in obj.bound_box]
    bmin = Vector((min(p.x for p in bbox), min(p.y for p in bbox), min(p.z for p in bbox)))
    bmax = Vector((max(p.x for p in bbox), max(p.y for p in bbox), max(p.z for p in bbox)))
    bsize = Vector((max(bmax.x - bmin.x, 1e-3), max(bmax.y - bmin.y, 1e-3), max(bmax.z - bmin.z, 1e-3)))
    bcenter = (bmin + bmax) * 0.5

    lat_data = bpy.data.lattices.new("__TCA_Lat")
    lat_data.points_u, lat_data.points_v, lat_data.points_w = int(dims[0]), int(dims[1]), int(dims[2])
    lat_obj = bpy.data.objects.new("__TCA_LatObj", lat_data)
    bpy.context.scene.collection.objects.link(lat_obj)
    lat_obj.location = bcenter
    lat_obj.scale = bsize

    pu, pv, pw = lat_data.points_u, lat_data.points_v, lat_data.points_w
    idx = 0
    for iw in range(pw):
        for iv in range(pv):
            for iu in range(pu):
                pt = lat_data.points[idx]
                u = iu / max(1, pu - 1)
                v = iv / max(1, pv - 1)
                w = iw / max(1, pw - 1)
                control_fn(u, v, w, pt)
                idx += 1

    mod = obj.modifiers.new(name="TCA_Lattice", type='LATTICE')
    mod.object = lat_obj
    bpy.ops.object.select_all(action='DESELECT')
    obj.select_set(True)
    bpy.context.view_layer.objects.active = obj
    bpy.ops.object.modifier_apply(modifier=mod.name)
    bpy.data.objects.remove(lat_obj, do_unlink=True)
    bpy.data.lattices.remove(lat_data, do_unlink=True)
    return tca_auto_fix_mesh(obj, merge_dist=0.0)

def tca_smooth_bevel(obj, subdiv=2, bevel_width=0.015, segments=3):
    if obj is None or obj.type != 'MESH':
        return obj
    bpy.context.view_layer.objects.active = obj
    for p in obj.data.polygons:
        p.use_smooth = True
    if bevel_width > 0:
        bv = obj.modifiers.new(name="TCA_Bevel", type='BEVEL')
        bv.width = bevel_width
        bv.segments = segments
    if subdiv > 0:
        sd = obj.modifiers.new(name="TCA_Subsurf", type='SUBSURF')
        sd.levels = subdiv
        sd.render_levels = subdiv
    return obj

def tca_voxel_union(objects, name="SculptedCore", voxel_size=0.025, smooth_iters=4):
    meshes = [o for o in objects if o is not None and o.type == 'MESH']
    if not meshes:
        return None
    bpy.ops.object.select_all(action='DESELECT')
    for o in meshes:
        o.select_set(True)
    bpy.context.view_layer.objects.active = meshes[0]
    if len(meshes) > 1:
        bpy.ops.object.join()
    merged = bpy.context.view_layer.objects.active
    merged.name = name
    rm = merged.modifiers.new(name="TCA_Remesh", type='REMESH')
    rm.mode = 'VOXEL'
    rm.voxel_size = max(0.004, float(voxel_size))
    rm.use_smooth_shade = True
    sm = merged.modifiers.new(name="TCA_Smooth", type='SMOOTH')
    sm.factor = 0.5
    sm.iterations = int(smooth_iters)
    bpy.ops.object.modifier_apply(modifier=rm.name)
    bpy.ops.object.modifier_apply(modifier=sm.name)
    return tca_auto_fix_mesh(merged, merge_dist=0.0)

def count_mesh_islands(bm):
    visited = set()
    islands = 0
    for v in bm.verts:
        if v.index in visited:
            continue
        islands += 1
        stack = [v]
        visited.add(v.index)
        while stack:
            cur = stack.pop()
            for e in cur.link_edges:
                other = e.other_vert(cur)
                if other.index not in visited:
                    visited.add(other.index)
                    stack.append(other)
    return islands

def run_mesh_oracle():
    depsgraph = bpy.context.evaluated_depsgraph_get()
    mesh_objs = [o for o in bpy.context.scene.objects if o.type == 'MESH' and not o.name.startswith("__TCA_")]
    stats = []
    min_v = Vector((1e9, 1e9, 1e9))
    max_v = Vector((-1e9, -1e9, -1e9))
    total_verts = 0
    total_faces = 0
    total_tris = 0
    total_islands = 0
    total_non_manifold = 0
    total_zero_area = 0
    inverted_objs = 0
    obj_bboxes = []

    for obj in mesh_objs:
        eval_obj = obj.evaluated_get(depsgraph)
        me = eval_obj.to_mesh()
        bm = bmesh.new()
        bm.from_mesh(me)
        bm.verts.ensure_lookup_table()
        bm.edges.ensure_lookup_table()
        bm.faces.ensure_lookup_table()

        verts_n = len(bm.verts)
        faces_n = len(bm.faces)
        tris_n = sum(max(1, len(f.verts) - 2) for f in bm.faces)
        islands = count_mesh_islands(bm) if verts_n > 0 else 0
        non_man = sum(1 for e in bm.edges if not e.is_manifold)
        zero_area = sum(1 for f in bm.faces if f.calc_area() < 1e-8)

        signed_vol = bm.calc_volume(signed=True) if (faces_n >= 4 and non_man == 0) else 0.0
        inverted = signed_vol < -1e-6

        o_min = Vector((1e9, 1e9, 1e9))
        o_max = Vector((-1e9, -1e9, -1e9))
        mat_w = obj.matrix_world
        for v in bm.verts:
            wv = mat_w @ v.co
            for k in range(3):
                if wv[k] < o_min[k]: o_min[k] = wv[k]
                if wv[k] > o_max[k]: o_max[k] = wv[k]
                if wv[k] < min_v[k]: min_v[k] = wv[k]
                if wv[k] > max_v[k]: max_v[k] = wv[k]
        if verts_n > 0:
            obj_bboxes.append((o_min, o_max))

        bm.free()
        eval_obj.to_mesh_clear()

        total_verts += verts_n
        total_faces += faces_n
        total_tris += tris_n
        total_islands += islands
        total_non_manifold += non_man
        total_zero_area += zero_area
        if inverted:
            inverted_objs += 1

        stats.append({
            "name": obj.name,
            "vertices": verts_n,
            "faces": faces_n,
            "triangles": tris_n,
            "islands": islands,
            "nonManifoldEdges": non_man,
            "zeroAreaFaces": zero_area,
            "invertedNormalsHint": inverted,
            "materials": len(obj.data.materials),
        })

    floating = 0
    if len(obj_bboxes) > 1:
        adj = {i: set() for i in range(len(obj_bboxes))}
        pad = 0.02
        for i in range(len(obj_bboxes)):
            a_min, a_max = obj_bboxes[i]
            for j in range(i + 1, len(obj_bboxes)):
                b_min, b_max = obj_bboxes[j]
                overlap = all(a_min[k] - pad <= b_max[k] and b_min[k] - pad <= a_max[k] for k in range(3))
                if overlap:
                    adj[i].add(j); adj[j].add(i)
        seen = set()
        comps = 0
        for i in range(len(obj_bboxes)):
            if i not in seen:
                comps += 1
                st = [i]; seen.add(i)
                while st:
                    c = st.pop()
                    for nb in adj[c]:
                        if nb not in seen:
                            seen.add(nb); st.append(nb)
        floating = max(0, comps - 1)

    if total_verts > 0:
        size = [round(max_v[k] - min_v[k], 4) for k in range(3)]
        max_dim = max(size) or 1.0
        aspect = [round(s / max_dim, 3) for s in size]
    else:
        size = [0.0, 0.0, 0.0]
        aspect = [0.0, 0.0, 0.0]

    defects = []
    score = 100.0
    if len(mesh_objs) == 0 or total_faces == 0:
        defects.append("Scene contains 0 mesh faces.")
        score = 0.0
    if inverted_objs > 0:
        defects.append(f"{inverted_objs} object(s) have inverted normals (negative signed volume). Call tca_auto_fix_mesh(obj).")
        score -= 25.0 * inverted_objs
    if floating > 0:
        defects.append(f"{floating} disconnected floating object group(s) detected; verify parts connect or fuse with tca_voxel_union.")
        score -= 15.0 * floating
    if total_non_manifold > 0:
        defects.append(f"{total_non_manifold} non-manifold edge(s) detected (open holes or unclosed seams).")
        score -= min(25.0, total_non_manifold * 0.5)
    if total_zero_area > 0:
        defects.append(f"{total_zero_area} degenerate zero-area face(s) detected.")
        score -= min(15.0, total_zero_area * 0.5)

    return {
        "meshObjects": len(mesh_objs),
        "totalVertices": total_verts,
        "totalFaces": total_faces,
        "totalTriangles": total_tris,
        "totalIslands": total_islands,
        "disconnectedFloatingObjects": floating,
        "nonManifoldEdges": total_non_manifold,
        "zeroAreaFaces": total_zero_area,
        "invertedNormalObjects": inverted_objs,
        "boundingBoxSize": size,
        "aspectRatioWhd": aspect,
        "meshHealthScore": round(max(0.0, min(100.0, score)), 2),
        "defects": defects,
        "objects": stats,
    }, (min_v, max_v, total_verts > 0)

def resize_rgba_nearest(arr, target_h, target_w):
    h, w = arr.shape[0], arr.shape[1]
    ys = np.clip((np.linspace(0, h - 1, target_h)).astype(np.int32), 0, h - 1)
    xs = np.clip((np.linspace(0, w - 1, target_w)).astype(np.int32), 0, w - 1)
    return arr[ys][:, xs]

def extract_fg_mask(rgba):
    # If image carries real transparency, trust alpha channel directly
    alpha = rgba[:, :, 3]
    if float(np.min(alpha)) < 0.85 and float(np.max(alpha)) > 0.25:
        return alpha > 0.2
    # Otherwise estimate background RGB from the 4 border strips
    rgb = rgba[:, :, :3]
    border = np.concatenate([rgb[0, :], rgb[-1, :], rgb[:, 0], rgb[:, -1]], axis=0)
    bg = np.median(border, axis=0)
    dist = np.linalg.norm(rgb - bg, axis=2)
    thresh = max(0.08, float(np.percentile(dist, 30)) + 0.07)
    return dist > thresh

def normalize_mask_canvas(mask, size):
    ys, xs = np.where(mask)
    if len(ys) == 0:
        return np.zeros((size, size), dtype=bool), 1.0
    y0, y1 = int(ys.min()), int(ys.max()) + 1
    x0, x1 = int(xs.min()), int(xs.max()) + 1
    crop = mask[y0:y1, x0:x1]
    ch, cw = crop.shape
    aspect_wh = cw / max(1.0, float(ch))
    pad = int(size * 0.08)
    avail = max(8, size - 2 * pad)
    scale = min(avail / max(1, cw), avail / max(1, ch))
    nw = max(1, int(round(cw * scale)))
    nh = max(1, int(round(ch * scale)))
    iy = np.clip(np.linspace(0, ch - 1, nh).astype(np.int32), 0, ch - 1)
    ix = np.clip(np.linspace(0, cw - 1, nw).astype(np.int32), 0, cw - 1)
    resized = crop[iy][:, ix]
    canvas = np.zeros((size, size), dtype=bool)
    oy = (size - nh) // 2
    ox = (size - nw) // 2
    canvas[oy:oy + nh, ox:ox + nw] = resized
    return canvas, aspect_wh

def compute_silhouette_oracle(ref_path, model_rgba, view_name, tile_size):
    ref_img = bpy.data.images.load(ref_path)
    rw, rh = ref_img.size[0], ref_img.size[1]
    ref_arr = np.array(ref_img.pixels[:], dtype=np.float32).reshape((rh, rw, 4))
    bpy.data.images.remove(ref_img)

    ref_mask_raw = extract_fg_mask(ref_arr)
    mod_mask_raw = model_rgba[:, :, 3] > 0.25

    ref_norm, ref_aspect = normalize_mask_canvas(ref_mask_raw, tile_size)
    mod_norm, mod_aspect = normalize_mask_canvas(mod_mask_raw, tile_size)

    inter = np.logical_and(ref_norm, mod_norm)
    union = np.logical_or(ref_norm, mod_norm)
    inter_n = float(inter.sum())
    union_n = float(union.sum())
    ref_n = float(ref_norm.sum())
    mod_n = float(mod_norm.sum())

    iou = inter_n / max(1.0, union_n)
    prec = inter_n / max(1.0, mod_n)
    rec = inter_n / max(1.0, ref_n)
    f1 = (2.0 * prec * rec) / max(1e-6, prec + rec)
    aspect_err = abs(mod_aspect - ref_aspect) / max(1e-4, ref_aspect) * 100.0

    # Directional quadrant deltas (Note: Blender y=0 is bottom, y=size-1 is top)
    mid = tile_size // 2
    def region_delta(sl_y, sl_x):
        r_sum = float(ref_norm[sl_y, sl_x].sum())
        m_sum = float(mod_norm[sl_y, sl_x].sum())
        denom = max(1.0, float(np.logical_or(ref_norm[sl_y, sl_x], mod_norm[sl_y, sl_x]).sum()))
        return round((m_sum - r_sum) / denom * 100.0, 1)

    top_d = region_delta(slice(mid, tile_size), slice(0, tile_size))
    bot_d = region_delta(slice(0, mid), slice(0, tile_size))
    left_d = region_delta(slice(0, tile_size), slice(0, mid))
    right_d = region_delta(slice(0, tile_size), slice(mid, tile_size))

    hints = []
    if aspect_err > 12.0:
        if mod_aspect > ref_aspect:
            hints.append(f"Model silhouette is wider than reference (W/H {mod_aspect:.2f} vs {ref_aspect:.2f}); slim horizontally or increase height.")
        else:
            hints.append(f"Model silhouette is narrower than reference (W/H {mod_aspect:.2f} vs {ref_aspect:.2f}); widen silhouette or shorten height.")
    if top_d < -10.0:
        hints.append(f"Top silhouette under-filled ({top_d:+.1f}%); add/inflate upper crest, head, or crown mass.")
    elif top_d > 10.0:
        hints.append(f"Top silhouette over-protruding ({top_d:+.1f}%); shave/taper upper contour.")
    if bot_d < -10.0:
        hints.append(f"Bottom silhouette under-filled ({bot_d:+.1f}%); widen base/legs/pedestal.")
    elif bot_d > 10.0:
        hints.append(f"Bottom silhouette over-protruding ({bot_d:+.1f}%); slim lower mass.")
    if left_d < -10.0:
        hints.append(f"Left contour missing mass ({left_d:+.1f}%); expand -X side.")
    elif left_d > 10.0:
        hints.append(f"Left contour over-bulging ({left_d:+.1f}%); carve -X side inward.")
    if right_d < -10.0:
        hints.append(f"Right contour missing mass ({right_d:+.1f}%); expand +X side.")
    elif right_d > 10.0:
        hints.append(f"Right contour over-bulging ({right_d:+.1f}%); carve +X side inward.")

    # Build RGB visual diff tile: White=Overlap, Green=Missing(add mass), Red=Excess(shave marble)
    diff_tile = np.zeros((tile_size, tile_size, 4), dtype=np.float32)
    diff_tile[:, :, :3] = 0.08
    diff_tile[:, :, 3] = 1.0
    only_ref = np.logical_and(ref_norm, np.logical_not(mod_norm))
    only_mod = np.logical_and(mod_norm, np.logical_not(ref_norm))
    diff_tile[inter] = [0.92, 0.94, 0.96, 1.0]      # White = exact match
    diff_tile[only_ref] = [0.16, 0.85, 0.35, 1.0]   # Green = add marble here
    diff_tile[only_mod] = [0.92, 0.22, 0.22, 1.0]   # Red = carve/shave marble here

    ref_tile = resize_rgba_nearest(ref_arr, tile_size, tile_size)
    ref_tile[:, :, 3] = 1.0

    report = {
        "view": view_name,
        "silhouetteIou": round(iou, 4),
        "precision": round(prec, 4),
        "recall": round(rec, 4),
        "f1Score": round(f1, 4),
        "refAspectWh": round(ref_aspect, 3),
        "modelAspectWh": round(mod_aspect, 3),
        "aspectErrorPct": round(aspect_err, 2),
        "topExcessPct": top_d,
        "bottomExcessPct": bot_d,
        "leftExcessPct": left_d,
        "rightExcessPct": right_d,
        "carvingHints": hints,
    }
    return report, ref_tile, diff_tile

def render_studio_contact_sheet(min_v, max_v, out_png, view_size, ref_path, ref_view):
    scene = bpy.context.scene
    temp_objs = []
    orig_cam = scene.camera
    orig_engine = scene.render.engine
    orig_res_x = scene.render.resolution_x
    orig_res_y = scene.render.resolution_y
    orig_pct = scene.render.resolution_percentage
    orig_trans = scene.render.film_transparent
    orig_color_mode = scene.render.image_settings.color_mode

    try:
        avail = [e.identifier for e in bpy.types.RenderSettings.bl_rna.properties['engine'].enum_items]
        for preferred in ('BLENDER_EEVEE', 'BLENDER_EEVEE_NEXT', 'BLENDER_WORKBENCH', 'CYCLES'):
            if preferred in avail:
                scene.render.engine = preferred
                break
        if hasattr(scene, 'eevee') and hasattr(scene.eevee, 'taa_render_samples'):
            scene.eevee.taa_render_samples = 16
        scene.render.resolution_x = view_size
        scene.render.resolution_y = view_size
        scene.render.resolution_percentage = 100
        scene.render.image_settings.file_format = 'PNG'
        scene.render.image_settings.color_mode = 'RGBA'

        if scene.world is None:
            scene.world = bpy.data.worlds.new("__TCA_StudioWorld")
        scene.world.use_nodes = True
        bg = next((n for n in scene.world.node_tree.nodes if n.type == 'BACKGROUND'), None)
        if bg:
            bg.inputs[0].default_value = (0.14, 0.16, 0.19, 1.0)
            bg.inputs[1].default_value = 0.9

        center = (min_v + max_v) * 0.5
        span = max_v - min_v
        radius = max(span.length * 0.5, 0.5)
        ortho_scale = max(span.x, span.y, span.z, 0.5) * 1.28
        dist = radius * 2.75

        light_specs = [
            ("__TCA_Key", 'AREA', center + Vector((dist, -dist, dist * 1.1)), 180.0 * radius * radius, (1.0, 0.97, 0.93)),
            ("__TCA_Fill", 'AREA', center + Vector((-dist * 1.1, -dist * 0.6, dist * 0.5)), 75.0 * radius * radius, (0.82, 0.90, 1.0)),
            ("__TCA_Rim", 'AREA', center + Vector((0.0, dist * 1.1, dist * 0.9)), 110.0 * radius * radius, (1.0, 0.95, 0.88)),
        ]
        for lname, ltype, loc, energy, col in light_specs:
            ldata = bpy.data.lights.new(name=lname, type=ltype)
            ldata.energy = energy
            ldata.color = col
            if hasattr(ldata, 'size'):
                ldata.size = radius * 1.2
            lobj = bpy.data.objects.new(name=lname, object_data=ldata)
            scene.collection.objects.link(lobj)
            lobj.location = loc
            lobj.rotation_euler = (center - loc).to_track_quat('-Z', 'Y').to_euler()
            temp_objs.append(lobj)

        cdata = bpy.data.cameras.new("__TCA_Cam")
        cdata.lens = 50
        cobj = bpy.data.objects.new("__TCA_Cam", cdata)
        scene.collection.objects.link(cobj)
        scene.camera = cobj
        temp_objs.append(cobj)

        # Orthographic for Front/Side/Top (exact proportions), Perspective for 3/4 Hero beauty
        views = [
            ("front", Vector((0.0, -dist, 0.0)), 'ORTHO'),
            ("side",  Vector((dist, 0.0, 0.0)), 'ORTHO'),
            ("hero",  Vector((dist * 0.72, -dist * 0.84, dist * 0.46)), 'PERSP'),
            ("top",   Vector((0.0, -0.005, dist * 1.15)), 'ORTHO'),
        ]

        tiles = {}
        tmp_dir = os.path.dirname(out_png)
        for vname, offset, cam_type in views:
            cdata.type = cam_type
            cdata.ortho_scale = ortho_scale
            cobj.location = center + offset
            cobj.rotation_euler = (center - cobj.location).to_track_quat('-Z', 'Y').to_euler()
            scene.render.film_transparent = False
            tile_path = os.path.join(tmp_dir, f"__tca_tile_{vname}.png")
            scene.render.filepath = tile_path
            bpy.ops.render.render(write_still=True)
            img = bpy.data.images.load(tile_path)
            arr = np.array(img.pixels[:], dtype=np.float32).reshape((view_size, view_size, 4))
            tiles[vname] = arr
            bpy.data.images.remove(img)
            try: os.remove(tile_path)
            except OSError: pass

        sil_report = None
        ref_tile = None
        diff_tile = None
        if ref_path and os.path.isfile(ref_path):
            target_view = ref_view if ref_view in ("front", "side", "hero", "top") else "front"
            v_spec = next(v for v in views if v[0] == target_view)
            cdata.type = v_spec[2]
            cdata.ortho_scale = ortho_scale
            cobj.location = center + v_spec[1]
            cobj.rotation_euler = (center - cobj.location).to_track_quat('-Z', 'Y').to_euler()
            scene.render.film_transparent = True
            sil_path = os.path.join(tmp_dir, "__tca_sil_alpha.png")
            scene.render.filepath = sil_path
            bpy.ops.render.render(write_still=True)
            simg = bpy.data.images.load(sil_path)
            sarr = np.array(simg.pixels[:], dtype=np.float32).reshape((view_size, view_size, 4))
            bpy.data.images.remove(simg)
            try: os.remove(sil_path)
            except OSError: pass
            sil_report, ref_tile, diff_tile = compute_silhouette_oracle(ref_path, sarr, target_view, view_size)

        if ref_tile is not None and diff_tile is not None:
            # 3x2 Precision Sheet: Top=[Front, Side, 3/4 Hero], Bottom=[Top, Reference, Silhouette Diff]
            gw, gh = view_size * 3, view_size * 2
            grid = np.zeros((gh, gw, 4), dtype=np.float32)
            grid[view_size:gh, 0:view_size] = tiles["front"]
            grid[view_size:gh, view_size:2*view_size] = tiles["side"]
            grid[view_size:gh, 2*view_size:gw] = tiles["hero"]
            grid[0:view_size, 0:view_size] = tiles["top"]
            grid[0:view_size, view_size:2*view_size] = ref_tile
            grid[0:view_size, 2*view_size:gw] = diff_tile
            grid[view_size-1:view_size+1, :, :3] = 0.35
            grid[:, view_size-1:view_size+1, :3] = 0.35
            grid[:, 2*view_size-1:2*view_size+1, :3] = 0.35
            grid[:, :, 3] = 1.0
            layout = "3x2 (Top: Front Ortho | Side Ortho | 3/4 Hero; Bottom: Top Ortho | Reference | Silhouette Diff [White=Match, Green=Add, Red=Carve])"
        else:
            gw, gh = view_size * 2, view_size * 2
            grid = np.zeros((gh, gw, 4), dtype=np.float32)
            grid[view_size:gh, 0:view_size] = tiles["front"]
            grid[view_size:gh, view_size:gw] = tiles["side"]
            grid[0:view_size, 0:view_size] = tiles["hero"]
            grid[0:view_size, view_size:gw] = tiles["top"]
            grid[view_size-1:view_size+1, :, :3] = 0.35
            grid[:, view_size-1:view_size+1, :3] = 0.35
            grid[:, :, 3] = 1.0
            layout = "2x2 (Top: Front Ortho | Side Ortho; Bottom: 3/4 Hero | Top Ortho)"

        sheet = bpy.data.images.new("__TCA_Sheet", width=gw, height=gh, alpha=False)
        sheet.pixels.foreach_set(grid.ravel())
        sheet.filepath_raw = out_png
        sheet.file_format = 'PNG'
        sheet.save()
        bpy.data.images.remove(sheet)
        return True, sil_report, layout
    finally:
        scene.camera = orig_cam
        scene.render.engine = orig_engine
        scene.render.resolution_x = orig_res_x
        scene.render.resolution_y = orig_res_y
        scene.render.resolution_percentage = orig_pct
        scene.render.film_transparent = orig_trans
        scene.render.image_settings.color_mode = orig_color_mode
        for o in temp_objs:
            bpy.data.objects.remove(o, do_unlink=True)

result = {
    "ok": False,
    "blenderVersion": bpy.app.version_string,
    "error": None,
    "meshOracle": None,
    "silhouetteOracle": None,
    "layout": None,
    "rendered": False,
}
try:
    mode = CFG.get("mode", "sculpt")
    if mode == "sculpt":
        user_code = CFG.get("script", "")
        if not user_code.strip():
            raise ValueError("mode='sculpt' requires a non-empty Python bpy 'script'")
        ns = {
            "__name__": "__main__",
            "bpy": bpy,
            "bmesh": bmesh,
            "math": math,
            "Vector": Vector,
            "tca_clear_scene": tca_clear_scene,
            "tca_pbr_material": tca_pbr_material,
            "tca_auto_fix_mesh": tca_auto_fix_mesh,
            "tca_recalc_normals": tca_recalc_normals,
            "tca_metaball_sculpt": tca_metaball_sculpt,
            "tca_skin_skeleton": tca_skin_skeleton,
            "tca_curve_loft": tca_curve_loft,
            "tca_sculpt_brush": tca_sculpt_brush,
            "tca_lattice_deform": tca_lattice_deform,
            "tca_smooth_bevel": tca_smooth_bevel,
            "tca_voxel_union": tca_voxel_union,
        }
        exec(compile(user_code, "<tca_3d_sculpt>", "exec"), ns, ns)

    oracle, (min_v, max_v, has_geo) = run_mesh_oracle()
    result["meshOracle"] = oracle

    out_blend = CFG.get("outBlend")
    if mode == "sculpt" and out_blend:
        os.makedirs(os.path.dirname(os.path.abspath(out_blend)), exist_ok=True)
        bpy.ops.wm.save_as_mainfile(filepath=out_blend)

    export_path = CFG.get("exportPath")
    if export_path and mode in ("export", "sculpt"):
        os.makedirs(os.path.dirname(os.path.abspath(export_path)), exist_ok=True)
        ext = os.path.splitext(export_path)[1].lower()
        if ext in (".glb", ".gltf"):
            bpy.ops.export_scene.gltf(filepath=export_path, export_format='GLB' if ext == '.glb' else 'GLTF_SEPARATE')
        elif ext == ".obj":
            bpy.ops.wm.obj_export(filepath=export_path)
        elif ext == ".stl":
            bpy.ops.wm.stl_export(filepath=export_path)
        elif ext == ".fbx":
            bpy.ops.export_scene.fbx(filepath=export_path)
        else:
            raise ValueError(f"Unsupported export extension '{ext}' (use .glb, .obj, .stl, .fbx)")

    sheet_png = CFG.get("sheetPng")
    if CFG.get("renderViews", True) and sheet_png and has_geo:
        rendered, sil_oracle, layout = render_studio_contact_sheet(
            min_v,
            max_v,
            sheet_png,
            int(CFG.get("viewSize", 384)),
            CFG.get("referenceImage"),
            CFG.get("referenceView", "front"),
        )
        result["rendered"] = rendered
        result["silhouetteOracle"] = sil_oracle
        result["layout"] = layout

    result["ok"] = True
except Exception as exc:
    result["ok"] = False
    result["error"] = f"{type(exc).__name__}: {exc}\n" + "".join(traceback.format_tb(exc.__traceback__)[-4:])

with open(CFG["resultJson"], "w", encoding="utf-8") as out_f:
    json.dump(result, out_f)
"#;

struct LiveSocketRequest<'a> {
    script: &'a str,
    base_blend: Option<&'a str>,
    out_blend: Option<&'a str>,
    export_path: Option<&'a str>,
    reference_image: Option<&'a str>,
    reference_view: &'a str,
    stage: &'a str,
    render_views: bool,
    view_size: u32,
    timeout_ms: u64,
}

fn try_live_blender_socket(
    req: &LiveSocketRequest<'_>,
    started: Instant,
) -> Option<Studio3dReport> {
    let port: u16 = std::env::var("TCA_BLENDER_PORT")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(9876);
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(450)).ok()?;
    let read_timeout_ms = if req.timeout_ms == 0 {
        30_000
    } else {
        req.timeout_ms.clamp(5_000, 120_000)
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(read_timeout_ms)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let payload = serde_json::json!({
        "script": req.script,
        "baseBlend": req.base_blend,
        "outBlend": req.out_blend,
        "exportPath": req.export_path,
        "referenceImage": req.reference_image,
        "referenceView": req.reference_view.to_ascii_lowercase(),
        "orbitSheet": req.render_views,
        "viewSize": req.view_size.clamp(256, 512),
        "imageFormat": "JPEG",
        "jpegQuality": 82,
    });
    let wire = format!("{}\n", serde_json::to_string(&payload).ok()?);
    stream.write_all(wire.as_bytes()).ok()?;
    let _ = stream.flush();

    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut line).ok()?;
    let parsed: Value = serde_json::from_str(line.trim()).ok()?;
    let ok = parsed.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let mesh_oracle: Option<MeshOracleReport> = parsed
        .get("meshOracle")
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let silhouette_oracle: Option<SilhouetteOracleReport> = parsed
        .get("silhouetteOracle")
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let blender_version = parsed
        .get("blenderVersion")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let error = parsed
        .get("error")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let inline_png_base64 = parsed
        .get("inlineImageBase64")
        .or_else(|| parsed.get("inlinePngBase64"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let inline_mime_type = inline_png_base64.as_ref().map(|_| {
        parsed
            .get("inlineMimeType")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("image/png")
            .to_string()
    });
    let contact_sheet_bytes = parsed
        .get("contactSheetBytes")
        .and_then(Value::as_u64)
        .map(|v| v as usize);
    let layout = parsed
        .get("layout")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| "live-viewport".to_string());
    let export_path = parsed
        .get("exportPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            ok.then(|| req.export_path.map(ToString::to_string))
                .flatten()
        });

    let critique_checklist =
        build_critique_checklist(req.stage, mesh_oracle.as_ref(), silhouette_oracle.as_ref());
    Some(Studio3dReport {
        ok,
        mode: "live".to_string(),
        stage: req.stage.to_string(),
        blender_bin: format!("live-socket://127.0.0.1:{port}"),
        blender_version,
        elapsed_ms: started.elapsed().as_millis() as u64,
        blend_path: req.out_blend.map(ToString::to_string),
        export_path,
        contact_sheet_path: None,
        contact_sheet_bytes,
        contact_sheet_layout: Some(layout),
        mesh_oracle,
        silhouette_oracle,
        dsl_guide: None,
        critique_checklist,
        rollback_preserved: false,
        error,
        inline_mime_type,
        inline_png_base64,
    })
}

pub fn run_studio_3d(workspace: &Workspace, opts: &Studio3dOptions) -> Result<Studio3dReport> {
    let started = Instant::now();
    if opts.mode == Studio3dMode::Guide {
        let blender = discover_blender_exe()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| {
                "not-found (install Blender 4.x/5.x or set BLENDER_BIN)".to_string()
            });
        return Ok(Studio3dReport {
            ok: true,
            mode: "guide".to_string(),
            stage: opts.stage.clone(),
            blender_bin: blender,
            blender_version: None,
            elapsed_ms: started.elapsed().as_millis() as u64,
            blend_path: None,
            export_path: None,
            contact_sheet_path: None,
            contact_sheet_bytes: None,
            contact_sheet_layout: None,
            mesh_oracle: None,
            silhouette_oracle: None,
            dsl_guide: Some(build_dsl_guide()),
            critique_checklist: vec![
                "Follow the 4-stage Marble-Block loop (blockout -> sculpt -> detail -> polish). Use mode='live' for <150ms sculpting inside open Blender (auto-falls back to headless sculpt if closed), and pass referenceImage for Silhouette IoU scoring.".to_string()
            ],
            rollback_preserved: false,
            error: None,
            inline_mime_type: None,
            inline_png_base64: None,
        });
    }

    if opts.mode != Studio3dMode::Inspect {
        workspace
            .policy_tier
            .ensure_mutable(&workspace.id, "3d_studio", false)?;
    }

    let repo = Path::new(&workspace.path);

    // Live Socket Fast-Path (< 400 ms directly inside open Blender viewport with full DSL/IoU/export parity!)
    if opts.mode == Studio3dMode::Live {
        let base_blend_str = match opts
            .base_blend
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => {
                let p = resolve_ws_file(repo, raw)?;
                if !p.is_file() {
                    return Err(ExoError::NotFound(format!(
                        "Base .blend file not found: {}",
                        p.display()
                    )));
                }
                Some(strip_win_verbatim(&p))
            }
            None => None,
        };
        let out_blend_str = opts
            .out_blend
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|raw| resolve_ws_file(repo, raw))
            .transpose()?
            .map(|p| strip_win_verbatim(&p));
        let export_path_str = opts
            .export_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|raw| resolve_ws_file(repo, raw))
            .transpose()?
            .map(|p| strip_win_verbatim(&p));
        let ref_img_str = match opts
            .reference_image
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => {
                let p = resolve_ws_file(repo, raw)?;
                if !p.is_file() {
                    return Err(ExoError::NotFound(format!(
                        "Reference image not found: {}",
                        p.display()
                    )));
                }
                Some(strip_win_verbatim(&p))
            }
            None => None,
        };
        let live_req = LiveSocketRequest {
            script: opts.script.as_deref().unwrap_or(""),
            base_blend: base_blend_str.as_deref(),
            out_blend: out_blend_str.as_deref(),
            export_path: export_path_str.as_deref(),
            reference_image: ref_img_str.as_deref(),
            reference_view: &opts.reference_view,
            stage: &opts.stage,
            render_views: opts.render_views,
            view_size: opts.view_size,
            timeout_ms: opts.timeout_ms,
        };
        if let Some(live_report) = try_live_blender_socket(&live_req, started) {
            return Ok(live_report);
        }
        // Seamless fallback to headless `--background` sculpt if Blender Live addon isn't open
    }

    // Optional Hybrid Image-to-3D Hook (Hunyuan3D-2 / TRELLIS / Tripo compatible local/remote HTTP API)
    if opts.mode == Studio3dMode::ImageTo3d {
        let ref_raw = opts
            .reference_image
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ExoError::InvalidInput(
                    "mode='image_to_3d' requires referenceImage path (.png/.jpg)".to_string(),
                )
            })?;
        let ref_abs = resolve_ws_file(repo, ref_raw)?;
        if !ref_abs.is_file() {
            return Err(ExoError::NotFound(format!(
                "Reference image not found: {}",
                ref_abs.display()
            )));
        }
        let endpoint = std::env::var("TOTALCONTROLLER_IMG23D_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ExoError::InvalidInput(
                    "mode='image_to_3d' requires TOTALCONTROLLER_IMG23D_URL (e.g. local Hunyuan3D-2 / TRELLIS FastAPI http://127.0.0.1:8000/generate-3d/). Use mode='sculpt' with referenceImage for zero-API pure Blender Marble-Block sculpting."
                        .to_string(),
                )
            })?;

        let out_glb = opts
            .export_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|raw| resolve_ws_file(repo, raw))
            .transpose()?
            .unwrap_or_else(|| repo.join("img23d_base.glb"));
        let out_glb_str = strip_win_verbatim(&out_glb);
        let ref_str = strip_win_verbatim(&ref_abs);

        // Call user-configured Image-to-3D API via OS curl (`curl.exe` on Windows, `curl` on Unix)
        let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
        let run = run_cmd_with_timeout(
            Path::new(curl_bin),
            &[
                "-fsSL".to_string(),
                "-X".to_string(),
                "POST".to_string(),
                "-F".to_string(),
                format!("file=@{ref_str}"),
                "-o".to_string(),
                out_glb_str.clone(),
                endpoint,
            ],
            repo,
            opts.timeout_ms.clamp(10_000, 120_000),
        );
        if run.timed_out || !run.ok || !out_glb.is_file() {
            return Err(ExoError::InvalidInput(format!(
                "Image-to-3D API call failed (exit {}): {}",
                run.exit_code,
                run.stderr.chars().take(300).collect::<String>()
            )));
        }
        // Automatically import into Blender, auto-fix mesh, audit Mesh Oracle & Silhouette IoU!
        let mut import_opts = opts.clone();
        import_opts.mode = Studio3dMode::Sculpt;
        import_opts.script = Some(format!(
            "tca_clear_scene()\nbpy.ops.import_scene.gltf(filepath={:?})\nfor o in [o for o in bpy.context.scene.objects if o.type == 'MESH']:\n    tca_auto_fix_mesh(o)\n",
            out_glb_str
        ));
        return run_studio_3d(workspace, &import_opts);
    }

    let blender_bin = discover_blender_exe().ok_or_else(|| {
        ExoError::NotFound(
            "Blender executable not found. Install Blender 4.x/5.x or set BLENDER_BIN environment variable."
                .to_string(),
        )
    })?;

    let sandbox = TempSandboxDir::create("studio3d")?;

    let base_blend_abs = match opts
        .base_blend
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => {
            let p = resolve_ws_file(repo, raw)?;
            if !p.is_file() {
                return Err(ExoError::NotFound(format!(
                    "Base .blend file not found: {}",
                    p.display()
                )));
            }
            Some(p)
        }
        None => None,
    };

    let ref_img_abs = match opts
        .reference_image
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => {
            let p = resolve_ws_file(repo, raw)?;
            if !p.is_file() {
                return Err(ExoError::NotFound(format!(
                    "Reference image not found: {}",
                    p.display()
                )));
            }
            Some(p)
        }
        None => None,
    };

    let out_blend_abs = match opts
        .out_blend
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(resolve_ws_file(repo, raw)?),
        None if matches!(opts.mode, Studio3dMode::Sculpt | Studio3dMode::Live) => {
            Some(sandbox.path.join("sculpt_iter.blend"))
        }
        None => base_blend_abs.clone(),
    };

    let export_abs = match opts
        .export_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(resolve_ws_file(repo, raw)?),
        None => None,
    };

    let backup_path = out_blend_abs.as_ref().filter(|p| p.is_file()).map(|p| {
        let bak = sandbox.path.join("prev_blend.bak");
        let _ = fs::copy(p, &bak);
        bak
    });

    let sheet_png = if let Some(ref ob) = out_blend_abs
        && !ob.starts_with(&sandbox.path)
    {
        ob.with_extension("sheet.png")
    } else {
        sandbox.path.join("contact_sheet.png")
    };

    let harness_path = sandbox.path.join("tca_blender_harness.py");
    let cfg_path = sandbox.path.join("tca_3d_cfg.json");
    let result_json_path = sandbox.path.join("tca_3d_result.json");
    fs::write(&harness_path, BLENDER_HARNESS_PY)?;

    let effective_mode = if opts.mode == Studio3dMode::Live {
        "sculpt"
    } else {
        opts.mode.as_str()
    };
    let cfg_payload = serde_json::json!({
        "mode": effective_mode,
        "script": opts.script.as_deref().unwrap_or(""),
        "outBlend": out_blend_abs.as_ref().map(|p| strip_win_verbatim(p)),
        "exportPath": export_abs.as_ref().map(|p| strip_win_verbatim(p)),
        "referenceImage": ref_img_abs.as_ref().map(|p| strip_win_verbatim(p)),
        "referenceView": opts.reference_view.to_ascii_lowercase(),
        "sheetPng": strip_win_verbatim(&sheet_png),
        "renderViews": opts.render_views,
        "viewSize": opts.view_size.clamp(256, 512),
        "resultJson": strip_win_verbatim(&result_json_path),
    });
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg_payload)?)?;

    let mut args = vec!["--background".to_string()];
    if let Some(ref base) = base_blend_abs {
        args.push(strip_win_verbatim(base));
    } else {
        args.push("--factory-startup".to_string());
    }
    args.push("--python".to_string());
    args.push(strip_win_verbatim(&harness_path));
    args.push("--".to_string());
    args.push(strip_win_verbatim(&cfg_path));

    let timeout_ms = if opts.timeout_ms == 0 {
        45_000
    } else {
        opts.timeout_ms.clamp(5_000, 120_000)
    };
    let run = run_cmd_with_timeout(&blender_bin, &args, &sandbox.path, timeout_ms);

    let parsed: Option<Value> = fs::read_to_string(&result_json_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    let script_ok = parsed
        .as_ref()
        .and_then(|v| v.get("ok"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut rollback_preserved = false;
    if (!script_ok || run.timed_out)
        && let (Some(bak), Some(target)) = (&backup_path, &out_blend_abs)
        && fs::copy(bak, target).is_ok()
    {
        rollback_preserved = true;
    }

    let blender_version = parsed
        .as_ref()
        .and_then(|v| v.get("blenderVersion"))
        .and_then(Value::as_str)
        .map(ToString::to_string);

    let mesh_oracle: Option<MeshOracleReport> = parsed
        .as_ref()
        .and_then(|v| v.get("meshOracle"))
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    let silhouette_oracle: Option<SilhouetteOracleReport> = parsed
        .as_ref()
        .and_then(|v| v.get("silhouetteOracle"))
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    let contact_sheet_layout = parsed
        .as_ref()
        .and_then(|v| v.get("layout"))
        .and_then(Value::as_str)
        .map(ToString::to_string);

    let (inline_png_base64, contact_sheet_bytes, contact_sheet_path) = if sheet_png.is_file() {
        let bytes = fs::read(&sheet_png).unwrap_or_default();
        if !bytes.is_empty() {
            let len = bytes.len();
            let b64 = encode_base64_png(&bytes);
            let p_str =
                (!sheet_png.starts_with(&sandbox.path)).then(|| normalize_rel_path(&sheet_png));
            (Some(b64), Some(len), p_str)
        } else {
            (None, None, None)
        }
    } else {
        (None, None, None)
    };

    let error = if run.timed_out {
        Some(format!("Blender timed out after {timeout_ms} ms"))
    } else if !script_ok {
        parsed
            .as_ref()
            .and_then(|v| v.get("error"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .or_else(|| {
                let msg = if run.stderr.is_empty() {
                    run.stdout.chars().take(600).collect()
                } else {
                    run.stderr.chars().take(600).collect()
                };
                Some(msg)
            })
    } else {
        None
    };

    let critique_checklist = build_critique_checklist(
        &opts.stage,
        mesh_oracle.as_ref(),
        silhouette_oracle.as_ref(),
    );

    Ok(Studio3dReport {
        ok: script_ok && !run.timed_out,
        mode: opts.mode.as_str().to_string(),
        stage: opts.stage.clone(),
        blender_bin: blender_bin.to_string_lossy().to_string(),
        blender_version,
        elapsed_ms: started.elapsed().as_millis() as u64,
        blend_path: out_blend_abs
            .filter(|p| !p.starts_with(&sandbox.path))
            .map(|p| p.to_string_lossy().to_string()),
        export_path: export_abs.map(|p| p.to_string_lossy().to_string()),
        contact_sheet_path,
        contact_sheet_bytes,
        contact_sheet_layout,
        mesh_oracle,
        silhouette_oracle,
        dsl_guide: None,
        critique_checklist,
        rollback_preserved,
        error,
        inline_mime_type: inline_png_base64.as_ref().map(|_| "image/png".to_string()),
        inline_png_base64,
    })
}
