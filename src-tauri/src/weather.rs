// weather.rs — Chrona's data layer.
//
// Strategy: Open-Meteo is the structured backbone (geocoding + hi/lo + sunrise/
// sunset + is_day + a base condition), worldwide. For US locations the National
// Weather Service (api.weather.gov) is layered on top as the authoritative
// source: current observations (temp/humidity/wind + condition text) and — most
// importantly — *active alerts*, which drive the severe-weather scenes
// (tornado / flood / blizzard / ice / heat / wind) from official warnings rather
// than guessed thresholds. A failed alerts request keeps the previous alert
// until it expires. A failed fetch keeps the last good reading (persisted
// across restarts) and retries with backoff; no sample values are ever shown.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::Notify;

// NWS requires a descriptive User-Agent with contact info. A project URL is an
// acceptable contact; add an email here if you want NWS to be able to reach you.
const USER_AGENT: &str = "Chrona/0.1 (https://github.com/qBitnaut/chrona)";

pub const WEATHER_UPDATED: &str = "weather-updated";

// kept apart from settings.json so caching never touches the user's settings
const CACHE_FILE: &str = "weather.json";
const CACHE_KEY: &str = "last";
const FIRST_RETRY: Duration = Duration::from_secs(30);
const MAX_OBS_AGE_MS: i64 = 2 * 60 * 60 * 1000;
// how long resolved locations are reused; an IP location moves with the machine
const IP_TTL_MS: i64 = 60 * 60 * 1000;
const PLACE_TTL_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WeatherData {
    pub place: String,
    pub region: String,
    pub temp_f: i64,
    pub feels_like_f: i64,
    pub hi_f: i64,
    pub lo_f: i64,
    pub condition: String,
    pub is_day: bool,
    pub humidity: i64,
    pub wind_mph: i64,
    pub sunrise: String,
    pub sunset: String,
    pub updated: i64,   // epoch millis
    pub source: String, // "nws" | "open-meteo"
    // official NWS alert; the frontend lets it override `condition` until it expires
    #[serde(default)]
    pub alert: Option<Alert>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Alert {
    pub event: String,     // NWS event name, e.g. "Winter Storm Watch"
    pub condition: String, // internal condition it maps to; empty = keep the scene
    pub expires: i64,      // epoch millis
    // the point it was issued for
    pub lat: f64,
    pub lon: f64,
}

// Outcome of the most recent fetch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Link {
    #[default]
    Pending, // nothing attempted yet this run
    Live,
    Offline,
}

// What the frontend receives.
#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub data: Option<WeatherData>, // last good reading, if one was ever obtained
    pub status: Link,
}

#[derive(Default)]
pub struct Cache {
    data: Option<WeatherData>,
    link: Link,
    failures: u32, // consecutive
}

impl Cache {
    fn record(&mut self, result: Option<WeatherData>) {
        match result {
            Some(data) => {
                self.data = Some(data);
                self.link = Link::Live;
                self.failures = 0;
            }
            None => {
                self.link = Link::Offline;
                self.failures = self.failures.saturating_add(1);
            }
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            data: self.data.clone(),
            status: self.link,
        }
    }
}

// 30s, 60s, 120s… after failures, never longer than the normal interval.
fn next_delay(failures: u32, interval: Duration) -> Duration {
    if failures == 0 {
        return interval;
    }
    let factor = 1u32 << (failures - 1).min(16);
    FIRST_RETRY.saturating_mul(factor).min(interval)
}

pub struct WeatherState {
    pub cache: Mutex<Cache>,
    pub client: reqwest::Client,
    pub notify: Notify,
    lookups: Mutex<Lookups>,
}

// Lookups that rarely change, kept between refreshes. Cleared when a fetch fails
// (the network may have changed) and when location settings change.
#[derive(Default)]
struct Lookups {
    ip: Option<Cached<Location>>,
    geocode: Option<Cached<Location>>,
    nws: Option<Cached<NwsSite>>,
}

struct Cached<T> {
    key: String,
    at: i64, // wall clock, so time spent suspended counts
    value: T,
}

fn cached<T: Clone>(slot: &Option<Cached<T>>, key: &str, ttl: i64, now: i64) -> Option<T> {
    slot.as_ref()
        .filter(|c| c.key == key && (0..ttl).contains(&(now - c.at)))
        .map(|c| c.value.clone())
}

impl WeatherState {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(std::time::Duration::from_secs(12))
            .build()
            .unwrap_or_default();
        WeatherState {
            cache: Mutex::default(),
            client,
            notify: Notify::new(),
            lookups: Mutex::default(),
        }
    }
}

fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ── settings (read straight from the tauri-plugin-store JSON) ────────────────
struct WxSettings {
    detect: bool,
    place: String,
    region: String,
    lat: Option<f64>,
    lon: Option<f64>,
    refresh_min: u64,
}

