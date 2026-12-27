// weather.js — live-weather hook backed by the Rust data layer.
// Rust owns fetching/caching/refresh (NWS primary in the US, Open-Meteo
// fallback + geocoding). The frontend just asks for the current snapshot and
// listens for `weather-updated` pushes from the background refresh task.
// `data` is the last good reading, or null if none has ever been obtained.
import React from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

const WEATHER_UPDATED = "weather-updated";

export function useWeather() {
  const [data, setData] = React.useState(null);
  const [status, setStatus] = React.useState("loading"); // loading | live | offline

  const apply = React.useCallback((payload) => {
    if (!payload) return;
    if (payload.data) setData(payload.data);
    setStatus(payload.status === "pending" ? "loading" : payload.status);
  }, []);

  React.useEffect(() => {
    let un = null, alive = true;
    listen(WEATHER_UPDATED, (e) => { if (alive) apply(e.payload); })
      .then((u) => {
        un = u;
        if (!alive) return u();
        // Initial snapshot, asked for once we're listening so no update is missed.
        invoke("get_weather").then(apply).catch(() => { if (alive) setStatus("offline"); });
      });
    return () => { alive = false; if (un) un(); };
  }, [apply]);

  const refresh = React.useCallback(() => {
    setStatus("loading");
    invoke("refresh_weather").then(apply).catch(() => setStatus("offline"));
  }, [apply]);

  return { data, status, refresh };
}
