//! "Add to apps" for the AppImage. An AppImage is one file that runs from
//! wherever it was saved and never shows in the apps menu, so Ferrocast offers, once, to
//! put it there: a copy in `~/.local/lib/ferrocast`, a menu entry and icons, all in the
//! person's own folders (no password). `packaging/linux/install.sh` writes the same files.
//!
//! Off everywhere else: packages (.deb, .rpm) bring their own entry, and
//! macOS and Windows have installers.

use std::io;
use std::path::{Path, PathBuf};

use tauri::{AppHandle, Manager as _};
use tauri_plugin_dialog::{DialogExt as _, MessageDialogBuilder, MessageDialogButtons, MessageDialogKind};

/// The file in the data folder that says the offer was turned down.
const DISMISSED: &str = "apps-menu-dismissed";
const ENTRY_NAME: &str = "ferrocast.desktop";
const TEMPLATE: &str = include_str!("../../../packaging/linux/ferrocast.desktop");
const ICONS: [(&str, &[u8]); 2] =
    [("128x128", include_bytes!("../icons/128x128.png")), ("256x256", include_bytes!("../icons/128x128@2x.png"))];

/// The person's folders the app goes into.
#[derive(Debug, Clone)]
pub struct Places {
    home: PathBuf,
    /// `~/.local/share`
    data: PathBuf,
    /// `~/.config`
    config: PathBuf,
}

impl Places {
    fn real() -> Option<Places> {
        Some(Places { home: dirs::home_dir()?, data: dirs::data_dir()?, config: dirs::config_dir()? })
    }

    /// Where the installed copy lives.
    fn app(&self) -> PathBuf {
        self.home.join(".local/lib/ferrocast/Ferrocast.AppImage")
    }

    fn entry(&self) -> PathBuf {
        self.data.join("applications").join(ENTRY_NAME)
    }
}

/// The `.AppImage` file this process runs from. `APPIMAGE` alone isn't proof: a program
/// started from another AppImage (a terminal, say) inherits that one's, so this executable
/// must also be inside the mount `APPDIR` names.
fn from_appimage(appimage: Option<PathBuf>, appdir: Option<PathBuf>, exe: &Path) -> Option<PathBuf> {
    let (file, dir) = (appimage?, appdir?);
    let ours = dir.is_absolute() && exe.starts_with(&dir);
    (ours && file.is_absolute() && file.is_file()).then_some(file)
}

fn running_appimage() -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    from_appimage(
        std::env::var_os("APPIMAGE").map(Into::into),
        std::env::var_os("APPDIR").map(Into::into),
        &std::env::current_exe().ok()?,
    )
}

/// The system's own data folders, without the AppImage's mount: its start script puts its
/// own `usr/share` first, which holds an entry no menu ever sees.
fn system_data_dirs() -> Vec<PathBuf> {
    let listed = std::env::var_os("XDG_DATA_DIRS")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let mount = std::env::var_os("APPDIR").map(PathBuf::from);
    std::env::split_paths(&listed)
        .filter(|d| d.is_absolute() && mount.as_ref().is_none_or(|m| !d.starts_with(m)))
        .collect()
}

/// Whether some entry already shows Ferrocast in the menu: ours, a package's, or one made
/// by a tool such as Gear Lever. Ours counts only while the file it starts is there. The
/// hidden `ferrocast://` handler the app registers at each start (main.rs) doesn't count.
fn in_menu(places: &Places, system: &[PathBuf]) -> bool {
    std::iter::once(&places.data).chain(system).any(|dir| {
        let Ok(files) = std::fs::read_dir(dir.join("applications")) else {
            return false;
        };
        files.flatten().map(|f| f.path()).any(|path| {
            if path == places.entry() {
                return places.app().is_file();
            }
            path.extension().is_some_and(|e| e == "desktop")
                && std::fs::read_to_string(&path).is_ok_and(|text| {
                    let has = |line: &str| text.lines().any(|l| l.trim() == line);
                    has("StartupWMClass=ferrocast") && !has("NoDisplay=true")
                })
        })
    })
}

