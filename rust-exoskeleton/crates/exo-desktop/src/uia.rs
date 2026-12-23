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
use uiautomation::types::{ControlType, Handle, Point, TreeScope, UIProperty};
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

/// Gives a control the reference it already had, so one that the model remembers never comes to mean
/// another control. New ones get numbers not used before in the same window.
#[cfg(windows)]
pub(crate) struct RefNames {
    known: HashMap<Vec<i32>, String>,
    next: usize,
}

#[cfg(windows)]
impl RefNames {
    pub(crate) fn for_window(hwnd: isize) -> Self {
        let before = active_uia_targets_map();
        let same_window = before.values().filter(|t| t.hwnd == hwnd);
        let next = same_window.clone().map(|t| t.number()).max().unwrap_or(0) + 1;
        Self {
            known: same_window
                .filter(|t| !t.runtime_id.is_empty())
                .map(|t| (t.runtime_id.clone(), t.ref_id.clone()))
                .collect(),
            next,
        }
    }

    pub(crate) fn name(&mut self, runtime_id: &[i32]) -> String {
        self.known.remove(runtime_id).unwrap_or_else(|| {
            self.next += 1;
            format!("e{}", self.next - 1)
        })
    }
}

#[cfg(windows)]
impl CachedUiaTarget {
    fn number(&self) -> usize {
        self.ref_id.trim_start_matches('e').parse().unwrap_or(0)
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

/// What identifies a control: both when it was observed and when it is about to be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiaIdentity {
    pub runtime_id: Vec<i32>,
    pub control_type: String,
    pub automation_id: Option<String>,
    pub name: String,
}

/// Finds the one live control that is the observed one, or refuses.
///
/// The runtime id decides when there is one: a look-alike (the next row's "Delete") never replaces
/// a control that is gone. Type, automation id and label must still agree, because lists recycle
/// controls and a "Play" button may have become "Pause".
pub fn resolve_uia_target(
    target: &CachedUiaTarget,
    live: &[UiaIdentity],
) -> std::result::Result<usize, String> {
    let label = format!("Element #{} ('{}')", target.ref_id, target.name);
    let has_id = !target.runtime_id.is_empty();
    let same = |c: &UiaIdentity| {
        // Editable controls may expose their content as the name.
        let content_as_name = has_id
            && matches!(
                target.control_type.as_str(),
                "Edit" | "Document" | "ComboBox"
            );
        c.control_type == target.control_type
            && c.automation_id == target.automation_id
            && (c.name == target.name || content_as_name)
    };
    let pool: Vec<usize> = (0..live.len())
        .filter(|&i| !has_id || live[i].runtime_id == target.runtime_id)
        .collect();
    let matches: Vec<usize> = pool.iter().copied().filter(|&i| same(&live[i])).collect();
    match (matches.as_slice(), pool.as_slice()) {
        ([only], _) => Ok(*only),
        ([], [now, ..]) if has_id => Err(format!(
            "{label} is now '{}'; re-run tca_screen_observe",
            live[*now].name
        )),
        ([], _) => Err(format!("{label} disappeared; re-run tca_screen_observe")),
        (many, _) => Err(format!(
            "{label} is ambiguous: {} identical controls and no id to tell them apart. Nothing was done.",
            many.len()
        )),
    }
}

impl UiaElementNode {
    /// One line: reference, type, name, value, what can be done and where its centre is.
    pub fn line(&self) -> String {
        let mut line = format!("#{} {} \"{}\"", self.ref_id, self.control_type, self.name);
        if let Some(value) = self.value_preview.as_ref().filter(|v| **v != self.name) {
            line.push_str(&format!(" = \"{value}\""));
        }
        if !self.patterns.is_empty() {
            line.push_str(&format!(" [{}]", self.patterns.join(",")));
        }
        if !self.enabled {
            line.push_str(" disabled");
        }
        line.push_str(&format!(" @{},{}", self.x, self.y));
        line
    }
}

/// What is different in a window after an action.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UiaChanges {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub appeared: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gone: Vec<String>,
}

