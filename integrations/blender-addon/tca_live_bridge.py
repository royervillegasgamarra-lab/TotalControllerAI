bl_info = {
    "name": "TotalControllerAI Live 3D Socket Bridge",
    "author": "TotalControllerAI",
    "version": (3, 2, 0),
    "blender": (4, 0, 0),
    "location": "View3D > Sidebar > TotalControllerAI",
    "description": "Local 127.0.0.1:9876 zero-friction socket bridge for live Marble-Block sculpting (full DSL parity incl. tca_lattice_deform), Silhouette IoU 3x2/2x2 fast JPEG sheets, baseBlend, export, and Mesh Oracle inside open Blender.",
    "category": "3D View",
}

import base64
import bpy
import bmesh
import json
import math
import os
import queue
import socket
import tempfile
import threading
import traceback
import numpy as np
from mathutils import Vector

TCA_PORT = int(os.environ.get("TCA_BLENDER_PORT", "9876"))
_SERVER_SOCK = None
_SERVER_THREAD = None
_REQ_QUEUE = queue.Queue()
_RUNNING = False


def tca_clear_scene():
    for obj in list(bpy.data.objects):
        bpy.data.objects.remove(obj, do_unlink=True)


def tca_pbr_material(name, base_color=(0.82, 0.80, 0.76, 1.0), roughness=0.35, metallic=0.0, coat=0.0, bump_strength=0.0, bump_scale=25.0):
    mat = bpy.data.materials.get(name) or bpy.data.materials.new(name=name)
    mat.use_nodes = True
    nt = mat.node_tree
    bsdf = next((n for n in nt.nodes if n.type == "BSDF_PRINCIPLED"), None) or nt.nodes.new("ShaderNodeBsdfPrincipled")
    if "Base Color" in bsdf.inputs:
        bsdf.inputs["Base Color"].default_value = base_color
    if "Roughness" in bsdf.inputs:
        bsdf.inputs["Roughness"].default_value = roughness
    if "Metallic" in bsdf.inputs:
        bsdf.inputs["Metallic"].default_value = metallic
    for k in ("Coat Weight", "Clearcoat"):
        if k in bsdf.inputs:
            bsdf.inputs[k].default_value = coat
            break
    if bump_strength and bump_strength > 0.0 and "Normal" in bsdf.inputs:
        noise = nt.nodes.new("ShaderNodeTexNoise")
        noise.inputs["Scale"].default_value = float(bump_scale)
        if "Detail" in noise.inputs:
            noise.inputs["Detail"].default_value = 6.0
        bump = nt.nodes.new("ShaderNodeBump")
        bump.inputs["Strength"].default_value = float(bump_strength)
        nt.links.new(noise.outputs["Fac"], bump.inputs["Height"])
        nt.links.new(bump.outputs["Normal"], bsdf.inputs["Normal"])
    return mat


def tca_auto_fix_mesh(obj, merge_dist=0.0005):
    if obj is None or obj.type != "MESH":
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
        if "scale" in spec:
            sc = spec["scale"]
            el.size_x, el.size_y, el.size_z = float(sc[0]), float(sc[1]), float(sc[2])
    bpy.context.view_layer.update()
    bpy.ops.object.select_all(action="DESELECT")
    obj.select_set(True)
    bpy.context.view_layer.objects.active = obj
    bpy.ops.object.convert(target="MESH")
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
    skin = obj.modifiers.new(name="TCA_Skin", type="SKIN")
    skin.use_smooth_shade = True
    if obj.data.skin_vertices:
        for idx, sv in enumerate(obj.data.skin_vertices[0].data):
            r = radii[idx] if idx < len(radii) else (0.1, 0.1)
            sv.radius = (float(r), float(r)) if isinstance(r, (int, float)) else (float(r[0]), float(r[1]))
    if subdiv > 0:
        sd = obj.modifiers.new(name="TCA_Subsurf", type="SUBSURF")
        sd.levels = int(subdiv)
        sd.render_levels = int(subdiv)
    if smooth_iters > 0:
        sm = obj.modifiers.new(name="TCA_Smooth", type="SMOOTH")
        sm.factor = 0.45
        sm.iterations = int(smooth_iters)
    bpy.ops.object.select_all(action="DESELECT")
    obj.select_set(True)
    bpy.context.view_layer.objects.active = obj
    bpy.ops.object.convert(target="MESH")
    out_obj = bpy.context.view_layer.objects.active
    out_obj.name = name
    return tca_auto_fix_mesh(out_obj)


