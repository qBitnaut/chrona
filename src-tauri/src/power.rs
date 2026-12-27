// power.rs — are we running on battery? Used by "pause animation on battery".

#[tauri::command]
pub fn on_battery() -> bool {
    platform_on_battery()
}

#[cfg(target_os = "linux")]
fn platform_on_battery() -> bool {
    discharging(std::path::Path::new("/sys/class/power_supply"))
}

// True when a system battery is draining and no mains adapter is online. A
// desktop has no system battery, so it is never paused.
#[cfg(target_os = "linux")]
fn discharging(root: &std::path::Path) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    let (mut draining, mut mains) = (false, false);
    for entry in entries.flatten() {
        let read = |name: &str| {
            std::fs::read_to_string(entry.path().join(name))
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        // scope=Device marks peripheral batteries (mice, keyboards, headsets)
        if read("scope") == "Device" {
            continue;
        }
        match read("type").as_str() {
            "Battery" => draining |= read("status") == "Discharging",
            "Mains" => mains |= read("online") == "1",
            _ => {}
        }
    }
    draining && !mains
}

#[cfg(windows)]
fn platform_on_battery() -> bool {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    if unsafe { GetSystemPowerStatus(&mut status) } == 0 {
        return false;
    }
    // ACLineStatus 0 = offline; BatteryFlag 128 = no system battery
    status.ACLineStatus == 0 && status.BatteryFlag & 128 == 0
}

#[cfg(not(any(target_os = "linux", windows)))]
fn platform_on_battery() -> bool {
    false
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs;

    fn supplies(name: &str, list: &[&[(&str, &str)]]) -> bool {
        let root = std::env::temp_dir().join(format!("chrona-power-{}-{name}", std::process::id()));
        for (i, attrs) in list.iter().enumerate() {
            let dir = root.join(format!("ps{i}"));
            fs::create_dir_all(&dir).unwrap();
            for (file, value) in attrs.iter() {
                fs::write(dir.join(file), format!("{value}\n")).unwrap();
            }
        }
        let result = discharging(&root);
        let _ = fs::remove_dir_all(&root);
        result
    }

    #[test]
    fn only_a_draining_system_battery_counts() {
        let laptop: &[(&str, &str)] = &[("type", "Battery"), ("status", "Discharging")];
        let charging: &[(&str, &str)] = &[("type", "Battery"), ("status", "Charging")];
        let mouse: &[(&str, &str)] =
            &[("type", "Battery"), ("scope", "Device"), ("status", "Discharging")];
        let plugged: &[(&str, &str)] = &[("type", "Mains"), ("online", "1")];
        let unplugged: &[(&str, &str)] = &[("type", "Mains"), ("online", "0")];

        assert!(supplies("laptop", &[laptop, unplugged]));
        assert!(!supplies("charging", &[charging, plugged]));
        assert!(!supplies("plugged", &[laptop, plugged]));
        assert!(!supplies("desktop-with-mouse", &[mouse]));
        assert!(!supplies("none", &[]));
    }
}
