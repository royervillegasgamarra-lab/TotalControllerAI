use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::time::Instant;

#[cfg(windows)]
use exo_core::ExoError;
use exo_core::Result;
use exo_core::config::ControlPaths;
#[cfg(windows)]
use exo_core::privacy::redact_secrets;
use serde::{Deserialize, Serialize};
#[cfg(windows)]
use uiautomation::patterns::{
    UIExpandCollapsePattern, UIInvokePattern, UISelectionItemPattern, UITogglePattern,
    UIValuePattern,
};
#[cfg(windows)]
use uiautomation::types::{Handle, TreeScope};
#[cfg(windows)]
use uiautomation::{UIAutomation, UIElement};

use crate::dpi_win32::WindowInfo;
#[cfg(windows)]
use crate::dpi_win32::{
    find_window, init_dpi_awareness, normalize_coord, virtual_screen_bounds, wake_chromium_uia,
};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiaElementNode {
    pub ref_id: String,
    pub index: usize,
    pub control_type: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_preview: Option<String>,
    pub patterns: Vec<String>,
    pub enabled: bool,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub norm_x: i32,
    pub norm_y: i32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiaObserveReport {
    pub found: bool,
    pub dpi_aware_v2: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowInfo>,
    pub total_scanned: usize,
    pub truncated: bool,
    pub observe_ms: u64,
    pub elements: Vec<UiaElementNode>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CachedUiaTarget {
    pub ref_id: String,
    pub index: usize,
    pub hwnd: isize,
    pub runtime_id: Vec<i32>,
    pub control_type: String,
    pub name: String,
    pub automation_id: Option<String>,
    pub patterns: Vec<String>,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub norm_x: i32,
    pub norm_y: i32,
}

pub const UIA_SNAPSHOT_TTL_MS: u64 = 60_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedUiaSnapshot {
    pub captured_at_unix_ms: u64,
    pub window_hwnd: isize,
    pub targets: HashMap<String, CachedUiaTarget>,
}

struct MemoryUiaCache {
    captured_at_unix_ms: u64,
    targets: HashMap<String, CachedUiaTarget>,
}

static LAST_UIA_TARGETS: OnceLock<Mutex<MemoryUiaCache>> = OnceLock::new();

fn snapshot_store() -> &'static Mutex<MemoryUiaCache> {
    LAST_UIA_TARGETS.get_or_init(|| {
        Mutex::new(MemoryUiaCache {
            captured_at_unix_ms: 0,
            targets: HashMap::new(),
        })
    })
}

pub fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn default_uia_snapshot_path() -> PathBuf {
    ControlPaths::from_env()
        .memory_dir
        .join("last-uia-snapshot.json")
}

pub fn save_uia_snapshot_to_file(
    path: &Path,
    window_hwnd: isize,
    targets: &HashMap<String, CachedUiaTarget>,
    captured_at_unix_ms: u64,
) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let payload = PersistedUiaSnapshot {
        captured_at_unix_ms,
        window_hwnd,
        targets: targets.clone(),
    };
    if let Ok(raw) = serde_json::to_string_pretty(&payload) {
        let _ = fs::write(path, raw);
    }
}

pub fn load_uia_snapshot_from_file(
    path: &Path,
    now_unix_ms: u64,
    ttl_ms: u64,
) -> Option<(u64, HashMap<String, CachedUiaTarget>)> {
    let raw = fs::read_to_string(path).ok()?;
    let parsed: PersistedUiaSnapshot = serde_json::from_str(&raw).ok()?;
    if now_unix_ms.saturating_sub(parsed.captured_at_unix_ms) <= ttl_ms {
        Some((parsed.captured_at_unix_ms, parsed.targets))
    } else {
        None
    }
}

pub(crate) fn store_uia_snapshot(window_hwnd: isize, cache_map: HashMap<String, CachedUiaTarget>) {
    let now_ms = current_unix_ms();
    save_uia_snapshot_to_file(
        &default_uia_snapshot_path(),
        window_hwnd,
        &cache_map,
        now_ms,
    );
    if let Ok(mut guard) = snapshot_store().lock() {
        guard.captured_at_unix_ms = now_ms;
        guard.targets = cache_map;
    }
}

fn active_uia_targets_map() -> HashMap<String, CachedUiaTarget> {
    let now = current_unix_ms();
    let Ok(mut guard) = snapshot_store().lock() else {
        return HashMap::new();
    };
    if !guard.targets.is_empty()
        && now.saturating_sub(guard.captured_at_unix_ms) <= UIA_SNAPSHOT_TTL_MS
    {
        return guard.targets.clone();
    }
    if let Some((disk_ts, disk_targets)) =
        load_uia_snapshot_from_file(&default_uia_snapshot_path(), now, UIA_SNAPSHOT_TTL_MS)
    {
        guard.captured_at_unix_ms = disk_ts;
        guard.targets = disk_targets.clone();
        return disk_targets;
    }
    guard.targets.clear();
    HashMap::new()
}