def tca_curve_loft(points_with_radius, name="TaperedForm", resolution=16, bevel_res=8, cyclic=False):
    curve_data = bpy.data.curves.new(name=f"{name}_Curve", type="CURVE")
    curve_data.dimensions = "3D"
    curve_data.resolution_u = int(resolution)
    curve_data.bevel_depth = 1.0
    curve_data.bevel_resolution = int(bevel_res)
    curve_data.use_fill_caps = True
    spline = curve_data.splines.new("NURBS")
    pts = list(points_with_radius)
    spline.points.add(max(0, len(pts) - 1))
    for i, pt in enumerate(pts):
        spline.points[i].co = (float(pt[0]), float(pt[1]), float(pt[2]), 1.0)
        spline.points[i].radius = max(0.001, float(pt[3]) if len(pt) > 3 else 0.1)
    spline.use_endpoint_u = not cyclic
    spline.use_cyclic_u = bool(cyclic)
    obj = bpy.data.objects.new(name, curve_data)
    bpy.context.scene.collection.objects.link(obj)
    bpy.ops.object.select_all(action="DESELECT")
    obj.select_set(True)
    bpy.context.view_layer.objects.active = obj
    bpy.ops.object.convert(target="MESH")
    out_obj = bpy.context.view_layer.objects.active
    out_obj.name = name
    return tca_auto_fix_mesh(out_obj)


def tca_sculpt_brush(obj, center, radius, delta, falloff="smooth", symmetry_x=False):
    if obj is None or obj.type != "MESH":
        return obj
    rad = max(1e-4, float(radius))
    centers = [Vector(center)]
    is_scalar = isinstance(delta, (int, float))
    deltas = [float(delta) if is_scalar else Vector(delta)]
    if symmetry_x and abs(centers[0].x) > 1e-4:
        centers.append(Vector((-centers[0].x, centers[0].y, centers[0].z)))
        deltas.append(float(delta) if is_scalar else Vector((-Vector(delta).x, Vector(delta).y, Vector(delta).z)))
    bm = bmesh.new()
    bm.from_mesh(obj.data)
    bm.verts.ensure_lookup_table()
    bm.normal_update()
    mat_w = obj.matrix_world
    mat_inv = mat_w.inverted()
    for v in bm.verts:
        wco = mat_w @ v.co
        shift = Vector((0.0, 0.0, 0.0))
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
                u = 1.0 - t
                w = u * u * (3.0 - 2.0 * u)
            if is_scalar:
                shift += (mat_w.to_3x3() @ v.normal).normalized() * (d * w)
            else:
                shift += d * w
        if shift.length > 0.0:
            v.co = mat_inv @ (wco + shift)
    bmesh.ops.recalc_face_normals(bm, faces=bm.faces)
    bm.to_mesh(obj.data)
    bm.free()
    obj.data.update()
    return obj


