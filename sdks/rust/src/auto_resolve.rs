//! Resolve `"auto"` sentinels in a profile config — port of
//! `resolve_auto_fields` in the launcher. Reads live geo (through the bound
//! proxy when present, direct otherwise), falls back to host TZ/locale, then
//! writes concrete timezone / navigator.language / accept_language /
//! languages / icu_locale / geolocation values.

use serde_json::{json, Value};

use crate::geo::{geo_check_via, GeoInfo};
use crate::proxy::ParsedProxy;

fn country_to_locale(cc: &str) -> &'static str {
    match cc.to_ascii_uppercase().as_str() {
        "US" => "en-US",
        "GB" | "UK" => "en-GB",
        "CA" => "en-CA",
        "AU" => "en-AU",
        "NZ" => "en-NZ",
        "IE" => "en-IE",
        "ZA" => "en-ZA",
        "IN" => "en-IN",
        "DE" => "de-DE",
        "AT" => "de-AT",
        "CH" => "de-CH",
        "FR" => "fr-FR",
        "BE" => "fr-BE",
        "ES" => "es-ES",
        "MX" => "es-MX",
        "AR" => "es-AR",
        "CO" => "es-CO",
        "CL" => "es-CL",
        "IT" => "it-IT",
        "NL" => "nl-NL",
        "PL" => "pl-PL",
        "BR" => "pt-BR",
        "PT" => "pt-PT",
        "RO" => "ro-RO",
        "RU" => "ru-RU",
        "BY" => "be-BY",
        "UA" => "uk-UA",
        "TR" => "tr-TR",
        "GR" => "el-GR",
        "CZ" => "cs-CZ",
        "SK" => "sk-SK",
        "HU" => "hu-HU",
        "SE" => "sv-SE",
        "FI" => "fi-FI",
        "NO" => "nb-NO",
        "DK" => "da-DK",
        "BG" => "bg-BG",
        "HR" => "hr-HR",
        "SI" => "sl-SI",
        "RS" => "sr-RS",
        "IL" => "he-IL",
        "SA" | "AE" | "EG" => "ar-SA",
        "ID" => "id-ID",
        "MY" => "ms-MY",
        "PH" => "fil-PH",
        "VN" => "vi-VN",
        "TH" => "th-TH",
        "CN" => "zh-CN",
        "HK" => "zh-HK",
        "TW" => "zh-TW",
        "JP" => "ja-JP",
        "KR" => "ko-KR",
        _ => "en-US",
    }
}

pub fn has_auto_fields(cfg: &Value) -> bool {
    if cfg.get("timezone").and_then(|v| v.as_str()) == Some("auto") {
        return true;
    }
    if cfg
        .get("navigator")
        .and_then(|n| n.get("language"))
        .and_then(|v| v.as_str())
        == Some("auto")
    {
        return true;
    }
    if cfg
        .get("geolocation")
        .and_then(|g| g.get("mode"))
        .and_then(|v| v.as_str())
        == Some("auto")
    {
        return true;
    }
    false
}

/// Fill automatic fields from the selected network route.
pub async fn resolve_auto_fields(
    cfg: &mut Value,
    proxy: Option<&ParsedProxy>,
) -> anyhow::Result<Option<GeoInfo>> {
    let want_tz = cfg.get("timezone").and_then(|v| v.as_str()) == Some("auto");
    let want_lang = cfg
        .get("navigator")
        .and_then(|n| n.get("language"))
        .and_then(|v| v.as_str())
        == Some("auto");
    let want_geo = cfg
        .get("geolocation")
        .and_then(|g| g.get("mode"))
        .and_then(|v| v.as_str())
        == Some("auto");
    if !want_tz && !want_lang && !want_geo {
        return Ok(None);
    }

    use std::net::IpAddr;
    use std::time::Duration;

    let missing = |geo: Option<&GeoInfo>| {
        [
            (
                want_tz && geo.map_or(true, |geo| geo.timezone.trim().is_empty()),
                "timezone",
            ),
            (
                want_lang && geo.map_or(true, |geo| geo.country_code.trim().is_empty()),
                "language",
            ),
            (
                want_geo
                    && geo.map_or(true, |geo| {
                        geo.latitude.is_none() || geo.longitude.is_none()
                    }),
                "geolocation",
            ),
        ]
        .into_iter()
        .filter_map(|(missing, field)| missing.then_some(field))
        .collect::<Vec<_>>()
    };
    let query = |provider, seconds| async move {
        tokio::time::timeout(Duration::from_secs(seconds), geo_check_via(proxy, provider))
            .await
            .ok()?
            .ok()
            .filter(|geo| geo.ip.parse::<IpAddr>().is_ok())
    };
    let mut geo = query("ipwho.is", 2).await;
    if geo.is_none() || !missing(geo.as_ref()).is_empty() {
        let backup = query("ipapi.co", 3).await.filter(|backup| {
            geo.as_ref().map_or(true, |first| {
                first.ip.parse::<IpAddr>().ok() == backup.ip.parse::<IpAddr>().ok()
                    && missing(Some(backup)).len() < missing(Some(first)).len()
            })
        });
        geo = backup.or(geo);
    }
    let fields = missing(geo.as_ref());
    let Some(geo) = geo.filter(|_| fields.is_empty()) else {
        let route = if proxy.is_some() {
            "the bound proxy"
        } else {
            "the direct connection"
        };
        anyhow::bail!(
            "Could not resolve automatic settings through {route}: {}",
            fields.join(", ")
        );
    };
    let resolved_locale = country_to_locale(&geo.country_code).to_string();
    if want_tz {
        cfg["timezone"] = json!(geo.timezone);
    }

    if want_lang {
        let base = resolved_locale
            .split('-')
            .next()
            .unwrap_or("en")
            .to_string();
        let accept = if resolved_locale == "en-US" {
            "en-US,en;q=0.9".to_string()
        } else {
            format!("{resolved_locale},{base};q=0.9,en-US;q=0.8,en;q=0.7")
        };
        let languages: Vec<String> = if resolved_locale == "en-US" {
            vec!["en-US".into(), "en".into()]
        } else {
            vec![resolved_locale.clone(), base, "en-US".into(), "en".into()]
        };
        if !cfg.get("navigator").map(|n| n.is_object()).unwrap_or(false) {
            cfg["navigator"] = json!({});
        }
        let nav = cfg["navigator"].as_object_mut().unwrap();
        nav.insert("language".into(), json!(resolved_locale));
        nav.insert("accept_language".into(), json!(accept));
        nav.insert("languages".into(), json!(languages));
        cfg["icu_locale"] = json!(resolved_locale);
    }

    if want_geo {
        cfg["geolocation"] = json!({
            "mode": "manual", "latitude": geo.latitude, "longitude": geo.longitude, "accuracy": 50.0,
        });
    }

    Ok(Some(geo))
}