pub fn compare_uia(before: &UiaObserveReport, after: &UiaObserveReport) -> UiaChanges {
    const MOST: usize = 25;
    let old: HashMap<&str, &UiaElementNode> = before
        .elements
        .iter()
        .map(|e| (e.ref_id.as_str(), e))
        .collect();
    let now: Vec<&str> = after.elements.iter().map(|e| e.ref_id.as_str()).collect();
    let mut changes = UiaChanges::default();
    for element in &after.elements {
        match old.get(element.ref_id.as_str()) {
            None => changes.appeared.push(element.line()),
            Some(was)
                if was.name != element.name
                    || was.value_preview != element.value_preview
                    || was.enabled != element.enabled =>
            {
                changes.changed.push(element.line());
            }
            _ => {}
        }
    }
    // The list may have been cut short, and then absence says nothing.
    if !after.truncated {
        changes.gone = before
            .elements
            .iter()
            .filter(|e| !now.contains(&e.ref_id.as_str()))
            .map(|e| format!("#{} \"{}\"", e.ref_id, e.name))
            .collect();
    }
    for list in [
        &mut changes.appeared,
        &mut changes.changed,
        &mut changes.gone,
    ] {
        let more = list.len().saturating_sub(MOST);
        if more > 0 {
            list.truncate(MOST);
            list.push(format!("and {more} more"));
        }
    }
    changes
}

/// Name of whatever is at a point of the screen.
#[cfg(windows)]
pub fn label_at(x: i32, y: i32) -> Option<String> {
    let automation = UIAutomation::new().ok()?;
    automation
        .element_from_point(Point::new(x, y))
        .ok()?
        .get_name()
        .ok()
}

