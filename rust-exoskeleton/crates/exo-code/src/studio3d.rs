//! Modelling in Blender: runs a script, looks at the result from fixed views and measures it.
//!
//! The Python code is a single copy for both ways of working: `live`, inside the Blender that the
//! user has open, and headless. It travels with each job, so there is nothing to keep in step.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use exo_core::privacy::is_sensitive_path;
use exo_core::task::{self, Phase};
use exo_core::workspaces::Workspace;
use exo_core::{ExoError, Result};
use serde_json::{Value, json};

use crate::oracles::{TempSandboxDir, run_cmd_with_timeout};

const DSL_PY: &str = include_str!("../../../../integrations/blender-addon/tca_dsl.py");
const VIEW_PY: &str = include_str!("../../../../integrations/blender-addon/tca_view.py");
const PROTOCOL: u64 = 4;
/// Other Blender bridges, the official one among them, use 9876.
const DEFAULT_PORT: u16 = 9877;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Studio3dMode {
    #[default]
    Sculpt,
    Live,
    Inspect,
    Export,
    Guide,
    ImageTo3d,
    /// Goes on waiting for a live job that did not finish in time.
    Status,
    Cancel,
}

impl Studio3dMode {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("live" | "viewport") => Self::Live,
            Some("inspect" | "audit") => Self::Inspect,
            Some("export") => Self::Export,
            Some("guide" | "help" | "dsl") => Self::Guide,
            Some("image_to_3d" | "image-to-3d" | "img23d") => Self::ImageTo3d,
            Some("status") => Self::Status,
            Some("cancel") => Self::Cancel,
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
            Self::Status => "status",
            Self::Cancel => "cancel",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Studio3dOptions {
    pub mode: Studio3dMode,
    pub stage: String,
    pub script: Option<String>,
    pub base_blend: Option<String>,
    pub out_blend: Option<String>,
    pub export_path: Option<String>,
    /// `[{image, view, height, ground, center, landmarks}]`.
    pub references: Vec<Value>,
    pub render_views: bool,
    pub view_size: u64,
    pub timeout_ms: u64,
    pub job_id: Option<String>,
    /// `views`, `shading`, `zoom`, `zoomView`, `viewport`, `onError`: as they are for Python.
    pub look: serde_json::Map<String, Value>,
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

const DSL_GUIDE: &str = r#"Order: proportions -> volumes -> anatomical planes -> detail -> polish. One change per call, with its intention, and look at the result before the next one.
Script: Python with bpy, bmesh, np, Vector and these helpers. Divide long work with lines `# %% What this step does`: Blender goes on answering between steps, the Orb shows them and it can be stopped there. When a live script fails, the scene goes back to how it was.

BUILD
tca_metaball_sculpt([{type:'BALL'|'ELLIPSOID'|'CAPSULE', co, radius, scale, stiffness, negative}], name, resolution=0.06, threshold=0.6)  organic volume
tca_skin_skeleton(verts, edges, radii, name, subdiv=2, smooth_iters=2)  limbs, necks, claws, tails
tca_curve_loft([(x,y,z,radius),...], name, resolution=16, bevel_res=8, cyclic=False)  beaks, horns, handles
tca_voxel_union(objects, name, voxel_size=0.025, smooth_iters=4, keep_sources=False)  one closed mesh; keep_sources keeps the parts
SHAPE
tca_sculpt_brush(obj, center, radius, delta, falloff='smooth'|'gaussian'|'sharp', symmetry_x=False)  delta: vector to push, number to inflate (+) or carve (-)
tca_lattice_deform(obj, fn(u,v,w,pt), dims=(4,4,4), live=False)  proportions; live=True keeps the cage
tca_symmetrize(obj, tolerance=0.02)
WITHOUT LOSING THE BASE
tca_mirror(obj, axis='X', live=True); tca_boolean(obj, other, 'DIFFERENCE'|'UNION'|'INTERSECT', live=True); tca_multires(obj, levels=2)
tca_shape_key(obj, name, fn(co)->co, value=1.0)  variation on top of the base form
tca_version(label) / tca_restore_version(label)  keeps a hidden copy of the model, or puts it back
FINISH
tca_smooth_bevel(obj, subdiv=2, bevel_width=0.015, segments=3); tca_auto_fix_mesh(obj, merge_dist=0.0005)
tca_pbr_material(name, base_color, roughness, metallic, coat, bump_strength, bump_scale)
tca_landmark(name, (x,y,z), parent=None)  marks a point of the model to measure it; tca_clear_scene()

LOOK
views: front, back, side (from +X), left, top, hero, normals, wire. shading: solid, material, normals, wire. zoom: object, landmark or [x,y,z,radius], from zoomView. In live mode the sheet also has the viewport as the user sees it.
references: [{image, view, height, ground, center, landmarks:{eye:[px,py]}}]. Without height only the shape is compared (silhouetteIou, contourErrorPct). With the real height of the subject in Blender units, size and position are too (realIou), and each landmark against its tca_landmark. Give at least front and side.
meshHealthScore says that the mesh is clean, not that it looks like the reference. No number replaces looking at it."#;

/// Folder shared with the addon: it writes the access token there when it starts.
fn blender_live_home() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("TCA_BLENDER_HOME").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(home).join(".totalcontrollerai"))
}

