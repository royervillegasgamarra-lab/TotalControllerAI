"""Runs one job, looks at the result and measures it. The same code serves the open Blender and
the headless one; the engine carries this file and sends it with each job.

`run_job` is a generator: every `yield` says what comes next, in the words the user sees. The live
bridge returns to Blender's interface between two of them, which is also where it can stop.
"""
import base64
import math
import os
import re
import shutil
import tempfile
import traceback

import bmesh
import bpy
import numpy as np
from mathutils import Matrix, Vector
from mathutils.bvhtree import BVHTree
from mathutils.kdtree import KDTree

HEAVY_FACES = 60_000
EXPORTS = (".glb", ".gltf", ".obj", ".stl", ".fbx")
# Direction from which each view looks, and its up axis.
VIEWS = {
    "front": ((0.0, -1.0, 0.0), "ORTHO"),
    "back": ((0.0, 1.0, 0.0), "ORTHO"),
    "side": ((1.0, 0.0, 0.0), "ORTHO"),
    "left": ((-1.0, 0.0, 0.0), "ORTHO"),
    "top": ((0.0, -0.001, 1.0), "ORTHO"),
    "hero": ((0.62, -0.68, 0.38), "PERSP"),
}
# Results of the previous job by file, to say what each change did.
_LAST = {}


def _meshes():
    return [
        o
        for o in bpy.context.scene.objects
        if o.type == "MESH" and not o.name.startswith("__TCA_") and not o.hide_render
    ]


def _world_coords(obj, mesh):
    co = np.empty(len(mesh.vertices) * 3, dtype=np.float32)
    mesh.vertices.foreach_get("co", co)
    m = np.array(obj.matrix_world, dtype=np.float32)
    return co.reshape((-1, 3)) @ m[:3, :3].T + m[:3, 3]


# ---------------------------------------------------------------- mesh


def _islands(count, edges):
    """Connected parts, joining labels until nothing changes."""
    if count == 0:
        return 0
    label = np.arange(count)
    while len(edges):
        low = np.minimum(label[edges[:, 0]], label[edges[:, 1]])
        new = label.copy()
        np.minimum.at(new, edges[:, 0], low)
        np.minimum.at(new, edges[:, 1], low)
        new = new[new]
        if np.array_equal(new, label):
            break
        label = new
    return len(np.unique(label))


