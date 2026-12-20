// ShardX Launcher — Tauri backend.

#[cfg(not(all(target_os = "windows", target_arch = "x86_64")))]
compile_error!("ShardX Launcher supports only Windows x64 (x86_64-pc-windows-msvc)");

mod api;
mod browser_cdp;
mod cookies;
mod display_name;
mod display_order;
mod download;
mod errors;
mod extension_sync;
mod extensions;
mod fingerprint_identity;
mod fingerprints;
mod launch;
mod mcp_setup;
mod operations;
mod pixel_font_data;
mod portable_login;
mod process;
mod profile;
mod profile_backup;
mod protected_data;
mod proxy;
mod runtime;
mod settings;
mod startup_path;
mod store;
mod taskbar_icon;
mod template_validation;
mod trash;
mod window_sizing;
mod workspace_backup;

use anyhow::Context;
pub(crate) use fingerprint_identity::randomize_platform_version;
use serde_json::Value;

/// App handle set in `run()` setup; lets the axum API reach a webview window.
static APP_HANDLE: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();
static HOST_LOGICAL_PROCESSORS: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
static HOST_RAM_BUCKET_GB: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

pub fn app_handle() -> Option<&'static tauri::AppHandle> {
    APP_HANDLE.get()
}

/// Launcher's own webview window (for monitor queries); None when headless.
pub fn main_window() -> Option<tauri::WebviewWindow> {
    use tauri::Manager;
    let app = APP_HANDLE.get()?;
    app.get_webview_window("main")
        .or_else(|| app.webview_windows().into_values().next())
}

/// Invalidate the relevant UI data after a persisted store change.
pub fn notify_store_changed(kind: &str) {
    use tauri::Emitter;
    if let Some(w) = main_window() {
        let _ = w.emit("store-changed", kind);
    }
}

// ---- MCP installation ----

/// Download MCP server source into the portable app data directory.
#[tauri::command]
async fn mcp_install() -> Result<String, String> {
    mcp_setup::install_mcp()
        .await
        .map(|p| p.display().to_string())
        .map_err(|e| e.to_string())
}

// ---- Profiles ----

#[derive(serde::Serialize)]
struct ListedProfile {
    #[serde(flatten)]
    profile: profile::ProfileMeta,
    launch_blocker: Option<String>,
}

#[tauri::command]
async fn profile_list() -> Result<Vec<ListedProfile>, String> {
    tokio::task::spawn_blocking(|| -> anyhow::Result<_> {
        let _guard = process::lock_profile_resources()?;
        let profiles = display_order::sort_profiles(profile::list_all()?)?;
        let mut blockers = portable_login::launch_blockers(&store::config_root()?, &profiles);
        Ok(profiles
            .into_iter()
            .map(|profile| ListedProfile {
                launch_blocker: blockers.remove(&profile.id),
                profile,
            })
            .collect())
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
fn profile_move_order(
    id: String,
    anchor_id: Option<String>,
    placement: display_order::Placement,
) -> Result<(), String> {
    let profiles = profile::list_all().map_err(|e| e.to_string())?;
    if !profiles.iter().any(|profile| profile.id == id) {
        return Err("profile no longer exists".to_string());
    }
    let default_ids: Vec<String> = profiles.into_iter().map(|profile| profile.id).collect();
    display_order::move_profile(&default_ids, &id, anchor_id.as_deref(), placement)
        .map_err(|e| e.to_string())?;
    notify_store_changed("profiles");
    Ok(())
}

#[tauri::command]
fn profile_get(id: String) -> Result<Value, String> {
    let _resource_guard = process::lock_profile_resources().map_err(|e| e.to_string())?;
    profile::ensure_stopped(&id).map_err(|e| e.to_string())?;
    let mut stored = profile::load_raw(&id).map_err(|e| e.to_string())?;
    // Backfill gpu_preset_id for legacy profiles by matching webgl.renderer.
    if stored.meta.gpu_preset_id.is_none() {
        if let Some(gid) = infer_gpu_preset_id(&stored.config) {
            stored.meta.gpu_preset_id = Some(gid);
            let _ = profile::save_raw(&mut stored);
        }
    }
    let revision = profile::revision(&stored).map_err(|e| e.to_string())?;
    let mut value = serde_json::to_value(stored).map_err(|e| e.to_string())?;
    value["_revision"] = revision.into();
    if let Some(inline) = value
        .pointer_mut("/_meta/inline_proxy")
        .and_then(|value| value.as_object_mut())
    {
        inline.remove("username");
        inline.remove("password");
        inline.remove("credentials_protected");
    }
    Ok(value)
}

#[tauri::command]
fn profile_rename(id: String, name: String) -> Result<(), String> {
    let _resource_guard = process::lock_profile_resources().map_err(|e| e.to_string())?;
    profile::ensure_stopped(&id).map_err(|e| e.to_string())?;

    let mut stored = profile::load_raw(&id).map_err(|e| e.to_string())?;
    if stored.config.get("name").and_then(Value::as_str) == Some(name.as_str()) {
        return Ok(());
    }
    let name = display_name::normalize(&name).map_err(|e| e.to_string())?;
    stored
        .config
        .insert("name".into(), Value::String(name.to_string()));
    profile::save_raw(&mut stored).map_err(|e| e.to_string())?;
    notify_store_changed("profiles");
    Ok(())
}

#[tauri::command]
async fn profile_set_notes(id: String, notes: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || profile::set_notes(&id, notes))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
fn profile_set_taskbar_label(id: String, label: String) -> Result<(), String> {
    let _resource_guard = process::lock_profile_resources().map_err(|e| e.to_string())?;
    profile::ensure_stopped(&id).map_err(|e| e.to_string())?;
    let label = profile::normalize_taskbar_label(&label).map_err(|e| e.to_string())?;
    let mut stored = profile::load_raw(&id).map_err(|e| e.to_string())?;
    if stored.meta.taskbar_label == label {
        return Ok(());
    }
    stored.meta.taskbar_label = label;
    profile::save_raw(&mut stored).map_err(|e| e.to_string())?;
    notify_store_changed("profiles");
    Ok(())
}

/// Recover library fingerprint id by matching webgl.renderer (+ screen if ambiguous).
pub(crate) fn infer_gpu_preset_id(config: &serde_json::Map<String, Value>) -> Option<String> {
    let renderer = config.get("webgl")?.get("renderer")?.as_str()?;
    let scr = config.get("screen");
    let sw = scr.and_then(|s| s.get("width")).and_then(|v| v.as_i64());
    let sh = scr.and_then(|s| s.get("height")).and_then(|v| v.as_i64());

    let entries = fingerprints::list_all().ok()?;
    let mut renderer_match: Option<String> = None;
    let platform = config.get("navigator")?.get("platform")?.as_str()?;
    for e in &entries {
        if !e.issues.is_empty() || e.platform != platform {
            continue;
        }
        let er = e
            .payload
            .get("webgl")
            .and_then(|w| w.get("renderer"))
            .and_then(|v| v.as_str());
        if er != Some(renderer) {
            continue;
        }
        let es = e.payload.get("screen");
        let ew = es.and_then(|s| s.get("width")).and_then(|v| v.as_i64());
        let eh = es.and_then(|s| s.get("height")).and_then(|v| v.as_i64());
        if sw.is_some() && ew == sw && eh == sh {
            return Some(e.id.clone());
        }
        renderer_match.get_or_insert_with(|| e.id.clone());
    }
    renderer_match
}

/// Realistic (hardware_concurrency, deviceMemory) combos per Mac model id.
fn mac_hw_configs(model: &str) -> Option<&'static [(u32, u32)]> {
    Some(match model {
        "mac-m1-air13" | "mac-m1-mbp13" | "mac-m1-imac24" => &[(8, 8), (8, 16)],
        "mac-m1-pro-mbp14" | "mac-m1-pro-mbp16" => &[(8, 16), (10, 16), (10, 32)],
        "mac-m1-max-mbp14" | "mac-m1-max-mbp16" => &[(10, 32)],
        "mac-m2-air13" | "mac-m2-air15" | "mac-m2-mbp13" => &[(8, 8), (8, 16)],
        "mac-m2-pro-mbp14" | "mac-m2-pro-mbp16" => &[(10, 16), (12, 16), (12, 32)],
        "mac-m2-max-mbp14" | "mac-m2-max-mbp16" => &[(12, 32)],
        "mac-m3-air13" | "mac-m3-air15" | "mac-m3-mbp14" | "mac-m3-imac24" => &[(8, 8), (8, 16)],
        "mac-m3-pro-mbp14" | "mac-m3-pro-mbp16" => &[(11, 16), (12, 16), (12, 32)],
        "mac-m3-max-mbp14" | "mac-m3-max-mbp16" => &[(14, 32), (16, 32)],
        "mac-m4-air13" | "mac-m4-air15" | "mac-m4-mbp14" | "mac-m4-imac24" => &[(10, 16), (10, 32)],
        "mac-m4-pro-mbp14" | "mac-m4-pro-mbp16" => &[(12, 16), (14, 16), (14, 32)],
        "mac-m4-max-mbp14" | "mac-m4-max-mbp16" => &[(14, 32), (16, 32)],
        "mac-m5-mbp14" => &[(10, 16), (10, 32)],
        _ => return None,
    })
}

/// A valid logical-processor / device-memory pairing for one fingerprint.
#[derive(serde::Serialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct HardwareConfig {
    pub hardware_concurrency: u32,
    pub device_memory: u32,
}

/// Host logical CPU count (counts SMT threads); fallback 8.
fn host_logical_cores() -> u32 {
    *HOST_LOGICAL_PROCESSORS.get_or_init(|| {
        std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(8)
    })
}

/// Host physical RAM in GiB from the native Windows API.
fn host_ram_gb() -> Option<u32> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return None;
    }
    Some((status.ullTotalPhys / (1024 * 1024 * 1024)) as u32)
}