/// `path` inside the quotes of an `Exec=` line: quoted as the Desktop Entry spec says,
/// then escaped again as a string value, with `%` doubled (it starts a field code).
fn exec_escape(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            '\\' => out.push_str(r"\\\\"),
            '"' | '`' | '$' => {
                out.push_str(r"\\");
                out.push(c);
            }
            '%' => out.push_str("%%"),
            c => out.push(c),
        }
    }
    out
}

fn entry_text(app: &Path) -> io::Result<String> {
    // A line break would end the Exec line and start another one.
    let path = app
        .to_str()
        .filter(|p| !p.chars().any(char::is_control))
        .ok_or_else(|| io::Error::other("your home folder's name can't be used in a menu entry"))?;
    Ok(TEMPLATE.replace("@EXEC@", &exec_escape(path)))
}

/// Writes `to` in one step: a failure never leaves half a file in its place.
fn write_whole(to: &Path, fill: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    let dir = to.parent().ok_or_else(|| io::Error::other("no folder to write in"))?;
    std::fs::create_dir_all(dir)?;
    let name = to.file_name().unwrap_or_default().to_string_lossy();
    let temp = dir.join(format!(".{name}.new"));
    let done = fill(&temp).and_then(|()| std::fs::rename(&temp, to));
    if done.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    done
}

/// Puts the AppImage at `file` in the menu and returns the installed copy's path.
fn add(file: &Path, places: &Places) -> io::Result<PathBuf> {
    let app = places.app();
    // Before anything is copied, so a name that can't work leaves nothing behind.
    let entry = entry_text(&app)?;
    if file != app {
        write_whole(&app, |temp| {
            std::fs::copy(file, temp)?;
            make_executable(temp)?;
            // Opened for writing: Windows can't flush a read-only handle (the tests run there).
            std::fs::OpenOptions::new().write(true).open(temp)?.sync_all()
        })?;
    }
    for (size, png) in ICONS {
        let icon = format!("icons/hicolor/{size}/apps/ferrocast.png");
        write_whole(&places.data.join(icon), |temp| std::fs::write(temp, png))?;
    }
    // Last: the menu never shows an app that isn't there yet.
    write_whole(&places.entry(), |temp| std::fs::write(temp, entry))?;
    // Extras: the app is in the menu even if these fail.
    if let Err(e) = link_command(&app, &places.home.join(".local/bin/ferrocast")) {
        tracing::warn!(error = %e, "couldn't add the ferrocast command");
    }
    // Launch at login and the ferrocast:// links (sign-in comes back through them).
    let login = places.config.join("autostart/Ferrocast.desktop");
    let links = places.data.join("applications/ferrocast-handler.desktop");
    for entry in [login, links] {
        if let Err(e) = follow(file, &app, &entry) {
            tracing::warn!(error = %e, entry = %entry.display(), "still starts the downloaded file");
        }
    }
    Ok(app)
}