def _symmetry(coords, size):
    """Share of vertices with a counterpart on the other side of X=0."""
    step = max(1, len(coords) // 4000)
    tree = KDTree(len(coords))
    for i, co in enumerate(coords):
        tree.insert(co, i)
    tree.balance()
    sample = coords[::step]
    near = size * 0.01
    hits = sum(1 for x, y, z in sample if tree.find((-x, y, z))[2] <= near)
    return round(100.0 * hits / max(1, len(sample)), 1)


def _self_intersections(bm):
    tree = BVHTree.FromBMesh(bm, epsilon=0.0)
    bm.faces.ensure_lookup_table()
    found = 0
    for a, b in tree.overlap(tree):
        if a < b and not set(bm.faces[a].verts) & set(bm.faces[b].verts):
            found += 1
    return found


def mesh_report(stage="blockout"):
    depsgraph = bpy.context.evaluated_depsgraph_get()
    totals = dict.fromkeys(("vertices", "faces", "triangles", "islands", "nonManifoldEdges", "zeroAreaFaces"), 0)
    objects, defects, boxes = [], [], []
    inverted = 0
    skipped = False
    low, high = np.full(3, np.inf), np.full(3, -np.inf)
    for obj in _meshes():
        ev = obj.evaluated_get(depsgraph)
        me = ev.to_mesh()
        coords = _world_coords(obj, me)
        faces = len(me.polygons)
        edges = np.empty(len(me.edges) * 2, dtype=np.int32)
        me.edges.foreach_get("vertices", edges)
        edges = edges.reshape((-1, 2))
        sides = np.empty(faces, dtype=np.int32)
        me.polygons.foreach_get("loop_total", sides)
        areas = np.empty(faces, dtype=np.float32)
        me.polygons.foreach_get("area", areas)
        bm = bmesh.new()
        bm.from_mesh(me)
        open_edges = sum(1 for e in bm.edges if not e.is_manifold)
        inside_out = faces >= 4 and open_edges == 0 and bm.calc_volume(signed=True) < -1e-6
        info = {
            "name": obj.name,
            "vertices": len(coords),
            "faces": faces,
            "triangles": int(np.maximum(sides - 2, 1).sum()) if faces else 0,
            "islands": _islands(len(coords), edges),
            "nonManifoldEdges": open_edges,
            "zeroAreaFaces": int((areas < 1e-8).sum()),
            "materials": len(obj.data.materials),
        }
        if faces:
            size = float(np.ptp(coords, axis=0).max())
            info["quadPct"] = round(100.0 * float((sides == 4).mean()), 1)
            valence = np.bincount(edges.ravel(), minlength=len(coords))
            info["poles"] = int((valence >= 6).sum())
            if faces <= HEAVY_FACES:
                info["symmetryXPct"] = _symmetry(coords, size)
                info["selfIntersections"] = _self_intersections(bm)
                if info["selfIntersections"]:
                    defects.append(f"{info['selfIntersections']} faces cross each other in '{obj.name}'")
            else:
                skipped = True
            solid = areas[areas > 1e-10]
            if len(solid):
                # How uneven the density is: 1 means that all the faces are alike.
                info["densitySpread"] = round(float(np.percentile(solid, 95) / max(1e-10, np.percentile(solid, 5))) ** 0.5, 1)
            lo, hi = coords.min(axis=0), coords.max(axis=0)
            low, high = np.minimum(low, lo), np.maximum(high, hi)
            boxes.append((obj.name, lo, hi))
        bm.free()
        ev.to_mesh_clear()
        for key in totals:
            totals[key] += info[key]
        if inside_out:
            inverted += 1
            defects.append(f"'{obj.name}' is inside out (tca_auto_fix_mesh)")
        if open_edges:
            defects.append(f"{open_edges} open or shared edges in '{obj.name}'")
        if info["zeroAreaFaces"]:
            defects.append(f"{info['zeroAreaFaces']} faces without area in '{obj.name}'")
        # What is right does not need to be told object by object.
        objects.append({k: v for k, v in info.items() if v != 0})

    # Groups of objects that do not even come near each other.
    group = list(range(len(boxes)))
    for i, (_, a_lo, a_hi) in enumerate(boxes):
        for j in range(i):
            _, b_lo, b_hi = boxes[j]
            if np.all(a_lo - 0.02 <= b_hi) and np.all(b_lo - 0.02 <= a_hi):
                old, new = group[i], group[j]
                group = [new if g == old else g for g in group]
    floating = max(0, len(set(group)) - 1)
    if floating:
        defects.append(f"{floating} groups of objects float apart from the rest")
    if totals["faces"] == 0:
        defects.append("the scene has no faces")
        score = 0.0
    else:
        score = 100.0 - 25.0 * inverted - 15.0 * floating
        score -= min(25.0, totals["nonManifoldEdges"] * 0.5) + min(15.0, totals["zeroAreaFaces"] * 0.5)
    size = [round(float(v), 4) for v in (high - low)] if boxes else [0.0, 0.0, 0.0]
    report = {
        "meshObjects": len(objects),
        "totalVertices": totals["vertices"],
        "totalFaces": totals["faces"],
        "totalTriangles": totals["triangles"],
        "totalIslands": totals["islands"],
        "disconnectedFloatingObjects": floating,
        "nonManifoldEdges": totals["nonManifoldEdges"],
        "zeroAreaFaces": totals["zeroAreaFaces"],
        "invertedNormalObjects": inverted,
        "boundingBoxSize": size,
        # Clean topology, not likeness: that is what the references measure.
        "meshHealthScore": round(max(0.0, min(100.0, score)), 2),
        "defects": defects[:12],
        "objects": sorted(objects, key=lambda o: -o.get("faces", 0))[:12],
    }
    if len(objects) > 12:
        report["objectsOmitted"] = len(objects) - 12
    if skipped:
        report["note"] = f"symmetry and crossings are not measured above {HEAVY_FACES} faces"
    return report, (low, high) if boxes else None


# ---------------------------------------------------------------- pictures


def _pixels(path):
    img = bpy.data.images.load(path, check_existing=False)
    try:
        w, h = img.size
        arr = np.empty(w * h * 4, dtype=np.float32)
        img.pixels.foreach_get(arr)
        return arr.reshape((h, w, 4))
    finally:
        bpy.data.images.remove(img)


def _resize(arr, h, w):
    ys = np.clip(np.linspace(0, arr.shape[0] - 1, h).round().astype(np.int32), 0, arr.shape[0] - 1)
    xs = np.clip(np.linspace(0, arr.shape[1] - 1, w).round().astype(np.int32), 0, arr.shape[1] - 1)
    return arr[ys][:, xs]


def _fit(arr, size):
    """Whole picture inside a square, without stretching it."""
    h, w = arr.shape[:2]
    k = size / max(h, w)
    small = _resize(arr, max(1, round(h * k)), max(1, round(w * k)))
    out = np.zeros((size, size, 4), dtype=np.float32)
    out[:, :, 3] = 1.0
    y, x = (size - small.shape[0]) // 2, (size - small.shape[1]) // 2
    out[y : y + small.shape[0], x : x + small.shape[1]] = small
    out[:, :, 3] = 1.0
    return out


def _subject(rgba):
    alpha = rgba[:, :, 3]
    if float(alpha.min()) < 0.85 and float(alpha.max()) > 0.25:
        return alpha > 0.2
    rgb = rgba[:, :, :3]
    border = np.concatenate([rgb[0], rgb[-1], rgb[:, 0], rgb[:, -1]], axis=0)
    away = np.linalg.norm(rgb - np.median(border, axis=0), axis=2)
    return away > max(0.08, float(np.percentile(away, 30)) + 0.07)


def _box(mask):
    ys, xs = np.where(mask)
    if len(ys) == 0:
        return None
    return int(ys.min()), int(ys.max()) + 1, int(xs.min()), int(xs.max()) + 1


def _normalised(mask, size):
    """The subject alone, filling the square: compares the shape and forgets size and place."""
    canvas = np.zeros((size, size), dtype=bool)
    box = _box(mask)
    if box is None:
        return canvas, 1.0
    y0, y1, x0, x1 = box
    crop = mask[y0:y1, x0:x1]
    h, w = crop.shape
    k = size * 0.84 / max(h, w)
    small = _resize(crop, max(1, round(h * k)), max(1, round(w * k)))
    y, x = (size - small.shape[0]) // 2, (size - small.shape[1]) // 2
    canvas[y : y + small.shape[0], x : x + small.shape[1]] = small
    return canvas, w / h


def _contour(mask, limit=700):
    inner = mask.copy()
    inner[1:-1, 1:-1] &= mask[:-2, 1:-1] & mask[2:, 1:-1] & mask[1:-1, :-2] & mask[1:-1, 2:]
    inner[0], inner[-1], inner[:, 0], inner[:, -1] = False, False, False, False
    pts = np.argwhere(mask & ~inner).astype(np.float32)
    return pts[:: max(1, len(pts) // limit)]


def _chamfer(a, b):
    """Mean distance between both contours, in % of the height of the reference."""
    pa, pb = _contour(a), _contour(b)
    if len(pa) == 0 or len(pb) == 0:
        return None
    dist = np.linalg.norm(pa[:, None] - pb[None], axis=2)
    box = _box(a)
    return round(50.0 * float(dist.min(axis=1).mean() + dist.min(axis=0).mean()) / (box[1] - box[0]), 2)


def _iou(a, b):
    return round(float((a & b).sum()) / max(1.0, float((a | b).sum())), 4)


class _Camera:
    """Looks at the scene without leaving a trace in it."""

    def __init__(self, center, radius, tile, shading, folder):
        self.center, self.radius, self.tile, self.folder = center, radius, tile, folder
        self.scene = bpy.context.scene
        render, shade = self.scene.render, self.scene.display.shading
        image = render.image_settings
        self.saved = [
            (owner, name, getattr(owner, name))
            for owner, names in (
                (render, ("engine", "resolution_x", "resolution_y", "resolution_percentage", "filepath", "film_transparent")),
                (image, ("file_format", "color_mode")),
                (shade, ("light", "color_type", "show_cavity", "studio_light")),
                (self.scene, ("camera", "world")),
            )
            for name in names
        ]
        self.temp = []
        render.resolution_x = render.resolution_y = tile
        render.resolution_percentage = 100
        image.file_format, image.color_mode = "PNG", "RGBA"
        data = bpy.data.cameras.new("__TCA_Cam")
        data.lens = 50
        self.cam = self._link("__TCA_Cam", data)
        self.scene.camera = self.cam
        if shading == "material":
            self._studio()
        else:
            render.engine = "BLENDER_WORKBENCH"
            shade.light, shade.color_type, shade.show_cavity = "STUDIO", "MATERIAL", True

    def _link(self, name, data):
        obj = bpy.data.objects.new(name, data)
        self.scene.collection.objects.link(obj)
        self.temp.append(obj)
        return obj

    def _studio(self):
        engines = [e.identifier for e in bpy.types.RenderSettings.bl_rna.properties["engine"].enum_items]
        self.scene.render.engine = next(e for e in ("BLENDER_EEVEE", "BLENDER_EEVEE_NEXT", "CYCLES") if e in engines or e == "CYCLES")
        if hasattr(self.scene, "eevee") and hasattr(self.scene.eevee, "taa_render_samples"):
            self.saved.append((self.scene.eevee, "taa_render_samples", self.scene.eevee.taa_render_samples))
            self.scene.eevee.taa_render_samples = 16
        self.world = bpy.data.worlds.new("__TCA_World")
        self.world.use_nodes = True
        back = next((n for n in self.world.node_tree.nodes if n.type == "BACKGROUND"), None)
        if back:
            back.inputs[0].default_value = (0.14, 0.16, 0.19, 1.0)
            back.inputs[1].default_value = 0.9
        self.scene.world = self.world
        d, r2 = self.radius * 2.75, self.radius**2
        for where, energy, color in (
            ((d, -d, d * 1.1), 180, (1.0, 0.97, 0.93)),
            ((-d * 1.1, -d * 0.6, d * 0.5), 75, (0.82, 0.90, 1.0)),
            ((0.0, d * 1.1, d * 0.9), 110, (1.0, 0.95, 0.88)),
        ):
            light = bpy.data.lights.new("__TCA_Light", "AREA")
            light.energy, light.color, light.size = energy * r2, color, self.radius * 1.2
            obj = self._link("__TCA_Light", light)
            obj.location = self.center + Vector(where)
            obj.rotation_euler = (self.center - obj.location).to_track_quat("-Z", "Y").to_euler()

    def look(self, view, center=None, radius=None, transparent=False):
        """Picture from a view, bottom row first."""
        way, kind = VIEWS[view]
        center, radius = center or self.center, radius or self.radius
        self.cam.data.type = kind
        self.cam.data.ortho_scale = radius * 2.3
        # From the same place, a closer look is a longer lens.
        self.cam.data.lens = 50 * max(1.0, self.radius / radius)
        self.cam.data.clip_end = max(1000.0, self.radius * 20)
        self.cam.location = center + Vector(way).normalized() * max(radius, self.radius) * 3.1
        self.cam.rotation_euler = (center - self.cam.location).to_track_quat("-Z", "Y").to_euler()
        return self._shoot(transparent)

    def _shoot(self, transparent=False):
        render = self.scene.render
        render.film_transparent = transparent
        render.filepath = os.path.join(self.folder, "tile.png")
        bpy.ops.render.render(write_still=True)
        return _pixels(render.filepath)

    def look_as(self, how, view, **where):
        """The same view as `normals` or `wire`."""
        render, shade = self.scene.render, self.scene.display.shading
        engine, light = render.engine, shade.light
        render.engine = "BLENDER_WORKBENCH"
        mods = []
        try:
            if how == "normals":
                shade.light = "MATCAP"
                shade.studio_light = "check_normal+y.exr"
            else:
                for obj in _meshes():
                    if len(obj.data.polygons) <= HEAVY_FACES:
                        mod = obj.modifiers.new("__TCA_Wire", "WIREFRAME")
                        mod.thickness = (where.get("radius") or self.radius) * 0.008
                        mods.append((obj, mod))
            return self.look(view, **where)
        finally:
            for obj, mod in mods:
                obj.modifiers.remove(mod)
            shade.light = light
            render.engine = engine

    def close(self):
        for obj in self.temp:
            data = obj.data
            bpy.data.objects.remove(obj, do_unlink=True)
            (bpy.data.cameras if isinstance(data, bpy.types.Camera) else bpy.data.lights).remove(data)
        for owner, name, value in reversed(self.saved):
            try:
                setattr(owner, name, value)
            except (TypeError, AttributeError):
                pass
        if hasattr(self, "world"):
            bpy.data.worlds.remove(self.world)


def _find_viewport():
    for window in bpy.context.window_manager.windows:
        for area in window.screen.areas:
            if area.type == "VIEW_3D":
                region = next((r for r in area.regions if r.type == "WINDOW"), None)
                if region:
                    return window, area, region
    return None


def viewport_picture(tile, folder):
    """What the user has in front: their angle and their shading, without moving anything."""
    found = None if bpy.app.background else _find_viewport()
    if found is None:
        return None
    window, area, region = found
    render = bpy.context.scene.render
    keep = (render.resolution_x, render.resolution_y, render.resolution_percentage, render.filepath, render.image_settings.file_format)
    try:
        k = tile * 1.5 / max(region.width, region.height)
        render.resolution_x, render.resolution_y = max(16, round(region.width * k)), max(16, round(region.height * k))
        render.resolution_percentage = 100
        render.image_settings.file_format = "PNG"
        render.filepath = os.path.join(folder, "viewport.png")
        with bpy.context.temp_override(window=window, area=area, region=region):
            bpy.ops.render.opengl(write_still=True, view_context=True)
        return _pixels(render.filepath)
    except RuntimeError:
        return None
    finally:
        render.resolution_x, render.resolution_y, render.resolution_percentage, render.filepath, render.image_settings.file_format = keep


def frame_viewport(center, radius):
    found = _find_viewport()
    if found:
        view = found[1].spaces.active.region_3d
        view.view_location = center
        view.view_distance = max(1.0, radius * 2.8)
        found[1].tag_redraw()


# ---------------------------------------------------------------- references


def _hints(ref, mod, ref_aspect, mod_aspect):
    mid = ref.shape[0] // 2
    parts = {
        "top": (slice(mid, None), slice(None)),
        "bottom": (slice(0, mid), slice(None)),
        "left": (slice(None), slice(0, mid)),
        "right": (slice(None), slice(mid, None)),
    }
    out, hints = {}, []
    for name, at in parts.items():
        union = max(1.0, float((ref[at] | mod[at]).sum()))
        pct = round((float(mod[at].sum()) - float(ref[at].sum())) / union * 100.0, 1)
        out[f"{name}ExcessPct"] = pct
        if abs(pct) > 10.0:
            hints.append(f"{name}: {'too much' if pct > 0 else 'missing'} volume ({pct:+.1f}%)")
    error = abs(mod_aspect - ref_aspect) / max(1e-4, ref_aspect) * 100.0
    if error > 12.0:
        hints.append(f"too {'wide' if mod_aspect > ref_aspect else 'narrow'}: width/height {mod_aspect:.2f}, reference {ref_aspect:.2f}")
    out["aspectErrorPct"] = round(error, 2)
    return out, hints


def _screen_axes(view):
    way = Vector(VIEWS[view][0]).normalized()
    turn = (-way).to_track_quat("-Z", "Y").to_matrix()
    return turn @ Vector((1, 0, 0)), turn @ Vector((0, 1, 0))


def compare(cam, ref, tile):
    """One reference against the model. With the real `height` of the subject, also its size and
    position, which filling the square hides."""
    picture = _pixels(ref["image"])
    view = ref.get("view", "front")
    ref_mask = _subject(picture)
    model = cam.look(view, transparent=True)[:, :, 3] > 0.25
    a, ref_aspect = _normalised(ref_mask, tile)
    b, mod_aspect = _normalised(model, tile)
    both = float((a & b).sum())
    report = {
        "view": view,
        "silhouetteIou": _iou(a, b),
        "precision": round(both / max(1.0, float(b.sum())), 4),
        "recall": round(both / max(1.0, float(a.sum())), 4),
        "contourErrorPct": _chamfer(a, b),
    }
    deltas, hints = _hints(a, b, ref_aspect, mod_aspect)
    report.update(deltas)

    box, height = _box(ref_mask), float(ref.get("height") or 0.0)
    if box and height > 0 and VIEWS[view][1] == "ORTHO":
        y0, y1, x0, x1 = box
        unit = height / (y1 - y0)
        right, up = _screen_axes(view)
        ground, middle = float(ref.get("ground", 0.0)), float(ref.get("center", 0.0))
        # Place in the world of each pixel of the camera, and pixel of the photograph there.
        span = cam.radius * 2.3
        step = (np.arange(tile) + 0.5) / tile * span - span / 2
        cols = ((step + cam.center.dot(right) - middle) / unit + (x0 + x1) / 2).astype(np.int32)
        rows = ((step + cam.center.dot(up) - ground) / unit + y0).astype(np.int32)
        ok_r, ok_c = (rows >= 0) & (rows < ref_mask.shape[0]), (cols >= 0) & (cols < ref_mask.shape[1])
        real = np.zeros((tile, tile), dtype=bool)
        real[np.ix_(ok_r, ok_c)] = ref_mask[np.ix_(rows[ok_r], cols[ok_c])]
        report["realIou"] = _iou(real, model)
        report["realContourErrorPct"] = _chamfer(real, model)
        mine = _box(model)
        if mine:
            size = (mine[1] - mine[0]) / tile * span
            if abs(size - height) > height * 0.03:
                hints.append(f"height {size:.2f}, it should be {height:.2f}")
            theirs = _box(real)
            if theirs:
                shift = ((mine[2] + mine[3]) - (theirs[2] + theirs[3])) / 2 / tile * span
                if abs(shift) > height * 0.03:
                    hints.append(f"{abs(shift):.2f} too far to the {'right' if shift > 0 else 'left'} of the view")
        a, b = real, model
        marks = {}
        for name, (px, py) in (ref.get("landmarks") or {}).items():
            mark = bpy.data.objects.get(f"TCA_LM_{name}")
            if mark is None:
                marks[name] = "missing: place it with tca_landmark"
                continue
            at = mark.matrix_world.translation
            # Photographs count rows from the top.
            want = ((px - (x0 + x1) / 2) * unit + middle, (ref_mask.shape[0] - py - y0) * unit + ground)
            dx, dy = at.dot(right) - want[0], at.dot(up) - want[1]
            marks[name] = {"errorPct": round(100.0 * math.hypot(dx, dy) / height, 1), "move": [round(-dx, 3), round(-dy, 3)]}
        if marks:
            report["landmarks"] = marks
    report["hints"] = hints

    diff = np.full((tile, tile, 4), 0.08, dtype=np.float32)
    diff[a & b] = (0.92, 0.94, 0.96, 1.0)
    diff[a & ~b] = (0.16, 0.85, 0.35, 1.0)
    diff[b & ~a] = (0.92, 0.22, 0.22, 1.0)
    diff[:, :, 3] = 1.0
    return report, _fit(picture, tile), diff


# ---------------------------------------------------------------- sheet


def _sheet(tiles, tile, folder):
    cols = min(len(tiles), 2 if len(tiles) in (2, 4) else 3)
    rows = math.ceil(len(tiles) / cols)
    grid = np.full((rows * tile, cols * tile, 4), 0.05, dtype=np.float32)
    for i, (_, arr) in enumerate(tiles):
        y, x = (rows - 1 - i // cols) * tile, (i % cols) * tile
        grid[y : y + tile, x : x + tile] = arr
        grid[y : y + 1, x : x + tile, :3] = 0.35
        grid[y : y + tile, x : x + 1, :3] = 0.35
    grid[:, :, 3] = 1.0
    path = os.path.join(folder, "sheet.jpg")
    img = bpy.data.images.new("__TCA_Sheet", width=cols * tile, height=rows * tile, alpha=False)
    try:
        img.pixels.foreach_set(grid.ravel())
        img.filepath_raw, img.file_format = path, "JPEG"
        img.save()
    finally:
        bpy.data.images.remove(img)
    names = [name for name, _ in tiles]
    layout = " / ".join(" | ".join(names[r : r + cols]) for r in range(0, len(names), cols))
    with open(path, "rb") as f:
        return f.read(), layout


def _target(zoom):
    """`zoom` is an object, a landmark or [x, y, z, radius]."""
    if isinstance(zoom, str):
        obj = bpy.data.objects.get(zoom) or bpy.data.objects.get(f"TCA_LM_{zoom}")
        if obj is None:
            raise ValueError(f"zoom: there is no object '{zoom}'")
        if obj.type != "MESH":
            return obj.matrix_world.translation.copy(), None
        corners = [obj.matrix_world @ Vector(c) for c in obj.bound_box]
        center = sum(corners, Vector()) / 8
        return center, max((c - center).length for c in corners)
    return Vector(zoom[:3]), float(zoom[3]) if len(zoom) > 3 else None


def _export(path):
    os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
    ext = os.path.splitext(path)[1].lower()
    if ext in (".glb", ".gltf"):
        bpy.ops.export_scene.gltf(filepath=path, export_format="GLB" if ext == ".glb" else "GLTF_SEPARATE")
    elif ext == ".obj":
        bpy.ops.wm.obj_export(filepath=path)
    elif ext == ".stl":
        bpy.ops.wm.stl_export(filepath=path)
    elif ext == ".fbx":
        bpy.ops.export_scene.fbx(filepath=path)
    else:
        raise ValueError(f"Unsupported export extension '{ext}' (use {', '.join(EXPORTS)})")


def _steps(script):
    """A script can be divided with lines like `# %% Shaping the torso`. Blender goes on answering
    between steps, and there the work can be stopped."""
    parts = re.split(r"(?m)^#\s*%%[ \t]*(.*)$", script)
    # Same line numbers as in the whole script, so that errors point to the right place.
    line = parts[0].count("\n")
    if parts[0].strip():
        yield "", parts[0]
    for label, code in zip(parts[1::2], parts[2::2]):
        yield label.strip(), "\n" * line + code
        line += code.count("\n")


def _numbers(mesh, references):
    out = {"faces": mesh["totalFaces"], "health": mesh["meshHealthScore"]}
    for ref in references:
        for key in ("silhouetteIou", "contourErrorPct", "realIou"):
            if ref.get(key) is not None:
                out[f"{ref['view']}.{key}"] = ref[key]
    return out


def run_job(cfg, result, helpers):
    """Fills `result` as it goes. Raises when the script fails."""
    script = cfg.get("script") or ""
    if script.strip():
        ns = {"__name__": "__main__", "bpy": bpy, "bmesh": bmesh, "math": math, "np": np, "Vector": Vector, "Matrix": Matrix}
        ns.update({k: v for k, v in helpers.items() if k.startswith("tca_")})
        steps = [(label, compile(code, "<script>", "exec")) for label, code in _steps(script)]
        for i, (label, code) in enumerate(steps):
            yield label or "Esculpiendo", (i, len(steps))
            result["executed"] = True
            result["step"] = label or None
            exec(code, ns, ns)
        result["step"] = None
        bpy.context.view_layer.update()

    yield "Midiendo la malla", None
    mesh, box = mesh_report()
    result["meshOracle"] = mesh

    if cfg.get("outBlend"):
        yield "Guardando", None
        os.makedirs(os.path.dirname(os.path.abspath(cfg["outBlend"])), exist_ok=True)
        # A copy: the user's session keeps pointing at the user's own file.
        bpy.ops.wm.save_as_mainfile(filepath=cfg["outBlend"], copy=True)
    if cfg.get("exportPath"):
        yield "Exportando", None
        _export(cfg["exportPath"])
        result["exportPath"] = cfg["exportPath"]

    reports = []
    if box is not None and cfg.get("renderViews", True):
        folder = tempfile.mkdtemp(prefix="tca_view_")
        cam = None
        try:
            tile = max(192, min(640, int(cfg.get("viewSize") or 384)))
            low, high = Vector(box[0]), Vector(box[1])
            references = cfg.get("references") or []
            for ref in references:
                if ref.get("view", "front") not in VIEWS:
                    raise ValueError(f"references: unknown view '{ref.get('view')}' (use {', '.join(VIEWS)})")
                if ref.get("height"):
                    # The place of the real subject must be in the picture too.
                    ground = float(ref.get("ground", 0.0))
                    low.z, high.z = min(low.z, ground), max(high.z, ground + float(ref["height"]))
            center, radius = (low + high) / 2, max(0.05, (high - low).length / 2)
            if cfg.get("firstLook"):
                frame_viewport(center, radius)
            shading = cfg.get("shading") or "solid"
            wanted = cfg.get("views") or ["front", "side", "hero", "top"]
            tiles = []
            real = viewport_picture(tile, folder) if cfg.get("viewport") else None
            if real is not None:
                tiles.append(("viewport of the user", _fit(real, tile)))
            cam = _Camera(center, radius, tile, shading, folder)

            def look(view, **where):
                if shading in ("normals", "wire"):
                    return cam.look_as(shading, view, **where)
                return cam.look(view, **where)

            for i, view in enumerate(wanted):
                yield "Mirando el modelo", (i, len(wanted))
                if view in VIEWS:
                    tiles.append((view, look(view)))
                elif view in ("normals", "wire"):
                    tiles.append((f"hero {view}", cam.look_as(view, "hero")))
                else:
                    raise ValueError(f"views: unknown '{view}' (use {', '.join(VIEWS)}, normals, wire)")
            if cfg.get("zoom"):
                yield "Mirando de cerca", None
                at, near = _target(cfg["zoom"])
                view = cfg.get("zoomView") or "hero"
                tiles.append((f"zoom {view}", look(view, center=at, radius=near or radius * 0.25)))
            for i, ref in enumerate(references):
                yield "Comparando con la referencia", (i, len(references))
                report, photo, diff = compare(cam, ref, tile)
                reports.append(report)
                tiles.append((f"reference {report['view']}", photo))
                tiles.append(("difference: white matches, green is missing, red is too much", diff))
            cam.close()
            cam = None
            data, result["layout"] = _sheet(tiles, tile, folder)
            result["sheetBytes"] = len(data)
            result["sheet"] = base64.b64encode(data).decode("ascii")
        finally:
            if cam is not None:
                cam.close()
            shutil.rmtree(folder, ignore_errors=True)
    if reports:
        result["silhouetteOracle"] = reports[0]
        result["references"] = reports[1:]

    # What this change did, so that it can be kept or undone knowing it.
    key = cfg.get("compareKey") or "live"
    now = _numbers(mesh, reports)
    before = _LAST.get(key) or cfg.get("previous") or {}
    change = {k: round(v - before[k], 4) for k, v in now.items() if k in before and abs(v - before[k]) > 1e-9}
    if change:
        result["change"] = change
    result["numbers"] = _LAST[key] = now
    result["ok"] = True


def describe_error(exc):
    where = [f for f in traceback.extract_tb(exc.__traceback__) if f.filename == "<script>"]
    line = f" (line {where[-1].lineno} of the script)" if where else ""
    if isinstance(exc, SyntaxError) and exc.filename == "<script>":
        line = f" (line {exc.lineno} of the script)"
    tail = "" if where or line else "\n" + "".join(traceback.format_tb(exc.__traceback__)[-3:])
    return f"{type(exc).__name__}: {exc}{line}{tail}"


def headless(cfg_path, helpers):
    import json

    with open(cfg_path, encoding="utf-8") as f:
        cfg = json.load(f)
    result = {"ok": False, "blenderVersion": bpy.app.version_string}
    try:
        for label, count in run_job(cfg, result, helpers):
            # The engine reads it to show what is being done.
            print("@tca " + json.dumps([label, count]), flush=True)
    except Exception as exc:
        result["error"] = describe_error(exc)
    with open(cfg["resultJson"], "w", encoding="utf-8") as f:
        json.dump(result, f)
