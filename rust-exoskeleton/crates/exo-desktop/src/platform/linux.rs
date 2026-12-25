//! Linux native implementation of `PlatformBackend`:
//! - Accessibility: AT-SPI2 over D-Bus (mapping widgets to `#e1..#eN` with `UiaElementNode` schema).
//! - Screen capture: `xcap` (X11 + Wayland PipeWire).
//! - Input: `ydotool`/uinput (Wayland) or `xdotool`/XTest (X11) with automatic detection.
//! - OCR: `tesseract stdin stdout --psm 6 tsv` piping in-memory PNG bytes.
//! - Audio: pipes synthesized WAV buffer to `pw-play` (PipeWire) or `aplay` (ALSA).

use std::collections::HashMap;
use std::io::Write;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Instant;

use exo_core::config::{ControlPaths, find_tool_binary};
use exo_core::privacy::redact_secrets;
use exo_core::{ExoError, Result};
use xcap::Window;
use xcap::image::codecs::png::PngEncoder;
use xcap::image::{ColorType, ImageEncoder};

use crate::actions::parse_hotkey_tokens;
use crate::capture::{CaptureOptions, CaptureReport, capture_screen_with_options};
use crate::dpi_win32::{
    VirtualScreen, WindowBounds, WindowInfo, find_window, record_capture_surface,
    virtual_screen_bounds,
};
use crate::killswitch::KillSwitch;
use crate::ocr::{
    MAX_OCR_LINES, OcrObserveReport, capture_surface_for_ocr, primary_lang, store_ocr_targets,
};
use crate::platform::{PlatformBackend, parse_atspi_nodes_json, parse_tesseract_tsv};
use crate::uia::{UiaObserveReport, lookup_cached_uia_target, store_uia_snapshot};

pub struct LinuxBackend;

pub static LINUX_BACKEND: LinuxBackend = LinuxBackend;

fn is_wayland_session() -> bool {
    std::env::var("WAYLAND_DISPLAY")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
}

fn has_display_session() -> bool {
    is_wayland_session()
        || std::env::var("DISPLAY")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
}