/// Physical RAM rounded to Chrome's {8,16,32} deviceMemory bucket; unknown → 16.
fn host_ram_bucket_gb() -> u32 {
    *HOST_RAM_BUCKET_GB.get_or_init(|| match host_ram_gb() {
        Some(gb) if gb >= 32 => 32,
        Some(gb) if gb >= 16 => 16,
        Some(_) => 8,
        None => 16,
    })
}

fn hardware_from_payload(payload: &serde_json::Map<String, Value>) -> Option<HardwareConfig> {
    let nav = payload.get("navigator")?.as_object()?;
    let hardware_concurrency = nav.get("hardware_concurrency")?.as_u64()? as u32;
    let device_memory = nav.get("device_memory")?.as_u64()? as u32;
    Some(HardwareConfig {
        hardware_concurrency,
        device_memory,
    })
}

/// The canonical hardware choices shared by generation, validation and the UI.
fn hardware_configs(
    model: &str,
    platform: &str,
    donor: Option<HardwareConfig>,
) -> Vec<HardwareConfig> {
    if let Some(pool) = mac_hw_configs(model) {
        return pool
            .iter()
            .map(|&(hardware_concurrency, device_memory)| HardwareConfig {
                hardware_concurrency,
                device_memory,
            })
            .collect();
    }

    if platform == "Windows" || platform == "Linux" {
        let host_cores = host_logical_cores();
        // Logical-processor counts seen on current x86 CPUs (SMT + hybrid cores).
        const X86_LOGICAL_PROCESSORS: [u32; 9] = [4, 6, 8, 12, 16, 20, 24, 28, 32];
        let lo = host_cores.saturating_sub(4);
        let hi = host_cores.saturating_add(2);
        let mut core_candidates: Vec<u32> = X86_LOGICAL_PROCESSORS
            .into_iter()
            .filter(|&n| n >= lo && n <= hi)
            .collect();
        if core_candidates.is_empty() {
            if let Some(nearest) = X86_LOGICAL_PROCESSORS
                .into_iter()
                .min_by_key(|&n| n.abs_diff(host_cores))
            {
                core_candidates.push(nearest);
            }
        }

        let host_memory = host_ram_bucket_gb();
        let mut out = Vec::new();
        for hardware_concurrency in core_candidates {
            // Keep memory at or below the host, with 16 GiB preferred for
            // higher-thread-count machines. Low-memory hosts remain usable.
            let floor = if hardware_concurrency >= 12 { 16 } else { 8 };
            let mut memory_candidates: Vec<u32> = [8u32, 16, 32]
                .into_iter()
                .filter(|&m| m >= floor && m <= host_memory)
                .collect();
            if memory_candidates.is_empty() {
                memory_candidates.push(host_memory);
            }
            out.extend(
                memory_candidates
                    .into_iter()
                    .map(|device_memory| HardwareConfig {
                        hardware_concurrency,
                        device_memory,
                    }),
            );
        }
        return out;
    }

    // User-imported fingerprints outside the curated model tables retain
    // their donor pairing as a single coherent option.
    donor.into_iter().collect()
}

fn hardware_configs_for_entry(entry: &fingerprints::LibraryEntry) -> Vec<HardwareConfig> {
    let platform = entry
        .payload
        .get("navigator")
        .and_then(|n| n.get("platform"))
        .and_then(|v| v.as_str())
        .unwrap_or(&entry.platform);
    let donor = entry.payload.as_object().and_then(hardware_from_payload);
    hardware_configs(&entry.id, platform, donor)
}

fn hardware_configs_for_preset(preset_id: &str) -> Result<Vec<HardwareConfig>, String> {
    let entry = fingerprints::get(preset_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("unknown fingerprint id: {preset_id}"))?;
    let configs = hardware_configs_for_entry(&entry);
    if configs.is_empty() {
        return Err(format!(
            "no hardware configurations available for fingerprint: {preset_id}"
        ));
    }
    Ok(configs)
}