type Told<T> = std::result::Result<T, String>;

/// The addon of the open Blender.
struct Live {
    port: u16,
    token: String,
}

impl Live {
    fn connect(port: u16) -> Told<TcpStream> {
        let addr: SocketAddr = ([127, 0, 0, 1], port).into();
        let stream = TcpStream::connect_timeout(&addr, Duration::from_millis(450))
            .map_err(|e| format!("Blender Live is not reachable: {e}"))?;
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        Ok(stream)
    }

    /// Makes sure that who listens is our addon before saying anything private.
    fn open(port: u16, home: Option<&Path>) -> Told<Self> {
        let mut stream = Self::connect(port)?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        stream
            .write_all(b"{\"op\":\"hello\"}\n")
            .map_err(|e| e.to_string())?;
        let mut hello = Vec::new();
        let mut byte = [0u8; 1];
        while hello.len() < 4_096 && stream.read(&mut byte).is_ok_and(|n| n == 1) {
            if byte[0] == b'\n' {
                break;
            }
            hello.push(byte[0]);
        }
        let hello: Value = serde_json::from_slice(&hello).unwrap_or_default();
        if hello["tca"] != true || hello["protocol"] != PROTOCOL {
            return Err(format!(
                "port {port} is used by another program or by an old TotalControllerAI addon; reinstall tca_live_bridge.py"
            ));
        }
        let token = home
            .map(|h| h.join(format!("blender-live-{port}.token")))
            .and_then(|p| fs::read_to_string(p).ok())
            .ok_or("the Blender Live access token could not be read; restart the addon")?;
        Ok(Self {
            port,
            token: token.trim().to_string(),
        })
    }

    /// One message and its reply, both preceded by their length.
    fn ask(&self, mut msg: Value) -> Told<Value> {
        msg["token"] = json!(self.token);
        let data = msg.to_string();
        let mut stream = Self::connect(self.port)?;
        // The addon answers a status within its `waitMs`, which is much shorter.
        let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
        let len = u32::try_from(data.len()).map_err(|e| e.to_string())?;
        let exchange = || -> std::io::Result<Vec<u8>> {
            stream.write_all(&len.to_be_bytes())?;
            stream.write_all(data.as_bytes())?;
            let mut head = [0u8; 4];
            stream.read_exact(&mut head)?;
            let mut reply = Vec::new();
            let size = u64::from(u32::from_be_bytes(head));
            stream.take(size).read_to_end(&mut reply)?;
            Ok(reply)
        };
        let reply = exchange().map_err(|e| format!("Blender Live did not answer: {e}"))?;
        serde_json::from_slice(&reply).map_err(|e| format!("unreadable answer: {e}"))
    }

