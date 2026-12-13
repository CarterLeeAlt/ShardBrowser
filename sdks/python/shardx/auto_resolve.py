"""Resolve automatic settings on the selected network route."""
from __future__ import annotations

from ipaddress import ip_address
from typing import Optional

from .geo import GeoInfo, geo_check_via
from .proxy import ParsedProxy


def _country_to_locale(cc: str) -> str:
    """ISO-3166 alpha-2 → BCP-47 locale. Ported 1:1 from the launcher's
    Rust `country_to_locale` (src-tauri/src/proxy.rs).  Authoritative
    table the desktop launcher uses — keep in sync if the Rust side
    ever changes."""
    return _CC_TO_LOCALE.get((cc or "").upper(), "en-US")


_CC_TO_LOCALE: dict[str, str] = {
    "US": "en-US", "GB": "en-GB", "UK": "en-GB", "CA": "en-CA",
    "AU": "en-AU", "NZ": "en-NZ", "IE": "en-IE", "ZA": "en-ZA", "IN": "en-IN",
    "DE": "de-DE", "AT": "de-AT", "CH": "de-CH",
    "FR": "fr-FR", "BE": "fr-BE",
    "ES": "es-ES", "MX": "es-MX", "AR": "es-AR", "CO": "es-CO", "CL": "es-CL",
    "IT": "it-IT", "NL": "nl-NL", "PL": "pl-PL",
    "BR": "pt-BR", "PT": "pt-PT",
    "RO": "ro-RO", "RU": "ru-RU", "BY": "be-BY", "UA": "uk-UA",
    "TR": "tr-TR", "GR": "el-GR",
    "CZ": "cs-CZ", "SK": "sk-SK", "HU": "hu-HU",
    "SE": "sv-SE", "FI": "fi-FI", "NO": "nb-NO", "DK": "da-DK",
    "BG": "bg-BG", "HR": "hr-HR", "SI": "sl-SI", "RS": "sr-RS",
    "IL": "he-IL",
    "SA": "ar-SA", "AE": "ar-SA", "EG": "ar-SA",
    "ID": "id-ID", "MY": "ms-MY", "PH": "fil-PH", "VN": "vi-VN", "TH": "th-TH",
    "CN": "zh-CN", "HK": "zh-HK", "TW": "zh-TW",
    "JP": "ja-JP", "KR": "ko-KR",
}


def has_auto_fields(cfg: dict) -> bool:
    """True when at least one auto-resolvable sentinel is present."""
    if cfg.get("timezone") == "auto":
        return True
    nav = cfg.get("navigator") or {}
    if nav.get("language") == "auto":
        return True
    geo = cfg.get("geolocation") or {}
    if isinstance(geo, dict) and geo.get("mode") == "auto":
        return True
    return False


def resolve_auto_fields(cfg: dict, proxy: Optional[ParsedProxy]) -> Optional[GeoInfo]:
    want_tz   = cfg.get("timezone") == "auto"
    want_lang = (cfg.get("navigator") or {}).get("language") == "auto"
    geo_dict  = cfg.get("geolocation") or {}
    want_geo  = isinstance(geo_dict, dict) and geo_dict.get("mode") == "auto"
    if not (want_tz or want_lang or want_geo):
        return None

    def missing(geo: Optional[GeoInfo]) -> list[str]:
        return [field for field, unavailable in (
            ("timezone", want_tz and (geo is None or not geo.timezone.strip())),
            ("language", want_lang and (geo is None or not geo.country_code.strip())),
            ("geolocation", want_geo and (geo is None or geo.latitude is None or geo.longitude is None)),
        ) if unavailable]

    def query(provider: str, timeout: float) -> Optional[GeoInfo]:
        try:
            geo = geo_check_via(proxy, provider, timeout)
            ip_address(geo.ip)
            return geo
        except Exception:
            return None

    geo = query("ipwho.is", 2.0)
    if geo is None or missing(geo):
        backup = query("ipapi.co", 3.0)
        if backup is not None and (geo is None or (ip_address(geo.ip) == ip_address(backup.ip) and len(missing(backup)) < len(missing(geo)))):
            geo = backup
    if geo is None or missing(geo):
        route = "the bound proxy" if proxy is not None else "the direct connection"
        fields = ", ".join(missing(geo))
        raise RuntimeError(f"Could not resolve automatic settings through {route}: {fields}")

    resolved_locale = _country_to_locale(geo.country_code)
    if want_tz:
        cfg["timezone"] = geo.timezone

    if want_lang:
        base = resolved_locale.split("-", 1)[0]
        if resolved_locale == "en-US":
            accept = "en-US,en;q=0.9"
            languages = ["en-US", "en"]
        else:
            accept = f"{resolved_locale},{base};q=0.9,en-US;q=0.8,en;q=0.7"
            languages = [resolved_locale, base, "en-US", "en"]
        nav = cfg.setdefault("navigator", {})
        nav["language"] = resolved_locale
        nav["accept_language"] = accept
        nav["languages"] = languages
        # Always overwrite — matches launch.rs (even hardcoded values are replaced).
        cfg["icu_locale"] = resolved_locale

    if want_geo:
        cfg["geolocation"] = {
            "mode": "manual", "latitude": geo.latitude, "longitude": geo.longitude, "accuracy": 50.0,
        }

    return geo