fn linux_list_windows() -> Vec<WindowInfo> {
    if !has_display_session() {
        return Vec::new();
    }
    let active_pid: Option<u32> = find_tool_binary(&[], &["xdotool"]).and_then(|bin| {
        let out = Command::new(bin)
            .args(["getactivewindow", "getwindowpid"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    });

    let Ok(windows) = Window::all() else {
        return Vec::new();
    };
    let mut result = Vec::with_capacity(windows.len());
    for w in windows {
        let title = w.title().unwrap_or_default().trim().to_string();
        if title.is_empty() {
            continue;
        }
        let pid = w.pid().unwrap_or(0);
        let id = w.id().unwrap_or(0) as isize;
        let process = w.app_name().unwrap_or_else(|_| "unknown".to_string());
        let minimized = w.is_minimized().unwrap_or(false);
        let x = w.x().unwrap_or(0);
        let y = w.y().unwrap_or(0);
        let width = w.width().unwrap_or(0) as i32;
        let height = w.height().unwrap_or(0) as i32;
        result.push(WindowInfo {
            hwnd: id,
            pid,
            process,
            title,
            active: active_pid.is_some_and(|ap| ap != 0 && ap == pid),
            minimized,
            requires_elevation: false,
            bounds: WindowBounds {
                x,
                y,
                w: width.max(0),
                h: height.max(0),
            },
        });
    }
    if !result.iter().any(|w| w.active)
        && let Some(first) = result.first_mut()
    {
        first.active = true;
    }
    result
}

const LINUX_ATSPI_INSPECT_PY: &str = r#"
import json, sys
target_title = (sys.argv[1] if len(sys.argv) > 1 else "").lower()
max_nodes = int(sys.argv[2]) if len(sys.argv) > 2 else 60
try:
    import gi
    gi.require_version('Atspi', '2.0')
    from gi.repository import Atspi
except Exception:
    print("[]")
    sys.exit(0)

desktop = Atspi.get_desktop(0)
root_win = None
for ai in range(desktop.get_child_count()):
    app = desktop.get_child_at_index(ai)
    if not app:
        continue
    for wi in range(app.get_child_count()):
        win = app.get_child_at_index(wi)
        if not win:
            continue
        name = (win.get_name() or "").strip()
        if not target_title or target_title in name.lower():
            root_win = (ai, wi, win)
            break
    if root_win:
        break

if not root_win:
    print("[]")
    sys.exit(0)

nodes = []
def walk(acc, path):
    if len(nodes) >= max_nodes or acc is None:
        return
    try:
        role = acc.get_role_name() or "Unknown"
        name = (acc.get_name() or "").strip()
        comp = acc.get_component_iface()
        ext = comp.get_extents(Atspi.CoordType.SCREEN) if comp else None
        patterns = []
        if acc.get_action_iface():
            patterns.append("invoke")
        val = None
        if acc.get_editable_text_iface():
            patterns.append("value")
        ti = acc.get_text_iface()
        if ti:
            try:
                val = ti.get_text(0, min(60, ti.get_character_count()))
            except Exception:
                pass
        if ext and ext.width > 0 and ext.height > 0 and (name or patterns):
            nodes.append({
                "role": role,
                "name": name,
                "value": val,
                "patterns": patterns,
                "enabled": True,
                "x": int(ext.x),
                "y": int(ext.y),
                "w": int(ext.width),
                "h": int(ext.height),
                "path_indices": list(path),
            })
        cnt = min(acc.get_child_count(), 64)
        for idx in range(cnt):
            if len(nodes) >= max_nodes:
                break
            walk(acc.get_child_at_index(idx), path + [idx])
    except Exception:
        pass

walk(root_win[2], [root_win[0], root_win[1]])
print(json.dumps(nodes))
"#;

const LINUX_ATSPI_ACT_PY: &str = r#"
import json, sys
path = json.loads(sys.argv[1])
op = sys.argv[2].lower()
value = sys.argv[3] if len(sys.argv) > 3 else ""
import gi
gi.require_version('Atspi', '2.0')
from gi.repository import Atspi

acc = Atspi.get_desktop(0)
for idx in path:
    acc = acc.get_child_at_index(int(idx))
    if acc is None:
        raise RuntimeError("AT-SPI2 node disappeared")

# The path only says where the node was: refuse when another one took its place.
expected = sys.argv[4] if len(sys.argv) > 4 else ""
current = (acc.get_name() or "").strip()
if expected and not expected.startswith("<unnamed:") and current and current[:100] != expected:
    raise RuntimeError("AT-SPI2 node changed; re-run tca_screen_observe")

if op in ("invoke", "click", "toggle", "select"):
    act = acc.get_action_iface()
    if not act or act.get_n_actions() <= 0:
        raise RuntimeError("AT-SPI2 element exposes no Action interface")
    act.do_action(0)
    print("atspi.invoke:ok")
elif op in ("set-value", "value", "type"):
    ed = acc.get_editable_text_iface()
    if not ed:
        raise RuntimeError("AT-SPI2 element exposes no EditableText interface")
    ed.set_text_contents(value)
    print("atspi.set_value:ok")
elif op == "focus":
    comp = acc.get_component_iface()
    if comp:
        comp.grab_focus()
    print("atspi.focus:ok")
else:
    raise RuntimeError(f"Unsupported AT-SPI2 op: {op}")
"#;

fn linux_inspect_atspi(title_query: Option<&str>, max_nodes: usize) -> Result<UiaObserveReport> {
    let started = Instant::now();
    let cap = max_nodes.clamp(5, 120);
    let vs = virtual_screen_bounds();
    let Some(win) = find_window(title_query) else {
        return Ok(UiaObserveReport {
            found: false,
            dpi_aware_v2: true,
            window: None,
            total_scanned: 0,
            truncated: false,
            observe_ms: started.elapsed().as_millis() as u64,
            elements: Vec::new(),
        });
    };

    let py = find_tool_binary(&["TOTALCONTROLLER_PYTHON_BIN"], &["python3", "python"]);
    let raw_json = if let Some(py_bin) = py {
        let out = Command::new(py_bin)
            .args([
                "-c",
                LINUX_ATSPI_INSPECT_PY,
                title_query.unwrap_or(&win.title),
                &cap.to_string(),
            ])
            .output()
            .ok();
        out.filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_else(|| "[]".to_string())
    } else {
        "[]".to_string()
    };

    let pairs = parse_atspi_nodes_json(&raw_json, &win, vs, cap);
    let total_scanned = pairs.len();
    let mut elements = Vec::with_capacity(pairs.len());
    let mut cache_map = HashMap::with_capacity(pairs.len());
    for (node, cached) in pairs {
        cache_map.insert(cached.ref_id.clone(), cached);
        elements.push(node);
    }
    store_uia_snapshot(win.hwnd, cache_map);

    Ok(UiaObserveReport {
        found: true,
        dpi_aware_v2: true,
        window: Some(win),
        total_scanned,
        truncated: total_scanned >= cap,
        observe_ms: started.elapsed().as_millis() as u64,
        elements,
    })
}

fn linux_execute_atspi_pattern(ref_id: &str, op: &str, value: Option<&str>) -> Result<String> {
    let target = lookup_cached_uia_target(ref_id).ok_or_else(|| {
        ExoError::NotFound(format!(
            "AT-SPI2 reference '{ref_id}' not found in active snapshot; call tca_screen_observe first"
        ))
    })?;
    let py = find_tool_binary(&["TOTALCONTROLLER_PYTHON_BIN"], &["python3", "python"]).ok_or_else(
        || ExoError::NotFound("python3 with AT-SPI2 (pygobject) not available".to_string()),
    )?;
    let path_json = serde_json::to_string(&target.runtime_id)?;
    let out = Command::new(py)
        .args([
            "-c",
            LINUX_ATSPI_ACT_PY,
            &path_json,
            op,
            value.unwrap_or(""),
            &target.name,
        ])
        .output()?;
    if !out.status.success() {
        let stderr = redact_secrets(&String::from_utf8_lossy(&out.stderr));
        return Err(ExoError::InvalidInput(format!(
            "AT-SPI2 action '{op}' on #{} failed: {}",
            target.ref_id,
            stderr.trim()
        )));
    }
    Ok(format!("atspi.{op}:#{}:{}", target.ref_id, target.name))
}

fn linux_inject_click(x: i32, y: i32, button: &str, kill_switch: &KillSwitch) -> Result<String> {
    if kill_switch.is_aborted() {
        return Err(ExoError::InvalidInput(
            "Aborted by kill switch before Linux click".to_string(),
        ));
    }
    let is_right = button.eq_ignore_ascii_case("right");
    let is_middle = button.eq_ignore_ascii_case("middle")
        || button.eq_ignore_ascii_case("mid")
        || button.eq_ignore_ascii_case("mmb");

    if is_wayland_session()
        && let Some(ydo) = find_tool_binary(&[], &["ydotool"])
    {
        let btn_code = if is_right {
            "0xC1"
        } else if is_middle {
            "0xC2"
        } else {
            "0xC0"
        };
        let mv = Command::new(&ydo)
            .args([
                "mousemove",
                "--absolute",
                "-x",
                &x.to_string(),
                "-y",
                &y.to_string(),
            ])
            .status()?;
        if !mv.success() {
            return Err(ExoError::InvalidInput(
                "ydotool mousemove failed (ensure ydotoold is running)".to_string(),
            ));
        }
        let clk = Command::new(&ydo).args(["click", btn_code]).status()?;
        if !clk.success() {
            return Err(ExoError::InvalidInput("ydotool click failed".to_string()));
        }
        kill_switch.update_cursor_anchor(x, y);
        return Ok(format!("clicked:{x},{y}:{button}:ydotool"));
    }

    if let Some(xdo) = find_tool_binary(&[], &["xdotool"]) {
        let btn_num = if is_right {
            "3"
        } else if is_middle {
            "2"
        } else {
            "1"
        };
        let status = Command::new(&xdo)
            .args([
                "mousemove",
                "--sync",
                &x.to_string(),
                &y.to_string(),
                "click",
                btn_num,
            ])
            .status()?;
        if !status.success() {
            return Err(ExoError::InvalidInput("xdotool click failed".to_string()));
        }
        kill_switch.update_cursor_anchor(x, y);
        return Ok(format!("clicked:{x},{y}:{button}:xdotool"));
    }

    Err(ExoError::NotFound(
        "No Linux input injector found. Install `ydotool` (Wayland) or `xdotool` (X11)."
            .to_string(),
    ))
}

fn linux_inject_type(text: &str, kill_switch: &KillSwitch) -> Result<String> {
    if kill_switch.is_aborted() {
        return Err(ExoError::InvalidInput(
            "Aborted by kill switch before Linux type".to_string(),
        ));
    }
    if is_wayland_session()
        && let Some(ydo) = find_tool_binary(&[], &["ydotool"])
    {
        let st = Command::new(&ydo).args(["type", "--", text]).status()?;
        if !st.success() {
            return Err(ExoError::InvalidInput("ydotool type failed".to_string()));
        }
        return Ok(format!("typed:{}_chars:ydotool", text.chars().count()));
    }
    if let Some(xdo) = find_tool_binary(&[], &["xdotool"]) {
        let st = Command::new(&xdo)
            .args(["type", "--clearmodifiers", "--delay", "2", "--", text])
            .status()?;
        if !st.success() {
            return Err(ExoError::InvalidInput("xdotool type failed".to_string()));
        }
        return Ok(format!("typed:{}_chars:xdotool", text.chars().count()));
    }
    Err(ExoError::NotFound(
        "No Linux typing injector found. Install `ydotool` (Wayland) or `xdotool` (X11)."
            .to_string(),
    ))
}

fn linux_inject_hotkey(combo: &str) -> Result<String> {
    let keys = parse_hotkey_tokens(combo)?;
    let xdo_combo: String = keys
        .iter()
        .map(|k| k.to_xdotool_name())
        .collect::<Vec<_>>()
        .join("+");
    if let Some(xdo) = find_tool_binary(&[], &["xdotool"]) {
        let st = Command::new(&xdo)
            .args(["key", "--clearmodifiers", &xdo_combo])
            .status()?;
        if !st.success() {
            return Err(ExoError::InvalidInput(format!(
                "xdotool key '{xdo_combo}' failed"
            )));
        }
        return Ok(format!("hotkey:{combo}:xdotool"));
    }
    if let Some(ydo) = find_tool_binary(&[], &["ydotool"]) {
        // Basic ydotool fallback
        let st = Command::new(&ydo).args(["key", &xdo_combo]).status()?;
        if !st.success() {
            return Err(ExoError::InvalidInput(format!(
                "ydotool key '{combo}' failed"
            )));
        }
        return Ok(format!("hotkey:{combo}:ydotool"));
    }
    Err(ExoError::NotFound(
        "No Linux hotkey injector found. Install `xdotool` (X11) or `ydotool` (Wayland)."
            .to_string(),
    ))
}

/// `es,en` as tesseract calls them: `spa+eng`.
fn tesseract_langs(asked: &str) -> String {
    let names: Vec<String> = asked
        .split([',', '+', ' '])
        .map(primary_lang)
        .filter(|l| !l.is_empty() && l != "auto")
        .map(|l| match l.as_str() {
            "es" => "spa".to_string(),
            "en" => "eng".to_string(),
            "pt" => "por".to_string(),
            "fr" => "fra".to_string(),
            "de" => "deu".to_string(),
            "it" => "ita".to_string(),
            _ => l,
        })
        .collect();
    names.join("+")
}

fn linux_run_ocr(
    window_title: Option<&str>,
    lang: Option<&str>,
    limit: usize,
) -> Result<OcrObserveReport> {
    let started = Instant::now();
    let tesseract = find_tool_binary(&["TOTALCONTROLLER_TESSERACT_BIN"], &["tesseract"])
        .ok_or_else(|| {
            ExoError::NotFound(
                "tesseract not found in PATH; install `tesseract-ocr` for Linux OCR".to_string(),
            )
        })?;

    let (source, origin_x, origin_y, img) = capture_surface_for_ocr(window_title)?;
    let mut png_bytes = Vec::new();
    let encoder = PngEncoder::new(&mut png_bytes);
    encoder
        .write_image(
            img.as_raw(),
            img.width(),
            img.height(),
            ColorType::Rgba8.into(),
        )
        .map_err(|e| ExoError::InvalidInput(format!("PNG encode for tesseract failed: {e}")))?;

    let langs = lang.map(tesseract_langs).filter(|l| !l.is_empty());
    let mut child = Command::new(&tesseract)
        .args(["stdin", "stdout", "--psm", "6"])
        .args(langs.iter().flat_map(|l| ["-l", l.as_str()]))
        .arg("tsv")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&png_bytes);
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        let stderr = redact_secrets(&String::from_utf8_lossy(&output.stderr));
        return Err(ExoError::InvalidInput(format!(
            "tesseract OCR failed: {}",
            stderr.trim()
        )));
    }

    let tsv = String::from_utf8_lossy(&output.stdout);
    let surface = VirtualScreen {
        x: origin_x,
        y: origin_y,
        w: img.width().max(1) as i32,
        h: img.height().max(1) as i32,
    };
    record_capture_surface(surface);
    let all_targets = parse_tesseract_tsv(&tsv, origin_x, origin_y, surface);
    let language = langs.unwrap_or_else(|| "tesseract".to_string());
    store_ocr_targets(&source, &language, all_targets.clone());

    let cap = limit.clamp(1, MAX_OCR_LINES);
    let total_lines = all_targets.len();
    let targets = all_targets.into_iter().take(cap).collect::<Vec<_>>();

    Ok(OcrObserveReport {
        source,
        language,
        missing: Vec::new(),
        total_lines,
        returned: targets.len(),
        observe_ms: started.elapsed().as_millis() as u64,
        targets,
    })
}