def tca_lattice_deform(obj, control_fn, dims=(4, 4, 4)):
    if obj is None or obj.type != "MESH":
        return obj
    bpy.context.view_layer.update()
    bbox = [obj.matrix_world @ Vector(corner) for corner in obj.bound_box]
    bmin = Vector((min(p.x for p in bbox), min(p.y for p in bbox), min(p.z for p in bbox)))
    bmax = Vector((max(p.x for p in bbox), max(p.y for p in bbox), max(p.z for p in bbox)))
    bsize = Vector((
        max(bmax.x - bmin.x, 1e-3),
        max(bmax.y - bmin.y, 1e-3),
        max(bmax.z - bmin.z, 1e-3),
    ))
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

    mod = obj.modifiers.new(name="TCA_Lattice", type="LATTICE")
    mod.object = lat_obj
    bpy.ops.object.select_all(action="DESELECT")
    obj.select_set(True)
    bpy.context.view_layer.objects.active = obj
    bpy.ops.object.modifier_apply(modifier=mod.name)
    bpy.data.objects.remove(lat_obj, do_unlink=True)
    bpy.data.lattices.remove(lat_data, do_unlink=True)
    return tca_auto_fix_mesh(obj, merge_dist=0.0)


def tca_voxel_union(objects, name="SculptedCore", voxel_size=0.025, smooth_iters=4):
    meshes = [o for o in objects if o is not None and o.type == "MESH"]
    if not meshes:
        return None
    bpy.ops.object.select_all(action="DESELECT")
    for o in meshes:
        o.select_set(True)
    bpy.context.view_layer.objects.active = meshes[0]
    if len(meshes) > 1:
        bpy.ops.object.join()
    merged = bpy.context.view_layer.objects.active
    merged.name = name
    rm = merged.modifiers.new(name="TCA_Remesh", type="REMESH")
    rm.mode = "VOXEL"
    rm.voxel_size = max(0.004, float(voxel_size))
    rm.use_smooth_shade = True
    sm = merged.modifiers.new(name="TCA_Smooth", type="SMOOTH")
    sm.factor = 0.5
    sm.iterations = int(smooth_iters)
    bpy.ops.object.modifier_apply(modifier=rm.name)
    bpy.ops.object.modifier_apply(modifier=sm.name)
    return tca_auto_fix_mesh(merged, merge_dist=0.0)


def tca_smooth_bevel(obj, subdiv=2, bevel_width=0.015, segments=3):
    if obj is None or obj.type != "MESH":
        return obj
    if bevel_width > 0:
        bv = obj.modifiers.new(name="TCA_Bevel", type="BEVEL")
        bv.width = bevel_width
        bv.segments = segments
    if subdiv > 0:
        sd = obj.modifiers.new(name="TCA_Subsurf", type="SUBSURF")
        sd.levels = subdiv
        sd.render_levels = subdiv
    return tca_auto_fix_mesh(obj, merge_dist=0.0)


def _count_bmesh_islands(bm):
    if len(bm.verts) == 0:
        return 0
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


def _scene_mesh_bounds():
    depsgraph = bpy.context.evaluated_depsgraph_get()
    mesh_objs = [o for o in bpy.context.scene.objects if o.type == "MESH" and not o.name.startswith("__TCA_")]
    min_v = Vector((1e9, 1e9, 1e9))
    max_v = Vector((-1e9, -1e9, -1e9))
    has_verts = False
    for obj in mesh_objs:
        ev = obj.evaluated_get(depsgraph)
        me = ev.to_mesh()
        mw = obj.matrix_world
        for v in me.vertices:
            wv = mw @ v.co
            has_verts = True
            for k in range(3):
                if wv[k] < min_v[k]:
                    min_v[k] = wv[k]
                if wv[k] > max_v[k]:
                    max_v[k] = wv[k]
        ev.to_mesh_clear()
    if not has_verts:
        return Vector((0.0, 0.0, 0.0)), 1.5
    center = (min_v + max_v) * 0.5
    radius = max(0.25, (max_v - min_v).length * 0.5)
    return center, radius


def _point_camera_at(cam_obj, target):
    direction = target - cam_obj.location
    cam_obj.rotation_euler = direction.to_track_quat("-Z", "Y").to_euler()


def _frame_live_viewport(center, radius):
    """Smoothly frames the active 3D viewport on the model so the user watches live sculpting."""
    try:
        for area in bpy.context.screen.areas:
            if area.type == "VIEW_3D":
                for space in area.spaces:
                    if space.type == "VIEW_3D" and space.region_3d:
                        space.region_3d.view_location = center
                        space.region_3d.view_distance = max(1.0, radius * 2.8)
                        area.tag_redraw()
                        return
    except Exception:
        pass


