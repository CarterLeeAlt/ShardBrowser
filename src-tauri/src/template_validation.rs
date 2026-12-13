use serde_json::{Map, Value};

pub(crate) fn remove_unsupported_fields(config: &mut Map<String, Value>) {
    if config
        .get("navigator")
        .and_then(|nav| nav.get("platform"))
        .and_then(Value::as_str)
        == Some("Linux")
    {
        for name in ["navigator", "client_hints"] {
            if let Some(group) = config.get_mut(name).and_then(Value::as_object_mut) {
                group.remove("platform_version");
            }
        }
    }
}

/// These optional features were absent on the Windows 158.0.8127.36 build 3 runtime.
pub(crate) fn remove_unavailable_graphics(config: &mut Map<String, Value>) {
    let platform = config
        .get("navigator")
        .and_then(|nav| nav.get("platform"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    for (group, field) in [
        ("webgl", "extensions"),
        ("webgl", "extensions_v2"),
        ("webgpu", "features"),
    ] {
        let Some(features) = config
            .get_mut(group)
            .and_then(|value| value.get_mut(field))
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        features.retain(|feature| {
            let Some(name) = feature.as_str() else {
                return true;
            };
            match (group, platform.as_str(), name) {
                (
                    "webgl",
                    "macOS" | "Linux" | "Android",
                    "WEBGL_compressed_texture_astc"
                    | "WEBGL_compressed_texture_etc"
                    | "WEBGL_compressed_texture_etc1",
                ) => false,
                ("webgl", "macOS", "WEBGL_compressed_texture_pvrtc") => false,
                ("webgl", "macOS" | "Android", "WEBGL_render_shared_exponent")
                    if field == "extensions_v2" =>
                {
                    false
                }
                ("webgpu", "Windows" | "macOS" | "Android", "shader-f16") => false,
                ("webgpu", "macOS" | "Windows", "subgroup-size-control") => false,
                (
                    "webgpu",
                    "macOS" | "Android",
                    "texture-compression-astc"
                    | "texture-compression-astc-sliced-3d"
                    | "texture-compression-etc2",
                ) => false,
                ("webgpu", "macOS", "atomic-vec2u-min-max" | "texture-compression-unaligned") => {
                    false
                }
                _ => true,
            }
        });
    }
}

pub(crate) fn identity_fields(config: &Map<String, Value>) -> [Option<&Value>; 5] {
    let nav = config.get("navigator");
    [
        nav.and_then(|value| value.get("platform")),
        nav.and_then(|value| value.get("platform_value")),
        nav.and_then(|value| value.get("user_agent")),
        nav.and_then(|value| value.get("platform_version")),
        config.get("client_hints"),
    ]
}

/// Validate explicitly configured browser identity fields.
pub(crate) fn identity_errors(config: &Map<String, Value>) -> Vec<String> {
    let nav = config.get("navigator").unwrap_or(&Value::Null);
    let hints = config.get("client_hints").unwrap_or(&Value::Null);
    let platform = nav.get("platform").and_then(Value::as_str);
    let ua = nav.get("user_agent").and_then(Value::as_str);
    let mut issues = Vec::new();
    if let Some(platform) = platform {
        if !matches!(platform, "Windows" | "macOS" | "Linux" | "Android") {
            issues.push(format!("navigator.platform: {platform}"));
        }
        if let Some(ua) = ua {
            let ua_platform = if ua.contains("Android") {
                Some("Android")
            } else if ua.contains("Windows") {
                Some("Windows")
            } else if ua.contains("Macintosh") {
                Some("macOS")
            } else if ua.contains("Linux") {
                Some("Linux")
            } else {
                None
            };
            if ua_platform != Some(platform) {
                issues.push(format!(
                    "navigator.user_agent: {ua} · navigator.platform: {platform}"
                ));
            }
        }
        if let Some(value) = nav.get("platform_value").and_then(Value::as_str) {
            let matches_platform = match platform {
                "Windows" => value == "Win32",
                "macOS" => value == "MacIntel",
                "Linux" | "Android" => value.starts_with("Linux"),
                _ => false,
            };
            if !matches_platform {
                issues.push(format!(
                    "navigator.platform_value: {value} · navigator.platform: {platform}"
                ));
            }
        }
        if let Some(value) = hints.get("platform").and_then(Value::as_str) {
            if value != platform {
                issues.push(format!(
                    "client_hints.platform: {value} · navigator.platform: {platform}"
                ));
            }
        }
        if platform != "Android" && hints.get("mobile").and_then(Value::as_bool) == Some(true) {
            issues.push(format!(
                "client_hints.mobile: true · navigator.platform: {platform}"
            ));
        }
    }

    for (group, value, fields) in [
        (
            "navigator",
            nav,
            [
                "platform",
                "platform_value",
                "user_agent",
                "platform_version",
            ]
            .as_slice(),
        ),
        (
            "client_hints",
            hints,
            [
                "platform",
                "architecture",
                "bitness",
                "platform_version",
                "brand_version",
                "brand_full_version",
            ]
            .as_slice(),
        ),
    ] {
        if !value.is_null() && !value.is_object() {
            issues.push(format!("{group}: expected an object"));
        }
        for field in fields {
            if value.get(field).is_some_and(|item| !item.is_string()) {
                issues.push(format!("{group}.{field}: expected a string"));
            }
        }
    }
    if hints.get("mobile").is_some_and(|value| !value.is_boolean()) {
        issues.push("client_hints.mobile: expected a boolean".into());
    }
    if let Some(arch) = hints.get("architecture").and_then(Value::as_str) {
        if !matches!(arch, "" | "x86" | "arm") || (platform != Some("Android") && arch.is_empty()) {
            issues.push(format!("client_hints.architecture: {arch:?}"));
        }
        if let Some(ua) = ua {
            if (ua.contains("x86_64") || ua.contains("Win64; x64")) && arch == "arm" {
                issues.push(format!(
                    "client_hints.architecture: {arch} · navigator.user_agent: {ua}"
                ));
            }
        }
    }
    if let Some(bitness) = hints.get("bitness").and_then(Value::as_str) {
        if !matches!(bitness, "" | "32" | "64") {
            issues.push(format!("client_hints.bitness: {bitness:?}"));
        }
    }
    if let (Some(platform), Some(renderer)) = (
        platform,
        config
            .get("webgl")
            .and_then(|value| value.get("renderer"))
            .and_then(Value::as_str),
    ) {
        let api_platform = if renderer.contains("Direct3D") || renderer.contains("D3D11") {
            Some("Windows")
        } else if renderer.contains("Metal") {
            Some("macOS")
        } else {
            None
        };
        if api_platform.is_some_and(|expected| expected != platform) {
            issues.push(format!(
                "webgl.renderer: {renderer} · navigator.platform: {platform}"
            ));
        }
    }

    let major = ua
        .and_then(|ua| ua.split_once("Chrome/"))
        .and_then(|(_, version)| version.split('.').next());
    for field in ["brand_version", "brand_full_version"] {
        let hints_version = hints.get(field).and_then(Value::as_str);
        if let (Some(major), Some(hints_version)) = (major, hints_version) {
            if hints_version.split('.').next() != Some(major) {
                issues.push(format!(
                    "navigator.user_agent Chrome/{major} · client_hints.{field}: {hints_version}"
                ));
            }
        }
    }
    if let (Some(a), Some(b)) = (
        nav.get("platform_version").and_then(Value::as_str),
        hints.get("platform_version").and_then(Value::as_str),
    ) {
        if a != b {
            issues.push(format!(
                "navigator.platform_version: {a} · client_hints.platform_version: {b}"
            ));
        }
    }
    issues
}

pub(crate) fn check_identity(config: &Map<String, Value>) -> anyhow::Result<()> {
    let issues = identity_errors(config);
    if !issues.is_empty() {
        return Err(crate::errors::Failure::InvalidInput(issues.join("; ")).into());
    }
    Ok(())
}

pub(crate) fn template_errors(config: &Map<String, Value>) -> Vec<String> {
    let mut issues = identity_errors(config);
    let nav = config.get("navigator").unwrap_or(&Value::Null);
    for key in ["platform", "platform_value", "user_agent"] {
        if nav
            .get(key)
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            issues.push(format!("navigator.{key}: expected a nonempty string"));
        }
    }
    if !nav
        .get("user_agent")
        .and_then(Value::as_str)
        .is_some_and(|ua| ua.contains("Chrome/"))
    {
        issues.push("navigator.user_agent: Chrome version is required".into());
    }
    for (group, fields) in [
        (
            "screen",
            ["width", "height", "avail_width", "avail_height"].as_slice(),
        ),
        (
            "window",
            ["outer_width", "outer_height", "inner_width", "inner_height"].as_slice(),
        ),
    ] {
        for field in fields {
            if let Some(value) = config.get(group).and_then(|value| value.get(*field)) {
                if value.as_u64().is_none_or(|size| size == 0) {
                    issues.push(format!("{group}.{field}: expected a positive integer"));
                }
            }
        }
    }
    for (group, pairs) in [
        (
            "screen",
            [("width", "avail_width"), ("height", "avail_height")],
        ),
        (
            "window",
            [
                ("outer_width", "inner_width"),
                ("outer_height", "inner_height"),
            ],
        ),
    ] {
        for (whole, part) in pairs {
            let dimensions = config.get(group);
            let dimension = |field| {
                dimensions
                    .and_then(|value| value.get(field))
                    .and_then(Value::as_u64)
            };
            if let (Some(whole_value), Some(part_value)) = (dimension(whole), dimension(part)) {
                if part_value > whole_value {
                    issues.push(format!(
                        "{group}.{part}: {part_value} exceeds {group}.{whole}: {whole_value}"
                    ));
                }
            }
        }
    }

    if nav
        .get("hardware_concurrency")
        .is_some_and(|value| value.as_u64().is_none_or(|count| count == 0))
    {
        issues.push("navigator.hardware_concurrency: expected a positive integer".into());
    }
    if nav
        .get("device_memory")
        .is_some_and(|value| value.as_f64().is_none_or(|memory| memory <= 0.0))
    {
        issues.push("navigator.device_memory: expected a positive number".into());
    }
    for (group, key) in [
        ("webgl", "extensions"),
        ("webgl", "extensions_v2"),
        ("webgpu", "features"),
    ] {
        if let Some(value) = config.get(group).and_then(|value| value.get(key)) {
            if !value.as_array().is_some_and(|values| {
                values
                    .iter()
                    .all(|value| value.as_str().is_some_and(|name| !name.is_empty()))
            }) {
                issues.push(format!("{group}.{key}: expected a list of feature names"));
            }
        }
    }
    issues
}

pub(crate) fn repair_identity(
    config: &mut Map<String, Value>,
    template: &Value,
) -> anyhow::Result<()> {
    use anyhow::Context;
    let source = template
        .get("navigator")
        .and_then(Value::as_object)
        .context("Missing template navigator")?;
    let nav = config
        .entry("navigator")
        .or_insert_with(|| Value::Object(Map::new()));
    let nav = nav.as_object_mut().context("Invalid profile navigator")?;
    for field in [
        "platform",
        "platform_value",
        "platform_version",
        "user_agent",
    ] {
        match source.get(field) {
            Some(value) => {
                nav.insert(field.into(), value.clone());
            }
            None => {
                nav.remove(field);
            }
        }
    }
    if let Some(hints) = template.get("client_hints") {
        config.insert("client_hints".into(), hints.clone());
    } else {
        config.remove("client_hints");
    }
    if let Some(runtime) = crate::runtime::IdentityRuntime::installed() {
        runtime.normalize(config);
    }
    remove_unsupported_fields(config);
    check_identity(config)
}
