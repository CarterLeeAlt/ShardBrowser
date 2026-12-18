use crate::{
    process::{self, Tracker},
    profile, proxy, settings, store,
};
use anyhow::{Context, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;

const BROWSER_CHROME_LABEL: &str = "X";

/// Launch result: OS pid plus CDP endpoint when remote-debugging is on.
/// Warnings carry non-fatal launch observations (proxy exit changes, geo
/// degradation) that the UI surfaces without blocking the browser.
pub struct LaunchOutcome {
    pub pid: u32,
    pub cdp: Option<process::CdpInfo>,
    pub warnings: Vec<String>,
}

/// Resolve the ShardX executable from the portable runtime cache.
pub fn resolve_binary() -> Result<PathBuf> {
    if let Ok(pb) = crate::runtime::binary_path() {
        if pb.exists() {
            return Ok(pb);
        }
    }
    anyhow::bail!(
        "ShardX browser is missing from the portable runtime — restart the launcher to download it"
    )
}

pub async fn launch_profile(
    profile_id: &str,
    enable_cdp: bool,
    headless: bool,
) -> Result<LaunchOutcome> {
    // Reserve before any proxy probes or file writes. Launch preflight can take
    // several seconds, so a plain running-process check would leave a window
    // where a second caller could start the same profile or mutate its proxy.
    let launch_reservation = Tracker::shared().reserve_launch(profile_id)?;
    crate::runtime::ensure_migration_complete()?;
    let bin = resolve_binary()?;
    let mut stored = profile::load_raw(profile_id)?;
    crate::portable_login::prepare_launch(profile_id, stored.meta.temporary)?;
    let validate_extensions = || -> Result<()> {
        let _guard = process::lock_profile_resources()?;
        crate::extensions::load_paths(&stored.meta.extensions)?;
        Ok(())
    };
    if validate_extensions().is_err() {
        let damaged_defaults: Vec<_> = stored
            .meta
            .extensions
            .iter()
            .filter(|id| {
                crate::extension_sync::is_default_extension(id)
                    && !matches!(crate::extensions::installed_version(id), Ok(Some(_)))
            })
            .cloned()
            .collect();
        if !damaged_defaults.is_empty() {
            eprintln!(
                "[extensions] repairing default extensions before launching {profile_id}: {}",
                damaged_defaults.join(", ")
            );
            launch_reservation
                .wait(crate::extension_sync::repair_for_launch(&damaged_defaults))
                .await?;
        }
        validate_extensions()?;
    }
    // Older editor builds reconstructed an existing profile from its donor
    // fingerprint whenever an unrelated field such as NAME changed. That
    // restored the donor's fixed screen/window dimensions and made Chromium's
    // window impossible to maximize or resize beyond those bounds. Detect that
    // exact rollback and re-apply the same real-display clamp used at profile
    // creation. Persist best-effort; the repaired in-memory config still makes
    // this launch usable if the disk update happens to fail.
    if display_matches_fingerprint_template(&stored) {
        if let Some(window) = crate::main_window() {
            let before_screen = stored.config.get("screen").cloned();
            let before_window = stored.config.get("window").cloned();
            crate::clamp_screen_to_real_display(&window, &mut stored.config);
            let changed = before_screen != stored.config.get("screen").cloned()
                || before_window != stored.config.get("window").cloned();
            if changed {
                if let Err(error) = profile::save_raw(&mut stored) {
                    eprintln!(
                        "[launcher] repaired display config for {profile_id} in memory but could not persist it: {error}"
                    );
                } else {
                    eprintln!(
                        "[launcher] repaired donor display bounds for renamed profile {profile_id}"
                    );
                }
            }
        }
    }
    // Stored proxy by id, else ephemeral inline (quick profiles, not in store).
    let bound_proxy: Option<proxy::ProxyEntry> = if let Some(proxy_id) =
        stored.meta.proxy_id.as_deref()
    {
        Some(
            proxy::get(proxy_id)
                .with_context(|| format!("load bound proxy {proxy_id}"))?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "This profile is bound to proxy {proxy_id}, but that proxy no longer exists. Launch was blocked to prevent a direct-IP connection."
                    )
                })?,
        )
    } else {
        stored.meta.inline_proxy.clone()
    };

    // Resolve one authoritative live network identity for the complete launch.
    // Reusing it for auto fields and WebRTC avoids contradictory provider
    // answers within the same browser start.
    let mut warnings = Vec::<String>::new();
    let mut proxy_udp_ok = false;
    let session_geo = if let Some(bound_proxy) = bound_proxy.as_ref() {
        let webrtc = stored
            .config
            .get("webrtc")
            .and_then(|value| value.as_str())
            .unwrap_or("block");
        let check = launch_reservation
            .wait(proxy::check_for_launch(
                bound_proxy,
                !matches!(webrtc, "block" | "tcp_only"),
            ))
            .await?;
        proxy_udp_ok = check.udp_ok;
        match check.geo {
            Ok(mut geo) => {
                let needs_location = !geo_fields_missing(&stored.config, Some(&geo)).is_empty()
                    || geo.country_code.is_empty();
                if let Some(snapshot) = needs_location
                    .then(|| proxy::launch_geo_fallback(bound_proxy, &geo.ip))
                    .flatten()
                {
                    warnings.push(
                        "Using the last complete location for the verified proxy exit.".into(),
                    );
                    geo = proxy::GeoInfo {
                        ip: snapshot.ip,
                        country: snapshot.country,
                        country_code: snapshot.country_code,
                        region: snapshot.region,
                        city: snapshot.city,
                        isp: snapshot.isp,
                        timezone: snapshot.timezone,
                        latitude: snapshot.latitude,
                        longitude: snapshot.longitude,
                        accuracy_meters: snapshot.accuracy_meters,
                        provider: snapshot.provider,
                    };
                }
                Some(geo)
            }
            Err(error) => {
                warnings.push(format!(
                    "Proxy is reachable but its exit location was unavailable: {error:#}"
                ));
                None
            }
        }
    } else {
        None
    };

    // Strip launcher-only fields and resolve "auto" sentinels before serialising.
    let mut raw = stored.config.clone();
    raw.remove("_meta");
    crate::template_validation::remove_unsupported_fields(&mut raw);
    if crate::runtime::IdentityRuntime::installed()
        .is_some_and(|runtime| runtime.uses_audited_windows_engine())
    {
        crate::template_validation::remove_unavailable_graphics(&mut raw);
    }
    warnings.extend(crate::template_validation::identity_errors(&raw));
    let real_screen = settings::load()?.screen_resolution_mode.as_deref() == Some("real");
    if real_screen {
        // The engine's explicit fingerprint screen takes precedence over its
        // host screen switch. Leave the saved profile intact for other modes.
        raw.remove("screen");
    }
    launch_reservation
        .wait(resolve_auto_fields(
            profile_id,
            &mut raw,
            bound_proxy.as_ref(),
            session_geo.as_ref(),
        ))
        .await?;
    align_speech_voices(&mut raw);
    if let Some((entry, geo)) = bound_proxy.as_ref().zip(session_geo.as_ref()) {
        if !geo.country_code.is_empty() {
            warnings.extend(profile::enforce_session_network_identity(
                &mut stored,
                &entry.id,
                geo,
            )?);
        }
    }
    // ShardX Browser renders `name` as the blue label in its chrome. Override
    // only this launch-time clone: the launcher-visible NAME remains stored,
    // while profile id, user-data directory, noise seeds, and every actual
    // fingerprint setting stay untouched and isolated per browser.
    raw.insert(
        "name".into(),
        serde_json::Value::String(BROWSER_CHROME_LABEL.into()),
    );
    let json = serde_json::to_string(&raw).context("serialize profile")?;

    // Prepare files only after the bound proxy passes preflight.
    let udd = profile::user_data_dir(profile_id)?;
    let extension_paths =
        crate::extensions::prepare_profile_load_paths(profile_id, &stored.meta.extensions, &udd)?;
    if let Some(enabled) = raw
        .get("navigator")
        .and_then(|nav| nav.get("do_not_track"))
        .and_then(serde_json::Value::as_bool)
    {
        apply_do_not_track(&udd, enabled)?;
    }
    let launch_bin = if headless {
        bin.clone()
    } else {
        let taskbar_label = stored.effective_taskbar_label();
        match crate::taskbar_icon::prepare_profile_binary(&bin, profile_id, &taskbar_label) {
            Ok(profile_binary) => profile_binary,
            Err(error) => {
                eprintln!(
                    "[launcher] taskbar badge unavailable for {profile_id}: {error:#}; using original browser binary"
                );
                bin.clone()
            }
        }
    };

    // Pass fingerprint by file path — inline JSON overflows Windows' 32767-char CreateProcess limit.
    let fp_file = udd.join("fingerprint.json");
    std::fs::write(&fp_file, &json).context("write fingerprint.json")?;

    // Pre-warm Widevine CDM to avoid first-DRM-page component-updater stall.
    if let Err(e) = install_widevine(&udd) {
        eprintln!("[launcher] widevine pre-warm skipped: {e}");
    }

    let mut launch_args = Vec::<OsString>::new();
    // The current ShardX engine keeps library extensions not selected for this
    // launch unloaded, while preserving extensions installed inside the profile.
    launch_args.push(
        format!(
            "--shardx-extension-library={}",
            store::extensions_dir()?.display()
        )
        .into(),
    );
    if !extension_paths.is_empty() {
        let joined = extension_paths
            .iter()
            .map(|path| path.to_string_lossy())
            .collect::<Vec<_>>()
            .join(",");
        launch_args.push(format!("--load-extension={joined}").into());
    }
    launch_args.push(format!("--fingerprint-profile={}", fp_file.display()).into());
    launch_args.push(format!("--user-data-dir={}", udd.display()).into());
    launch_args.push("--no-first-run".into());
    launch_args.push("--disable-quic".into());
    eprintln!("[launcher] QUIC disabled by launcher policy");

    // Disable Chromium's GPU service for WebGPU; the navigator API remains available.
    let webgpu_present = raw.get("webgpu").map(|v| !v.is_null()).unwrap_or(false);
    if !webgpu_present {
        launch_args.push("--disable-features=WebGPUService".into());
    }

    // Interactive launches: restore previous session, suppress crash bubble.
    if !headless && !enable_cdp {
        launch_args.push("--restore-last-session".into());
        launch_args.push("--hide-crash-restore-bubble".into());
    }

    match bound_proxy.as_ref() {
        Some(p) => {
            launch_args.push(format!("--proxy-server={}", p.to_proxy_server_arg()).into());
        }
        None => {
            // Chromium falls back to the OS proxy (e.g. Clash system proxy) when
            // no proxy switch is given; a direct profile must bypass it explicitly.
            launch_args.push("--no-proxy-server".into());
            eprintln!("[launcher] no proxy bound -> --no-proxy-server (OS proxy bypassed)");
        }
    }

    // WebRTC IP policy: block / tcp_only / auto (auto = relay if UDP, else tcp_only).
    let webrtc_mode = raw
        .get("webrtc")
        .and_then(|v| v.as_str())
        .unwrap_or("block");
    let proxy_public_ip = session_geo
        .as_ref()
        .map(|geo| geo.ip.as_str())
        .filter(|ip| !ip.is_empty());
    let (webrtc_args, webrtc_log) = webrtc_launch_args(
        webrtc_mode,
        bound_proxy.is_some(),
        proxy_udp_ok,
        proxy_public_ip,
    );
    launch_args.extend(webrtc_args);
    eprintln!("{webrtc_log}");

    // Screen resolution mode: presence-only switch to use host monitor.
    if real_screen {
        launch_args.push("--shardx-real-screen".into());
    }

    // CDP: port=0 makes Chrome pick free port and write DevToolsActivePort.
    if enable_cdp {
        let _ = std::fs::remove_file(udd.join("DevToolsActivePort"));
        launch_args.push("--remote-debugging-port=0".into());
        launch_args.push("--remote-allow-origins=*".into());
    }

    if headless {
        launch_args.push("--headless=new".into());
    }

    launch_reservation.commit()?;
    let (child, taskbar_binary, actual_launch_bin) = match browser_command(
        &launch_bin,
        &launch_args,
    )
    .spawn()
    {
        Ok(child) => {
            let taskbar_binary = (launch_bin != bin).then(|| launch_bin.clone());
            (child, taskbar_binary, launch_bin.clone())
        }
        Err(badge_error) if launch_bin != bin => {
            // Some endpoint-security products allow resource creation but block
            // the modified copy at CreateProcess time. Preserve browser access
            // by retrying once with the untouched engine and identical args.
            eprintln!(
                "[launcher] profile taskbar binary failed to start for {profile_id}: {badge_error}; retrying original browser binary"
            );
            let child = browser_command(&bin, &launch_args)
                .spawn()
                .with_context(|| {
                    format!("spawn original ShardX after taskbar launcher failed: {badge_error}")
                })?;
            (child, None, bin.clone())
        }
        Err(error) => return Err(error).context("spawn ShardX"),
    };
    let pid = Tracker::shared().track(
        profile_id.to_string(),
        child,
        &actual_launch_bin,
        &udd,
        stored.meta.temporary,
    );
    if let Some(taskbar_binary) = taskbar_binary {
        crate::taskbar_icon::watch_profile_taskbar(pid, profile_id.to_string(), taskbar_binary);
    }

    if let Err(error) = profile::touch_launched(profile_id, None) {
        // The child is already running and tracked. Metadata failure must not
        // turn a successful launch into a false error that encourages retries.
        eprintln!("[launcher] browser started but last-run metadata could not be saved for {profile_id}: {error}");
    }

    let cdp = if enable_cdp {
        match read_devtools_endpoint(&udd).await {
            Some(c) => {
                eprintln!(
                    "[launcher] CDP ready for {profile_id}: {}",
                    c.web_socket_debugger_url
                );
                Tracker::shared().set_cdp(profile_id, pid, c.clone());
                Some(c)
            }
            None => {
                eprintln!("[launcher] CDP: DevToolsActivePort not found within timeout");
                None
            }
        }
    } else {
        None
    };

    Ok(LaunchOutcome { pid, cdp, warnings })
}

