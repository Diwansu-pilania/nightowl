use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};

use crate::config::{Env, env_trimmed};

/// Per-OS data directory, or `NIGHTOWL_DATA_DIR` for an isolated one.
pub fn data_directory(env: &Env, platform: &str, home: &Path) -> PathBuf {
    if let Some(custom) = env_trimmed(env, "NIGHTOWL_DATA_DIR") {
        return std::path::absolute(custom).unwrap_or_else(|_| PathBuf::from(custom));
    }
    match platform {
        "windows" => env_trimmed(env, "LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| home.join("AppData").join("Local")).join("NightOwl"),
        "macos" => home.join("Library").join("Application Support").join("NightOwl"),
        _ => env_trimmed(env, "XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local").join("share")).join("nightowl"),
    }
}

pub fn default_data_directory(env: &Env) -> Result<PathBuf> {
    // Without HOME, ask the OS; never fall back to the current folder, which would split history.
    let home = env_trimmed(env, if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).or_else(std::env::home_dir);
    match home {
        Some(home) => Ok(data_directory(env, std::env::consts::OS, &home)),
        None if env_trimmed(env, "NIGHTOWL_DATA_DIR").is_some() => Ok(data_directory(env, std::env::consts::OS, Path::new(""))),
        None => Err(anyhow!("Could not find your home directory. Set NIGHTOWL_DATA_DIR to choose where conversations are saved.")),
    }
}

/// The key that groups saved conversations by folder.
///
/// On Windows the UI has already resolved links (see packages/cli/src/index.tsx).
/// `canonicalize` would also expand 8.3 names and mapped drives, which gives a
/// different key from the one existing conversations were saved under.
pub fn canonical_workspace(path: &Path) -> Result<String> {
    if cfg!(windows) {
        std::fs::metadata(path)?;
        return Ok(std::path::absolute(path)?.to_string_lossy().to_lowercase());
    }
    Ok(std::fs::canonicalize(path)?.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn selects_os_data_paths_and_supports_an_isolated_directory() {
        let home = Path::new("home");
        assert_eq!(data_directory(&env(&[("NIGHTOWL_DATA_DIR", "custom-state")]), "linux", home), std::path::absolute("custom-state").unwrap());
        assert_eq!(data_directory(&env(&[("LOCALAPPDATA", "local-data")]), "windows", home), Path::new("local-data").join("NightOwl"));
        assert_eq!(data_directory(&env(&[]), "macos", home), home.join("Library").join("Application Support").join("NightOwl"));
        assert_eq!(data_directory(&env(&[("XDG_DATA_HOME", "xdg")]), "linux", home), Path::new("xdg").join("nightowl"));
    }

    #[test]
    fn canonical_workspace_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let first = canonical_workspace(dir.path()).unwrap();
        assert_eq!(first, canonical_workspace(&dir.path().join(".")).unwrap());
        assert!(!first.starts_with(r"\\?\"));
    }
}
