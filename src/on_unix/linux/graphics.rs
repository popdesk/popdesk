//! Without a graphics card, Linux can draw through one of two programs. In the versions
//! that many PCs have, the one for Vulkan, lavapipe, sends popdesk's window to the X
//! server in the wrong format, and the window stays empty. The one for OpenGL works.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// The setting with the drivers that Vulkan may use.
const DRIVERS: &str = "VK_ICD_FILENAMES";

/// Hides lavapipe from popdesk and its picture window. Real graphics cards are used as
/// always. Has to run before popdesk starts its first thread.
pub fn avoid_lavapipe() {
    let chosen = [DRIVERS, "VK_DRIVER_FILES"];
    if super::is_wayland()
        || chosen
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
    {
        return;
    }
    if let Some(others) = without_lavapipe(&driver_folders()) {
        // SAFETY: there's only one thread, so nobody reads the settings meanwhile.
        unsafe { std::env::set_var(DRIVERS, others) };
    }
}

/// Every driver but lavapipe, or `None` if it isn't there.
fn without_lavapipe(folders: &[PathBuf]) -> Option<OsString> {
    let mut drivers: Vec<PathBuf> = folders
        .iter()
        .filter_map(|folder| std::fs::read_dir(folder).ok())
        .flat_map(|files| files.flatten().map(|file| file.path()))
        .filter(|file| file.extension() == Some(OsStr::new("json")))
        .collect();
    let all = drivers.len();
    drivers.retain(|file| !is_lavapipe(file));
    if drivers.len() == all {
        return None;
    }
    if drivers.is_empty() {
        // An empty setting would count as none.
        return Some("none".into());
    }
    std::env::join_paths(drivers).ok()
}

fn is_lavapipe(driver: &Path) -> bool {
    let name = driver.file_name().unwrap_or_default().to_string_lossy();
    name.starts_with("lvp_")
}

/// Where Vulkan looks for drivers.
fn driver_folders() -> Vec<PathBuf> {
    let list = |name: &str, otherwise: &str| {
        let value = std::env::var_os(name).filter(|value| !value.is_empty());
        let value = value.unwrap_or_else(|| otherwise.into());
        std::env::split_paths(&value).collect::<Vec<_>>()
    };
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let at_home = |path: &str| home.join(path).to_string_lossy().into_owned();
    [
        list("XDG_CONFIG_HOME", &at_home(".config")),
        list("XDG_CONFIG_DIRS", "/etc/xdg"),
        vec!["/etc".into()],
        list("XDG_DATA_HOME", &at_home(".local/share")),
        list("XDG_DATA_DIRS", "/usr/local/share:/usr/share"),
    ]
    .concat()
    .into_iter()
    .map(|folder| folder.join("vulkan/icd.d"))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_every_driver_but_lavapipe() {
        let folder = std::env::temp_dir().join(format!("popdesk-drivers-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let folders = [folder.join("missing"), folder.clone()];
        let add = |name: &str| std::fs::write(folder.join(name), "{}").unwrap();

        add("readme.txt");
        assert_eq!(without_lavapipe(&folders), None, "there are no drivers");
        add("lvp_icd.x86_64.json");
        assert_eq!(without_lavapipe(&folders), Some("none".into()));
        add("nvidia_icd.json");
        let nvidia = folder.join("nvidia_icd.json").into_os_string();
        assert_eq!(without_lavapipe(&folders), Some(nvidia));
        std::fs::remove_file(folder.join("lvp_icd.x86_64.json")).unwrap();
        assert_eq!(without_lavapipe(&folders), None, "it's fine as it is");

        std::fs::remove_dir_all(folder).unwrap();
    }
}