/// True only when both stored display blocks exactly match the bound library
/// donor. A normally created profile has already been clamped and therefore no
/// longer matches; the equality is the migration marker left by the old editor.
fn display_matches_fingerprint_template(stored: &profile::StoredProfile) -> bool {
    let Some(preset_id) = stored.meta.gpu_preset_id.as_deref() else {
        return false;
    };
    let Ok(Some(fingerprint)) = crate::fingerprints::get(preset_id) else {
        return false;
    };
    let Some(template) = fingerprint.payload.as_object() else {
        return false;
    };

    ["screen", "window"].into_iter().all(|key| {
        let stored_value = stored.config.get(key);
        stored_value.is_some() && stored_value == template.get(key)
    })
}

fn browser_command(binary: &Path, args: &[OsString]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(binary);
    command.args(args);
    command.stdout(Stdio::null()).stderr(Stdio::null());
    // 0x08000000 = CREATE_NO_WINDOW — suppress the brief console flash when a
    // Tauri GUI app spawns the engine binary.
    command.creation_flags(0x08000000);
    command
}

/// Poll `<udd>/DevToolsActivePort` for ~6s; line 1 = port, line 2 = ws path.
async fn read_devtools_endpoint(udd: &Path) -> Option<process::CdpInfo> {
    let file = udd.join("DevToolsActivePort");
    for _ in 0..60 {
        if let Ok(txt) = std::fs::read_to_string(&file) {
            let mut lines = txt.lines();
            if let (Some(port_s), Some(path)) = (lines.next(), lines.next()) {
                if let Ok(port) = port_s.trim().parse::<u16>() {
                    return Some(process::CdpInfo {
                        port,
                        http_url: format!("http://127.0.0.1:{port}"),
                        web_socket_debugger_url: format!("ws://127.0.0.1:{port}{}", path.trim()),
                    });
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    None
}

type BrowserConfig = serde_json::Map<String, serde_json::Value>;

const WEBRTC_IP_HANDLING_DISABLE_NON_PROXIED_UDP: &str =
    "--webrtc-ip-handling-policy=disable_non_proxied_udp";
const PROVIDER_GEO_ACCURACY_MIN_METERS: f64 = 1_000.0;
const PROVIDER_GEO_ACCURACY_MAX_METERS: f64 = 20_000.0;
const FALLBACK_GEO_ACCURACY_MIN_METERS: u64 = 1_500;
const FALLBACK_GEO_ACCURACY_MAX_METERS: u64 = 5_000;

fn webrtc_launch_args(
    mode: &str,
    has_proxy: bool,
    proxy_udp_ok: bool,
    proxy_public_ip: Option<&str>,
) -> (Vec<OsString>, &'static str) {
    let mut args = Vec::<OsString>::new();
    match mode {
        "block" => {
            args.push(WEBRTC_IP_HANDLING_DISABLE_NON_PROXIED_UDP.into());
            args.push("--shardx-webrtc-policy=block".into());
            (
                args,
                "[launcher] WebRTC blocked (servers stripped, relay-only, UDP off)",
            )
        }
        "tcp_only" => {
            args.push(WEBRTC_IP_HANDLING_DISABLE_NON_PROXIED_UDP.into());
            args.push("--shardx-webrtc-policy=tcp_only".into());
            if let Some(ip) = proxy_public_ip {
                args.push(format!("--shardx-webrtc-public-ip={ip}").into());
            }
            (
                args,
                "[launcher] WebRTC: TCP-only (servers stripped, mDNS host only, UDP off)",
            )
        }
        _ => {
            if !has_proxy {
                // No proxy bound — let WebRTC use the host network natively
                // (real IP shows in ICE candidates, which is what the user wants
                // when they explicitly didn't bind a proxy).
                (args, "[launcher] WebRTC auto -> native (no proxy bound)")
            } else if !proxy_udp_ok {
                args.push(WEBRTC_IP_HANDLING_DISABLE_NON_PROXIED_UDP.into());
                args.push("--shardx-webrtc-policy=tcp_only".into());
                if let Some(ip) = proxy_public_ip {
                    args.push(format!("--shardx-webrtc-public-ip={ip}").into());
                }
                (
                    args,
                    "[launcher] WebRTC auto -> TCP-only (no proxied UDP available)",
                )
            } else {
                (args, "[launcher] WebRTC auto -> through proxy UDP relay")
            }
        }
    }
}

fn auto_geolocation_accuracy(profile_id: &str, geo: &proxy::GeoInfo) -> f64 {
    if let Some(meters) = geo
        .accuracy_meters
        .filter(|value| value.is_finite() && *value > 0.0)
    {
        return meters
            .clamp(
                PROVIDER_GEO_ACCURACY_MIN_METERS,
                PROVIDER_GEO_ACCURACY_MAX_METERS,
            )
            .round();
    }
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(profile_id.as_bytes());
    hasher.update(b"|");
    if let (Some(lat), Some(lng)) = (geo.latitude, geo.longitude) {
        hasher.update(format!("{lat:.4},{lng:.4}").as_bytes());
    }
    let digest = hasher.finalize();
    let sample = u64::from_le_bytes(digest[..8].try_into().expect("sha256 has 32 bytes"));
    let span = FALLBACK_GEO_ACCURACY_MAX_METERS - FALLBACK_GEO_ACCURACY_MIN_METERS + 1;
    (FALLBACK_GEO_ACCURACY_MIN_METERS + (sample % span)) as f64
}

fn normalize_locale_tag(tag: &str) -> String {
    tag.trim().replace('_', "-").to_ascii_lowercase()
}

fn windows_local_voices_for_locale(locale: &str) -> (&'static str, &'static [&'static str]) {
    let normalized = normalize_locale_tag(locale);
    match normalized.as_str() {
        "en-us" => (
            "en-US",
            &[
                "Microsoft David - English (United States)",
                "Microsoft Mark - English (United States)",
                "Microsoft Zira - English (United States)",
            ],
        ),
        "en-gb" => (
            "en-GB",
            &[
                "Microsoft George - English (United Kingdom)",
                "Microsoft Hazel - English (United Kingdom)",
                "Microsoft Susan - English (United Kingdom)",
            ],
        ),
        "en-au" => (
            "en-AU",
            &[
                "Microsoft Catherine - English (Australia)",
                "Microsoft James - English (Australia)",
            ],
        ),
        "en-ca" => (
            "en-CA",
            &[
                "Microsoft Linda - English (Canada)",
                "Microsoft Richard - English (Canada)",
            ],
        ),
        "en-ie" => ("en-IE", &["Microsoft Sean - English (Ireland)"]),
        "en-in" => (
            "en-IN",
            &[
                "Microsoft Heera - English (India)",
                "Microsoft Ravi - English (India)",
            ],
        ),
        "ja-jp" | "ja" => (
            "ja-JP",
            &[
                "Microsoft Ayumi - Japanese (Japan)",
                "Microsoft Haruka - Japanese (Japan)",
                "Microsoft Ichiro - Japanese (Japan)",
            ],
        ),
        "zh-cn" | "zh-hans" | "zh-hans-cn" => (
            "zh-CN",
            &[
                "Microsoft Huihui - Chinese (Simplified, PRC)",
                "Microsoft Kangkang - Chinese (Simplified, PRC)",
                "Microsoft Yaoyao - Chinese (Simplified, PRC)",
            ],
        ),
        "zh-tw" | "zh-hant" | "zh-hant-tw" => (
            "zh-TW",
            &[
                "Microsoft Hanhan - Chinese (Traditional, Taiwan)",
                "Microsoft Yating - Chinese (Traditional, Taiwan)",
                "Microsoft Zhiwei - Chinese (Traditional, Taiwan)",
            ],
        ),
        "zh-hk" => (
            "zh-HK",
            &[
                "Microsoft Danny - Chinese (Traditional, Hong Kong S.A.R.)",
                "Microsoft Tracy - Chinese (Traditional, Hong Kong S.A.R.)",
            ],
        ),
        "de-at" => ("de-AT", &["Microsoft Michael - German (Austria)"]),
        "de-ch" => ("de-CH", &["Microsoft Karsten - German (Switzerland)"]),
        "de-de" | "de" => (
            "de-DE",
            &[
                "Microsoft Hedda - German (Germany)",
                "Microsoft Katja - German (Germany)",
                "Microsoft Stefan - German (Germany)",
            ],
        ),
        "fr-ca" => (
            "fr-CA",
            &[
                "Microsoft Caroline - French (Canada)",
                "Microsoft Claude - French (Canada)",
                "Microsoft Nathalie - French (Canada)",
            ],
        ),
        "fr-ch" => ("fr-CH", &["Microsoft Guillaume - French (Switzerland)"]),
        "fr-fr" | "fr-be" | "fr" => (
            "fr-FR",
            &[
                "Microsoft Hortense - French (France)",
                "Microsoft Julie - French (France)",
                "Microsoft Paul - French (France)",
            ],
        ),
        "es-es" | "es" => (
            "es-ES",
            &[
                "Microsoft Helena - Spanish (Spain)",
                "Microsoft Laura - Spanish (Spain)",
                "Microsoft Pablo - Spanish (Spain)",
            ],
        ),
        "es-mx" | "es-ar" | "es-co" | "es-cl" => (
            "es-MX",
            &[
                "Microsoft Raul - Spanish (Mexico)",
                "Microsoft Sabina - Spanish (Mexico)",
            ],
        ),
        "ko-kr" | "ko" => ("ko-KR", &["Microsoft Heami - Korean (Korea)"]),
        "it-it" | "it" => (
            "it-IT",
            &[
                "Microsoft Cosimo - Italian (Italy)",
                "Microsoft Elsa - Italian (Italy)",
            ],
        ),
        "pt-br" => (
            "pt-BR",
            &[
                "Microsoft Daniel - Portuguese (Brazil)",
                "Microsoft Maria - Portuguese (Brazil)",
            ],
        ),
        "pt-pt" | "pt" => ("pt-PT", &["Microsoft Helia - Portuguese (Portugal)"]),
        "ro-ro" | "ro" => ("ro-RO", &["Microsoft Andrei - Romanian (Romania)"]),
        "tr-tr" | "tr" => ("tr-TR", &["Microsoft Tolga - Turkish (Turkey)"]),
        "pl-pl" | "pl" => (
            "pl-PL",
            &[
                "Microsoft Adam - Polish (Poland)",
                "Microsoft Paulina - Polish (Poland)",
            ],
        ),
        "nl-nl" | "nl-be" | "nl" => ("nl-NL", &["Microsoft Frank - Dutch (Netherlands)"]),
        "ru-ru" | "ru" => (
            "ru-RU",
            &[
                "Microsoft Irina - Russian (Russia)",
                "Microsoft Pavel - Russian (Russia)",
            ],
        ),
        "el-gr" | "el" => ("el-GR", &["Microsoft Stefanos - Greek (Greece)"]),
        "cs-cz" | "cs" => ("cs-CZ", &["Microsoft Jakub - Czech (Czech Republic)"]),
        "sv-se" | "sv" => ("sv-SE", &["Microsoft Bengt - Swedish (Sweden)"]),
        "fi-fi" | "fi" => ("fi-FI", &["Microsoft Heidi - Finnish (Finland)"]),
        "nb-no" | "no-no" | "nb" | "no" => ("nb-NO", &["Microsoft Jon - Norwegian (Norway)"]),
        "da-dk" | "da" => ("da-DK", &["Microsoft Helle - Danish (Denmark)"]),
        "hu-hu" | "hu" => ("hu-HU", &["Microsoft Szabolcs - Hungarian (Hungary)"]),
        "bg-bg" | "bg" => ("bg-BG", &["Microsoft Ivan - Bulgarian (Bulgaria)"]),
        "hr-hr" | "hr" => ("hr-HR", &["Microsoft Matej - Croatian (Croatia)"]),
        "sk-sk" | "sk" => ("sk-SK", &["Microsoft Filip - Slovak (Slovakia)"]),
        "sl-si" | "sl" => ("sl-SI", &["Microsoft Lado - Slovenian (Slovenia)"]),
        "ar-sa" | "ar" => ("ar-SA", &["Microsoft Naayf - Arabic (Saudi Arabia)"]),
        "he-il" | "he" => ("he-IL", &["Microsoft Asaf - Hebrew (Israel)"]),
        "id-id" | "id" => ("id-ID", &["Microsoft Andika - Indonesian (Indonesia)"]),
        "ms-my" | "ms" => ("ms-MY", &["Microsoft Rizwan - Malay (Malaysia)"]),
        "vi-vn" | "vi" => ("vi-VN", &["Microsoft An - Vietnamese (Vietnam)"]),
        "th-th" | "th" => ("th-TH", &["Microsoft Pattara - Thai (Thailand)"]),
        "hi-in" | "hi" => (
            "hi-IN",
            &[
                "Microsoft Hemant - Hindi (India)",
                "Microsoft Kalpana - Hindi (India)",
            ],
        ),
        other => match other.split('-').next().unwrap_or("") {
            "ja" => windows_local_voices_for_locale("ja-JP"),
            "zh" => windows_local_voices_for_locale("zh-CN"),
            "de" => windows_local_voices_for_locale("de-DE"),
            "fr" => windows_local_voices_for_locale("fr-FR"),
            "es" => windows_local_voices_for_locale("es-ES"),
            "ko" => windows_local_voices_for_locale("ko-KR"),
            "it" => windows_local_voices_for_locale("it-IT"),
            "pt" => windows_local_voices_for_locale("pt-BR"),
            "ro" => windows_local_voices_for_locale("ro-RO"),
            "tr" => windows_local_voices_for_locale("tr-TR"),
            "pl" => windows_local_voices_for_locale("pl-PL"),
            "nl" => windows_local_voices_for_locale("nl-NL"),
            "ru" => windows_local_voices_for_locale("ru-RU"),
            "el" => windows_local_voices_for_locale("el-GR"),
            "cs" => windows_local_voices_for_locale("cs-CZ"),
            "sv" => windows_local_voices_for_locale("sv-SE"),
            "fi" => windows_local_voices_for_locale("fi-FI"),
            "nb" | "no" => windows_local_voices_for_locale("nb-NO"),
            "da" => windows_local_voices_for_locale("da-DK"),
            "hu" => windows_local_voices_for_locale("hu-HU"),
            "bg" => windows_local_voices_for_locale("bg-BG"),
            "hr" => windows_local_voices_for_locale("hr-HR"),
            "sk" => windows_local_voices_for_locale("sk-SK"),
            "sl" => windows_local_voices_for_locale("sl-SI"),
            "ar" => windows_local_voices_for_locale("ar-SA"),
            "he" => windows_local_voices_for_locale("he-IL"),
            "id" => windows_local_voices_for_locale("id-ID"),
            "ms" => windows_local_voices_for_locale("ms-MY"),
            "vi" => windows_local_voices_for_locale("vi-VN"),
            "th" => windows_local_voices_for_locale("th-TH"),
            "hi" => windows_local_voices_for_locale("hi-IN"),
            _ => windows_local_voices_for_locale("en-US"),
        },
    }
}

fn select_default_voice(voices: &mut [serde_json::Value], normalized_locale: &str) {
    let base = normalized_locale
        .split('-')
        .next()
        .unwrap_or(normalized_locale);
    let matches_tier = |voice: &serde_json::Value, require_local: bool, exact: bool| {
        let is_local = voice
            .get("local_service")
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        if require_local && !is_local {
            return false;
        }
        let Some(lang) = voice.get("lang").and_then(serde_json::Value::as_str) else {
            return false;
        };
        let norm = normalize_locale_tag(lang);
        if exact {
            norm == normalized_locale
        } else {
            norm.split('-').next() == Some(base)
        }
    };
    let best_tier = [(true, true), (true, false), (false, true), (false, false)]
        .into_iter()
        .find(|&(require_local, exact)| {
            voices
                .iter()
                .any(|voice| matches_tier(voice, require_local, exact))
        });
    let Some((require_local, exact)) = best_tier else {
        return;
    };
    let current_default = voices.iter().position(|voice| {
        voice.get("is_default").and_then(serde_json::Value::as_bool) == Some(true)
            && matches_tier(voice, require_local, exact)
    });
    let default_idx = current_default.or_else(|| {
        voices
            .iter()
            .position(|voice| matches_tier(voice, require_local, exact))
    });
    if let Some(default_idx) = default_idx {
        for (index, voice) in voices.iter_mut().enumerate() {
            if let Some(obj) = voice.as_object_mut() {
                obj.insert(
                    "is_default".into(),
                    serde_json::Value::Bool(index == default_idx),
                );
            }
        }
    }
}

fn align_speech_voices(cfg: &mut BrowserConfig) {
    let Some(platform) = cfg
        .get("navigator")
        .and_then(|nav| nav.get("platform"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    let Some(locale) = cfg
        .get("navigator")
        .and_then(|nav| nav.get("language"))
        .and_then(serde_json::Value::as_str)
        .filter(|lang| !lang.trim().is_empty() && *lang != "auto")
        .map(normalize_locale_tag)
    else {
        return;
    };
    let Some(voices) = cfg
        .get_mut("speech")
        .and_then(|speech| speech.get_mut("voices"))
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    if voices.is_empty() {
        return;
    }

    match platform.as_str() {
        "Windows" => {
            let locale_base = locale.split('-').next().unwrap_or(&locale);
            let existing_local_exact = voices.iter().any(|voice| {
                voice
                    .get("local_service")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
                    && voice
                        .get("lang")
                        .and_then(serde_json::Value::as_str)
                        .map(normalize_locale_tag)
                        .is_some_and(|norm| norm == locale)
            });
            if existing_local_exact {
                select_default_voice(voices, &locale);
                return;
            }
            let (target_lang, names) = windows_local_voices_for_locale(&locale);
            let target_norm = normalize_locale_tag(target_lang);
            let target_base = target_norm.split('-').next().unwrap_or(&target_norm);
            let existing_local_matches_requested_base = voices.iter().any(|voice| {
                voice
                    .get("local_service")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
                    && voice
                        .get("lang")
                        .and_then(serde_json::Value::as_str)
                        .map(normalize_locale_tag)
                        .is_some_and(|norm| norm.split('-').next() == Some(locale_base))
            });
            if target_base != locale_base && existing_local_matches_requested_base {
                select_default_voice(voices, &locale);
                return;
            }
            let existing_local_matches_target = voices.iter().any(|voice| {
                voice
                    .get("local_service")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
                    && voice
                        .get("lang")
                        .and_then(serde_json::Value::as_str)
                        .map(normalize_locale_tag)
                        .is_some_and(|norm| norm == target_norm)
            });
            if existing_local_matches_target {
                select_default_voice(voices, &target_norm);
                return;
            }
            let mut remote_voices: Vec<serde_json::Value> = voices
                .drain(..)
                .filter(|voice| {
                    voice
                        .get("local_service")
                        .and_then(serde_json::Value::as_bool)
                        != Some(true)
                })
                .collect();
            for voice in &mut remote_voices {
                if let Some(obj) = voice.as_object_mut() {
                    obj.insert("is_default".into(), serde_json::Value::Bool(false));
                }
            }
            let mut aligned = Vec::with_capacity(names.len() + remote_voices.len());
            for (index, name) in names.iter().enumerate() {
                aligned.push(serde_json::json!({
                    "is_default": index == 0,
                    "lang": target_lang,
                    "local_service": true,
                    "name": name,
                }));
            }
            aligned.extend(remote_voices);
            *voices = aligned;
        }
        "macOS" | "Linux" | "Android" => {
            select_default_voice(voices, &locale);
        }
        _ => {}
    }
}

fn auto_fields(config: &BrowserConfig) -> (bool, bool, bool) {
    (
        config.get("timezone").and_then(|value| value.as_str()) == Some("auto"),
        config
            .get("navigator")
            .and_then(|value| value.get("language"))
            .and_then(|value| value.as_str())
            == Some("auto"),
        config
            .get("geolocation")
            .and_then(|value| value.get("mode"))
            .and_then(|value| value.as_str())
            == Some("auto"),
    )
}

fn geo_fields_missing(config: &BrowserConfig, geo: Option<&proxy::GeoInfo>) -> Vec<&'static str> {
    let (timezone, language, location) = auto_fields(config);
    [
        (
            timezone && geo.is_none_or(|geo| geo.timezone.trim().is_empty()),
            "timezone",
        ),
        (
            language && geo.is_none_or(|geo| geo.country_code.trim().is_empty()),
            "language",
        ),
        (
            location && geo.is_none_or(|geo| geo.latitude.is_none() || geo.longitude.is_none()),
            "geolocation",
        ),
    ]
    .into_iter()
    .filter_map(|(missing, field)| missing.then_some(field))
    .collect()
}

async fn resolve_auto_fields(
    profile_id: &str,
    cfg: &mut BrowserConfig,
    proxy_opt: Option<&proxy::ProxyEntry>,
    preflight_geo: Option<&proxy::GeoInfo>,
) -> Result<()> {
    let (want_tz_auto, want_lang_auto, want_geo_auto) = auto_fields(cfg);
    if !(want_tz_auto || want_lang_auto || want_geo_auto) {
        return Ok(());
    }
    let direct_geo = if proxy_opt.is_none() {
        proxy::geo_check_via(None, None).await.ok()
    } else {
        None
    };
    let geo = preflight_geo.or(direct_geo.as_ref());
    let missing = geo_fields_missing(cfg, geo);
    if !missing.is_empty() {
        let route = proxy_opt
            .map(|entry| format!("proxy {}", entry.name))
            .unwrap_or_else(|| "direct connection".into());
        anyhow::bail!("Could not resolve auto settings through {route}: {}. Test the connection or set these fields manually.", missing.join(", "));
    }
    let geo = geo.context("missing exit location")?;
    if want_tz_auto {
        cfg.insert("timezone".into(), geo.timezone.clone().into());
    }
    if want_lang_auto {
        let resolved_locale = proxy::country_to_locale(&geo.country_code).to_string();
        let base = resolved_locale
            .split('-')
            .next()
            .unwrap_or(&resolved_locale)
            .to_string();
        let accept = if resolved_locale == "en-US" {
            "en-US,en;q=0.9".to_string()
        } else {
            format!("{resolved_locale},{base};q=0.9,en-US;q=0.8,en;q=0.7")
        };
        let languages = if resolved_locale == "en-US" {
            vec![
                serde_json::Value::String("en-US".into()),
                serde_json::Value::String("en".into()),
            ]
        } else {
            vec![
                serde_json::Value::String(resolved_locale.clone()),
                serde_json::Value::String(base),
                serde_json::Value::String("en-US".into()),
                serde_json::Value::String("en".into()),
            ]
        };
        if let Some(nav) = cfg.get_mut("navigator").and_then(|v| v.as_object_mut()) {
            nav.insert(
                "language".into(),
                serde_json::Value::String(resolved_locale.clone()),
            );
            nav.insert("accept_language".into(), serde_json::Value::String(accept));
            nav.insert("languages".into(), serde_json::Value::Array(languages));
        }
        // Always overwrite icu_locale so it matches resolved navigator.language.
        cfg.insert(
            "icu_locale".into(),
            serde_json::Value::String(resolved_locale),
        );
    }

    if want_geo_auto {
        let accuracy = auto_geolocation_accuracy(profile_id, geo);
        cfg.insert("geolocation".into(), serde_json::json!({
            "mode": "manual", "latitude": geo.latitude, "longitude": geo.longitude, "accuracy": accuracy,
        }));
    }

    Ok(())
}

fn apply_do_not_track(user_data: &Path, enabled: bool) -> Result<()> {
    let state = user_data.join("Local State");
    let mut profiles = std::collections::BTreeSet::from(["Default".to_owned()]);
    match std::fs::read(&state) {
        Ok(bytes) => {
            let value: serde_json::Value =
                serde_json::from_slice(&bytes).context("Read Chromium Local State for DNT")?;
            if let Some(entries) = value
                .pointer("/profile/info_cache")
                .and_then(serde_json::Value::as_object)
            {
                profiles.extend(entries.keys().cloned());
            }
            if let Some(name) = value
                .pointer("/profile/last_used")
                .and_then(serde_json::Value::as_str)
            {
                profiles.insert(name.to_owned());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Read Chromium Local State for DNT"),
    }
    let mut changes = Vec::new();
    for name in profiles {
        anyhow::ensure!(
            name != "." && name != ".." && !name.contains(['/', '\\', ':']) && !name.is_empty(),
            "Invalid Chromium profile directory for DNT"
        );
        let dir = user_data.join(&name);
        for path in [dir.clone(), dir.join("Preferences")] {
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                use std::os::windows::fs::MetadataExt;
                anyhow::ensure!(
                    meta.file_attributes() & 0x400 == 0,
                    "DNT preferences must not traverse a reparse point: {}",
                    path.display()
                );
            }
        }
        let path = dir.join("Preferences");
        let mut prefs: serde_json::Map<String, serde_json::Value> = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("Read Chromium preferences {}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Read Chromium preferences {}", path.display()))
            }
        };
        if prefs
            .get("enable_do_not_track")
            .and_then(serde_json::Value::as_bool)
            != Some(enabled)
        {
            prefs.insert("enable_do_not_track".into(), enabled.into());
            changes.push((path, serde_json::to_vec(&prefs)?));
        }
    }
    for (path, content) in changes {
        store::publish_bytes(&path, &content)
            .with_context(|| format!("Apply DNT to {}", path.display()))?;
    }
    Ok(())
}

/// Copy the installed runtime CDM into Chromium's per-profile versioned layout.
fn install_widevine(udd: &Path) -> Result<()> {
    let src = crate::runtime::widevine_dir()?;
    let manifest_path = src.join("manifest.json");
    let manifest_text = std::fs::read_to_string(&manifest_path).with_context(|| {
        format!(
            "read installed Widevine manifest {}",
            manifest_path.display()
        )
    })?;
    let manifest: serde_json::Value =
        serde_json::from_str(&manifest_text).context("parse widevine manifest.json")?;
    let version = manifest
        .get("version")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("widevine manifest missing `version`"))?;

    let widevine_root = udd.join("WidevineCdm");
    let versioned = widevine_root.join(version);
    if versioned.exists() {
        return Ok(());
    }
    // Clean up any stale flat layout from older launcher versions.
    let flat_manifest = widevine_root.join("manifest.json");
    if flat_manifest.exists() {
        for stray in ["manifest.json", "LICENSE", "_platform_specific"] {
            let p = widevine_root.join(stray);
            if p.is_dir() {
                let _ = std::fs::remove_dir_all(&p);
            } else if p.exists() {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    copy_dir_recursive(&src, &versioned)
        .with_context(|| format!("copy {} → {}", src.display(), versioned.display()))?;
    // Chromium reads this single-line marker on startup.
    std::fs::write(
        widevine_root.join("latest-component-updated-version"),
        version,
    )?;
    eprintln!("[launcher] widevine pre-warmed: {}", versioned.display());
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ty = entry.file_type()?;
        if ty.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if ty.is_symlink() {
            // Resolve symlinks so dst tree stays portable across hosts.
            let target = std::fs::read_link(&from)?;
            let resolved = if target.is_absolute() {
                target
            } else {
                from.parent().unwrap().join(target)
            };
            if resolved.is_dir() {
                copy_dir_recursive(&resolved, &to)?;
            } else {
                std::fs::copy(&resolved, &to)?;
            }
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Read host TZ from /etc/localtime symlink, fall back to $TZ.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn do_not_track_preserves_preferences_for_each_chromium_profile() {
        let store = store::TestStore::new();
        let prefs = r#"{"profile":{"name":"Keep"},"enable_do_not_track":false}"#;
        for name in ["Default", "Profile 2", "Profile 3"] {
            let dir = store.root.join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("Preferences"), prefs).unwrap();
        }
        std::fs::write(
            store.root.join("Local State"),
            r#"{"profile":{"info_cache":{"Profile 2":{}},"last_used":"Profile 3"}}"#,
        )
        .unwrap();
        for enabled in [true, false] {
            apply_do_not_track(&store.root, enabled).unwrap();
            for name in ["Default", "Profile 2", "Profile 3"] {
                let actual: serde_json::Value = serde_json::from_slice(
                    &std::fs::read(store.root.join(name).join("Preferences")).unwrap(),
                )
                .unwrap();
                assert_eq!(
                    actual,
                    serde_json::json!({"profile":{"name":"Keep"},"enable_do_not_track":enabled})
                );
            }
        }
        std::fs::write(store.root.join("Profile 2/Preferences"), b"{").unwrap();
        assert!(apply_do_not_track(&store.root, true).is_err());
        assert_eq!(
            std::fs::read(store.root.join("Profile 2/Preferences")).unwrap(),
            b"{"
        );
        let untouched: serde_json::Value =
            serde_json::from_slice(&std::fs::read(store.root.join("Default/Preferences")).unwrap())
                .unwrap();
        assert_eq!(untouched["enable_do_not_track"], false);
    }

    #[test]
    fn widevine_is_copied_from_the_installed_runtime() {
        let store = store::TestStore::new();
        let runtime = crate::runtime::widevine_dir().unwrap();
        assert!(runtime.starts_with(&store.root));
        let dll = Path::new("_platform_specific/win_x64/widevinecdm.dll");
        std::fs::create_dir_all(runtime.join(dll.parent().unwrap())).unwrap();
        let manifest = r#"{"version":"4.10.3050.0"}"#;
        std::fs::write(runtime.join("manifest.json"), manifest).unwrap();
        std::fs::write(runtime.join(dll), b"test CDM").unwrap();
        let user_data = store.root.join("test-profile");

        install_widevine(&user_data).unwrap();
        install_widevine(&user_data).unwrap();

        let cdm = user_data.join("WidevineCdm");
        let version = cdm.join("4.10.3050.0");
        assert_eq!(
            std::fs::read_to_string(cdm.join("latest-component-updated-version")).unwrap(),
            "4.10.3050.0"
        );
        assert_eq!(
            std::fs::read_to_string(version.join("manifest.json")).unwrap(),
            manifest
        );
        assert_eq!(std::fs::read(version.join(dll)).unwrap(), b"test CDM");
    }

    #[test]
    fn webrtc_launch_args_use_desktop_flag_for_restricted_modes() {
        let (block_args, _) = webrtc_launch_args("block", true, false, Some("198.51.100.1"));
        assert_eq!(
            block_args,
            vec![
                OsString::from("--webrtc-ip-handling-policy=disable_non_proxied_udp"),
                OsString::from("--shardx-webrtc-policy=block"),
            ]
        );
        let (tcp_args, _) = webrtc_launch_args("tcp_only", true, true, Some("198.51.100.1"));
        assert_eq!(
            tcp_args,
            vec![
                OsString::from("--webrtc-ip-handling-policy=disable_non_proxied_udp"),
                OsString::from("--shardx-webrtc-policy=tcp_only"),
                OsString::from("--shardx-webrtc-public-ip=198.51.100.1"),
            ]
        );
        let (auto_fallback, _) = webrtc_launch_args("auto", true, false, Some("198.51.100.1"));
        assert_eq!(auto_fallback, tcp_args);
        let (auto_udp, _) = webrtc_launch_args("auto", true, true, Some("198.51.100.1"));
        assert!(auto_udp.is_empty());
        let (auto_direct, _) = webrtc_launch_args("auto", false, false, None);
        assert!(auto_direct.is_empty());
    }

    #[test]
    fn auto_geolocation_accuracy_prefers_clamped_provider_and_falls_back_deterministically() {
        let base_geo = proxy::GeoInfo {
            ip: "198.51.100.7".into(),
            country: "United States".into(),
            country_code: "US".into(),
            region: "California".into(),
            city: "Los Angeles".into(),
            isp: "Test ISP".into(),
            timezone: "America/Los_Angeles".into(),
            latitude: Some(34.0522293),
            longitude: Some(-118.2436823),
            accuracy_meters: None,
            provider: "ipwho.is".into(),
        };
        let fallback_a = auto_geolocation_accuracy("profile-a", &base_geo);
        assert_eq!(
            fallback_a,
            auto_geolocation_accuracy("profile-a", &base_geo)
        );
        assert!((1_500.0..=5_000.0).contains(&fallback_a));
        let fallback_b = auto_geolocation_accuracy("profile-b", &base_geo);
        assert!((1_500.0..=5_000.0).contains(&fallback_b));
        assert_ne!(fallback_a, fallback_b);

        let mut with_provider = base_geo.clone();
        with_provider.accuracy_meters = Some(20_000.0);
        assert_eq!(
            auto_geolocation_accuracy("profile-a", &with_provider),
            20_000.0
        );
        with_provider.accuracy_meters = Some(500.0);
        assert_eq!(
            auto_geolocation_accuracy("profile-a", &with_provider),
            1_000.0
        );
        with_provider.accuracy_meters = Some(100_000.0);
        assert_eq!(
            auto_geolocation_accuracy("profile-a", &with_provider),
            20_000.0
        );
    }

    #[test]
    fn align_speech_voices_replaces_mismatched_windows_local_voices() {
        let mut cfg = serde_json::json!({
            "navigator": { "platform": "Windows", "language": "en-US" },
            "speech": {
                "voices": [
                    { "is_default": true, "lang": "ru-RU", "local_service": true, "name": "Microsoft Irina - Russian (Russia)" },
                    { "is_default": false, "lang": "ru-RU", "local_service": true, "name": "Microsoft Pavel - Russian (Russia)" },
                    { "is_default": false, "lang": "en-US", "local_service": false, "name": "Google US English" }
                ]
            }
        })
        .as_object()
        .unwrap()
        .clone();

        align_speech_voices(&mut cfg);
        let voices = cfg["speech"]["voices"].as_array().unwrap();
        assert_eq!(voices.len(), 4);
        assert_eq!(voices[0]["lang"], "en-US");
        assert_eq!(voices[0]["is_default"], true);
        assert_eq!(voices[0]["local_service"], true);
        assert_eq!(
            voices[0]["name"],
            "Microsoft David - English (United States)"
        );
        assert_eq!(voices[3]["name"], "Google US English");
        assert_eq!(voices[3]["local_service"], false);
        assert_eq!(voices[3]["is_default"], false);

        // Russian profile keeps Russian local voices unchanged.
        let mut ru_cfg = serde_json::json!({
            "navigator": { "platform": "Windows", "language": "ru-RU" },
            "speech": {
                "voices": [
                    { "is_default": true, "lang": "ru-RU", "local_service": true, "name": "Microsoft Irina - Russian (Russia)" }
                ]
            }
        })
        .as_object()
        .unwrap()
        .clone();
        align_speech_voices(&mut ru_cfg);
        assert_eq!(
            ru_cfg["speech"]["voices"][0]["name"],
            "Microsoft Irina - Russian (Russia)"
        );

        // Windows regional variants (en-IE, de-AT, de-CH) use official Windows local voices,
        // while languages without an offline Windows SAPI pack (uk-UA) fall back to en-US
        // unless the profile already carries a matching local voice.
        let mut ie_cfg = serde_json::json!({
            "navigator": { "platform": "Windows", "language": "en-IE" },
            "speech": {
                "voices": [
                    { "is_default": true, "lang": "ru-RU", "local_service": true, "name": "Microsoft Irina - Russian (Russia)" }
                ]
            }
        })
        .as_object()
        .unwrap()
        .clone();
        align_speech_voices(&mut ie_cfg);
        assert_eq!(ie_cfg["speech"]["voices"][0]["lang"], "en-IE");
        assert_eq!(
            ie_cfg["speech"]["voices"][0]["name"],
            "Microsoft Sean - English (Ireland)"
        );

        let mut at_cfg = serde_json::json!({
            "navigator": { "platform": "Windows", "language": "de-AT" },
            "speech": {
                "voices": [
                    { "is_default": true, "lang": "ru-RU", "local_service": true, "name": "Microsoft Irina - Russian (Russia)" }
                ]
            }
        })
        .as_object()
        .unwrap()
        .clone();
        align_speech_voices(&mut at_cfg);
        assert_eq!(at_cfg["speech"]["voices"][0]["lang"], "de-AT");
        assert_eq!(
            at_cfg["speech"]["voices"][0]["name"],
            "Microsoft Michael - German (Austria)"
        );

        // Preserve existing matching default voice (Pavel) and mixed-locale local voices (no-NO -> nb-NO).
        let mut pavel_cfg = serde_json::json!({
            "navigator": { "platform": "Windows", "language": "ru-RU" },
            "speech": {
                "voices": [
                    { "is_default": false, "lang": "ru-RU", "local_service": true, "name": "Microsoft Irina - Russian (Russia)" },
                    { "is_default": true, "lang": "ru-RU", "local_service": true, "name": "Microsoft Pavel - Russian (Russia)" }
                ]
            }
        })
        .as_object()
        .unwrap()
        .clone();
        align_speech_voices(&mut pavel_cfg);
        assert_eq!(pavel_cfg["speech"]["voices"][0]["is_default"], false);
        assert_eq!(pavel_cfg["speech"]["voices"][1]["is_default"], true);

        let mut mixed_no_cfg = serde_json::json!({
            "navigator": { "platform": "Windows", "language": "no-NO" },
            "speech": {
                "voices": [
                    { "is_default": true, "lang": "en-US", "local_service": true, "name": "Microsoft David - English (United States)" },
                    { "is_default": false, "lang": "nb-NO", "local_service": true, "name": "Custom Norwegian" }
                ]
            }
        })
        .as_object()
        .unwrap()
        .clone();
        align_speech_voices(&mut mixed_no_cfg);
        assert_eq!(
            mixed_no_cfg["speech"]["voices"][1]["name"],
            "Custom Norwegian"
        );
        assert_eq!(mixed_no_cfg["speech"]["voices"][1]["is_default"], true);

        let mut custom_win = serde_json::json!({
            "navigator": { "platform": "Windows", "language": "be-BY" },
            "speech": {
                "voices": [
                    { "is_default": false, "lang": "be-BY", "local_service": true, "name": "Custom Belarusian" }
                ]
            }
        })
        .as_object()
        .unwrap()
        .clone();
        align_speech_voices(&mut custom_win);
        assert_eq!(
            custom_win["speech"]["voices"][0]["name"],
            "Custom Belarusian"
        );
        assert_eq!(custom_win["speech"]["voices"][0]["is_default"], true);

        // macOS normalizes underscores (en_GB -> en-GB) and Linux aligns remote default voice.
        let mut mac_cfg = serde_json::json!({
            "navigator": { "platform": "macOS", "language": "en_GB" },
            "speech": {
                "voices": [
                    { "is_default": true, "lang": "en-US", "local_service": true, "name": "Samantha" },
                    { "is_default": false, "lang": "en-GB", "local_service": true, "name": "Daniel" }
                ]
            }
        })
        .as_object()
        .unwrap()
        .clone();
        align_speech_voices(&mut mac_cfg);
        assert_eq!(mac_cfg["speech"]["voices"][0]["is_default"], false);
        assert_eq!(mac_cfg["speech"]["voices"][1]["is_default"], true);

        let mut linux_cfg = serde_json::json!({
            "navigator": { "platform": "Linux", "language": "ja-JP" },
            "speech": {
                "voices": [
                    { "is_default": true, "lang": "de-DE", "local_service": false, "name": "Google Deutsch" },
                    { "is_default": false, "lang": "ja-JP", "local_service": false, "name": "Google 日本語" }
                ]
            }
        })
        .as_object()
        .unwrap()
        .clone();
        align_speech_voices(&mut linux_cfg);
        assert_eq!(linux_cfg["speech"]["voices"][0]["is_default"], false);
        assert_eq!(linux_cfg["speech"]["voices"][1]["is_default"], true);
    }
}
