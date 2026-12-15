//! Small `key=value` settings file in the HikView data folder (no secrets here; logins are saved separately).

use std::path::PathBuf;
use std::sync::Mutex;

/// Serializes read-modify-write: several sessions may save their window position at once.
static SET_LOCK: Mutex<()> = Mutex::new(());

/// The HikView data folder.
pub fn dir() -> Option<PathBuf> {
    #[cfg(windows)]
    return Some(PathBuf::from(std::env::var_os("APPDATA")?).join("HikView"));
    #[cfg(target_os = "macos")]
    return Some(
        PathBuf::from(std::env::var_os("HOME")?)
            .join("Library")
            .join("Application Support")
            .join("HikView"),
    );
    #[cfg(not(any(windows, target_os = "macos")))]
    None
}

fn path() -> Option<PathBuf> {
    Some(dir()?.join("settings.txt"))
}

fn all() -> Vec<(String, String)> {
    let text = path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

pub fn get(key: &str) -> Option<String> {
    all().into_iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

pub fn set(key: &str, value: &str) {
    let _guard = SET_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(p) = path() else { return };
    let mut kv: Vec<_> = all().into_iter().filter(|(k, _)| k != key).collect();
    kv.push((key.into(), value.replace(['\r', '\n'], " ")));
    let _ = std::fs::create_dir_all(p.parent().unwrap());
    let _ = std::fs::write(
        p,
        kv.iter()
            .map(|(k, v)| format!("{k}={v}\n"))
            .collect::<String>(),
    );
}

pub fn flag(key: &str, default: bool) -> bool {
    get(key).map_or(default, |v| v == "1")
}