fn read_settings(app: &AppHandle) -> WxSettings {
    use tauri_plugin_store::StoreExt;
    let mut s = WxSettings {
        detect: false,
        place: "Fort Worth".into(),
        region: "TX".into(),
        lat: None,
        lon: None,
        refresh_min: 30,
    };
    if let Ok(store) = app.store("settings.json") {
        if let Some(v) = store.get("detect") {
            s.detect = v.as_bool().unwrap_or(false);
        }
        if let Some(v) = store.get("place") {
            if let Some(p) = v.as_str() {
                if !p.trim().is_empty() {
                    s.place = p.to_string();
                }
            }
        }
        if let Some(v) = store.get("region") {
            if let Some(r) = v.as_str() {
                s.region = r.to_string();
            }
        }
        s.lat = store.get("lat").and_then(|v| v.as_f64());
        s.lon = store.get("lon").and_then(|v| v.as_f64());
        if let Some(v) = store.get("refreshMin") {
            s.refresh_min = v.as_u64().unwrap_or(30).max(5);
        }
    }
    s
}

// Rough US bounding boxes (CONUS + AK + HI) — used when the user picked exact
// coordinates so we know whether to layer NWS on top.
fn us_bounds(lat: f64, lon: f64) -> bool {
    (24.0..=49.5).contains(&lat) && (-125.0..=-66.5).contains(&lon)
        || (51.0..=72.0).contains(&lat) && (-170.0..=-129.0).contains(&lon)
        || (18.0..=23.0).contains(&lat) && (-161.0..=-154.0).contains(&lon)
}

pub fn refresh_minutes(app: &AppHandle) -> u64 {
    read_settings(app).refresh_min.max(5)
}

// ── Open-Meteo weather_code → internal condition ─────────────────────────────
fn code_to_condition(code: i64) -> &'static str {
    match code {
        0 => "clear",
        1 | 2 => "partly",
        3 => "overcast",
        45 | 48 => "fog",
        51..=55 => "drizzle",
        56 | 57 => "sleet",
        61 | 63 => "rain",
        65 => "heavy-rain",
        66 | 67 => "sleet",
        71..=75 | 77 => "snow",
        80 | 81 => "rain",
        82 => "heavy-rain",
        85 | 86 => "snow",
        c if c >= 95 => "thunder",
        _ => "partly",
    }
}

// NWS observation text → internal condition (best-effort substring match).
fn nws_text_to_condition(text: &str) -> Option<&'static str> {
    let t = text.to_lowercase();
    let has = |k: &str| t.contains(k);
    // the tornado funnel is reserved for a Tornado Warning, never observation text
    let cond = if has("blizzard") {
        "blizzard"
    } else if has("thunder") || has("tornado") {
        "thunder"
    } else if has("freezing") || has("sleet") || has("ice pellets") {
        "sleet"
    } else if has("snow") || has("flurries") || has("wintry") {
        "snow"
    } else if has("heavy rain") {
        "heavy-rain"
    } else if has("drizzle") {
        "drizzle"
    } else if has("rain") || has("showers") || has("shower") {
        "rain"
    } else if has("fog") || has("mist") || has("haze") || has("smoke") {
        "fog"
    } else if has("overcast") {
        "overcast"
    } else if has("partly") || has("mostly sunny") || has("few clouds") || has("scattered") {
        "partly"
    } else if has("mostly cloudy") || has("broken clouds") || has("cloudy") {
        "overcast"
    } else if has("windy") || has("breezy") || has("blustery") {
        "windy"
    } else if has("clear") || has("sunny") || has("fair") {
        "clear"
    } else {
        return None;
    };
    Some(cond)
}

// NWS alert "event" → severe condition. The rank orders warnings above a
// Tornado Watch, then advisories, then other watches; hazard breaks ties, so the
// worst active alert wins. An empty condition keeps the observed weather scene
// and only shows the event name.
fn alert_to_condition(event: &str) -> Option<((u8, u8), &'static str)> {
    let e = event.to_lowercase();
    let has = |keys: &[&str]| keys.iter().any(|k| e.contains(k));
    let (hazard, condition) = if has(&["tornado"]) {
        // the funnel is for a warning only, never a watch
        (9, if e.ends_with("watch") { "" } else { "tornado" })
    } else if has(&["severe thunderstorm"]) {
        (8, "thunder")
    } else if has(&["flood"]) {
        (7, "flood")
    } else if has(&["blizzard", "snow squall"]) {
        (6, "blizzard")
    } else if has(&["lake effect snow"]) {
        (5, "snow")
    } else if has(&["ice storm", "winter storm", "winter weather"]) {
        (5, "icy")
    // "Wind Chill" products were renamed to the cold ones in 2024
    } else if has(&["extreme cold", "cold weather", "wind chill"]) {
        (4, "icy")
    } else if has(&["freeze", "frost", "freezing fog"]) {
        (3, "icy")
    } else if has(&["excessive heat", "extreme heat", "heat advisory"]) {
        (2, "heat")
    } else if has(&["high wind", "wind advisory", "wind warning"]) {
        (1, "windy")
    } else {
        return None;
    };
    let level = if e.ends_with("warning") {
        3
    } else if e == "tornado watch" {
        2
    } else if e.ends_with("watch") {
        0
    } else {
        1 // advisories and statements
    };
    Some(((level, hazard), condition))
}

