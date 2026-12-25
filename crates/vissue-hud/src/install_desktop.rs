//! `vissue hud --install-desktop` writes a user-local launcher and Sway overlay rules.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Decorated / pop-out app_id.
pub use crate::app::POPOUT_APP_ID as APP_ID;
/// Overlay app_id (Sway float/sticky).
pub use crate::place::OVERLAY_APP_ID;

/// Human name.
pub const APP_NAME: &str = "vissue HUD";

/// Name of the launcher's icon in the icon theme.
const ICON_NAME: &str = "vissue-hud";
/// The mark of the project. The crate is packaged alone, so it has a copy.
const ICON: &str = include_str!("../assets/vissue-hud.svg");

/// Sway fragment: float/sticky overlay + bindsym toggle.
#[must_use]
pub fn sway_overlay_rules() -> String {
    let overlay = crate::place::overlay_criteria();
    format!(
        "# vissue overlay ({OVERLAY_APP_ID}). Include from sway config:\n\
         #   include ~/.config/vissue/sway-hud.conf\n\
         for_window {overlay} floating enable\n\
         for_window {overlay} border pixel 0\n\
         for_window {overlay} sticky enable\n\
         bindsym $mod+Shift+v exec vissue hud --toggle\n"
    )
}

/// Paths written by a successful install.
#[derive(Debug, Clone, Default)]
pub struct Report {
    /// Files created or replaced.
    pub wrote: Vec<PathBuf>,
}

impl Report {
    /// Lines for stdout.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        self.wrote
            .iter()
            .map(|p| format!("wrote {}", p.display()))
            .collect()
    }
}

/// Install under `xdg_data` / `xdg_config` using `exe` as Exec=.
///
/// # Errors
///
/// Returns an error when the application or config directory cannot be
/// created, or when either file cannot be written.
pub fn install(home: &Path, exe: &Path, xdg_data: Option<&Path>) -> io::Result<Report> {
    let data = xdg_data
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("XDG_DATA_HOME").map(PathBuf::from))
        .unwrap_or_else(|| home.join(".local/share"));
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    write_files(&data, &config, exe)
}

fn write_files(data: &Path, config: &Path, exe: &Path) -> io::Result<Report> {
    let mut report = Report::default();

    let apps = data.join("applications");
    fs::create_dir_all(&apps)?;
    let desktop = apps.join("vissue-hud.desktop");
    let exec = exe.display();
    fs::write(
        &desktop,
        format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name={APP_NAME}\n\
             Comment=Summonable vissue task board\n\
             Exec={exec}\n\
             TryExec={exec}\n\
             Icon={ICON_NAME}\n\
             Terminal=false\n\
             Categories=Utility;ProjectManagement;\n\
             StartupWMClass={APP_ID}\n\
             Keywords=issue;tracker;hud;\n"
        ),
    )?;
    report.wrote.push(desktop);

    let icons = data.join("icons/hicolor/scalable/apps");
    fs::create_dir_all(&icons)?;
    let icon = icons.join(ICON_NAME).with_extension("svg");
    fs::write(&icon, ICON)?;
    report.wrote.push(icon);

    let vissue_cfg = config.join("vissue");
    fs::create_dir_all(&vissue_cfg)?;
    let sway = vissue_cfg.join("sway-hud.conf");
    fs::write(&sway, sway_overlay_rules())?;
    report.wrote.push(sway);
    Ok(report)
}

/// CLI: install using this process executable.
///
/// # Errors
///
/// Returns an error when `HOME` is unset, the executable path cannot be
/// read, or [`install`] fails.
pub fn run_cli() -> io::Result<Report> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME unset"))?;
    let exe = std::env::current_exe()?;
    let report = install(&home, &exe, None)?;
    for line in report.lines() {
        println!("{line}");
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sway_rules_name_overlay_and_toggle() {
        let s = sway_overlay_rules();
        assert!(s.contains(OVERLAY_APP_ID));
        assert!(s.contains("vissue hud --toggle"));
        assert!(s.contains("floating enable"));
    }

    /// A rule on an id that no window carries matches nothing and says nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_rules_and_the_launcher_name_the_windows_the_board_opens() {
        let overlay = crate::app::board_window().platform_specific;
        let popout = crate::app::popout_window().platform_specific;
        let rule = format!("[app_id=\"^{}$\"]", overlay.application_id);
        assert_eq!(sway_overlay_rules().matches(&rule).count(), 3, "{rule}");
        assert_eq!(APP_ID, popout.application_id);
    }

    /// A launcher whose icon is not in the theme shows a blank square.
    #[test]
    fn the_launcher_names_an_icon_that_the_install_writes() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("share");
        write_files(&data, &root.path().join("config"), Path::new("/bin/true")).unwrap();
        let desktop = fs::read_to_string(data.join("applications/vissue-hud.desktop")).unwrap();
        let name = desktop
            .lines()
            .find_map(|line| line.strip_prefix("Icon="))
            .expect("an icon");
        let icon = data.join(format!("icons/hicolor/scalable/apps/{name}.svg"));
        assert_eq!(fs::read_to_string(icon).unwrap(), ICON);

        let mark = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/logo-mark.svg");
        if let Ok(mark) = fs::read_to_string(mark) {
            assert_eq!(ICON, mark, "the crate's copy of the mark is out of date");
        }
    }

    #[test]
    fn install_writes_desktop_and_sway() {
        let root = std::env::temp_dir().join(format!("vissue-hud-install-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let exe = root.join("bin/vissue-hud");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"x").unwrap();
        let data = root.join("share");
        let report = install(&root, &exe, Some(&data)).unwrap();
        assert!(
            report
                .wrote
                .iter()
                .any(|p| p.ends_with("vissue-hud.desktop"))
        );
        assert!(report.wrote.iter().any(|p| p.ends_with("sway-hud.conf")));
        let desktop = fs::read_to_string(data.join("applications/vissue-hud.desktop")).unwrap();
        assert!(desktop.contains("Exec="));
        let _ = fs::remove_dir_all(&root);
    }
}
