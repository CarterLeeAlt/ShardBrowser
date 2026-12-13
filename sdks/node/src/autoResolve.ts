// Resolve automatic settings on the selected network route.
import { isIP } from "node:net";

import { geoCheckVia, type GeoInfo } from "./geo.js";
import type { ParsedProxy } from "./proxy.js";


/** ISO-3166 alpha-2 → BCP-47 locale.  Ported 1:1 from launcher's Rust
 *  `country_to_locale` (src-tauri/src/proxy.rs).  Authoritative table the
 *  desktop launcher uses — keep in sync if the Rust side ever changes. */
function countryToLocale(cc: string): string {
  return CC_TO_LOCALE[(cc ?? "").toUpperCase()] ?? "en-US";
}

const CC_TO_LOCALE: Record<string, string> = {
  US: "en-US", GB: "en-GB", UK: "en-GB", CA: "en-CA",
  AU: "en-AU", NZ: "en-NZ", IE: "en-IE", ZA: "en-ZA", IN: "en-IN",
  DE: "de-DE", AT: "de-AT", CH: "de-CH",
  FR: "fr-FR", BE: "fr-BE",
  ES: "es-ES", MX: "es-MX", AR: "es-AR", CO: "es-CO", CL: "es-CL",
  IT: "it-IT", NL: "nl-NL", PL: "pl-PL",
  BR: "pt-BR", PT: "pt-PT",
  RO: "ro-RO", RU: "ru-RU", BY: "be-BY", UA: "uk-UA",
  TR: "tr-TR", GR: "el-GR",
  CZ: "cs-CZ", SK: "sk-SK", HU: "hu-HU",
  SE: "sv-SE", FI: "fi-FI", NO: "nb-NO", DK: "da-DK",
  BG: "bg-BG", HR: "hr-HR", SI: "sl-SI", RS: "sr-RS",
  IL: "he-IL",
  SA: "ar-SA", AE: "ar-SA", EG: "ar-SA",
  ID: "id-ID", MY: "ms-MY", PH: "fil-PH", VN: "vi-VN", TH: "th-TH",
  CN: "zh-CN", HK: "zh-HK", TW: "zh-TW",
  JP: "ja-JP", KR: "ko-KR",
};

export function hasAutoFields(cfg: Record<string, unknown>): boolean {
  if (cfg["timezone"] === "auto") return true;
  const nav = cfg["navigator"] as Record<string, unknown> | undefined;
  if (nav && nav["language"] === "auto") return true;
  const geo = cfg["geolocation"] as Record<string, unknown> | undefined;
  if (geo && typeof geo === "object" && geo["mode"] === "auto") return true;
  return false;
}

export async function resolveAutoFields(
  cfg: Record<string, unknown>,
  proxy: ParsedProxy | null,
): Promise<GeoInfo | null> {
  const wantTz = cfg["timezone"] === "auto";
  const nav = cfg["navigator"] as Record<string, unknown> | undefined;
  const wantLang = !!(nav && nav["language"] === "auto");
  const geoCfg = cfg["geolocation"] as Record<string, unknown> | undefined;
  const wantGeo = !!(geoCfg && typeof geoCfg === "object" && geoCfg["mode"] === "auto");
  if (!wantTz && !wantLang && !wantGeo) return null;

  const missing = (geo: GeoInfo | null) => [
    wantTz && !geo?.timezone.trim() ? "timezone" : null,
    wantLang && !geo?.countryCode.trim() ? "language" : null,
    wantGeo && (geo?.latitude == null || geo.longitude == null) ? "geolocation" : null,
  ].filter(field => field !== null);
  const query = async (provider: string, timeout: number): Promise<GeoInfo | null> => {
    try {
      const geo = await geoCheckVia(proxy, provider, timeout);
      return isIP(geo.ip) ? geo : null;
    } catch { return null; }
  };
  const preferred = await query("ipwho.is", 2000);
  const backup = !preferred || missing(preferred).length ? await query("ipapi.co", 3000) : null;
  const geo = backup && (!preferred || (preferred.ip === backup.ip && missing(backup).length < missing(preferred).length))
    ? backup : preferred;
  if (!geo || missing(geo).length) {
    const route = proxy ? "the bound proxy" : "the direct connection";
    throw new Error("Could not resolve automatic settings through " + route + ": " + missing(geo).join(", "));
  }
  const resolvedLocale = countryToLocale(geo.countryCode);
  if (wantTz) cfg["timezone"] = geo.timezone;

  if (wantLang) {
    const base = resolvedLocale.split("-", 1)[0];
    const accept = resolvedLocale === "en-US"
      ? "en-US,en;q=0.9"
      : `${resolvedLocale},${base};q=0.9,en-US;q=0.8,en;q=0.7`;
    const languages = resolvedLocale === "en-US"
      ? ["en-US", "en"]
      : [resolvedLocale, base, "en-US", "en"];
    const navObj = (cfg["navigator"] ??= {}) as Record<string, unknown>;
    navObj["language"] = resolvedLocale;
    navObj["accept_language"] = accept;
    navObj["languages"] = languages;
    // Always overwrite — matches launch.rs (even hardcoded values are replaced).
    cfg["icu_locale"] = resolvedLocale;
  }

  if (wantGeo) {
    cfg["geolocation"] = { mode: "manual", latitude: geo.latitude, longitude: geo.longitude, accuracy: 50.0 };
  }

  return geo;
}