def _resize_rgba_nearest(arr, target_h, target_w):
    h, w = arr.shape[0], arr.shape[1]
    ys = np.clip((np.linspace(0, h - 1, target_h)).astype(np.int32), 0, h - 1)
    xs = np.clip((np.linspace(0, w - 1, target_w)).astype(np.int32), 0, w - 1)
    return arr[ys][:, xs]


def _extract_fg_mask(rgba):
    alpha = rgba[:, :, 3]
    if float(np.min(alpha)) < 0.85 and float(np.max(alpha)) > 0.25:
        return alpha > 0.2
    rgb = rgba[:, :, :3]
    border = np.concatenate([rgb[0, :], rgb[-1, :], rgb[:, 0], rgb[:, -1]], axis=0)
    bg = np.median(border, axis=0)
    dist = np.linalg.norm(rgb - bg, axis=2)
    thresh = max(0.08, float(np.percentile(dist, 30)) + 0.07)
    return dist > thresh


def _normalize_mask_canvas(mask, size):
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


def _compute_silhouette_oracle(ref_path, model_rgba, view_name, tile_size):
    ref_img = bpy.data.images.load(ref_path, check_existing=False)
    rw, rh = ref_img.size[0], ref_img.size[1]
    ref_arr = np.array(ref_img.pixels[:], dtype=np.float32).reshape((rh, rw, 4))
    bpy.data.images.remove(ref_img)

    ref_mask_raw = _extract_fg_mask(ref_arr)
    mod_mask_raw = model_rgba[:, :, 3] > 0.25

    ref_norm, ref_aspect = _normalize_mask_canvas(ref_mask_raw, tile_size)
    mod_norm, mod_aspect = _normalize_mask_canvas(mod_mask_raw, tile_size)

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

    diff_tile = np.zeros((tile_size, tile_size, 4), dtype=np.float32)
    diff_tile[:, :, :3] = 0.08
    diff_tile[:, :, 3] = 1.0
    only_ref = np.logical_and(ref_norm, np.logical_not(mod_norm))
    only_mod = np.logical_and(mod_norm, np.logical_not(ref_norm))
    diff_tile[inter] = [0.92, 0.94, 0.96, 1.0]
    diff_tile[only_ref] = [0.16, 0.85, 0.35, 1.0]
    diff_tile[only_mod] = [0.92, 0.22, 0.22, 1.0]

    ref_tile = _resize_rgba_nearest(ref_arr, tile_size, tile_size)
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


def _export_scene(export_path):
    os.makedirs(os.path.dirname(os.path.abspath(export_path)), exist_ok=True)
    ext = os.path.splitext(export_path)[1].lower()
    if ext in (".glb", ".gltf"):
        bpy.ops.export_scene.gltf(
            filepath=export_path,
            export_format="GLB" if ext == ".glb" else "GLTF_SEPARATE",
        )
    elif ext == ".obj":
        bpy.ops.wm.obj_export(filepath=export_path)
    elif ext == ".stl":
        bpy.ops.wm.stl_export(filepath=export_path)
    elif ext == ".fbx":
        bpy.ops.export_scene.fbx(filepath=export_path)
    else:
        raise ValueError(f"Unsupported export extension '{ext}' (use .glb, .gltf, .obj, .stl, .fbx)")