fn validate_hardware_selection(payload: &serde_json::Map<String, Value>) -> Result<(), String> {
    let preset_id = payload
        .get("_meta")
        .and_then(|m| m.get("gpu_preset_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("gpu_preset_id is required for hardware validation")?;
    let selected = hardware_from_payload(payload)
        .ok_or("hardware_concurrency and device_memory are required")?;
    let configs = hardware_configs_for_preset(preset_id)?;
    if !configs.contains(&selected) {
        return Err(format!(
            "invalid hardware combination for {preset_id}: {} logical processors / {} GiB memory",
            selected.hardware_concurrency, selected.device_memory
        ));
    }
    Ok(())
}

/// Pick (hardware_concurrency, device_memory): Mac → curated table, Win/Linux → host-bracketed.
pub(crate) fn randomize_hardware(payload: &mut serde_json::Map<String, Value>) {
    let model = payload
        .get("_meta")
        .and_then(|m| m.get("gpu_preset_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let platform = payload
        .get("navigator")
        .and_then(|n| n.get("platform"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let donor = hardware_from_payload(payload);
    let configs = hardware_configs_for_preset(model)
        .unwrap_or_else(|_| hardware_configs(model, platform, donor));
    if configs.is_empty() {
        return;
    }
    let pick = configs[(uuid::Uuid::new_v4().as_bytes()[0] as usize) % configs.len()];

    if let Some(nav) = payload.get_mut("navigator").and_then(|v| v.as_object_mut()) {
        nav.insert(
            "hardware_concurrency".into(),
            Value::from(pick.hardware_concurrency),
        );
        nav.insert("device_memory".into(), Value::from(pick.device_memory));
    }
}

/// Keep profile.screen aligned with the real Windows display.
pub(crate) fn clamp_screen_to_real_display(
    window: &tauri::WebviewWindow,
    payload: &mut serde_json::Map<String, Value>,
) {
    let Some(monitor) = window
        .primary_monitor()
        .ok()
        .flatten()
        .or_else(|| window.current_monitor().ok().flatten())
    else {
        eprintln!("[launcher] display: no monitor info — screen clamp skipped");
        return;
    };
    let scale = monitor.scale_factor();
    if scale <= 0.0 {
        eprintln!("[launcher] display: bad scale_factor {scale} — screen clamp skipped");
        return;
    }
    let phys = monitor.size();
    let real_w = (phys.width as f64 / scale).round() as i64;
    let real_h = (phys.height as f64 / scale).round() as i64;
    eprintln!(
        "[launcher] display: name={:?} physical={}x{} scale={} -> logical={}x{}",
        monitor.name(),
        phys.width,
        phys.height,
        scale,
        real_w,
        real_h
    );
    if real_w <= 0 || real_h <= 0 {
        return;
    }

    let Some(scr) = payload.get("screen").and_then(|v| v.as_object()) else {
        eprintln!("[launcher] display: profile has no `screen` block — clamp skipped");
        return;
    };
    let fp_w = scr.get("width").and_then(|v| v.as_i64()).unwrap_or(0);
    let fp_h = scr.get("height").and_then(|v| v.as_i64()).unwrap_or(0);
    eprintln!("[launcher] display: fingerprint screen={fp_w}x{fp_h}");
    if fp_w <= 0 || fp_h <= 0 {
        return;
    }
    // Preserve FP menubar/dock insets for avail_*.
    let fp_avail_w = scr
        .get("avail_width")
        .and_then(|v| v.as_i64())
        .unwrap_or(fp_w);
    let fp_avail_h = scr
        .get("avail_height")
        .and_then(|v| v.as_i64())
        .unwrap_or(fp_h);
    let chrome_w = (fp_w - fp_avail_w).max(0);
    let chrome_h = (fp_h - fp_avail_h).max(0);
    let avail_w = (real_w - chrome_w).max(1);
    let avail_h = (real_h - chrome_h).max(1);

    if let Some(scr_mut) = payload.get_mut("screen").and_then(|v| v.as_object_mut()) {
        scr_mut.insert("width".into(), Value::from(real_w));
        scr_mut.insert("height".into(), Value::from(real_h));
        scr_mut.insert("avail_width".into(), Value::from(avail_w));
        scr_mut.insert("avail_height".into(), Value::from(avail_h));
        scr_mut.insert("device_pixel_ratio".into(), Value::from(scale));
    }
    // Keep window inside the avail area.
    if let Some(win) = payload.get_mut("window").and_then(|v| v.as_object_mut()) {
        win.insert("outer_width".into(), Value::from(avail_w));
        win.insert("inner_width".into(), Value::from(avail_w));
        let outer_h = (avail_h - 1).max(1);
        win.insert("outer_height".into(), Value::from(outer_h));
        win.insert("inner_height".into(), Value::from((outer_h - 87).max(1)));
    }
    eprintln!(
        "[launcher] display: CLAMPED screen to real {real_w}x{real_h} \
         (avail {avail_w}x{avail_h}, dpr {scale}) — FP claimed {fp_w}x{fp_h}"
    );
}

#[tauri::command]
fn profile_save(
    window: tauri::WebviewWindow,
    mut payload: Value,
) -> Result<profile::ProfileMeta, String> {
    let is_new = payload
        .get("_meta")
        .and_then(|m| m.get("id"))
        .and_then(|v| v.as_str())
        .map(|s| s.is_empty())
        .unwrap_or(true);
    let preset_changed = if is_new {
        false
    } else {
        let id = payload
            .get("_meta")
            .and_then(|m| m.get("id"))
            .and_then(|v| v.as_str())
            .ok_or("existing profile payload is missing its id")?;
        let incoming_preset = payload
            .get("_meta")
            .and_then(|m| m.get("gpu_preset_id"))
            .and_then(|v| v.as_str());
        profile::load_raw(id)
            .map_err(|e| e.to_string())?
            .meta
            .gpu_preset_id
            .as_deref()
            != incoming_preset
    };
    if is_new || preset_changed {
        let obj = payload
            .as_object_mut()
            .ok_or("profile payload must be an object")?;
        // A new fingerprint identity already contains one coherent hardware /
        // platform pick from Rust. Validate it and clamp its donor display to
        // the real monitor. Ordinary edits retain the existing durable
        // screen/window block and therefore skip this identity initialization.
        validate_hardware_selection(obj)?;
        clamp_screen_to_real_display(&window, obj);
    }
    save_profile_core(Some(&window), payload, false).map_err(|e| format!("{e:#}"))
}

/// Enrich a new profile in place: platform_version, hardware, screen clamp,
/// and privacy-safe network defaults.
pub fn enrich_new_config(
    window: Option<&tauri::WebviewWindow>,
    obj: &mut serde_json::Map<String, Value>,
) {
    randomize_platform_version(obj);
    randomize_hardware(obj);
    fingerprint_identity::prepare_new(obj);
    obj.entry("webrtc")
        .or_insert_with(|| Value::String("block".into()));
    if let Some(w) = window {
        clamp_screen_to_real_display(w, obj);
    }
}

/// Core of `profile_save`; enrichment selects hardware, while all new identities
/// receive consistency corrections at the unique-save boundary.
pub fn save_profile_core(
    window: Option<&tauri::WebviewWindow>,
    payload: Value,
    enrich: bool,
) -> anyhow::Result<profile::ProfileMeta> {
    let _resource_guard = process::lock_profile_resources()?;
    let mut payload = payload;
    operations::ensure_runtime_available()?;
    let expected_revision = payload
        .as_object_mut()
        .and_then(|obj| obj.remove("_revision"));

    let is_new = payload
        .get("_meta")
        .and_then(|m| m.get("id"))
        .and_then(|v| v.as_str())
        .map(|s| s.is_empty())
        .unwrap_or(true);
    if is_new && enrich {
        if let Some(obj) = payload.as_object_mut() {
            enrich_new_config(window, obj);
        }
    }

    let use_default_extensions = is_new && payload.pointer("/_meta/extensions").is_none();
    let mut stored: profile::StoredProfile = serde_json::from_value(payload)
        .map_err(|e| errors::Failure::InvalidInput(e.to_string()))?;
    if use_default_extensions {
        stored.meta.extensions = extensions::default_selection()?;
    }
    let current = if is_new {
        None
    } else {
        profile::ensure_stopped(&stored.meta.id)?;
        Some(profile::load_raw(&stored.meta.id)?)
    };
    if current
        .as_ref()
        .is_none_or(|current| current.meta.extensions != stored.meta.extensions)
    {
        extensions::load_paths(&stored.meta.extensions).map_err(|e| {
            e.context(errors::Failure::InvalidInput(
                "Invalid extension selection".into(),
            ))
        })?;
    }
    let profile_name = stored
        .config
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    // New profiles always validate. Existing legacy names are tolerated until
    // the name itself changes, so editing notes/proxy settings is not blocked.
    let name_changed = current.as_ref().is_none_or(|current| {
        current
            .config
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            != profile_name.as_str()
    });
    if name_changed {
        let name = display_name::normalize(&profile_name)
            .map_err(|e| errors::Failure::InvalidInput(e.to_string()))?;
        stored
            .config
            .insert("name".into(), Value::String(name.to_string()));
    }
    if let Some(current) = &current {
        if template_validation::identity_fields(&current.config)
            != template_validation::identity_fields(&stored.config)
        {
            template_validation::check_identity(&stored.config)?;
        }
        if current.meta.gpu_preset_id != stored.meta.gpu_preset_id {
            if let Some(id) = stored.meta.gpu_preset_id.as_deref() {
                fingerprints::check_profile_binding(id, &stored.config)?;
            }
        }
        let current_revision = profile::revision(current)?;
        if expected_revision.as_ref().and_then(Value::as_str) != Some(&current_revision) {
            return Err(errors::conflict(
                "Profile changed while saving. Reload the editor and try again.",
            )
            .into());
        }
    }
    if is_new {
        template_validation::check_identity(&stored.config)?;
        if let Some(id) = stored.meta.gpu_preset_id.as_deref() {
            fingerprints::check_profile_binding(id, &stored.config)?;
        }
        profile::save_new_unique(&mut stored)?;
    } else {
        profile::save_raw(&mut stored)?;
    }
    if is_new && !stored.meta.temporary {
        let order_result = (|| -> Result<(), String> {
            let current_profile_ids = profile::list_all()
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|profile| profile.id)
                .collect::<Vec<_>>();
            display_order::append_profiles(
                &current_profile_ids,
                std::slice::from_ref(&stored.meta.id),
            )
            .map_err(|e| e.to_string())
        })();
        if let Err(error) = order_result {
            // The profile itself is already durable. Preserve it; later list
            // reconciliation still places ids missing from saved order last.
            eprintln!(
                "[launcher] new profile {} display-order persistence failed: {error}",
                stored.meta.id
            );
        }
    }
    Ok(stored.into_summary())
}

#[tauri::command]
async fn profile_delete(id: String) -> Result<(), String> {
    profile_trash_many(vec![id]).await.map(|_| ())
}

#[tauri::command]
async fn profile_trash_many(ids: Vec<String>) -> Result<usize, String> {
    tauri::async_runtime::spawn_blocking(move || trash::move_profiles(&ids))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn trash_list() -> Result<Vec<trash::TrashEntry>, String> {
    tauri::async_runtime::spawn_blocking(trash::list)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn trash_restore(id: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || trash::restore(&id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn trash_purge(ids: Vec<String>) -> Result<usize, String> {
    tauri::async_runtime::spawn_blocking(move || trash::purge(&ids))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn trash_empty() -> Result<usize, String> {
    tauri::async_runtime::spawn_blocking(trash::empty)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

/// Run the default-extension sync now; background startup runs share the same
/// lock, so a manual click never races the automatic check.
#[tauri::command]
async fn extension_sync_now(app: tauri::AppHandle) -> extension_sync::SyncStatus {
    use tauri::Emitter;
    let status = extension_sync::sync(true).await;
    let _ = app.emit("extensions:sync", &status);
    status
}

#[tauri::command]
fn extension_sync_status() -> Option<extension_sync::SyncStatus> {
    extension_sync::last_status()
}

/// Background entry point used at startup and after the portable runtime is
/// installed. The launcher's download client (not the browser) owns the proxy.
pub(crate) fn spawn_extension_sync(force: bool) {
    use tauri::Emitter;
    let Some(app) = APP_HANDLE.get().cloned() else {
        return;
    };
    tauri::async_runtime::spawn(async move {
        let status = extension_sync::sync(force).await;
        let _ = app.emit("extensions:sync", &status);
    });
}

#[tauri::command]
async fn extension_list() -> Result<Vec<extensions::ExtensionEntry>, String> {
    tauri::async_runtime::spawn_blocking(extensions::list)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn extension_import(path: String) -> Result<extensions::ExtensionEntry, String> {
    let entry = tauri::async_runtime::spawn_blocking(move || {
        extensions::import(std::path::Path::new(&path))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))?;
    notify_store_changed("extensions");
    Ok(entry)
}

#[tauri::command]
async fn extension_delete(id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || extensions::delete(&id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))?;
    notify_store_changed("extensions");
    Ok(())
}

#[tauri::command]
fn profile_bind_proxy(profile_id: String, proxy_id: Option<String>) -> Result<(), String> {
    let _resource_guard = process::lock_profile_resources().map_err(|e| e.to_string())?;
    profile::ensure_stopped(&profile_id).map_err(|e| e.to_string())?;
    let mut p = profile::load_raw(&profile_id).map_err(|e| e.to_string())?;
    p.meta.proxy_id = proxy_id;
    profile::save_raw(&mut p).map_err(|e| e.to_string())
}

#[tauri::command]
fn profile_assign_proxies(
    pairs: Vec<profile::ProxyAssignment>,
    allow_sharing: bool,
) -> Result<usize, String> {
    let result = profile::assign_proxies(pairs, allow_sharing).map_err(|e| e.to_string());
    notify_store_changed("profiles");
    result
}

#[tauri::command]
fn profile_clone(id: String) -> Result<profile::ProfileMeta, String> {
    let cloned = profile::clone_profile(&id).map_err(|e| e.to_string())?;
    let order_result = (|| {
        let profiles = profile::list_all().map_err(|e| e.to_string())?;
        let default_ids: Vec<String> = profiles.into_iter().map(|profile| profile.id).collect();
        display_order::move_profile(
            &default_ids,
            &cloned.id,
            None,
            display_order::Placement::After,
        )
        .map_err(|e| e.to_string())
    })();

    if let Err(order_error) = order_result {
        return match profile::delete(&cloned.id) {
            Ok(()) => Err(order_error),
            Err(rollback_error) => Err(format!(
                "{order_error}; also failed to remove incomplete clone: {rollback_error}"
            )),
        };
    }

    notify_store_changed("profiles");
    Ok(cloned)
}

// ---- Clipboard (via tauri-plugin-clipboard-manager; webview navigator.clipboard throws) ----

#[tauri::command]
fn clipboard_write(app: tauri::AppHandle, text: String) -> Result<(), String> {
    use tauri_plugin_clipboard_manager::ClipboardExt;
    app.clipboard().write_text(text).map_err(|e| e.to_string())
}

#[tauri::command]
fn clipboard_read(app: tauri::AppHandle) -> Result<String, String> {
    use tauri_plugin_clipboard_manager::ClipboardExt;
    app.clipboard().read_text().map_err(|e| e.to_string())
}

#[tauri::command]
fn profile_set_folder(id: String, folder: String) -> Result<(), String> {
    let _resource_guard = process::lock_profile_resources().map_err(|e| e.to_string())?;
    profile::set_folder(&id, &folder).map_err(|e| e.to_string())
}

/// Delete folder; `delete_profiles` true → remove, false → unfile.
#[tauri::command]
async fn folder_delete(folder: String, delete_profiles: bool) -> Result<usize, String> {
    tauri::async_runtime::spawn_blocking(move || profile::delete_folder(&folder, delete_profiles))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

/// Host OS in fingerprint-library vocabulary.
fn host_platform() -> String {
    "Windows".to_string()
}

fn normalize_fingerprint_platform(platform: &str) -> String {
    match platform.trim().to_lowercase().as_str() {
        "windows" | "win" => "Windows".into(),
        "linux" => "Linux".into(),
        "android" => "Android".into(),
        "mac" | "macos" | "osx" | "darwin" => "macOS".into(),
        other => other.to_string(),
    }
}

/// Choose among the least-used templates for a platform. This is deliberately
/// a recommendation: a template explicitly selected by the user is never
/// replaced during save.
pub(crate) fn recommended_fingerprint_for(platform: Option<&str>) -> Result<String, String> {
    let want = platform
        .map(normalize_fingerprint_platform)
        .unwrap_or_else(host_platform);
    let all = fingerprints::list_all().map_err(|error| error.to_string())?;
    if all.is_empty() {
        return Err("fingerprint library is empty".into());
    }

    let matching = all
        .iter()
        .filter(|entry| entry.platform.eq_ignore_ascii_case(&want) && entry.issues.is_empty())
        .collect::<Vec<_>>();
    let pool = matching;
    if pool.is_empty() {
        return Err(format!("No usable templates for {want}"));
    }
    let usage = profile::gpu_preset_usage_counts().map_err(|error| error.to_string())?;
    let minimum = pool
        .iter()
        .map(|entry| usage.get(&entry.id).copied().unwrap_or(0))
        .min()
        .unwrap_or(0);
    let least_used = pool
        .into_iter()
        .filter(|entry| usage.get(&entry.id).copied().unwrap_or(0) == minimum)
        .collect::<Vec<_>>();
    let random = uuid::Uuid::new_v4();
    let pick =
        u64::from_le_bytes(random.as_bytes()[0..8].try_into().unwrap()) as usize % least_used.len();
    Ok(least_used[pick].id.clone())
}

#[tauri::command]
fn fingerprint_recommend(platform: String) -> Result<String, String> {
    recommended_fingerprint_for(Some(&platform))
}

#[tauri::command]
fn profile_create_from_template(
    window: tauri::WebviewWindow,
    template_id: String,
) -> Result<profile::ProfileMeta, String> {
    create_from_fingerprint_core(Some(&window), &template_id)
}

/// Merge library fingerprint into fresh profile map; tz/lang/geo set to "auto" sentinel.
pub fn merge_library_fingerprint(
    template_id: &str,
) -> Result<serde_json::Map<String, Value>, String> {
    let entry = fingerprints::get(template_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("unknown fingerprint id: {template_id}"))?;

    let mut merged = serde_json::Map::new();
    merged.insert(
        "_meta".into(),
        serde_json::json!({
            "id": "",
            "proxy_id": null,
            "last_launched_at": null,
            "gpu_preset_id": entry.id,
        }),
    );
    if let Some(o) = entry.payload.as_object() {
        for (k, v) in o {
            if k == "_meta" {
                continue;
            }
            merged.insert(k.clone(), v.clone());
        }
    }
    let raw_name = merged.get("name").and_then(|v| v.as_str()).unwrap_or("");
    merged.insert(
        "name".into(),
        Value::String(profile::generated_profile_name(raw_name, template_id)),
    );

    // launch-time resolver fills tz/lang/geo from the bound proxy
    merged.insert("timezone".into(), Value::String("auto".into()));
    if let Some(nav) = merged.get_mut("navigator").and_then(|v| v.as_object_mut()) {
        nav.insert("language".into(), Value::String("auto".into()));
        nav.remove("accept_language");
        nav.remove("languages");
    }
    merged.insert("geolocation".into(), serde_json::json!({ "mode": "auto" }));
    Ok(merged)
}

/// Build + persist a profile from a library fingerprint id (UI template path).
pub fn create_from_fingerprint_core(
    window: Option<&tauri::WebviewWindow>,
    template_id: &str,
) -> Result<profile::ProfileMeta, String> {
    let mut merged = merge_library_fingerprint(template_id)?;
    apply_default_noise(&mut merged);
    save_profile_core(window, Value::Object(merged), true).map_err(|e| format!("{e:#}"))
}

/// Produce uniquified fingerprint config WITHOUT persisting (API get-new-fingerprint).
pub fn build_fingerprint_config(
    window: Option<&tauri::WebviewWindow>,
    template_id: &str,
) -> Result<serde_json::Map<String, Value>, String> {
    let mut merged = merge_library_fingerprint(template_id)?;
    enrich_new_config(window, &mut merged);
    apply_default_noise(&mut merged);
    Ok(merged)
}

/// Replace the noise block with the policy used for every fresh identity.
/// Canvas and WebGL use stable per-profile noise; ClientRects, media, sensor,
/// and font vectors remain real by default.
pub(crate) fn apply_default_noise(cfg: &mut serde_json::Map<String, Value>) {
    cfg.insert(
        "noise".into(),
        serde_json::json!({
            "canvas":       { "enabled": true,  "seed": 0 },
            "webgl":        { "enabled": true,  "seed": 0, "intensity": 0.0005 },
            "audio":        { "enabled": false, "seed": 0 },
            "client_rects": { "enabled": false, "seed": 0, "max_offset": 0 },
            "sensors":      { "enabled": false, "seed": 0 },
            "fonts":        { "enabled": false, "seed": 0 }
        }),
    );
}

/// Add the new-identity noise policy only when the caller supplied no noise
/// block. Explicit settings on imports, API requests, and existing profiles
/// continue to round-trip unchanged.
pub fn ensure_default_noise(cfg: &mut serde_json::Map<String, Value>) {
    if cfg.contains_key("noise") {
        return;
    }
    apply_default_noise(cfg);
}

#[derive(serde::Serialize)]
pub struct PresetEnrichPicks {
    pub hardware_concurrency: u32,
    pub device_memory: u32,
    pub platform_version: Option<String>,
    pub hardware_configs: Vec<HardwareConfig>,
}

/// Editor preview: draw a fresh hw + platform_version triple from the same tables save uses.
#[tauri::command]
fn enrich_picks_for_preset(preset_id: String) -> Result<PresetEnrichPicks, String> {
    let entry = fingerprints::get(&preset_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("unknown fingerprint id: {preset_id}"))?;
    let hardware_configs = hardware_configs_for_entry(&entry);
    if hardware_configs.is_empty() {
        return Err(format!(
            "no hardware configurations available for fingerprint: {preset_id}"
        ));
    }
    let platform = entry
        .payload
        .get("navigator")
        .and_then(|n| n.get("platform"))
        .and_then(|v| v.as_str())
        .unwrap_or("macOS")
        .to_string();
    let mut payload = serde_json::Map::new();
    payload.insert(
        "_meta".into(),
        serde_json::json!({ "gpu_preset_id": preset_id }),
    );
    payload.insert(
        "navigator".into(),
        serde_json::json!({ "platform": platform }),
    );
    // Generate the editor's platform version and hardware exactly once.
    if let Some(webgl) = entry.payload.get("webgl") {
        payload.insert("webgl".into(), webgl.clone());
    }
    randomize_platform_version(&mut payload);
    let selected =
        hardware_configs[(uuid::Uuid::new_v4().as_bytes()[0] as usize) % hardware_configs.len()];
    if let Some(nav) = payload.get_mut("navigator").and_then(|v| v.as_object_mut()) {
        nav.insert(
            "hardware_concurrency".into(),
            Value::from(selected.hardware_concurrency),
        );
        nav.insert("device_memory".into(), Value::from(selected.device_memory));
    }
    let nav = payload
        .get("navigator")
        .and_then(|v| v.as_object())
        .ok_or("internal: navigator missing after randomize")?;
    let cores = nav
        .get("hardware_concurrency")
        .and_then(|v| v.as_u64())
        .ok_or("internal: hardware_concurrency missing")? as u32;
    let mem = nav
        .get("device_memory")
        .and_then(|v| v.as_u64())
        .ok_or("internal: device_memory missing")? as u32;
    let pv = nav
        .get("platform_version")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    Ok(PresetEnrichPicks {
        hardware_concurrency: cores,
        device_memory: mem,
        platform_version: pv,
        hardware_configs,
    })
}

// ---- Fingerprint library ----

#[derive(serde::Serialize)]
struct ProfileIdentityRepair {
    issues: Vec<String>,
    changes: Vec<IdentityFieldChange>,
}

#[derive(serde::Serialize)]
struct IdentityFieldChange {
    field: String,
    current: Option<Value>,
    proposed: Option<Value>,
}

fn identity_repair(stored: &profile::StoredProfile) -> anyhow::Result<ProfileIdentityRepair> {
    let issues = template_validation::identity_errors(&stored.config);
    let mut changes = Vec::new();
    if !issues.is_empty() {
        if let Some(entry) = stored
            .meta
            .gpu_preset_id
            .as_deref()
            .and_then(|id| fingerprints::get(id).ok().flatten())
        {
            let mut proposed = stored.config.clone();
            template_validation::repair_identity(&mut proposed, &entry.payload)?;
            let before = Value::Object(stored.config.clone());
            let after = Value::Object(proposed);
            for field in [
                "/navigator/platform",
                "/navigator/platform_value",
                "/navigator/user_agent",
                "/navigator/platform_version",
                "/client_hints",
            ] {
                let current = before.pointer(field).cloned();
                let proposed = after.pointer(field).cloned();
                if current != proposed {
                    changes.push(IdentityFieldChange {
                        field: field[1..].replace("/", "."),
                        current,
                        proposed,
                    });
                }
            }
        }
    }
    Ok(ProfileIdentityRepair { issues, changes })
}

#[tauri::command]
fn profile_identity_preview(id: String) -> Result<Value, String> {
    let stored = profile::load_raw(&id).map_err(|error| error.to_string())?;
    let preview = identity_repair(&stored).map_err(|error| error.to_string())?;
    Ok(
        serde_json::json!({ "issues": preview.issues, "changes": preview.changes, "revision": profile::revision(&stored).map_err(|error| error.to_string())? }),
    )
}

#[tauri::command]
fn profile_repair_identity(id: String, expected_revision: String) -> Result<(), String> {
    let repair = || -> anyhow::Result<()> {
        let _guard = process::lock_profile_resources()?;
        profile::ensure_stopped(&id)?;
        let mut stored = profile::load_raw(&id)?;
        anyhow::ensure!(
            profile::revision(&stored)? == expected_revision,
            "Profile changed while saving. Reload the editor and try again."
        );
        if template_validation::identity_errors(&stored.config).is_empty() {
            return Ok(());
        }
        let template_id = stored
            .meta
            .gpu_preset_id
            .as_deref()
            .context("This profile has no matching template")?;
        let entry = fingerprints::get(template_id)?.context("Unknown profile template")?;
        template_validation::repair_identity(&mut stored.config, &entry.payload)?;
        profile::save_raw(&mut stored)?;
        notify_store_changed("profiles");
        Ok(())
    };
    repair().map_err(|error| error.to_string())
}

#[tauri::command]
fn fingerprint_list() -> Result<Vec<fingerprints::LibraryEntry>, String> {
    fingerprints::list_all().map_err(|e| e.to_string())
}

#[tauri::command]
fn fingerprint_import(
    json_text: String,
    id_hint: Option<String>,
) -> Result<fingerprints::LibraryEntry, String> {
    fingerprints::import(&json_text, id_hint).map_err(|e| e.to_string())
}

#[tauri::command]
fn fingerprint_delete(id: String) -> Result<(), String> {
    fingerprints::delete(&id).map_err(|e| e.to_string())
}

/// Open one of the launcher's own portable directories from trusted Rust.
/// Canonicalizing both paths prevents a junction/symlink inside the portable
/// tree from redirecting the opener to an external directory.
fn open_portable_directory(
    app: &tauri::AppHandle,
    directory: std::path::PathBuf,
) -> Result<(), String> {
    let root = store::config_root().map_err(|e| e.to_string())?;
    let canonical_root = std::fs::canonicalize(&root).map_err(|e| e.to_string())?;
    let canonical_directory = std::fs::canonicalize(&directory).map_err(|e| e.to_string())?;

    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let executable_directory = executable
        .parent()
        .ok_or_else(|| "executable directory unavailable".to_string())?;
    let canonical_executable_directory =
        std::fs::canonicalize(executable_directory).map_err(|e| e.to_string())?;
    if !canonical_root.starts_with(&canonical_executable_directory) {
        return Err("portable root resolves outside the executable directory".into());
    }

    if !canonical_directory.starts_with(&canonical_root) {
        return Err("refusing to open a directory outside the portable root".into());
    }

    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_path(directory.to_string_lossy().into_owned(), None::<&str>)
        .map_err(|e| e.to_string())
}

/// Open the fixed portable fingerprint library directory.
#[tauri::command]
fn open_fingerprint_dir(app: tauri::AppHandle) -> Result<(), String> {
    let directory = store::fingerprints_dir().map_err(|e| e.to_string())?;
    open_portable_directory(&app, directory)
}

/// Open the fixed portable cookie-export directory.
#[tauri::command]
fn open_exports_dir(app: tauri::AppHandle) -> Result<(), String> {
    let directory = store::exports_dir().map_err(|e| e.to_string())?;
    open_portable_directory(&app, directory)
}

// ---- Process tracker ----

#[tauri::command]
fn launcher_process_state() -> Result<process::LauncherProcessState, String> {
    process::Tracker::shared()
        .launcher_state()
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn process_kill(profile_id: String) -> Result<bool, String> {
    process::Tracker::shared()
        .close(&profile_id)
        .await
        .map_err(|e| e.to_string())
}

// ---- Proxies ----

const PROXY_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(120);
const RUNTIME_UPDATE_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);

fn spawn_automatic_proxy_tests(requests: Vec<proxy::PreparedProxyTest>) {
    if !requests.is_empty() {
        tauri::async_runtime::spawn(proxy::full_test_batch_background(requests));
    }
}

fn test_restored_proxies(ids: &std::collections::HashSet<String>) {
    if ids.is_empty() {
        return;
    }
    match proxy::prepare_saved_proxy_tests(Some(ids)) {
        Ok(requests) => spawn_automatic_proxy_tests(requests),
        Err(error) => eprintln!("[launcher] restored proxy test scheduling failed: {error}"),
    }
}

fn start_proxy_refresh_loop() {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(PROXY_REFRESH_INTERVAL).await;
            match proxy::prepare_saved_proxy_tests(None) {
                Ok(requests) => proxy::full_test_batch_background(requests).await,
                Err(error) => eprintln!("[launcher] automatic proxy list refresh failed: {error}"),
            }
        }
    });
}

fn start_runtime_update_check_loop() {
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(RUNTIME_UPDATE_CHECK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            runtime::run_scheduled_update_check().await;
        }
    });
}

#[tauri::command]
fn proxy_list() -> Result<Vec<proxy::ProxyCatalogEntry>, String> {
    proxy::catalog().map_err(|e| e.to_string())
}

#[tauri::command]
fn proxy_active_ids() -> Vec<String> {
    profile::active_proxy_ids()
}

#[tauri::command]
fn proxy_move_order(
    id: String,
    anchor_id: Option<String>,
    placement: display_order::Placement,
) -> Result<(), String> {
    // Match proxy_list's append-at-bottom default.
    let proxies = proxy::list().map_err(|e| e.to_string())?;
    let default_ids: Vec<String> = proxies.into_iter().map(|proxy| proxy.id).collect();
    display_order::move_proxy(&default_ids, &id, anchor_id.as_deref(), placement)
        .map_err(|e| e.to_string())?;
    notify_store_changed("proxies");
    Ok(())
}

#[tauri::command]
fn proxy_save(entry: proxy::ProxySaveRequest) -> Result<proxy::ProxyMetadata, String> {
    let (saved, _created, _changed, test) =
        proxy::upsert_with_status(entry).map_err(|e| e.to_string())?;
    if let Some(test) = test {
        spawn_automatic_proxy_tests(vec![test]);
    }
    notify_store_changed("proxies");
    Ok(proxy::metadata(&saved))
}

#[tauri::command]
fn proxy_delete(id: String) -> Result<(), String> {
    proxy::delete(&id).map_err(|e| e.to_string())
}

#[tauri::command]
async fn proxy_full_test(id: String) -> Result<proxy::TestSnapshot, String> {
    proxy::full_test(&id).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn proxy_preview_test(
    session: uuid::Uuid,
    id: String,
) -> Result<proxy::TestSnapshot, String> {
    proxy::test_bulk_preview(session, &id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn proxy_preview_close(session: uuid::Uuid) {
    proxy::close_bulk_preview(session);
}

#[tauri::command]
fn proxy_history(id: String) -> Result<Vec<proxy::TestSnapshot>, String> {
    proxy::history(&id).map_err(|e| e.to_string())
}

#[tauri::command]
fn proxy_bulk_import(text: String, kind: String) -> Result<usize, String> {
    let default_kind = match kind.as_str() {
        "http" => proxy::ProxyKind::Http,
        "https" => proxy::ProxyKind::Https,
        _ => proxy::ProxyKind::Socks5,
    };
    let parsed = proxy::parse_bulk_strict(&text, default_kind).map_err(|e| e.to_string())?;
    let (added, tests) = proxy::bulk_save_with_entries(parsed).map_err(|e| e.to_string())?;
    let count = added.len();
    spawn_automatic_proxy_tests(tests);
    Ok(count)
}

/// Parse bulk-import text without saving (preview list with per-row test).
#[tauri::command]
fn proxy_bulk_parse(text: String, kind: String) -> Result<proxy::BulkPreviewSession, String> {
    let default_kind = match kind.as_str() {
        "http" => proxy::ProxyKind::Http,
        "https" => proxy::ProxyKind::Https,
        _ => proxy::ProxyKind::Socks5,
    };
    proxy::open_bulk_preview(&text, default_kind).map_err(|e| e.to_string())
}

/// Persist pre-tested proxies (bulk dialog).
#[tauri::command]
fn proxy_bulk_save(entries: Vec<proxy::ProxyEntry>, session: uuid::Uuid) -> Result<usize, String> {
    let (added, mut tests) = proxy::bulk_save_with_entries(entries).map_err(|e| e.to_string())?;
    let count = added.len();
    proxy::attach_preview_results(session, &mut tests);
    spawn_automatic_proxy_tests(tests);
    Ok(count)
}

// ---- Launcher ----

/// UI launch result: child pid plus non-fatal warnings (proxy exit changes,
/// geo degradation) that the UI surfaces as yellow toasts.
#[derive(serde::Serialize)]
struct LaunchResult {
    pid: u32,
    warnings: Vec<String>,
}

#[tauri::command]
async fn launch(profile_id: String) -> Result<LaunchResult, String> {
    // UI launches: no CDP, headed.
    launch::launch_profile(&profile_id, false, false)
        .await
        .map(|o| LaunchResult {
            pid: o.pid,
            warnings: o.warnings,
        })
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn launch_cancel(profile_id: String) -> Result<bool, String> {
    process::Tracker::shared()
        .cancel_launch(&profile_id)
        .map_err(|e| e.to_string())
}

// ---- Cookies ----

/// True if profile has a running browser process.
pub fn is_profile_running(profile_id: &str) -> bool {
    process::Tracker::shared().is_running_profile(profile_id)
}

/// True during launch preflight as well as after the browser process starts.
pub fn is_profile_active(profile_id: &str) -> bool {
    process::Tracker::shared().is_profile_active(profile_id)
}

#[tauri::command]
async fn profile_backup_export(
    profile_ids: Vec<String>,
) -> Result<profile_backup::ProfileBackupSummary, String> {
    tokio::task::spawn_blocking(move || profile_backup::export(profile_ids))
        .await
        .map_err(|error| format!("backup worker failed: {error}"))?
}

#[tauri::command]
async fn profile_backup_import(
    paths: Vec<String>,
) -> Result<profile_backup::ProfileBackupSummary, String> {
    let summary = tokio::task::spawn_blocking(move || profile_backup::import(paths))
        .await
        .map_err(|error| format!("backup worker failed: {error}"))??;
    test_restored_proxies(&summary.restored_proxy_ids);
    Ok(summary)
}

// ---- Settings ----

#[tauri::command]
async fn portable_login_status() -> Result<portable_login::Status, String> {
    tokio::task::spawn_blocking(portable_login::status)
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn portable_login_set_password(password: String) -> Result<portable_login::Status, String> {
    let status = tokio::task::spawn_blocking(move || portable_login::set_password(password))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:#}"))?;
    notify_store_changed("portable-login");
    Ok(status)
}

#[tauri::command]
async fn portable_login_unlock(password: String) -> Result<portable_login::Status, String> {
    let status = tokio::task::spawn_blocking(move || portable_login::unlock(password))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:#}"))?;
    notify_store_changed("portable-login");
    Ok(status)
}

#[tauri::command]
async fn workspace_backup_export(
    path: std::path::PathBuf,
    folders: Vec<String>,
) -> Result<workspace_backup::Summary, String> {
    tokio::task::spawn_blocking(move || workspace_backup::export(path, folders))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn workspace_backup_inspect(
    path: std::path::PathBuf,
) -> Result<workspace_backup::RestorePreview, String> {
    tokio::task::spawn_blocking(move || workspace_backup::inspect(path))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn workspace_backup_prepare_restore() -> Result<extension_sync::SyncStatus, String> {
    tokio::task::spawn_blocking(|| {
        workspace_backup::check_restore_destination(&store::config_root()?)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| format!("{error:#}"))?;
    Ok(extension_sync::sync(true).await)
}

#[tauri::command]
async fn workspace_backup_restore(
    path: std::path::PathBuf,
    id: uuid::Uuid,
    confirmation: String,
) -> Result<workspace_backup::RestoreOutcome, String> {
    let outcome =
        tokio::task::spawn_blocking(move || workspace_backup::restore(path, id, &confirmation))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("{error:#}"))?;
    if let workspace_backup::RestoreOutcome::Restored { proxy_ids, .. } = &outcome {
        test_restored_proxies(proxy_ids);
    }
    Ok(outcome)
}

#[tauri::command]
fn settings_get() -> Result<settings::Settings, String> {
    settings::load().map_err(|e| e.to_string())
}

#[tauri::command]
fn settings_save(value: settings::Settings) -> Result<(), String> {
    settings::save(&value).map_err(|e| e.to_string())
}

// ---- Automation API ----

/// API connection info: base URL + permanent Bearer JWT (no raw key exposed).
#[tauri::command]
fn api_info() -> Result<Value, String> {
    let settings = settings::ensure_secret().map_err(|e| e.to_string())?;
    let token = api::long_lived_token(&settings.api_secret)?;
    Ok(serde_json::json!({
        "enabled": settings.public.api_enabled,
        "port": settings.public.api_port,
        "base_url": format!("http://127.0.0.1:{}", settings.public.api_port),
        "token": token,
        "listener": api::listener_status(),
    }))
}

/// Rotate API secret; live-swap on running server invalidates prior tokens.
#[tauri::command]
fn api_regenerate_token() -> Result<Value, String> {
    let settings = settings::rotate_secret().map_err(|e| e.to_string())?;
    api::set_secret(&settings.api_secret);
    api_info()
}

#[tauri::command]
fn operation_status() -> operations::Status {
    operations::status()
}

#[tauri::command]
fn process_recovery_status() -> Value {
    process::Tracker::shared().recovery_status()
}

#[tauri::command]
async fn process_recovery_retry() -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(|| {
        process::Tracker::shared()
            .recover()
            .map_err(|e| format!("{e:#}"))?;
        profile::recover_interrupted_operations().map_err(|e| format!("{e:#}"))?;
        Ok(process::Tracker::shared().recovery_status())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Bring the main window back from the tray / minimized state and focus it.
fn show_main_window(app: &tauri::AppHandle) {
    use tauri::Manager;
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

#[derive(Clone, serde::Serialize)]
struct ExitBlockedPayload {
    running_count: usize,
    busy: bool,
}

/// Refuse normal launcher exit paths while a ShardX browser child is alive.
/// The backend tracker is authoritative, so this protection does not depend on
/// the frontend's two-second process poll being current.
fn block_exit_if_browsers_running(app: &tauri::AppHandle) -> bool {
    use tauri::Emitter;

    let running_count = process::Tracker::shared().active_profile_ids().len();
    let busy = operations::is_busy() || process::lease_recovery_is_incomplete();
    if running_count == 0 && !busy {
        return false;
    }

    eprintln!("[launcher] exit blocked: {running_count} browser process(es) still running");
    show_main_window(app);
    let _ = app.emit(
        "launcher:exit-blocked",
        ExitBlockedPayload {
            running_count,
            busy,
        },
    );
    true
}

pub fn run() {
    startup_path::enforce_valid_launcher_directory_or_exit();

    let result = tauri::Builder::default()
        // Must be the first plugin: a second launch focuses the running window.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            show_main_window(app);
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .on_window_event(|window, event| {
            use tauri::Manager;

            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    let to_tray = settings::load()
                        .map(|s| s.minimize_to_tray)
                        .unwrap_or(true);
                    if to_tray {
                        api.prevent_close();
                        let _ = window.hide();
                    } else if block_exit_if_browsers_running(window.app_handle()) {
                        // With minimize-to-tray disabled this close request is
                        // a real process exit, so the browser guard applies.
                        api.prevent_close();
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            profile_list,
            profile_move_order,
            profile_get,
            profile_rename,
            profile_set_notes,
            profile_set_taskbar_label,
            profile_save,
            profile_delete,
            profile_trash_many,
            trash_list,
            trash_restore,
            trash_purge,
            trash_empty,
            extension_list,
            extension_sync_now,
            extension_sync_status,
            extension_import,
            extension_delete,
            profile_bind_proxy,
            profile_assign_proxies,
            profile_clone,
            clipboard_write,
            clipboard_read,
            profile_set_folder,
            folder_delete,
            fingerprint_recommend,
            profile_create_from_template,
            enrich_picks_for_preset,
            fingerprint_list,
            profile_identity_preview,
            profile_repair_identity,
            fingerprint_import,
            fingerprint_delete,
            open_fingerprint_dir,
            open_exports_dir,
            launcher_process_state,
            operation_status,
            process_recovery_status,
            process_recovery_retry,
            process_kill,
            proxy_list,
            proxy_active_ids,
            proxy_move_order,
            proxy_save,
            proxy_delete,
            proxy_full_test,
            proxy_preview_test,
            proxy_preview_close,
            proxy_history,
            proxy_bulk_import,
            proxy_bulk_parse,
            proxy_bulk_save,
            launch,
            launch_cancel,
            portable_login_status,
            portable_login_set_password,
            portable_login_unlock,
            settings_get,
            settings_save,
            api_info,
            api_regenerate_token,
            profile_backup_export,
            profile_backup_import,
            workspace_backup_export,
            workspace_backup_prepare_restore,
            workspace_backup_inspect,
            workspace_backup_restore,
            mcp_install,
            runtime::runtime_apply_updates,
            runtime::runtime_check_updates,
            runtime::runtime_update_check_status,
            runtime::runtime_local_status,
            runtime::runtime_install,
        ])
        .setup(|app| {
            // The configured main window uses `create: false`, so it must be
            // created here. On Windows, explicitly use an absolute WebView2
            // data directory beside the executable; otherwise Tauri defaults
            // to `%LOCALAPPDATA%\com.shardx.launcher`.
            let mut window_config = app
                .config()
                .app
                .windows
                .first()
                .cloned()
                .expect("main window configuration missing");
            window_sizing::configure(&mut window_config)?;
            // The launcher draws its own titlebar.
            let mut window_builder =
                tauri::WebviewWindowBuilder::from_config(app.handle(), &window_config)?
                    .decorations(false);

            let launcher_root = {
                let exe_dir = std::env::current_exe()?
                    .parent()
                    .map(std::path::Path::to_path_buf)
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "executable directory unavailable",
                        )
                    })?;
                let launcher_root = exe_dir.join("shardx-launcher");
                let webview_data = launcher_root.join("webview2");
                std::fs::create_dir_all(&webview_data)?;
                window_builder = window_builder.data_directory(webview_data);
                launcher_root
            };

            let main_window = window_builder.build()?;
            if window_config.shadow {
                window_sizing::honor_client_minimum(main_window.hwnd()?.0 as _)?;
            }
            if let Err(error) = taskbar_icon::apply_launcher_taskbar_icon(
                main_window.hwnd()?.0 as isize,
                &launcher_root.join("icons"),
            ) {
                eprintln!("[launcher] launcher taskbar icon unavailable: {error:#}");
            }
            let _ = APP_HANDLE.set(app.handle().clone());

            {
                use tauri::menu::{Menu, MenuItem};
                use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
                let show = MenuItem::with_id(app, "tray_show", "显示启动器", true, None::<&str>)?;
                let quit = MenuItem::with_id(app, "tray_quit", "退出", true, None::<&str>)?;
                let menu = Menu::with_items(app, &[&show, &quit])?;
                if let Some(icon) = app.default_window_icon().cloned() {
                    TrayIconBuilder::with_id("main")
                        .icon(icon)
                        .tooltip("ShardX Launcher")
                        .menu(&menu)
                        .show_menu_on_left_click(false)
                        .on_menu_event(|app, e| match e.id.as_ref() {
                            "tray_show" => show_main_window(app),
                            "tray_quit" if !block_exit_if_browsers_running(app) => {
                                app.exit(0);
                            }
                            _ => {}
                        })
                        .on_tray_icon_event(|tray, e| {
                            if let TrayIconEvent::Click {
                                button: MouseButton::Left,
                                button_state: MouseButtonState::Up,
                                ..
                            } = e
                            {
                                show_main_window(tray.app_handle());
                            }
                        })
                        .build(app)?;
                }
            }

            // Restore durable browser leases before any profile mutation or
            // temporary-profile purge. A recovered browser immediately becomes
            // running/active, which blocks duplicate starts and protects its
            // user-data directory from edits or deletion.
            let lease_recovery_completed = match process::Tracker::shared().recover() {
                Ok(n) => {
                    if n > 0 {
                        eprintln!("[launcher] recovered {n} running browser lease(s)");
                    }
                    true
                }
                Err(e) => {
                    eprintln!("[launcher] process lease recovery failed: {e:#}");
                    false
                }
            };

            // Clean up temporary profiles from crashed runs only after a
            // complete lease recovery. If the lease file is unreadable or from
            // a newer version, leaving stale temporary profiles behind is safer
            // than deleting data from a browser that may still be running.
            if lease_recovery_completed {
                let profile_recovery_completed = match profile::recover_interrupted_operations() {
                    Ok(()) => true,
                    Err(e) => {
                        eprintln!("[launcher] profile operation recovery failed: {e:#}");
                        false
                    }
                };
                if profile_recovery_completed {
                    match profile::purge_temporary() {
                        Ok(n) if n > 0 => eprintln!("[launcher] purged {n} stale temporary profile(s)"),
                        Ok(_) => {}
                        Err(e) => eprintln!("[launcher] temporary purge failed: {e}"),
                    }
                } else {
                    eprintln!("[launcher] temporary profile purge skipped after profile operation recovery failure");
                }
            } else {
                eprintln!("[launcher] temporary profile purge skipped after lease recovery failure");
            }
            match profile_backup::cleanup_stale_artifacts() {
                Ok(n) if n > 0 => eprintln!("[launcher] removed {n} stale backup staging artifact(s)"),
                Ok(_) => {}
                Err(e) => eprintln!("[launcher] backup staging cleanup failed: {e}"),
            }
            if let Err(error) = workspace_backup::cleanup_interrupted_stage() {
                eprintln!("[launcher] workspace restore staging cleanup failed: {error:#}");
            }
            if lease_recovery_completed {
                if let Err(error) = extensions::recover_and_cleanup_on_startup() {
                    eprintln!("[extensions] startup recovery failed: {error:#}");
                }
            }

            // Keep stored proxy information fresh while the launcher remains
            // running (including when its window is hidden to the tray).
            start_proxy_refresh_loop();

            // Compare runtime metadata in the background now and every hour.
            // This never downloads or installs a runtime component.
            start_runtime_update_check_loop();

            // Fetch the two default extensions from their official store
            // entries. Portable first launches run this after the runtime is
            // installed instead of competing with that download.
            if runtime::is_engine_installed() {
                spawn_extension_sync(false);
            } else {
                eprintln!("[extensions] default extension sync waits for the portable runtime");
            }
            tauri::async_runtime::spawn(async {
                loop {
                    match tauri::async_runtime::spawn_blocking(trash::purge_expired).await {
                        Ok(Ok(_)) => {},
                        Ok(Err(error)) => eprintln!("[trash] expiry cleanup failed: {error:#}"),
                        Err(error) => eprintln!("[trash] expiry worker failed: {error}"),
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                }
            });

            // API task on the shared tokio runtime.
            match settings::ensure_secret() {
                Ok(settings) if settings.public.api_enabled => {
                    let (secret, port) = (settings.api_secret, settings.public.api_port);
                    tauri::async_runtime::spawn(async move {
                        api::serve(secret, port).await;
                    });
                }
                Ok(_) => eprintln!("[launcher] automation API disabled in settings"),
                Err(e) => eprintln!("[launcher] API secret init failed: {e}"),
            }
            Ok(())
        })
        .build(tauri::generate_context!());
    match result {
        Ok(app) => app.run(window_sizing::remember_size()),
        Err(error) => startup_path::show_fatal_startup_error_and_exit(&error.to_string()),
    }
}