pub fn lookup_cached_uia_target(ref_id: &str) -> Option<CachedUiaTarget> {
    let key = ref_id.trim().trim_start_matches('#').to_ascii_lowercase();
    active_uia_targets_map().get(&key).cloned()
}

pub fn latest_cached_uia_targets_for_hwnd(hwnd: Option<isize>) -> Vec<CachedUiaTarget> {
    let map = active_uia_targets_map();
    let mut list: Vec<CachedUiaTarget> = map
        .values()
        .filter(|t| hwnd.is_none_or(|h| t.hwnd == h))
        .cloned()
        .collect();
    list.sort_by_key(|t| t.index);
    list
}

#[cfg(windows)]
fn is_interactive_control_type(ct: &str) -> bool {
    matches!(
        ct,
        "Button"
            | "Edit"
            | "CheckBox"
            | "RadioButton"
            | "ComboBox"
            | "MenuItem"
            | "TabItem"
            | "Hyperlink"
            | "ListItem"
            | "TreeItem"
            | "Slider"
            | "SplitButton"
            | "Document"
    )
}

#[cfg(windows)]
fn detect_patterns_and_value(el: &UIElement) -> (Vec<String>, Option<String>) {
    let mut patterns = Vec::new();
    let mut value_preview = None;

    if el.get_pattern::<UIInvokePattern>().is_ok() {
        patterns.push("invoke".to_string());
    }
    if let Ok(vp) = el.get_pattern::<UIValuePattern>() {
        patterns.push("value".to_string());
        if let Ok(v) = vp.get_value() {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                let clean: String = redact_secrets(trimmed).chars().take(60).collect();
                value_preview = Some(clean);
            }
        }
    }
    if el.get_pattern::<UITogglePattern>().is_ok() {
        patterns.push("toggle".to_string());
    }
    if el.get_pattern::<UISelectionItemPattern>().is_ok() {
        patterns.push("select".to_string());
    }
    if el.get_pattern::<UIExpandCollapsePattern>().is_ok() {
        patterns.push("expand-collapse".to_string());
    }
    (patterns, value_preview)
}

#[cfg(windows)]
pub(crate) fn inspect_window_uia_win32(
    title_query: Option<&str>,
    max_nodes: usize,
) -> Result<UiaObserveReport> {
    let started = Instant::now();
    let dpi_aware_v2 = init_dpi_awareness();
    let screen = virtual_screen_bounds();
    let cap = max_nodes.clamp(5, 120);

    let Some(win) = find_window(title_query) else {
        return Ok(UiaObserveReport {
            found: false,
            dpi_aware_v2,
            window: None,
            total_scanned: 0,
            truncated: false,
            observe_ms: started.elapsed().as_millis() as u64,
            elements: Vec::new(),
        });
    };

    wake_chromium_uia(win.hwnd);

    let automation = UIAutomation::new()
        .map_err(|e| ExoError::InvalidInput(format!("UIAutomation init failed: {e}")))?;
    let root = automation
        .element_from_handle(Handle::from(win.hwnd))
        .map_err(|e| ExoError::InvalidInput(format!("UIAutomation handle lookup failed: {e}")))?;
    let cond = automation
        .create_true_condition()
        .map_err(|e| ExoError::InvalidInput(format!("UIAutomation condition failed: {e}")))?;

    let all = root
        .find_all(TreeScope::Descendants, &cond)
        .map_err(|e| ExoError::InvalidInput(format!("UIAutomation find_all failed: {e}")))?;

    let total_scanned = all.len();
    let mut elements = Vec::with_capacity(cap.min(total_scanned));
    let mut cache_map = HashMap::with_capacity(cap.min(total_scanned));
    let mut truncated = false;

    for el in all {
        if elements.len() >= cap {
            truncated = true;
            break;
        }
        if el.is_offscreen().unwrap_or(false) {
            continue;
        }
        let Ok(rect) = el.get_bounding_rectangle() else {
            continue;
        };
        let w = rect.get_width();
        let h = rect.get_height();
        if w <= 0 || h <= 0 {
            continue;
        }

        let control_type = el
            .get_control_type()
            .map(|ct| format!("{ct:?}"))
            .unwrap_or_else(|_| "Unknown".to_string());
        let name = el.get_name().unwrap_or_default().trim().to_string();
        let automation_id = el
            .get_automation_id()
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let (patterns, value_preview) = detect_patterns_and_value(&el);

        if name.is_empty()
            && automation_id.is_none()
            && (patterns.is_empty() || !is_interactive_control_type(&control_type))
        {
            continue;
        }

        let cx = rect.get_left() + w / 2;
        let cy = rect.get_top() + h / 2;
        let norm_x = normalize_coord(cx, screen.x, screen.w);
        let norm_y = normalize_coord(cy, screen.y, screen.h);
        let enabled = el.is_enabled().unwrap_or(true);
        let clean_name: String = if name.is_empty() {
            automation_id
                .clone()
                .unwrap_or_else(|| format!("<unnamed:{control_type}>"))
        } else {
            redact_secrets(&name).chars().take(100).collect()
        };

        let index = elements.len() + 1;
        let ref_id = format!("e{index}");
        let runtime_id = el.get_runtime_id().unwrap_or_default();

        cache_map.insert(
            ref_id.clone(),
            CachedUiaTarget {
                ref_id: ref_id.clone(),
                index,
                hwnd: win.hwnd,
                runtime_id,
                control_type: control_type.clone(),
                name: clean_name.clone(),
                automation_id: automation_id.clone(),
                patterns: patterns.clone(),
                x: cx,
                y: cy,
                w,
                h,
                norm_x,
                norm_y,
            },
        );

        elements.push(UiaElementNode {
            ref_id,
            index,
            control_type,
            name: clean_name,
            automation_id,
            value_preview,
            patterns,
            enabled,
            x: cx,
            y: cy,
            w,
            h,
            norm_x,
            norm_y,
        });
    }

    store_uia_snapshot(win.hwnd, cache_map);

    Ok(UiaObserveReport {
        found: true,
        dpi_aware_v2,
        window: Some(win),
        total_scanned,
        truncated,
        observe_ms: started.elapsed().as_millis() as u64,
        elements,
    })
}

