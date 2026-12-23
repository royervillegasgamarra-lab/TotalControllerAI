"""Sculpting helpers available to every script, live and headless.

The engine carries this file and sends it with each job, so both run exactly the same code and
updating the engine is enough.
"""
import math

import bmesh
import bpy
from mathutils import Vector
from mathutils.kdtree import KDTree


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


def tca_lattice_deform(obj, control_fn, dims=(4, 4, 4), live=False):
    """With live=True the cage and its modifier stay, to go on adjusting them."""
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
    if live:
        lat_obj.name = f"{obj.name}_Cage"
        return obj
    bpy.ops.object.select_all(action="DESELECT")
    obj.select_set(True)
    bpy.context.view_layer.objects.active = obj
    bpy.ops.object.modifier_apply(modifier=mod.name)
    bpy.data.objects.remove(lat_obj, do_unlink=True)
    bpy.data.lattices.remove(lat_data, do_unlink=True)
    return tca_auto_fix_mesh(obj, merge_dist=0.0)


def tca_voxel_union(objects, name="SculptedCore", voxel_size=0.025, smooth_iters=4, keep_sources=False):
    """With keep_sources=True the original parts are kept, hidden, to go back to them."""
    meshes = [o for o in objects if o is not None and o.type == "MESH"]
    if not meshes:
        return None
    if keep_sources:
        bpy.context.view_layer.update()
        store = _collection(f"{name}_Parts", hidden=True)
        for o in meshes:
            copy = o.copy()
            copy.data = o.data.copy()
            store.objects.link(copy)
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


def _collection(name, hidden=False):
    found = bpy.data.collections.get(name)
    if found is None:
        found = bpy.data.collections.new(name)
        bpy.context.scene.collection.children.link(found)
    found.hide_render = hidden
    found.hide_viewport = hidden
    return found


def tca_mirror(obj, axis="X", live=True):
    """Symmetry by modifier: only one half has to be modelled."""
    mod = obj.modifiers.new(name="TCA_Mirror", type="MIRROR")
    for i, name in enumerate("XYZ"):
        mod.use_axis[i] = name in axis.upper()
    mod.use_clip = True
    if not live:
        _apply(obj, mod)
    return obj


def tca_boolean(obj, other, operation="DIFFERENCE", live=True):
    """Cuts, joins or intersects. While it is live the other object can still be moved."""
    mod = obj.modifiers.new(name="TCA_Boolean", type="BOOLEAN")
    mod.operation = operation.upper()
    mod.object = other
    if live:
        other.display_type = "WIRE"
        other.hide_render = True
    else:
        _apply(obj, mod)
        bpy.data.objects.remove(other, do_unlink=True)
    return obj


def tca_multires(obj, levels=2):
    """Subdivision that keeps the base form editable under the detail."""
    mod = obj.modifiers.get("TCA_Multires") or obj.modifiers.new(name="TCA_Multires", type="MULTIRES")
    _activate(obj)
    for _ in range(int(levels)):
        bpy.ops.object.multires_subdivide(modifier=mod.name, mode="CATMULL_CLARK")
    return obj


def tca_shape_key(obj, name, move, value=1.0):
    """Stores a variation without touching the base form. move(co) gets a copy of each local
    position and returns the new one, or None to leave it."""
    if obj.data.shape_keys is None:
        obj.shape_key_add(name="Basis", from_mix=False)
    key = obj.data.shape_keys.key_blocks.get(name) or obj.shape_key_add(name=name, from_mix=False)
    basis = obj.data.shape_keys.key_blocks[0]
    for i, point in enumerate(basis.data):
        moved = move(point.co.copy())
        key.data[i].co = point.co if moved is None else moved
    key.value = float(value)
    return key


def tca_version(label):
    """Keeps a hidden copy of the visible meshes, to compare with or to go back to."""
    store = _collection(f"TCA_Version_{label}", hidden=True)
    for old in list(store.objects):
        bpy.data.objects.remove(old, do_unlink=True)
    for obj in [o for o in bpy.context.scene.objects if o.type == "MESH" and o.visible_get()]:
        copy = obj.copy()
        copy.data = obj.data.copy()
        copy["tca_name"] = obj.name
        store.objects.link(copy)
    return store


def tca_restore_version(label):
    """Puts back the meshes kept by tca_version(label)."""
    store = bpy.data.collections.get(f"TCA_Version_{label}")
    if store is None:
        raise ValueError(f"there is no version '{label}'")
    for obj in [o for o in bpy.context.scene.objects if o.type == "MESH" and o.visible_get()]:
        bpy.data.objects.remove(obj, do_unlink=True)
    back = []
    for kept in store.objects:
        copy = kept.copy()
        copy.data = kept.data.copy()
        copy.name = kept.get("tca_name", kept.name)
        bpy.context.scene.collection.objects.link(copy)
        back.append(copy)
    return back


def tca_landmark(name, co, parent=None):
    """Marks an anatomical point of the model, to measure it against the same point of the
    references ('landmarks')."""
    label = f"TCA_LM_{name}"
    mark = bpy.data.objects.get(label) or bpy.data.objects.new(label, None)
    if mark.name not in bpy.context.scene.collection.all_objects:
        bpy.context.scene.collection.objects.link(mark)
    mark.empty_display_size = 0.03
    mark.location = Vector(co)
    if parent is not None:
        bpy.context.view_layer.update()
        mark.parent = parent
        mark.matrix_parent_inverse = parent.matrix_world.inverted()
    return mark


def tca_symmetrize(obj, tolerance=0.02):
    """Matches each vertex with its mirror and averages both, without changing the topology."""
    verts = obj.data.vertices
    tree = KDTree(len(verts))
    for i, v in enumerate(verts):
        tree.insert(v.co, i)
    tree.balance()
    new = {}
    for i, v in enumerate(verts):
        other, j, dist = tree.find((-v.co.x, v.co.y, v.co.z))
        if dist <= tolerance:
            new[i] = Vector(((v.co.x - other.x) / 2, (v.co.y + other.y) / 2, (v.co.z + other.z) / 2))
    for i, co in new.items():
        verts[i].co = co
    obj.data.update()
    return obj


def _activate(obj):
    bpy.ops.object.select_all(action="DESELECT")
    obj.select_set(True)
    bpy.context.view_layer.objects.active = obj


def _apply(obj, mod):
    _activate(obj)
    bpy.ops.object.modifier_apply(modifier=mod.name)
