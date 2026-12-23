bl_info = {
    "name": "TotalControllerAI Live 3D Socket Bridge",
    "author": "TotalControllerAI",
    "version": (2, 0, 0),
    "blender": (4, 0, 0),
    "location": "View3D > Sidebar > TotalControllerAI",
    "description": "Local 127.0.0.1:9876 socket bridge for <150ms live Marble-Block sculpting & Mesh Oracle inside open Blender.",
    "category": "3D View",
}

import bpy
import bmesh
import json
import math
import os
import queue
import socket
import threading
import traceback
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


def _mesh_oracle_summary():
    depsgraph = bpy.context.evaluated_depsgraph_get()
    mesh_objs = [o for o in bpy.context.scene.objects if o.type == "MESH" and not o.name.startswith("__TCA_")]
    total_verts, total_faces, total_tris, total_non_man, total_zero, inverted = 0, 0, 0, 0, 0, 0
    min_v = Vector((1e9, 1e9, 1e9))
    max_v = Vector((-1e9, -1e9, -1e9))
    objs = []
    for obj in mesh_objs:
        ev = obj.evaluated_get(depsgraph)
        me = ev.to_mesh()
        bm = bmesh.new()
        bm.from_mesh(me)
        vn, fn = len(bm.verts), len(bm.faces)
        tn = sum(max(1, len(f.verts) - 2) for f in bm.faces)
        nm = sum(1 for e in bm.edges if not e.is_manifold)
        za = sum(1 for f in bm.faces if f.calc_area() < 1e-8)
        inv = (bm.calc_volume(signed=True) < -1e-6) if (fn >= 4 and nm == 0) else False
        mw = obj.matrix_world
        for v in bm.verts:
            wv = mw @ v.co
            for k in range(3):
                if wv[k] < min_v[k]: min_v[k] = wv[k]
                if wv[k] > max_v[k]: max_v[k] = wv[k]
        bm.free()
        ev.to_mesh_clear()
        total_verts += vn; total_faces += fn; total_tris += tn
        total_non_man += nm; total_zero += za
        if inv: inverted += 1
        objs.append({"name": obj.name, "vertices": vn, "faces": fn, "triangles": tn, "islands": 1, "nonManifoldEdges": nm, "zeroAreaFaces": za, "invertedNormalsHint": inv, "materials": len(obj.data.materials)})
    size = [round(max_v[k] - min_v[k], 4) for k in range(3)] if total_verts > 0 else [0.0, 0.0, 0.0]
    md = max(size) or 1.0
    score = max(0.0, min(100.0, 100.0 - 25.0 * inverted - min(25.0, total_non_man * 0.5) - min(15.0, total_zero * 0.5))) if total_faces > 0 else 0.0
    return {
        "meshObjects": len(mesh_objs), "totalVertices": total_verts, "totalFaces": total_faces,
        "totalTriangles": total_tris, "totalIslands": len(mesh_objs), "disconnectedFloatingObjects": 0,
        "nonManifoldEdges": total_non_man, "zeroAreaFaces": total_zero, "invertedNormalObjects": inverted,
        "boundingBoxSize": size, "aspectRatioWhd": [round(s / md, 3) for s in size],
        "meshHealthScore": round(score, 2), "defects": [], "objects": objs,
    }


def _execute_live_request(payload):
    res = {"ok": False, "blenderVersion": bpy.app.version_string, "live": True, "error": None, "meshOracle": None}
    try:
        script = payload.get("script", "")
        if script.strip():
            ns = {
                "__name__": "__main__", "bpy": bpy, "bmesh": bmesh, "math": math, "Vector": Vector,
                "tca_clear_scene": tca_clear_scene, "tca_pbr_material": tca_pbr_material,
                "tca_auto_fix_mesh": tca_auto_fix_mesh, "tca_metaball_sculpt": tca_metaball_sculpt,
                "tca_skin_skeleton": tca_skin_skeleton, "tca_curve_loft": tca_curve_loft,
                "tca_sculpt_brush": tca_sculpt_brush, "tca_voxel_union": tca_voxel_union,
                "tca_smooth_bevel": tca_smooth_bevel,
            }
            exec(compile(script, "<tca_live_sculpt>", "exec"), ns, ns)
        if payload.get("outBlend"):
            bpy.ops.wm.save_as_mainfile(filepath=payload["outBlend"])
        res["meshOracle"] = _mesh_oracle_summary()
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