fn parse_millis(v: Option<&Value>) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(v?.as_str()?)
        .ok()
        .map(|d| d.timestamp_millis())
}

// Worst unexpired alert in an /alerts/active response. None means the response
// is unusable; Some(None) means there is nothing to report.
fn best_alert(j: &Value, lat: f64, lon: f64, now: i64) -> Option<Option<Alert>> {
    let mut best: Option<((u8, u8), Alert)> = None;
    for f in j.get("features")?.as_array()? {
        let Some(p) = f.get("properties") else {
            continue;
        };
        let Some(event) = p.get("event").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some((rank, condition)) = alert_to_condition(event) else {
            continue;
        };
        // `ends` is when the hazard ends; `expires` only when the message does
        let expires = parse_millis(p.get("ends"))
            .or_else(|| parse_millis(p.get("expires")))
            .unwrap_or(now + 60 * 60 * 1000);
        if expires <= now || best.as_ref().is_some_and(|(r, _)| *r >= rank) {
            continue;
        }
        best = Some((
            rank,
            Alert {
                event: event.to_string(),
                condition: condition.to_string(),
                expires,
                lat,
                lon,
            },
        ));
    }
    Some(best.map(|(_, a)| a))
}

// A failed request is not "no alerts": keep the previous one for this location
// until it expires.
fn resolve_alert(
    fetched: Option<Option<Alert>>,
    previous: Option<Alert>,
    lat: f64,
    lon: f64,
    now: i64,
) -> Option<Alert> {
    fetched.unwrap_or_else(|| {
        previous.filter(|a| {
            a.expires > now && (a.lat - lat).abs() < 0.05 && (a.lon - lon).abs() < 0.05
        })
    })
}