#[cfg(windows)]
pub(crate) fn execute_uia_pattern_win32(
    ref_id: &str,
    op: &str,
    value: Option<&str>,
) -> Result<String> {
    init_dpi_awareness();
    let target = lookup_cached_uia_target(ref_id).ok_or_else(|| {
        ExoError::NotFound(format!(
            "UIA reference '{ref_id}' not found in active snapshot; call tca_screen_observe first"
        ))
    })?;

    wake_chromium_uia(target.hwnd);

    let automation = UIAutomation::new()
        .map_err(|e| ExoError::InvalidInput(format!("UIAutomation init failed: {e}")))?;
    let root = automation
        .element_from_handle(Handle::from(target.hwnd))
        .map_err(|e| {
            ExoError::InvalidInput(format!("Target window handle no longer valid: {e}"))
        })?;
    let cond = automation
        .create_true_condition()
        .map_err(|e| ExoError::InvalidInput(format!("UIAutomation condition failed: {e}")))?;
    let all = root
        .find_all(TreeScope::Descendants, &cond)
        .map_err(|e| ExoError::InvalidInput(format!("UIAutomation find_all failed: {e}")))?;

    let matched = all
        .into_iter()
        .find(|el| {
            if !target.runtime_id.is_empty()
                && let Ok(rid) = el.get_runtime_id()
                && rid == target.runtime_id
            {
                return true;
            }
            let aid_ok = match &target.automation_id {
                Some(expected_aid) => el
                    .get_automation_id()
                    .ok()
                    .is_some_and(|a| a.trim() == expected_aid),
                None => false,
            };
            if aid_ok {
                return true;
            }
            let name = el.get_name().unwrap_or_default();
            let ct = el
                .get_control_type()
                .map(|c| format!("{c:?}"))
                .unwrap_or_default();
            !target.name.starts_with("<unnamed:")
                && name.trim() == target.name
                && ct == target.control_type
        })
        .ok_or_else(|| {
            ExoError::NotFound(format!(
                "Element #{} ('{}') disappeared or changed; re-run tca_screen_observe",
                target.ref_id, target.name
            ))
        })?;

    let op_norm = op.trim().to_ascii_lowercase();
    match op_norm.as_str() {
        "invoke" | "click" => {
            if let Ok(inv) = matched.get_pattern::<UIInvokePattern>() {
                inv.invoke()
                    .map_err(|e| ExoError::InvalidInput(format!("UIInvokePattern failed: {e}")))?;
                Ok(format!("uia.invoke:#{}:{}", target.ref_id, target.name))
            } else if let Ok(tog) = matched.get_pattern::<UITogglePattern>() {
                tog.toggle()
                    .map_err(|e| ExoError::InvalidInput(format!("UITogglePattern failed: {e}")))?;
                Ok(format!("uia.toggle:#{}:{}", target.ref_id, target.name))
            } else if let Ok(sel) = matched.get_pattern::<UISelectionItemPattern>() {
                sel.select().map_err(|e| {
                    ExoError::InvalidInput(format!("UISelectionItemPattern failed: {e}"))
                })?;
                Ok(format!("uia.select:#{}:{}", target.ref_id, target.name))
            } else {
                Err(ExoError::InvalidInput(format!(
                    "Element #{} ('{}') does not expose Invoke/Toggle/SelectionItem COM pattern; use --mode drive click",
                    target.ref_id, target.name
                )))
            }
        }
        "set-value" | "value" | "type" => {
            let text = value.unwrap_or("");
            let vp = matched.get_pattern::<UIValuePattern>().map_err(|_| {
                ExoError::InvalidInput(format!(
                    "Element #{} ('{}') does not expose UIValuePattern",
                    target.ref_id, target.name
                ))
            })?;
            if vp.is_readonly().unwrap_or(false) {
                return Err(ExoError::InvalidInput(format!(
                    "Element #{} ('{}') is read-only",
                    target.ref_id, target.name
                )));
            }
            vp.set_value(text).map_err(|e| {
                ExoError::InvalidInput(format!("UIValuePattern::set_value failed: {e}"))
            })?;
            Ok(format!(
                "uia.set_value:#{}:{} ({} chars)",
                target.ref_id,
                target.name,
                text.chars().count()
            ))
        }
        "toggle" => {
            let tog = matched.get_pattern::<UITogglePattern>().map_err(|_| {
                ExoError::InvalidInput(format!(
                    "Element #{} ('{}') does not expose UITogglePattern",
                    target.ref_id, target.name
                ))
            })?;
            tog.toggle()
                .map_err(|e| ExoError::InvalidInput(format!("UITogglePattern failed: {e}")))?;
            Ok(format!("uia.toggle:#{}:{}", target.ref_id, target.name))
        }
        "select" => {
            let sel = matched
                .get_pattern::<UISelectionItemPattern>()
                .map_err(|_| {
                    ExoError::InvalidInput(format!(
                        "Element #{} ('{}') does not expose UISelectionItemPattern",
                        target.ref_id, target.name
                    ))
                })?;
            sel.select().map_err(|e| {
                ExoError::InvalidInput(format!("UISelectionItemPattern failed: {e}"))
            })?;
            Ok(format!("uia.select:#{}:{}", target.ref_id, target.name))
        }
        "expand" => {
            let ec = matched
                .get_pattern::<UIExpandCollapsePattern>()
                .map_err(|_| {
                    ExoError::InvalidInput(format!(
                        "Element #{} ('{}') does not expose UIExpandCollapsePattern",
                        target.ref_id, target.name
                    ))
                })?;
            ec.expand().map_err(|e| {
                ExoError::InvalidInput(format!("UIExpandCollapsePattern::expand failed: {e}"))
            })?;
            Ok(format!("uia.expand:#{}:{}", target.ref_id, target.name))
        }
        "collapse" => {
            let ec = matched
                .get_pattern::<UIExpandCollapsePattern>()
                .map_err(|_| {
                    ExoError::InvalidInput(format!(
                        "Element #{} ('{}') does not expose UIExpandCollapsePattern",
                        target.ref_id, target.name
                    ))
                })?;
            ec.collapse().map_err(|e| {
                ExoError::InvalidInput(format!("UIExpandCollapsePattern::collapse failed: {e}"))
            })?;
            Ok(format!("uia.collapse:#{}:{}", target.ref_id, target.name))
        }
        "focus" => {
            matched
                .set_focus()
                .map_err(|e| ExoError::InvalidInput(format!("UIElement::set_focus failed: {e}")))?;
            Ok(format!("uia.focus:#{}:{}", target.ref_id, target.name))
        }
        other => Err(ExoError::InvalidInput(format!(
            "Unsupported UIA pattern op '{other}'. Supported: invoke, set-value, toggle, select, expand, collapse, focus"
        ))),
    }
}

/// Inspects the active or title-matched accessibility tree (`#e1..#eN`):
/// COM UIA on Windows, AT-SPI2 over D-Bus on Linux.
pub fn inspect_window_uia(title_query: Option<&str>, max_nodes: usize) -> Result<UiaObserveReport> {
    crate::platform::current_backend().inspect_accessibility_tree(title_query, max_nodes)
}

/// Executes a background accessibility pattern (`invoke`, `set-value`, `toggle`, `select`, `expand`,
/// `collapse`, `focus`) on a previously observed `#eN` element without hijacking the cursor.
pub fn execute_uia_pattern_on_ref(ref_id: &str, op: &str, value: Option<&str>) -> Result<String> {
    crate::platform::current_backend().execute_accessibility_pattern(ref_id, op, value)
}