def tca_live_orbit_sheet(out_path=None, size=384, ref_path=None, ref_view="front", image_format="JPEG", jpeg_quality=82):
    """Renders a fast 2x2 (or 3x2 with referenceImage Silhouette IoU) studio orbit sheet
    directly inside the running Blender process via BLENDER_WORKBENCH and encodes as compact
    JPEG (default) or PNG without mutating the user's scene permanently."""
    scene = bpy.context.scene
    render = scene.render
    tile = max(256, min(512, int(size)))
    fmt_upper = str(image_format or "JPEG").strip().upper()
    use_jpeg = fmt_upper in ("JPEG", "JPG")
    center, radius = _scene_mesh_bounds()
    _frame_live_viewport(center, radius)

    saved = {
        "engine": render.engine,
        "camera": scene.camera,
        "rx": render.resolution_x,
        "ry": render.resolution_y,
        "pct": render.resolution_percentage,
        "fmt": render.image_settings.file_format,
        "cm": render.image_settings.color_mode,
        "quality": render.image_settings.quality,
        "filepath": render.filepath,
        "film_transparent": render.film_transparent,
    }

    cam_data = bpy.data.cameras.new("__TCA_LIVE_CAM_DATA")
    cam_obj = bpy.data.objects.new("__TCA_LIVE_CAM", cam_data)
    scene.collection.objects.link(cam_obj)

    tmp_dir = tempfile.mkdtemp(prefix="tca_live_orbit_")
    views = [
        ("front", Vector((0.0, -radius * 3.1, 0.0)), "ORTHO"),
        ("side", Vector((radius * 3.1, 0.0, 0.0)), "ORTHO"),
        ("hero", Vector((radius * 2.2, -radius * 2.4, radius * 1.35)), "PERSP"),
        ("top", Vector((0.0, -0.001, radius * 3.2)), "ORTHO"),
    ]
    tiles = {}

    try:
        render.engine = "BLENDER_WORKBENCH"
        if hasattr(scene, "display") and hasattr(scene.display, "shading"):
            scene.display.shading.light = "STUDIO"
            scene.display.shading.color_type = "MATERIAL"
            scene.display.shading.show_cavity = True
        render.resolution_x = tile
        render.resolution_y = tile
        render.resolution_percentage = 100
        render.image_settings.file_format = "PNG"
        render.image_settings.color_mode = "RGBA"
        render.film_transparent = False
        scene.camera = cam_obj

        for name, offset, cam_type in views:
            cam_data.type = cam_type
            cam_data.ortho_scale = radius * 2.45
            cam_data.lens = 48.0
            cam_obj.location = center + offset
            _point_camera_at(cam_obj, center)
            fpath = os.path.join(tmp_dir, f"{name}.png")
            render.filepath = fpath
            bpy.ops.render.render(write_still=True)

            img = bpy.data.images.load(fpath, check_existing=False)
            arr = np.array(img.pixels[:], dtype=np.float32).reshape((tile, tile, 4))
            bpy.data.images.remove(img)
            tiles[name] = arr

        sil_report = None
        ref_tile = None
        diff_tile = None
        if ref_path and os.path.isfile(ref_path):
            target_view = (ref_view or "front").lower()
            v_map = {v[0]: v for v in views}
            v_spec = v_map.get(target_view, views[0])
            cam_data.type = v_spec[2]
            cam_data.ortho_scale = radius * 2.45
            cam_data.lens = 48.0
            cam_obj.location = center + v_spec[1]
            _point_camera_at(cam_obj, center)
            render.film_transparent = True
            sil_path = os.path.join(tmp_dir, "__sil_alpha.png")
            render.filepath = sil_path
            bpy.ops.render.render(write_still=True)
            simg = bpy.data.images.load(sil_path, check_existing=False)
            sarr = np.array(simg.pixels[:], dtype=np.float32).reshape((tile, tile, 4))
            bpy.data.images.remove(simg)
            sil_report, ref_tile, diff_tile = _compute_silhouette_oracle(ref_path, sarr, target_view, tile)

        if ref_tile is not None and diff_tile is not None:
            gw, gh = tile * 3, tile * 2
            grid = np.zeros((gh, gw, 4), dtype=np.float32)
            grid[tile:gh, 0:tile, :] = tiles["front"]
            grid[tile:gh, tile:tile * 2, :] = tiles["side"]
            grid[tile:gh, tile * 2:gw, :] = tiles["hero"]
            grid[0:tile, 0:tile, :] = tiles["top"]
            grid[0:tile, tile:tile * 2, :] = ref_tile
            grid[0:tile, tile * 2:gw, :] = diff_tile
            grid[tile - 1:tile + 1, :, :3] = 0.12
            grid[:, tile - 1:tile + 1, :3] = 0.12
            grid[:, tile * 2 - 1:tile * 2 + 1, :3] = 0.12
            grid[:, :, 3] = 1.0
            layout = "3x2-live-orbit [Top: Front | Side | 3/4 Hero; Bottom: Top | Reference | Silhouette Diff]"
        else:
            gw, gh = tile * 2, tile * 2
            grid = np.zeros((gh, gw, 4), dtype=np.float32)
            grid[tile:gh, 0:tile, :] = tiles["front"]
            grid[tile:gh, tile:gw, :] = tiles["side"]
            grid[0:tile, 0:tile, :] = tiles["hero"]
            grid[0:tile, tile:gw, :] = tiles["top"]
            grid[tile - 1:tile + 1, :, :3] = 0.12
            grid[:, tile - 1:tile + 1, :3] = 0.12
            grid[:, :, 3] = 1.0
            layout = "2x2-live-orbit [Front | Side / Hero | Top]"

        ext = "jpg" if use_jpeg else "png"
        sheet_path = out_path or os.path.join(tmp_dir, f"live_orbit_sheet.{ext}")
        out_img = bpy.data.images.new("__TCA_LIVE_SHEET", width=gw, height=gh, alpha=False)
        out_img.pixels.foreach_set(grid.ravel())
        out_img.filepath_raw = sheet_path
        out_img.file_format = "JPEG" if use_jpeg else "PNG"
        render.image_settings.quality = max(40, min(95, int(jpeg_quality)))
        out_img.save()
        bpy.data.images.remove(out_img)

        with open(sheet_path, "rb") as f:
            raw_bytes = f.read()
        return {
            "base64": base64.b64encode(raw_bytes).decode("ascii"),
            "bytes": len(raw_bytes),
            "mimeType": "image/jpeg" if use_jpeg else "image/png",
            "layout": layout,
            "silhouetteOracle": sil_report,
        }
    finally:
        render.engine = saved["engine"]
        scene.camera = saved["camera"]
        render.resolution_x = saved["rx"]
        render.resolution_y = saved["ry"]
        render.resolution_percentage = saved["pct"]
        render.image_settings.file_format = saved["fmt"]
        render.image_settings.color_mode = saved["cm"]
        render.image_settings.quality = saved["quality"]
        render.filepath = saved["filepath"]
        render.film_transparent = saved["film_transparent"]
        try:
            bpy.data.objects.remove(cam_obj, do_unlink=True)
            bpy.data.cameras.remove(cam_data, do_unlink=True)
        except Exception:
            pass
        for fname in os.listdir(tmp_dir):
            try:
                os.remove(os.path.join(tmp_dir, fname))
            except OSError:
                pass
        try:
            os.rmdir(tmp_dir)
        except OSError:
            pass