// ── helpers ──────────────────────────────────────────────────────────────────
async fn get_json(client: &reqwest::Client, url: &str) -> Option<Value> {
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

// Format an Open-Meteo local ISO time ("2026-06-07T06:21") as "6:21 AM".
fn fmt_clock(iso: &str) -> String {
    // take the HH:MM after 'T'
    let time = iso.split('T').nth(1).unwrap_or("");
    let mut it = time.split(':');
    let h: i64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let m: &str = it.next().unwrap_or("00");
    let (h12, ap) = match h {
        0 => (12, "AM"),
        1..=11 => (h, "AM"),
        12 => (12, "PM"),
        _ => (h - 12, "PM"),
    };
    format!("{}:{} {}", h12, &m[..m.len().min(2)], ap)
}

fn round(v: f64) -> i64 {
    v.round() as i64
}

// ── location ─────────────────────────────────────────────────────────────────
#[derive(Clone)]
struct Location {
    lat: f64,
    lon: f64,
    name: String,
    region: String,
    is_us: bool,
}

// Open-Meteo's geocoder matches a bare city name; "City, ST" returns nothing.
// Split off the region/state hint so we query "City" and then prefer the match
// whose admin1/country matches the hint.
fn split_place(place: &str) -> (String, Option<String>) {
    match place.split_once(',') {
        Some((city, hint)) => {
            let hint = hint.trim();
            (
                city.trim().to_string(),
                if hint.is_empty() { None } else { Some(hint.to_string()) },
            )
        }
        None => (place.trim().to_string(), None),
    }
}

fn matches_hint(r: &Value, hint: &str) -> bool {
    let h = hint.to_lowercase();
    let f = |k: &str| {
        r.get(k)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase()
    };
    f("admin1_code") == h
        || f("country_code") == h
        || f("admin1") == h
        || f("country") == h
        || f("admin1").starts_with(&h)
        || f("country").starts_with(&h)
}

async fn geocode(client: &reqwest::Client, place: &str) -> Option<Location> {
    let (city, hint) = split_place(place);
    if city.is_empty() {
        return None;
    }
    let url = format!(
        "https://geocoding-api.open-meteo.com/v1/search?name={}&count=5&language=en&format=json",
        urlencoding(&city)
    );
    let j = get_json(client, &url).await?;
    let arr = j.get("results")?.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let r = match &hint {
        Some(h) => arr.iter().find(|r| matches_hint(r, h)).unwrap_or(&arr[0]),
        None => &arr[0],
    };
    let lat = r.get("latitude")?.as_f64()?;
    let lon = r.get("longitude")?.as_f64()?;
    let name = r
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("Here")
        .to_string();
    let country = r
        .get("country_code")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let region = r
        .get("admin1_code")
        .and_then(|v| v.as_str())
        .or_else(|| r.get("admin1").and_then(|v| v.as_str()))
        .unwrap_or(&country)
        .to_string();
    Some(Location {
        lat,
        lon,
        name,
        region,
        is_us: country.eq_ignore_ascii_case("US"),
    })
}

async fn ip_locate(client: &reqwest::Client) -> Option<Location> {
    let j = get_json(client, "https://ipapi.co/json/").await?;
    let lat = j.get("latitude")?.as_f64()?;
    let lon = j.get("longitude")?.as_f64()?;
    let name = j
        .get("city")
        .and_then(|v| v.as_str())
        .unwrap_or("My location")
        .to_string();
    let country = j
        .get("country_code")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let region = j
        .get("region_code")
        .and_then(|v| v.as_str())
        .or_else(|| j.get("region").and_then(|v| v.as_str()))
        .unwrap_or(&country)
        .to_string();
    Some(Location {
        lat,
        lon,
        name,
        region,
        is_us: country.eq_ignore_ascii_case("US"),
    })
}

// ── Open-Meteo forecast (structured base) ────────────────────────────────────
async fn open_meteo(client: &reqwest::Client, lat: f64, lon: f64) -> Option<WeatherData> {
    let url = format!(
        "https://api.open-meteo.com/v1/forecast?latitude={lat}&longitude={lon}\
&current=temperature_2m,apparent_temperature,relative_humidity_2m,is_day,weather_code,wind_speed_10m\
&daily=weather_code,temperature_2m_max,temperature_2m_min,sunrise,sunset\
&temperature_unit=fahrenheit&wind_speed_unit=mph&timezone=auto&forecast_days=1"
    );
    let j = get_json(client, &url).await?;
    let cur = j.get("current")?;
    let day = j.get("daily")?;
    let arr0 = |k: &str| -> Option<&Value> { day.get(k)?.as_array()?.first() };

    let code = cur.get("weather_code").and_then(|v| v.as_i64()).unwrap_or(2);
    // without the core readings this is a failed fetch; never invent them
    let temp_f = round(cur.get("temperature_2m").and_then(|v| v.as_f64())?);
    Some(WeatherData {
        place: String::new(),
        region: String::new(),
        temp_f,
        feels_like_f: cur
            .get("apparent_temperature")
            .and_then(|v| v.as_f64())
            .map(round)
            .unwrap_or(temp_f),
        hi_f: round(arr0("temperature_2m_max").and_then(|v| v.as_f64())?),
        lo_f: round(arr0("temperature_2m_min").and_then(|v| v.as_f64())?),
        condition: code_to_condition(code).to_string(),
        is_day: cur.get("is_day").and_then(|v| v.as_i64()).unwrap_or(1) == 1,
        humidity: round(cur.get("relative_humidity_2m").and_then(|v| v.as_f64()).unwrap_or(50.0)),
        wind_mph: round(cur.get("wind_speed_10m").and_then(|v| v.as_f64()).unwrap_or(5.0)),
        sunrise: arr0("sunrise").and_then(|v| v.as_str()).map(fmt_clock).unwrap_or_default(),
        sunset: arr0("sunset").and_then(|v| v.as_str()).map(fmt_clock).unwrap_or_default(),
        updated: now_millis(),
        source: "open-meteo".into(),
        alert: None,
    })
}

// ── NWS (US authoritative layer) ─────────────────────────────────────────────
// The forecast office's view of a point: its place name and nearest station.
#[derive(Clone)]
struct NwsSite {
    station_id: String,
    city: Option<String>,
    state: Option<String>,
}

async fn nws_site(client: &reqwest::Client, lat: f64, lon: f64) -> Option<NwsSite> {
    let url = format!("https://api.weather.gov/points/{:.4},{:.4}", lat, lon);
    let j = get_json(client, &url).await?;
    let props = j.get("properties")?;
    let stations_url = props.get("observationStations").and_then(|v| v.as_str())?;
    let stations = get_json(client, stations_url).await?;
    let first = stations.get("features")?.as_array()?.first()?;
    let station_id = first
        .get("properties")?
        .get("stationIdentifier")?
        .as_str()?
        .to_string();
    let rel = props.get("relativeLocation").and_then(|r| r.get("properties"));
    let city = rel
        .and_then(|p| p.get("city"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let state = rel
        .and_then(|p| p.get("state"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    Some(NwsSite {
        station_id,
        city,
        state,
    })
}

struct NwsObs {
    temp_f: Option<i64>,
    feels_f: Option<i64>,
    humidity: Option<i64>,
    wind_mph: Option<i64>,
    condition: Option<&'static str>,
}

// None for an observation that is unreadable or too old to override the forecast.
fn parse_obs(j: &Value, now: i64) -> Option<NwsObs> {
    let p = j.get("properties")?;
    if now - parse_millis(p.get("timestamp"))? > MAX_OBS_AGE_MS {
        return None;
    }

    // temperature: unitCode wmoUnit:degC
    let temp_f = p
        .get("temperature")
        .and_then(|t| t.get("value"))
        .and_then(|v| v.as_f64())
        .map(|c| round(c * 9.0 / 5.0 + 32.0));
    let humidity = p
        .get("relativeHumidity")
        .and_then(|t| t.get("value"))
        .and_then(|v| v.as_f64())
        .map(round);
    // windSpeed: usually km/h
    let wind_mph = p
        .get("windSpeed")
        .and_then(|t| {
            let val = t.get("value").and_then(|v| v.as_f64());
            let unit = t.get("unitCode").and_then(|v| v.as_str()).unwrap_or("");
            val.map(|v| {
                if unit.contains("m_s") {
                    v * 2.23694
                } else if unit.contains("km_h") {
                    v / 1.609
                } else {
                    v
                }
            })
        })
        .map(round);
    // apparent temperature: heat index (warm) or wind chill (cold), in degC
    let feels_f = p
        .get("heatIndex")
        .and_then(|t| t.get("value"))
        .and_then(|v| v.as_f64())
        .or_else(|| {
            p.get("windChill")
                .and_then(|t| t.get("value"))
                .and_then(|v| v.as_f64())
        })
        .map(|c| round(c * 9.0 / 5.0 + 32.0));
    let condition = p
        .get("textDescription")
        .and_then(|v| v.as_str())
        .and_then(nws_text_to_condition);

    Some(NwsObs {
        temp_f,
        feels_f,
        humidity,
        wind_mph,
        condition,
    })
}

// Site (cached) plus its latest observation.
async fn nws_current(state: &WeatherState, loc: &Location) -> (Option<NwsSite>, Option<NwsObs>) {
    if !loc.is_us {
        return (None, None);
    }
    let key = format!("{:.4},{:.4}", loc.lat, loc.lon);
    let hit = cached(&state.lookups.lock().unwrap().nws, &key, PLACE_TTL_MS, now_millis());
    let site = match hit {
        Some(site) => site,
        None => {
            let Some(site) = nws_site(&state.client, loc.lat, loc.lon).await else {
                return (None, None);
            };
            state.lookups.lock().unwrap().nws = Some(Cached {
                key,
                at: now_millis(),
                value: site.clone(),
            });
            site
        }
    };
    let url = format!(
        "https://api.weather.gov/stations/{}/observations/latest",
        site.station_id
    );
    let Some(j) = get_json(&state.client, &url).await else {
        state.lookups.lock().unwrap().nws = None; // the station may be gone
        return (Some(site), None);
    };
    (Some(site), parse_obs(&j, now_millis()))
}

async fn nws_alerts(client: &reqwest::Client, loc: &Location) -> Option<Option<Alert>> {
    if !loc.is_us {
        return Some(None);
    }
    let url = format!(
        "https://api.weather.gov/alerts/active?point={:.4},{:.4}",
        loc.lat, loc.lon
    );
    let j = get_json(client, &url).await?;
    best_alert(&j, loc.lat, loc.lon, now_millis())
}

// ── top-level fetch ──────────────────────────────────────────────────────────
// IP-detect, exact picked coordinates, or geocode text.
async fn locate(state: &WeatherState, cfg: &WxSettings) -> Option<Location> {
    let now = now_millis();
    if cfg.detect {
        if let Some(loc) = cached(&state.lookups.lock().unwrap().ip, "", IP_TTL_MS, now) {
            return Some(loc);
        }
        let loc = ip_locate(&state.client).await?;
        state.lookups.lock().unwrap().ip = Some(Cached {
            key: String::new(),
            at: now,
            value: loc.clone(),
        });
        return Some(loc);
    }
    if let (Some(lat), Some(lon)) = (cfg.lat, cfg.lon) {
        return Some(Location {
            lat,
            lon,
            name: cfg.place.clone(),
            region: cfg.region.clone(),
            is_us: us_bounds(lat, lon),
        });
    }
    if let Some(loc) = cached(&state.lookups.lock().unwrap().geocode, &cfg.place, PLACE_TTL_MS, now) {
        return Some(loc);
    }
    let loc = geocode(&state.client, &cfg.place).await?;
    state.lookups.lock().unwrap().geocode = Some(Cached {
        key: cfg.place.clone(),
        at: now,
        value: loc.clone(),
    });
    Some(loc)
}

async fn fetch_weather(app: &AppHandle) -> Option<WeatherData> {
    let state = app.state::<WeatherState>();
    let cfg = read_settings(app);

    // 1. resolve location
    let loc = locate(&state, &cfg).await?;

    // 2. structured base from Open-Meteo, plus NWS obs + alerts in the US
    let (base, (site, obs), alerts) = tokio::join!(
        open_meteo(&state.client, loc.lat, loc.lon),
        nws_current(&state, &loc),
        nws_alerts(&state.client, &loc),
    );
    let mut wd = base?;
    wd.place = loc.name.clone();
    wd.region = loc.region.clone();

    // 3. US: overlay NWS current obs + authoritative alert
    if let Some(site) = site {
        if let Some(c) = site.city {
            wd.place = c;
        }
        if let Some(s) = site.state {
            wd.region = s;
        }
    }
    if let Some(obs) = obs {
        if let Some(v) = obs.temp_f {
            wd.temp_f = v;
        }
        if let Some(v) = obs.feels_f {
            wd.feels_like_f = v;
        }
        if let Some(v) = obs.humidity {
            wd.humidity = v;
        }
        if let Some(v) = obs.wind_mph {
            wd.wind_mph = v;
        }
        if let Some(c) = obs.condition {
            wd.condition = c.to_string();
        }
        wd.source = "nws".into();
    }
    if loc.is_us {
        let previous = state.cache.lock().unwrap().data.as_ref().and_then(|d| d.alert.clone());
        wd.alert = resolve_alert(alerts, previous, loc.lat, loc.lon, now_millis());
        if wd.alert.is_some() {
            wd.source = "nws".into();
        }
    }

    Some(wd)
}

fn urlencoding(s: &str) -> String {
    // minimal percent-encoding for query values
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

// ── cache ────────────────────────────────────────────────────────────────────
/// Restore the last good reading so a restart (or boot before the network is
/// up) shows last conditions.
pub fn load_cached(app: &AppHandle) {
    use tauri_plugin_store::StoreExt;
    let cached = app
        .store(CACHE_FILE)
        .ok()
        .and_then(|s| s.get(CACHE_KEY))
        .and_then(|v| serde_json::from_value::<WeatherData>(v).ok());
    app.state::<WeatherState>().cache.lock().unwrap().data = cached;
}

fn save_cached(app: &AppHandle, data: &WeatherData) {
    use tauri_plugin_store::StoreExt;
    if let (Ok(store), Ok(value)) = (app.store(CACHE_FILE), serde_json::to_value(data)) {
        store.set(CACHE_KEY, value);
        let _ = store.save();
    }
}

fn clear_lookups(app: &AppHandle) {
    *app.state::<WeatherState>().lookups.lock().unwrap() = Lookups::default();
}

// Fetch, keep the result if it succeeded, and tell the windows either way.
async fn update(app: &AppHandle) -> Snapshot {
    let result = fetch_weather(app).await;
    match &result {
        Some(data) => save_cached(app, data),
        None => clear_lookups(app),
    }
    let snapshot = {
        let state = app.state::<WeatherState>();
        let mut cache = state.cache.lock().unwrap();
        cache.record(result);
        cache.snapshot()
    };
    let _ = app.emit(WEATHER_UPDATED, &snapshot);
    snapshot
}

// ── background refresh loop ──────────────────────────────────────────────────
pub fn spawn_refresh_loop(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            update(&app).await;

            let interval = Duration::from_secs(refresh_minutes(&app) * 60);
            let state = app.state::<WeatherState>();
            let failures = state.cache.lock().unwrap().failures;
            tokio::select! {
                _ = tokio::time::sleep(next_delay(failures, interval)) => {}
                _ = state.notify.notified() => {}
            }
        }
    });
}

// ── commands ─────────────────────────────────────────────────────────────────
#[tauri::command]
pub fn get_weather(state: tauri::State<'_, WeatherState>) -> Snapshot {
    let snapshot = state.cache.lock().unwrap().snapshot();
    // don't wait out the backoff when a window asks while we're offline
    if snapshot.status == Link::Offline {
        state.notify.notify_one();
    }
    snapshot
}

#[tauri::command]
pub async fn refresh_weather(app: AppHandle) -> Snapshot {
    clear_lookups(&app);
    update(&app).await
}

// Called when weather-affecting settings change: wake the loop to refetch.
pub fn nudge_refresh(app: &AppHandle) {
    clear_lookups(app);
    app.state::<WeatherState>().notify.notify_one();
}

// ── location search (so the user can pick a precise place) ───────────────────
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeoResult {
    pub label: String,
    pub name: String,
    pub region: String,
    pub lat: f64,
    pub lon: f64,
}

#[tauri::command]
pub async fn geocode_search(app: AppHandle, query: String) -> Vec<GeoResult> {
    let q = query.trim();
    if q.is_empty() {
        return vec![];
    }
    // accept "City, ST" by searching the city part; the results carry their own
    // admin1/country so the user picks the exact one
    let (city, _hint) = split_place(q);
    let client = app.state::<WeatherState>().client.clone();
    let url = format!(
        "https://geocoding-api.open-meteo.com/v1/search?name={}&count=8&language=en&format=json",
        urlencoding(&city)
    );
    let Some(j) = get_json(&client, &url).await else {
        return vec![];
    };
    let Some(arr) = j.get("results").and_then(|r| r.as_array()) else {
        return vec![];
    };
    arr.iter()
        .filter_map(|r| {
            let lat = r.get("latitude")?.as_f64()?;
            let lon = r.get("longitude")?.as_f64()?;
            let name = r.get("name")?.as_str()?.to_string();
            let admin1 = r.get("admin1").and_then(|v| v.as_str()).unwrap_or("");
            let country = r.get("country").and_then(|v| v.as_str()).unwrap_or("");
            let country_code = r.get("country_code").and_then(|v| v.as_str()).unwrap_or("");
            // region the widget shows: the state code in the US, else the country
            let region = if country_code.eq_ignore_ascii_case("US") {
                r.get("admin1_code")
                    .and_then(|v| v.as_str())
                    .unwrap_or(admin1)
                    .to_string()
            } else {
                country_code.to_string()
            };
            let mut label = name.clone();
            if !admin1.is_empty() {
                label.push_str(", ");
                label.push_str(admin1);
            }
            if !country.is_empty() {
                label.push_str(", ");
                label.push_str(country);
            }
            Some(GeoResult {
                label,
                name,
                region,
                lat,
                lon,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(temp_f: i64) -> WeatherData {
        serde_json::from_value(serde_json::json!({
            "place": "Oslo", "region": "NO", "tempF": temp_f, "feelsLikeF": temp_f,
            "hiF": temp_f, "loF": temp_f, "condition": "snow", "isDay": false,
            "humidity": 80, "windMph": 4, "sunrise": "9:18 AM", "sunset": "3:19 PM",
            "updated": 1, "source": "open-meteo"
        }))
        .unwrap()
    }

    #[test]
    fn failure_without_a_reading_invents_nothing() {
        let mut cache = Cache::default();
        cache.record(None);
        let snap = cache.snapshot();
        assert!(snap.data.is_none());
        assert_eq!(snap.status, Link::Offline);
    }

    #[test]
    fn failure_keeps_last_reading_and_success_resets() {
        let mut cache = Cache::default();
        cache.record(Some(reading(20)));
        cache.record(None);
        cache.record(None);
        assert_eq!(cache.failures, 2);
        assert_eq!(cache.link, Link::Offline);
        assert_eq!(cache.data.as_ref().unwrap().temp_f, 20);

        cache.record(Some(reading(25)));
        assert_eq!(cache.failures, 0);
        assert_eq!(cache.link, Link::Live);
        assert_eq!(cache.data.as_ref().unwrap().temp_f, 25);
    }

    fn at(rfc3339: &str) -> i64 {
        parse_millis(Some(&Value::from(rfc3339))).unwrap()
    }

    fn alerts(list: &[(&str, &str, Option<&str>)]) -> Value {
        let features: Vec<Value> = list
            .iter()
            .map(|(event, expires, ends)| {
                serde_json::json!({"properties": {"event": event, "expires": expires, "ends": ends}})
            })
            .collect();
        serde_json::json!({ "features": features })
    }

    const NOW: &str = "2026-01-10T12:00:00-06:00";
    const LATER: &str = "2026-01-10T18:00:00-06:00";
    const EARLIER: &str = "2026-01-10T11:00:00-06:00";

    fn winner(list: &[(&str, &str, Option<&str>)]) -> Option<String> {
        best_alert(&alerts(list), 32.75, -97.33, at(NOW))
            .unwrap()
            .map(|a| a.event)
    }

    #[test]
    fn warnings_outrank_advisories_and_watches() {
        let pick = |a, b| winner(&[(a, LATER, None), (b, LATER, None)]).unwrap();
        assert_eq!(pick("Tornado Watch", "Freeze Warning"), "Freeze Warning");
        assert_eq!(pick("Flood Watch", "Wind Advisory"), "Wind Advisory");
        assert_eq!(pick("Winter Weather Advisory", "High Wind Warning"), "High Wind Warning");
        assert_eq!(pick("Winter Storm Warning", "Tornado Warning"), "Tornado Warning");
        assert_eq!(pick("Tornado Watch", "Winter Storm Watch"), "Tornado Watch");
        assert_eq!(pick("Cold Weather Advisory", "Tornado Watch"), "Tornado Watch");
        assert_eq!(pick("Severe Thunderstorm Watch", "Tornado Watch"), "Tornado Watch");
        assert_eq!(pick("Tornado Watch", "Severe Thunderstorm Warning"), "Severe Thunderstorm Warning");
        assert_eq!(pick("Severe Thunderstorm Warning", "Tornado Warning"), "Tornado Warning");
        assert_eq!(pick("Freeze Warning", "Extreme Cold Warning"), "Extreme Cold Warning");
    }

    #[test]
    fn alert_events_map_to_scenes() {
        let scene = |event| alert_to_condition(event).map(|(_, c)| c);
        for event in [
            "Extreme Cold Warning",
            "Extreme Cold Watch",
            "Cold Weather Advisory",
            "Wind Chill Warning",
            "Wind Chill Watch",
            "Wind Chill Advisory",
            "Freezing Fog Advisory",
        ] {
            assert_eq!(scene(event), Some("icy"), "{event}");
        }
        assert_eq!(scene("Severe Thunderstorm Warning"), Some("thunder"));
        assert_eq!(scene("Severe Thunderstorm Watch"), Some("thunder"));
        assert_eq!(scene("Snow Squall Warning"), Some("blizzard"));
        assert_eq!(scene("Lake Effect Snow Warning"), Some("snow"));
        assert_eq!(scene("Tornado Warning"), Some("tornado"));
        assert_eq!(scene("Tornado Watch"), Some(""));
        assert_eq!(nws_text_to_condition("Tornado"), Some("thunder"));
        assert_eq!(winner(&[("Tornado Watch", LATER, None)]).unwrap(), "Tornado Watch");
    }

    #[test]
    fn ended_alerts_are_skipped_and_ends_beats_expires() {
        assert_eq!(winner(&[("Tornado Warning", EARLIER, None)]), None);
        assert_eq!(winner(&[("Tornado Warning", LATER, Some(EARLIER))]), None);
        // the message expired but the hazard has not ended
        let list = alerts(&[("Winter Storm Warning", EARLIER, Some(LATER))]);
        let alert = best_alert(&list, 0.0, 0.0, at(NOW)).unwrap().unwrap();
        assert_eq!(alert.expires, at(LATER));
    }

    #[test]
    fn failed_alert_request_keeps_the_previous_alert_until_it_expires() {
        let list = alerts(&[("Freeze Warning", LATER, None)]);
        let previous = best_alert(&list, 32.75, -97.33, at(NOW)).unwrap();
        let carry = |fetched, lat, now| resolve_alert(fetched, previous.clone(), lat, -97.33, now);

        assert_eq!(carry(None, 32.75, at(NOW)), previous);
        assert_eq!(carry(None, 32.75, at(LATER)), None); // expired
        assert_eq!(carry(None, 40.0, at(NOW)), None); // moved
        assert_eq!(carry(Some(None), 32.75, at(NOW)), None); // really cleared
        // an unusable response is a failure, not an empty list
        assert_eq!(best_alert(&serde_json::json!({}), 0.0, 0.0, 0), None);
    }

    #[test]
    fn stale_observations_are_ignored() {
        let obs = |timestamp: &str| {
            let j = serde_json::json!({"properties": {
                "timestamp": timestamp, "temperature": {"value": 0.0}
            }});
            parse_obs(&j, at(NOW)).and_then(|o| o.temp_f)
        };
        assert_eq!(obs("2026-01-10T10:30:00-06:00"), Some(32));
        assert_eq!(obs("2026-01-10T09:59:00-06:00"), None);
        assert_eq!(obs("not a time"), None);
    }

    #[test]
    fn lookups_expire_and_follow_their_key() {
        let slot = Some(Cached { key: "Oslo".into(), at: 1000, value: 7 });
        assert_eq!(cached(&slot, "Oslo", 500, 1499), Some(7));
        assert_eq!(cached(&slot, "Oslo", 500, 1500), None);
        assert_eq!(cached(&slot, "Oslo", 500, 999), None); // clock went backwards
        assert_eq!(cached(&slot, "Bergen", 500, 1000), None);
    }

    #[test]
    fn backoff_doubles_up_to_the_interval() {
        let interval = Duration::from_secs(30 * 60);
        let secs = |n| next_delay(n, interval).as_secs();
        assert_eq!(secs(0), 1800);
        assert_eq!(
            [secs(1), secs(2), secs(3), secs(6), secs(7)],
            [30, 60, 120, 960, 1800]
        );
        assert_eq!(secs(u32::MAX), 1800);
    }
}