#[cfg(not(windows))]
pub fn label_at(_x: i32, _y: i32) -> Option<String> {
    None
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

/// Everything that is read of each control. Asked for once for the whole window, instead of a
/// question to the other program for each value.
#[cfg(windows)]
const CACHED: &[UIProperty] = &[
    UIProperty::RuntimeId,
    UIProperty::Name,
    UIProperty::ControlType,
    UIProperty::AutomationId,
    UIProperty::IsOffscreen,
    UIProperty::IsEnabled,
    UIProperty::IsPassword,
    UIProperty::BoundingRectangle,
    UIProperty::ValueValue,
    UIProperty::IsInvokePatternAvailable,
    UIProperty::IsValuePatternAvailable,
    UIProperty::IsTogglePatternAvailable,
    UIProperty::IsSelectionItemPatternAvailable,
    UIProperty::IsExpandCollapsePatternAvailable,
];

#[cfg(windows)]
fn cached_flag(el: &UIElement, property: UIProperty) -> bool {
    el.get_cached_property_value(property)
        .ok()
        .and_then(|v| v.try_into().ok())
        .unwrap_or(false)
}

#[cfg(windows)]
fn cached_patterns_and_value(el: &UIElement) -> (Vec<String>, Option<String>) {
    let patterns = [
        ("invoke", UIProperty::IsInvokePatternAvailable),
        ("value", UIProperty::IsValuePatternAvailable),
        ("toggle", UIProperty::IsTogglePatternAvailable),
        ("select", UIProperty::IsSelectionItemPatternAvailable),
        (
            "expand-collapse",
            UIProperty::IsExpandCollapsePatternAvailable,
        ),
    ]
    .into_iter()
    .filter(|(_, property)| cached_flag(el, *property))
    .map(|(name, _)| name.to_string())
    .collect::<Vec<_>>();
    let value = patterns
        .iter()
        .any(|p| p == "value")
        .then(|| {
            el.get_cached_property_value(UIProperty::ValueValue)
                .ok()?
                .get_string()
                .ok()
        })
        .flatten()
        .filter(|v| !v.trim().is_empty() && !el.is_cached_password().unwrap_or(false))
        .map(|v| redact_secrets(v.trim()).chars().take(60).collect());
    (patterns, value)
}

#[cfg(windows)]
fn identity(
    runtime_id: Vec<i32>,
    control_type: Option<ControlType>,
    automation_id: Option<String>,
    name: Option<String>,
) -> UiaIdentity {
    let control_type = control_type.map_or_else(|| "Unknown".to_string(), |ct| format!("{ct:?}"));
    let automation_id = automation_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let raw_name = name.unwrap_or_default();
    let name = if raw_name.trim().is_empty() {
        automation_id
            .clone()
            .unwrap_or_else(|| format!("<unnamed:{control_type}>"))
    } else {
        redact_secrets(raw_name.trim()).chars().take(100).collect()
    };
    UiaIdentity {
        runtime_id,
        control_type,
        automation_id,
        name,
    }
}

#[cfg(windows)]
fn read_identity(el: &UIElement) -> UiaIdentity {
    identity(
        el.get_runtime_id().unwrap_or_default(),
        el.get_control_type().ok(),
        el.get_automation_id().ok(),
        el.get_name().ok(),
    )
}

#[cfg(windows)]
fn cached_identity(el: &UIElement) -> UiaIdentity {
    identity(
        el.get_runtime_id().unwrap_or_default(),
        el.get_cached_control_type().ok(),
        el.get_cached_automation_id().ok(),
        el.get_cached_name().ok(),
    )
}

/// Finds the live element behind an observed reference, or refuses.
#[cfg(windows)]
fn find_live_element(target: &CachedUiaTarget) -> Result<UIElement> {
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
    let mut all = root
        .find_all(TreeScope::Descendants, &cond)
        .map_err(|e| ExoError::InvalidInput(format!("UIAutomation find_all failed: {e}")))?;
    if !target.runtime_id.is_empty() {
        all.retain(|el| el.get_runtime_id().is_ok_and(|id| id == target.runtime_id));
    }
    let live: Vec<UiaIdentity> = all.iter().map(read_identity).collect();
    let index = resolve_uia_target(target, &live).map_err(ExoError::NotFound)?;
    Ok(all.swap_remove(index))
}

/// Where the observed control is right now: `(center_x, center_y, w, h)`.
#[cfg(windows)]
pub(crate) fn live_target_rect(target: &CachedUiaTarget) -> Result<(i32, i32, i32, i32)> {
    let el = find_live_element(target)?;
    let hidden = || {
        ExoError::NotFound(format!(
            "Element #{} ('{}') is no longer visible; re-run tca_screen_observe",
            target.ref_id, target.name
        ))
    };
    if el.is_offscreen().unwrap_or(false) {
        return Err(hidden());
    }
    let rect = el.get_bounding_rectangle().map_err(|_| hidden())?;
    let (w, h) = (rect.get_width(), rect.get_height());
    if w <= 0 || h <= 0 {
        return Err(hidden());
    }
    Ok((rect.get_left() + w / 2, rect.get_top() + h / 2, w, h))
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

    let failed = |e| ExoError::InvalidInput(format!("UIAutomation could not read the window: {e}"));
    let request = automation.create_cache_request().map_err(failed)?;
    for property in CACHED {
        request.add_property(*property).map_err(failed)?;
    }
    let all = root
        .find_all_build_cache(TreeScope::Descendants, &cond, &request)
        .map_err(failed)?;
    let mut names = RefNames::for_window(win.hwnd);

    let total_scanned = all.len();
    let mut elements = Vec::with_capacity(cap.min(total_scanned));
    let mut cache_map = HashMap::with_capacity(cap.min(total_scanned));
    let mut truncated = false;

    for el in all {
        if elements.len() >= cap {
            truncated = true;
            break;
        }
        if el.is_cached_offscreen().unwrap_or(false) {
            continue;
        }
        let Ok(rect) = el.get_cached_bounding_rectangle() else {
            continue;
        };
        let w = rect.get_width();
        let h = rect.get_height();
        if w <= 0 || h <= 0 {
            continue;
        }

        let UiaIdentity {
            runtime_id,
            control_type,
            automation_id,
            name: clean_name,
        } = cached_identity(&el);
        let unnamed = clean_name.starts_with("<unnamed:");

        let (patterns, value_preview) = cached_patterns_and_value(&el);

        if unnamed
            && automation_id.is_none()
            && (patterns.is_empty() || !is_interactive_control_type(&control_type))
        {
            continue;
        }

        let cx = rect.get_left() + w / 2;
        let cy = rect.get_top() + h / 2;
        let norm_x = normalize_coord(cx, screen.x, screen.w);
        let norm_y = normalize_coord(cy, screen.y, screen.h);
        let enabled = el.is_cached_enabled().unwrap_or(true);
        let index = elements.len() + 1;
        let ref_id = names.name(&runtime_id);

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

    let matched = find_live_element(&target)?;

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

#[cfg(test)]
mod identity_tests {
    use super::*;

    fn live(rid: &[i32], ct: &str, aid: Option<&str>, name: &str) -> UiaIdentity {
        UiaIdentity {
            runtime_id: rid.to_vec(),
            control_type: ct.to_string(),
            automation_id: aid.map(ToString::to_string),
            name: name.to_string(),
        }
    }

    fn observed(id: &UiaIdentity) -> CachedUiaTarget {
        CachedUiaTarget {
            ref_id: "e1".to_string(),
            index: 1,
            hwnd: 1,
            runtime_id: id.runtime_id.clone(),
            control_type: id.control_type.clone(),
            name: id.name.clone(),
            automation_id: id.automation_id.clone(),
            patterns: Vec::new(),
            x: 0,
            y: 0,
            w: 1,
            h: 1,
            norm_x: 0,
            norm_y: 0,
        }
    }

    #[test]
    fn picks_the_observed_row_among_identical_buttons() {
        let rows: Vec<_> = (0..5)
            .map(|i| live(&[42, i], "Button", Some("del"), "Delete"))
            .collect();
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(resolve_uia_target(&observed(row), &rows), Ok(i));
        }
    }

    #[test]
    fn never_falls_back_to_a_lookalike_when_the_control_is_gone() {
        let rows = [
            live(&[42, 1], "Button", Some("del"), "Delete"),
            live(&[42, 2], "Button", Some("del"), "Delete"),
        ];
        let err = resolve_uia_target(&observed(&rows[0]), &rows[1..]).expect_err("gone");
        assert!(err.contains("disappeared"), "{err}");
    }

    #[test]
    fn refuses_a_recycled_or_relabelled_control() {
        let play = live(&[42, 1], "Button", None, "Play");
        let pause = live(&[42, 1], "Button", None, "Pause");
        let err = resolve_uia_target(&observed(&play), &[pause]).expect_err("relabelled");
        assert!(err.contains("Pause"), "{err}");

        let field = live(&[42, 3], "Edit", Some("q"), "old text");
        let typed = live(&[42, 3], "Edit", Some("q"), "new text");
        assert_eq!(resolve_uia_target(&observed(&field), &[typed]), Ok(0));
    }

    #[test]
    fn without_a_runtime_id_only_a_unique_match_is_accepted() {
        let ok = live(&[], "Button", None, "OK");
        let other = live(&[], "Button", Some("x"), "OK");
        assert_eq!(
            resolve_uia_target(&observed(&ok), &[other, ok.clone()]),
            Ok(1)
        );
        let err = resolve_uia_target(&observed(&ok), &[ok.clone(), ok.clone()]).expect_err("two");
        assert!(err.contains("ambiguous"), "{err}");
    }
}