def _mesh_oracle_summary():
    depsgraph = bpy.context.evaluated_depsgraph_get()
    mesh_objs = [o for o in bpy.context.scene.objects if o.type == "MESH" and not o.name.startswith("__TCA_")]
    total_verts, total_faces, total_tris, total_islands, total_non_man, total_zero, inverted = 0, 0, 0, 0, 0, 0, 0
    min_v = Vector((1e9, 1e9, 1e9))
    max_v = Vector((-1e9, -1e9, -1e9))
    objs = []
    bboxes = []
    defects = []
    for obj in mesh_objs:
        ev = obj.evaluated_get(depsgraph)
        me = ev.to_mesh()
        bm = bmesh.new()
        bm.from_mesh(me)
        bm.verts.index_update()
        vn, fn = len(bm.verts), len(bm.faces)
        tn = sum(max(1, len(f.verts) - 2) for f in bm.faces)
        isl = _count_bmesh_islands(bm)
        nm = sum(1 for e in bm.edges if not e.is_manifold)
        za = sum(1 for f in bm.faces if f.calc_area() < 1e-8)
        inv = (bm.calc_volume(signed=True) < -1e-6) if (fn >= 4 and nm == 0) else False
        mw = obj.matrix_world
        o_min = Vector((1e9, 1e9, 1e9))
        o_max = Vector((-1e9, -1e9, -1e9))
        for v in bm.verts:
            wv = mw @ v.co
            for k in range(3):
                if wv[k] < min_v[k]: min_v[k] = wv[k]
                if wv[k] > max_v[k]: max_v[k] = wv[k]
                if wv[k] < o_min[k]: o_min[k] = wv[k]
                if wv[k] > o_max[k]: o_max[k] = wv[k]
        bm.free()
        ev.to_mesh_clear()
        total_verts += vn; total_faces += fn; total_tris += tn
        total_islands += isl; total_non_man += nm; total_zero += za
        if inv:
            inverted += 1
            defects.append(f"Inverted normals on '{obj.name}' (run tca_auto_fix_mesh)")
        if nm > 0:
            defects.append(f"{nm} non-manifold edges on '{obj.name}'")
        if vn > 0:
            bboxes.append((obj.name, o_min, o_max))
        objs.append({
            "name": obj.name, "vertices": vn, "faces": fn, "triangles": tn,
            "islands": isl, "nonManifoldEdges": nm, "zeroAreaFaces": za,
            "invertedNormalsHint": inv, "materials": len(obj.data.materials),
        })

    # Detect disconnected floating objects whose bounding boxes never touch any sibling
    floating = 0
    if len(bboxes) > 1:
        eps = 0.02
        for i, (name_a, min_a, max_a) in enumerate(bboxes):
            touches = False
            for j, (_, min_b, max_b) in enumerate(bboxes):
                if i == j:
                    continue
                if (max_a.x + eps >= min_b.x and max_b.x + eps >= min_a.x and
                    max_a.y + eps >= min_b.y and max_b.y + eps >= min_a.y and
                    max_a.z + eps >= min_b.z and max_b.z + eps >= min_a.z):
                    touches = True
                    break
            if not touches:
                floating += 1
                defects.append(f"Floating disconnected object '{name_a}' (fuse with tca_voxel_union)")

    size = [round(max_v[k] - min_v[k], 4) for k in range(3)] if total_verts > 0 else [0.0, 0.0, 0.0]
    md = max(size) or 1.0
    score = (
        max(0.0, min(100.0, 100.0 - 25.0 * inverted - 10.0 * floating - min(25.0, total_non_man * 0.5) - min(15.0, total_zero * 0.5)))
        if total_faces > 0 else 0.0
    )
    return {
        "meshObjects": len(mesh_objs), "totalVertices": total_verts, "totalFaces": total_faces,
        "totalTriangles": total_tris, "totalIslands": total_islands, "disconnectedFloatingObjects": floating,
        "nonManifoldEdges": total_non_man, "zeroAreaFaces": total_zero, "invertedNormalObjects": inverted,
        "boundingBoxSize": size, "aspectRatioWhd": [round(s / md, 3) for s in size],
        "meshHealthScore": round(score, 2), "defects": defects, "objects": objs,
    }