    /// Follows a job until it ends or time is up, telling what it does.
    fn follow(&self, id: &str, mut seen: Value, deadline: Instant) -> Told<Value> {
        let mut stopping = false;
        let mut misses = 0;
        loop {
            if seen["ok"] == false {
                return Err(seen["error"]
                    .as_str()
                    .unwrap_or("no reason given")
                    .to_string());
            }
            if seen["state"] == "done" {
                return Ok(seen["result"].take());
            }
            let count = seen["count"][0].as_u64().zip(seen["count"][1].as_u64());
            task::report(
                Phase::Blender,
                seen["label"].as_str().unwrap_or("Trabajando en Blender"),
                count.map(|(i, n)| (i as u32, n as u32)),
            );
            let mut msg = json!({
                "op": "status", "jobId": id, "waitMs": 250,
                "state": seen["state"], "label": seen["label"], "count": seen["count"],
            });
            if task::is_cancelled() && !stopping {
                stopping = true;
                msg["op"] = json!("cancel");
            } else if Instant::now() >= deadline {
                return Ok(json!({
                    "ok": true,
                    "stillRunning": true,
                    "jobId": id,
                    "doing": seen["label"],
                    "next": "mode 'status' with this jobId goes on waiting; mode 'cancel' stops it and undoes it",
                }));
            }
            match self.ask(msg) {
                Ok(now) => {
                    seen = now;
                    misses = 0;
                }
                // While Blender is busy a connection may fail; the job goes on.
                Err(why) if misses >= 5 => return Err(why),
                Err(_) => {
                    misses += 1;
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }
}

fn live_port() -> u16 {
    std::env::var("TCA_BLENDER_PORT")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

/// Runs the job in the open Blender. `Err` means that it was never sent, so running it headless
/// is safe. Once sent the result is always `Ok`, even on failure: repeating it elsewhere could
/// apply it twice.
fn run_live(live: &Live, id: &str, job: &Value, deadline: Instant) -> Value {
    let submit = || live.ask(json!({ "op": "submit", "jobId": id, "job": job }));
    // The same id is the same job, so a message that got lost can be repeated.
    let outcome = submit()
        .or_else(|_| submit())
        .and_then(|seen| live.follow(id, seen, deadline));
    outcome.unwrap_or_else(|why| {
        json!({
            "ok": false,
            "jobId": id,
            "error": format!(
                "{why}. The script was sent and may have run, so it was not repeated. Look at the scene, or ask with mode 'status', before trying again."
            ),
        })
    })
}

/// Measurements of each saved model, to say what the next change did.
static NUMBERS: Mutex<Option<HashMap<PathBuf, Value>>> = Mutex::new(None);

fn clean(raw: Option<&String>) -> Option<&str> {
    raw.map(|s| s.trim()).filter(|s| !s.is_empty())
}

fn input_file(repo: &Path, raw: Option<&str>, what: &str) -> Result<Option<PathBuf>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let path = resolve_ws_file(repo, raw)?;
    if !path.is_file() {
        return Err(ExoError::NotFound(format!(
            "{what} not found: {}",
            path.display()
        )));
    }
    Ok(Some(path))
}

/// Closes the result: next steps worth saying, and the picture in its hidden place.
fn finish(mut out: Value, opts: &Studio3dOptions, started: Instant) -> Value {
    out["mode"] = json!(opts.mode.as_str());
    out["elapsedMs"] = json!(started.elapsed().as_millis() as u64);
    if let Some(map) = out.as_object_mut() {
        map.remove("numbers");
        map.retain(|_, v| !v.is_null() && *v != json!([]));
        if let Some(sheet) = map.remove("sheet") {
            map.insert(
                "__exoInlineImage".to_string(),
                json!({ "data": sheet, "mimeType": "image/jpeg" }),
            );
        }
        if let Some(bytes) = map.remove("sheetBytes") {
            map.insert("contactSheetBytes".to_string(), bytes);
        }
    }
    out
}

pub fn run_studio_3d(workspace: &Workspace, opts: &Studio3dOptions) -> Result<Value> {
    let started = Instant::now();
    if opts.mode == Studio3dMode::Guide {
        let blender = discover_blender_exe().map_or_else(
            || "not-found (install Blender 4.x/5.x or set BLENDER_BIN)".to_string(),
            |p| p.to_string_lossy().to_string(),
        );
        let live = Live::open(live_port(), blender_live_home().as_deref());
        return Ok(json!({
            "ok": true,
            "mode": "guide",
            "blenderBin": blender,
            "live": live.map_or_else(|why| why, |_| "ready".to_string()),
            "__exoText": DSL_GUIDE,
        }));
    }
    let timeout = Duration::from_millis(match opts.timeout_ms {
        0 => 45_000,
        ms => ms.clamp(1_000, 600_000),
    });
    if matches!(opts.mode, Studio3dMode::Status | Studio3dMode::Cancel) {
        let id = clean(opts.job_id.as_ref())
            .ok_or_else(|| ExoError::InvalidInput("this mode needs 'jobId'".to_string()))?;
        let op = opts.mode.as_str();
        let out = Live::open(live_port(), blender_live_home().as_deref())
            .and_then(|live| {
                let seen = live.ask(json!({ "op": op, "jobId": id, "waitMs": 100 }))?;
                live.follow(id, seen, started + timeout)
            })
            .map_err(ExoError::NotFound)?;
        return Ok(finish(out, opts, started));
    }
    if opts.mode != Studio3dMode::Inspect {
        workspace
            .policy_tier
            .ensure_mutable(&workspace.id, "3d_studio", false)?;
    }

    let repo = Path::new(&workspace.path);
    // Optional Hybrid Image-to-3D Hook (Hunyuan3D-2 / TRELLIS / Tripo compatible local/remote HTTP API)
    if opts.mode == Studio3dMode::ImageTo3d {
        let ref_raw = opts
            .references
            .first()
            .and_then(|r| r["image"].as_str())
            .ok_or_else(|| {
                ExoError::InvalidInput(
                    "mode='image_to_3d' requires a reference image (.png/.jpg)".to_string(),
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

        let out_glb = clean(opts.export_path.as_ref())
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
        import_opts.export_path = None;
        import_opts.script = Some(format!(
            "tca_clear_scene()\nbpy.ops.import_scene.gltf(filepath={:?})\nfor o in [o for o in bpy.context.scene.objects if o.type == 'MESH']:\n    tca_auto_fix_mesh(o)\n",
            out_glb_str
        ));
        return run_studio_3d(workspace, &import_opts);
    }

    let base = input_file(repo, clean(opts.base_blend.as_ref()), "Base .blend file")?;
    let out_blend = clean(opts.out_blend.as_ref())
        .map(|raw| resolve_ws_file(repo, raw))
        .transpose()?;
    let export = clean(opts.export_path.as_ref())
        .map(|raw| resolve_ws_file(repo, raw))
        .transpose()?;
    if opts.mode == Studio3dMode::Export && export.is_none() {
        return Err(ExoError::InvalidInput(
            "mode 'export' needs 'exportPath'".to_string(),
        ));
    }
    let mut references = opts.references.clone();
    for reference in &mut references {
        let raw = reference["image"].as_str().map(str::to_string);
        let path = input_file(repo, clean(raw.as_ref()), "Reference image")?
            .ok_or_else(|| ExoError::InvalidInput("each reference needs 'image'".to_string()))?;
        reference["image"] = json!(strip_win_verbatim(&path));
    }
    let writes = matches!(opts.mode, Studio3dMode::Sculpt | Studio3dMode::Live);
    let script = opts.script.as_deref().unwrap_or("");
    if opts.mode == Studio3dMode::Sculpt && script.trim().is_empty() {
        return Err(ExoError::InvalidInput(
            "mode 'sculpt' needs a Python 'script' (mode 'guide' lists the helpers)".to_string(),
        ));
    }
    let as_text = |p: &Option<PathBuf>| p.as_ref().map(|p| strip_win_verbatim(p));
    let mut job = Value::Object(opts.look.clone());
    job["script"] = json!(if writes { script } else { "" });
    job["outBlend"] = json!(as_text(&out_blend).filter(|_| writes));
    job["exportPath"] = json!(as_text(&export));
    job["references"] = json!(references);
    job["renderViews"] = json!(opts.render_views);
    job["viewSize"] = json!(opts.view_size);

    let mut fallback = None;
    if opts.mode == Studio3dMode::Live {
        match Live::open(live_port(), blender_live_home().as_deref()) {
            Ok(live) => {
                job["baseBlend"] = json!(as_text(&base));
                job["runtime"] = json!([DSL_PY, VIEW_PY]);
                let id = new_job_id();
                let out = run_live(&live, &id, &job, started + timeout);
                return Ok(finish(out, opts, started));
            }
            // Nothing was sent: the headless run below is the first and only one.
            Err(why) => fallback = Some(why),
        }
    }

    let blender = discover_blender_exe().ok_or_else(|| {
        ExoError::NotFound(
            "Blender executable not found. Install Blender 4.x/5.x or set BLENDER_BIN environment variable."
                .to_string(),
        )
    })?;
    let sandbox = TempSandboxDir::create("studio3d")?;
    let result_file = sandbox.path.join("result.json");
    let config_file = sandbox.path.join("job.json");
    let main_file = sandbox.path.join("tca_main.py");
    fs::write(sandbox.path.join("tca_dsl.py"), DSL_PY)?;
    fs::write(sandbox.path.join("tca_view.py"), VIEW_PY)?;
    fs::write(
        &main_file,
        "import os, sys\nsys.path.insert(0, os.path.dirname(__file__))\nimport tca_dsl, tca_view\ntca_view.headless(sys.argv[sys.argv.index('--') + 1], vars(tca_dsl))\n",
    )?;
    job["resultJson"] = json!(strip_win_verbatim(&result_file));
    if let Some(base) = &base {
        let known = NUMBERS.lock().unwrap_or_else(PoisonError::into_inner);
        job["previous"] = json!(known.as_ref().and_then(|k| k.get(base)));
    }
    fs::write(&config_file, job.to_string())?;
    let backup = out_blend
        .as_ref()
        .filter(|p| writes && p.is_file())
        .map(|p| fs::read(p).map(|bytes| (p, bytes)))
        .transpose()?;

    let mut args = vec!["--background".to_string()];
    match &base {
        Some(base) => args.push(strip_win_verbatim(base)),
        None => args.push("--factory-startup".to_string()),
    }
    args.push("--python".to_string());
    args.push(strip_win_verbatim(&main_file));
    args.push("--".to_string());
    args.push(strip_win_verbatim(&config_file));
    let run = run_cmd_with_timeout(&blender, &args, &sandbox.path, timeout.as_millis() as u64);

    let mut out: Value = fs::read_to_string(&result_file)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_else(|| json!({ "ok": false }));
    if run.timed_out {
        out["ok"] = json!(false);
        out["error"] = json!(format!(
            "Blender did not finish in {} ms and was stopped",
            timeout.as_millis()
        ));
    } else if out["ok"] != true && out["error"].is_null() {
        let said = if run.stderr.is_empty() {
            &run.stdout
        } else {
            &run.stderr
        };
        out["error"] = json!(said.chars().take(600).collect::<String>());
    }
    if out["ok"] == true {
        if let Some(path) = out_blend.as_ref().filter(|_| writes) {
            let mut known = NUMBERS.lock().unwrap_or_else(PoisonError::into_inner);
            known
                .get_or_insert_default()
                .insert(path.clone(), out["numbers"].clone());
            out["blendPath"] = json!(strip_win_verbatim(path));
        }
    } else if let Some((path, bytes)) = backup {
        // Whatever the script managed to save, the previous model comes back.
        if fs::read(path).ok().as_ref() != Some(&bytes) {
            fs::write(path, &bytes)?;
        }
        out["rollbackPreserved"] = json!(true);
    }
    out["liveFallback"] = json!(fallback);
    Ok(finish(out, opts, started))
}

fn new_job_id() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!(
        "b{:x}-{:x}-{}",
        nanos & 0xffff_ffff_ffff,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, channel};

    use super::*;

    /// Fake addon: answers the hello with `hello`, and each message with the next of `answers`;
    /// without any left it stays silent. Everything received is reported.
    fn fake_addon(hello: &'static str, answers: Vec<Value>) -> (u16, Receiver<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut answers = answers.into_iter();
            for mut conn in listener.incoming().flatten() {
                let mut head = [0u8; 4];
                if conn.read_exact(&mut head).is_err() {
                    continue;
                }
                if head[0] == b'{' {
                    let mut rest = [0u8; 64];
                    let _ = conn.read(&mut rest);
                    let _ = conn.write_all(format!("{hello}\n").as_bytes());
                    continue;
                }
                let mut data = vec![0u8; u32::from_be_bytes(head) as usize];
                conn.read_exact(&mut data).expect("message");
                let _ = tx.send(serde_json::from_slice(&data).expect("json"));
                if let Some(answer) = answers.next() {
                    let text = answer.to_string();
                    let _ = conn.write_all(&(text.len() as u32).to_be_bytes());
                    let _ = conn.write_all(text.as_bytes());
                }
            }
        });
        (port, rx)
    }

    fn open(port: u16) -> Told<Live> {
        let home = std::env::temp_dir().join(format!("tca_live_{port}_{}", std::process::id()));
        fs::create_dir_all(&home).expect("home");
        fs::write(home.join(format!("blender-live-{port}.token")), "tok-1\n").expect("token");
        let live = Live::open(port, Some(&home));
        let _ = fs::remove_dir_all(&home);
        live
    }

    const HELLO: &str = r#"{"ok":true,"tca":true,"protocol":4}"#;

    #[test]
    fn nothing_private_goes_to_another_program() {
        for hello in [r#"{"status":"error"}"#, r#"{"tca":true,"protocol":2}"#] {
            let (port, seen) = fake_addon(hello, Vec::new());
            assert!(
                open(port)
                    .err()
                    .expect("foreign")
                    .contains("another program")
            );
            assert!(seen.try_iter().next().is_none());
        }
    }

    #[test]
    fn a_job_is_followed_and_a_repeated_message_keeps_its_id() {
        let running = json!({ "ok": true, "state": "running", "label": "a", "count": [0, 2] });
        let done = json!({ "ok": true, "state": "done", "result": { "ok": true, "n": 7 } });
        let (port, seen) = fake_addon(HELLO, vec![running.clone(), done]);
        let live = open(port).expect("live");
        let soon = Instant::now() + Duration::from_secs(5);
        assert_eq!(run_live(&live, "j1", &json!({}), soon)["n"], 7);
        let msgs: Vec<Value> = seen.try_iter().collect();
        assert_eq!(
            (&msgs[0]["op"], &msgs[1]["op"]),
            (&json!("submit"), &json!("status"))
        );
        assert!(
            msgs.iter()
                .all(|m| m["token"] == "tok-1" && m["jobId"] == "j1")
        );

        // Time is up: the job is not repeated, its id is given back.
        let (port, seen) = fake_addon(HELLO, vec![running]);
        let live = open(port).expect("live");
        let out = run_live(&live, "j2", &json!({}), Instant::now());
        assert_eq!(
            (&out["stillRunning"], &out["jobId"]),
            (&json!(true), &json!("j2"))
        );
        assert_eq!(seen.try_iter().filter(|m| m["op"] == "submit").count(), 1);
    }
}