fn linux_play_wav_bytes(wav_bytes: &'static [u8]) {
    let player = find_tool_binary(&[], &["pw-play"])
        .map(|p| (p, vec!["-".to_string()]))
        .or_else(|| {
            find_tool_binary(&[], &["aplay"]).map(|p| (p, vec!["-q".to_string(), "-".to_string()]))
        });
    let Some((bin, args)) = player else {
        return;
    };
    let _ = thread::Builder::new()
        .name("tca-linux-audio".to_string())
        .spawn(move || {
            if let Ok(mut child) = Command::new(bin)
                .args(&args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(wav_bytes);
                }
                let _ = child.wait();
            }
        });
}

impl PlatformBackend for LinuxBackend {
    fn list_windows(&self) -> Vec<WindowInfo> {
        linux_list_windows()
    }

    fn inspect_accessibility_tree(
        &self,
        title_query: Option<&str>,
        max_nodes: usize,
    ) -> Result<UiaObserveReport> {
        linux_inspect_atspi(title_query, max_nodes)
    }

    fn execute_accessibility_pattern(
        &self,
        ref_id: &str,
        op: &str,
        value: Option<&str>,
    ) -> Result<String> {
        linux_execute_atspi_pattern(ref_id, op, value)
    }

    fn inject_click(
        &self,
        x: i32,
        y: i32,
        button: &str,
        kill_switch: &KillSwitch,
    ) -> Result<String> {
        linux_inject_click(x, y, button, kill_switch)
    }

    fn inject_type(&self, text: &str, kill_switch: &KillSwitch) -> Result<String> {
        linux_inject_type(text, kill_switch)
    }

    fn inject_hotkey(&self, combo: &str) -> Result<String> {
        linux_inject_hotkey(combo)
    }

    fn capture_screen(
        &self,
        paths: &ControlPaths,
        opts: &CaptureOptions<'_>,
    ) -> Result<CaptureReport> {
        capture_screen_with_options(paths, opts)
    }

    fn run_ocr(
        &self,
        window_title: Option<&str>,
        lang: Option<&str>,
        limit: usize,
    ) -> Result<OcrObserveReport> {
        linux_run_ocr(window_title, lang, limit)
    }

    fn poll_killswitch(&self, kill_switch: &KillSwitch) -> bool {
        kill_switch.is_aborted()
    }

    fn play_wav_bytes(&self, wav_bytes: &'static [u8]) {
        linux_play_wav_bytes(wav_bytes);
    }
}
