// power.js — tracks whether the machine is running on battery.
import React from "react";
import { invoke } from "@tauri-apps/api/core";

const POLL_MS = 30 * 1000;

export function useOnBattery(enabled) {
  const [onBattery, setOnBattery] = React.useState(false);
  React.useEffect(() => {
    if (!enabled) return;
    let alive = true;
    const check = () => invoke("on_battery")
      .then((v) => { if (alive) setOnBattery(v); })
      .catch(() => {});
    check();
    const id = setInterval(check, POLL_MS);
    return () => { alive = false; clearInterval(id); };
  }, [enabled]);
  return enabled && onBattery;
}