def _execute_live_request(payload):
    res = {
        "ok": False, "blenderVersion": bpy.app.version_string, "live": True,
        "error": None, "meshOracle": None, "silhouetteOracle": None,
        "exportPath": None, "inlineImageBase64": None, "inlinePngBase64": None,
        "inlineMimeType": None, "contactSheetBytes": None, "layout": "live-viewport",
    }
    try:
        base_blend = payload.get("baseBlend")
        if base_blend and os.path.isfile(base_blend):
            bpy.ops.wm.open_mainfile(filepath=base_blend)

        script = payload.get("script", "")
        if script.strip():
            ns = {
                "__name__": "__main__", "bpy": bpy, "bmesh": bmesh, "math": math, "Vector": Vector,
                "tca_clear_scene": tca_clear_scene, "tca_pbr_material": tca_pbr_material,
                "tca_auto_fix_mesh": tca_auto_fix_mesh, "tca_recalc_normals": tca_recalc_normals,
                "tca_metaball_sculpt": tca_metaball_sculpt,
                "tca_skin_skeleton": tca_skin_skeleton, "tca_curve_loft": tca_curve_loft,
                "tca_sculpt_brush": tca_sculpt_brush, "tca_lattice_deform": tca_lattice_deform,
                "tca_voxel_union": tca_voxel_union,
                "tca_smooth_bevel": tca_smooth_bevel, "tca_live_orbit_sheet": tca_live_orbit_sheet,
            }
            exec(compile(script, "<tca_live_sculpt>", "exec"), ns, ns)

        out_blend = payload.get("outBlend")
        if out_blend:
            os.makedirs(os.path.dirname(os.path.abspath(out_blend)), exist_ok=True)
            bpy.ops.wm.save_as_mainfile(filepath=out_blend)

        export_path = payload.get("exportPath")
        if export_path:
            _export_scene(export_path)
            res["exportPath"] = export_path

        res["meshOracle"] = _mesh_oracle_summary()
        if payload.get("orbitSheet", False):
            sheet = tca_live_orbit_sheet(
                size=int(payload.get("viewSize", 384)),
                ref_path=payload.get("referenceImage"),
                ref_view=payload.get("referenceView", "front"),
                image_format=payload.get("imageFormat", "JPEG"),
                jpeg_quality=int(payload.get("jpegQuality", 82)),
            )
            res["inlineImageBase64"] = sheet["base64"]
            res["inlinePngBase64"] = sheet["base64"]
            res["inlineMimeType"] = sheet["mimeType"]
            res["contactSheetBytes"] = sheet["bytes"]
            res["layout"] = sheet["layout"]
            res["silhouetteOracle"] = sheet["silhouetteOracle"]
        res["ok"] = True
    except Exception as exc:
        res["error"] = f"{type(exc).__name__}: {exc}\n" + "".join(traceback.format_tb(exc.__traceback__)[-4:])
    return res