#[cfg(unix)]
fn make_executable(file: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn make_executable(_: &Path) -> io::Result<()> {
    Ok(())
}

/// The `ferrocast` command, for the terminal. A real file
/// with that name is someone else's and stays.
#[cfg(unix)]
fn link_command(app: &Path, link: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(link) {
        Ok(m) if !m.is_symlink() => return Ok(()),
        Ok(_) => std::fs::remove_file(link)?,
        Err(_) => {}
    }
    if let Some(dir) = link.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::os::unix::fs::symlink(app, link)
}

#[cfg(not(unix))]
fn link_command(_: &Path, _: &Path) -> io::Result<()> {
    Ok(())
}

/// The entries Tauri's plugins write name the downloaded file, which the person may now
/// delete: point `entry` at the installed copy.
fn follow(from: &Path, app: &Path, entry: &Path) -> io::Result<()> {
    let text = match std::fs::read_to_string(entry) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let (from, app) = (from.to_string_lossy(), app.to_string_lossy());
    let moved: String = text
        .split_inclusive('\n')
        .map(|l| match l.strip_prefix("Exec=") {
            Some(cmd) => format!("Exec={}", cmd.replacen(&*from, &app, 1)),
            None => l.to_string(),
        })
        .collect();
    if moved == text {
        return Ok(());
    }
    write_whole(entry, |temp| std::fs::write(temp, &moved))
}

/// Optional caches some desktops read; they also notice new files by themselves.
fn refresh(places: &Places) {
    let icons = places.data.join("icons/hicolor");
    let mut commands = vec![("update-desktop-database", vec!["-q".into()], places.data.join("applications"))];
    if icons.join("icon-theme.cache").is_file() {
        let args = ["-q", "-t", "-f"].map(String::from).to_vec();
        commands.push(("gtk-update-icon-cache", args, icons));
    }
    for (program, args, dir) in commands {
        let _ = std::process::Command::new(program)
            .args(args)
            .arg(dir)
            // The AppImage's own libraries and modules don't fit the system's tools.
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("GDK_PIXBUF_MODULE_FILE")
            .env_remove("GIO_MODULE_DIR")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// Asks, once, whether to add this AppImage to the menu. Does nothing for every other
/// install, or when it's there already.
pub fn offer(app: &AppHandle, dir: &Path) {
    let dismissed = dir.join(DISMISSED);
    let app = app.clone();
    // Reads the menu's folders: off the main thread.
    tauri::async_runtime::spawn_blocking(move || {
        let (Some(file), Some(places)) = (running_appimage(), Places::real()) else { return };
        if dismissed.exists() || in_menu(&places, &system_data_dirs()) {
            return;
        }
        let answer = app.clone();
        message(&app, "Add Ferrocast to your apps menu, so you can open it like any other app?")
            .buttons(MessageDialogButtons::OkCancelCustom("Add to apps".into(), "Not now".into()))
            .show(move |yes| {
                if yes {
                    install(&answer, &file, &places);
                } else if let Err(e) = std::fs::write(&dismissed, "") {
                    tracing::warn!(error = %e, "couldn't remember the apps menu answer: it's asked again next time");
                }
            });
    });
}

fn install(app: &AppHandle, file: &Path, places: &Places) {
    match add(file, places) {
        Ok(to) => {
            refresh(places);
            tracing::info!(to = %to.display(), "added to the apps menu");
            message(
                app,
                "Ferrocast is in your apps menu. Open it from there next time; you can delete the file you downloaded.",
            )
            .show(|_| {});
        }
        Err(e) => {
            tracing::warn!(error = %e, "couldn't add Ferrocast to the apps menu");
            let text = format!(
                "Ferrocast couldn't be added to your apps: {e}\n\nCheck that your disk has free space and that you can write to your home folder. Ferrocast asks again next time it opens."
            );
            message(app, &text).kind(MessageDialogKind::Error).show(|_| {});
        }
    }
}

/// A message over the window.
fn message(app: &AppHandle, text: &str) -> MessageDialogBuilder<tauri::Wry> {
    let m = app.dialog().message(text).title("Ferrocast");
    match app.get_webview_window("main") {
        Some(w) => m.parent(&w),
        None => m,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places(root: &Path) -> Places {
        Places { home: root.to_path_buf(), data: root.join(".local/share"), config: root.join(".config") }
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn only_a_process_inside_the_mount_is_an_appimage() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Ferrocast.AppImage");
        std::fs::write(&file, "x").unwrap();
        let mount = dir.path().join("mount");
        let exe = mount.join("usr/bin/ferrocast");
        let found = |f: &Path, m: &Path, e: &Path| from_appimage(Some(f.into()), Some(m.into()), e);
        assert_eq!(found(&file, &mount, &exe), Some(file.clone()));
        // Started from another AppImage's terminal: its variables, not ours.
        assert_eq!(found(&file, &mount, Path::new("/usr/bin/ferrocast")), None);
        // Moved or deleted since it was started.
        assert_eq!(found(&dir.path().join("gone"), &mount, &exe), None);
        assert_eq!(from_appimage(None, Some(mount), &exe), None);
        assert_eq!(from_appimage(Some(file), None, &exe), None);
    }

    #[test]
    fn adding_installs_a_copy_an_entry_and_icons_and_then_it_is_in_the_menu() {
        let dir = tempfile::tempdir().unwrap();
        let p = places(dir.path());
        let file = dir.path().join("Downloads/Ferrocast_1.AppImage");
        write(&file, "one");
        assert!(!in_menu(&p, &[]));

        let app = add(&file, &p).unwrap();
        assert_eq!(std::fs::read_to_string(&app).unwrap(), "one");
        assert!(file.is_file(), "the download is the person's to delete");
        assert!(in_menu(&p, &[]));
        let entry = std::fs::read_to_string(p.entry()).unwrap();
        assert!(!entry.contains("@EXEC@"));
        for (size, png) in ICONS {
            let icon = format!("icons/hicolor/{size}/apps/ferrocast.png");
            assert_eq!(std::fs::read(p.data.join(icon)).unwrap(), png);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(app.metadata().unwrap().permissions().mode() & 0o777, 0o755);
            let link = dir.path().join(".local/bin/ferrocast");
            assert_eq!(std::fs::read_link(link).unwrap(), app);
        }

        // Again from a newer download, and from the installed copy itself.
        write(&file, "two");
        add(&file, &p).unwrap();
        assert_eq!(std::fs::read_to_string(&app).unwrap(), "two");
        add(&app, &p).unwrap();
        assert_eq!(std::fs::read_to_string(&app).unwrap(), "two");

        // The installed copy was deleted by hand: its entry doesn't count any more.
        std::fs::remove_file(&app).unwrap();
        assert!(!in_menu(&p, &[]));
    }

    #[test]
    fn an_entry_from_a_package_or_another_tool_counts() {
        let dir = tempfile::tempdir().unwrap();
        let p = places(&dir.path().join("home"));
        let system = dir.path().join("usr/share");
        write(&system.join("applications/other.desktop"), "[Desktop Entry]\nName=Ferrocast\n");
        assert!(!in_menu(&p, std::slice::from_ref(&system)));
        let text = "[Desktop Entry]\nStartupWMClass=ferrocast\n";
        write(&system.join("applications/Ferrocast.desktop"), text);
        assert!(in_menu(&p, &[system]));
    }

    #[test]
    fn a_failed_copy_leaves_no_entry_and_no_half_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = places(dir.path());
        assert!(add(&dir.path().join("gone.AppImage"), &p).is_err());
        assert!(!p.entry().exists());
        let left = std::fs::read_dir(p.app().parent().unwrap()).unwrap().count();
        assert_eq!(left, 0);
    }

    #[test]
    fn the_path_is_escaped_in_the_entry() {
        // The same result as install.sh, which test-install.sh checks.
        let text = entry_text(Path::new("/home/ho me$x%y\"z/F.AppImage")).unwrap();
        assert!(text.contains("\nExec=\"/home/ho me\\\\$x%%y\\\\\"z/F.AppImage\" %U\n"), "{text}");
        assert_eq!(exec_escape(r"a\b"), r"a\\\\b");
        assert!(entry_text(Path::new("/home/a\nExec=evil/F.AppImage")).is_err());
    }

    #[test]
    fn launch_at_login_and_links_follow_to_the_installed_copy() {
        let dir = tempfile::tempdir().unwrap();
        let p = places(dir.path());
        let file = dir.path().join("Ferrocast.AppImage");
        write(&file, "x");
        let item = p.config.join("autostart/Ferrocast.desktop");
        write(&item, &format!("[Desktop Entry]\nExec={} --minimized\nTerminal=false\n", file.display()));
        // As tauri-plugin-deep-link writes it: quoted, hidden, and no menu entry.
        let links = p.data.join("applications/ferrocast-handler.desktop");
        let handler = |f: &Path| {
            format!("[Desktop Entry]\nExec=\"{}\" %u\nStartupWMClass=ferrocast\nNoDisplay=true\n", f.display())
        };
        write(&links, &handler(&file));
        assert!(!in_menu(&p, &[]));
        let app = add(&file, &p).unwrap();
        assert_eq!(std::fs::read_to_string(&links).unwrap(), handler(&app));
        assert_eq!(
            std::fs::read_to_string(&item).unwrap(),
            format!("[Desktop Entry]\nExec={} --minimized\nTerminal=false\n", app.display())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_real_command_with_our_name_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("ferrocast");
        std::fs::write(&link, "theirs").unwrap();
        link_command(Path::new("/x/F.AppImage"), &link).unwrap();
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "theirs");
    }
}