def _process_queue():
    while not _REQ_QUEUE.empty():
        payload, reply_q = _REQ_QUEUE.get_nowait()
        reply_q.put(_execute_live_request(payload))
    return 0.04 if _RUNNING else None


def _server_loop():
    global _SERVER_SOCK
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", TCA_PORT))
    srv.listen(4)
    srv.settimeout(0.5)
    _SERVER_SOCK = srv
    while _RUNNING:
        try:
            conn, _ = srv.accept()
        except socket.timeout:
            continue
        except OSError:
            break
        try:
            data = b""
            conn.settimeout(3.0)
            while True:
                chunk = conn.recv(65536)
                if not chunk:
                    break
                data += chunk
                if b"\n" in chunk:
                    break
            payload = json.loads(data.decode("utf-8").strip())
            reply_q = queue.Queue()
            _REQ_QUEUE.put((payload, reply_q))
            resp = reply_q.get(timeout=30.0)
            conn.sendall((json.dumps(resp) + "\n").encode("utf-8"))
        except Exception as exc:
            try:
                conn.sendall((json.dumps({"ok": False, "error": str(exc)}) + "\n").encode("utf-8"))
            except OSError:
                pass
        finally:
            conn.close()
    try:
        srv.close()
    except OSError:
        pass


def register():
    global _RUNNING, _SERVER_THREAD
    if _RUNNING:
        return
    _RUNNING = True
    _SERVER_THREAD = threading.Thread(target=_server_loop, daemon=True, name="tca-blender-live")
    _SERVER_THREAD.start()
    bpy.app.timers.register(_process_queue, first_interval=0.04, persistent=True)


def unregister():
    global _RUNNING
    _RUNNING = False
    if _SERVER_SOCK:
        try:
            _SERVER_SOCK.close()
        except OSError:
            pass


if __name__ == "__main__":
    register()
