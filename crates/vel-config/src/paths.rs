//! Native path spelling and profile locations.
use std::path::Path;
#[cfg(any(unix, windows))]
use std::path::PathBuf;

/// Spells a native path with `/` separators for virtual resource names.
pub fn slash_separated(path: &Path) -> std::borrow::Cow<'_, str> {
    let path = path.to_string_lossy();
    #[cfg(windows)]
    if path.contains('\\') {
        return path.replace('\\', "/").into();
    }
    path
}

/// Compare normalized paths, without following symlinks.
#[inline]
pub fn equal(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let a = display_path(a);
        let b = display_path(b);
        a.components()
            .zip(b.components())
            .all(|(a, b)| components_equal(a, b))
            && a.components().count() == b.components().count()
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Compare components with Win32's ordinal case folding, not the current locale.
#[cfg(windows)]
pub fn components_equal(a: std::path::Component<'_>, b: std::path::Component<'_>) -> bool {
    if a == b {
        return true;
    }
    std::mem::discriminant(&a) == std::mem::discriminant(&b)
        && vel_pathcase::windows_path_component_eq(a.as_os_str(), b.as_os_str())
}

/// Remove the Win32 verbatim prefix for display and lexical comparisons only.
#[cfg(windows)]
pub fn display_path(path: &Path) -> std::borrow::Cow<'_, Path> {
    use std::path::{Component, Prefix};
    let mut parts = path.components();
    if let Some(Component::Prefix(prefix)) = parts.next() {
        let mut display = match prefix.kind() {
            Prefix::VerbatimDisk(drive) => PathBuf::from(format!("{}:", char::from(drive))),
            Prefix::VerbatimUNC(server, share) => {
                let mut unc = std::ffi::OsString::from(r"\\");
                unc.push(server);
                unc.push(r"\");
                unc.push(share);
                PathBuf::from(unc)
            }
            _ => return path.into(),
        };
        if parts.next() == Some(Component::RootDir) {
            let mut rooted = display.into_os_string();
            rooted.push(r"\");
            display = rooted.into();
        }
        display.extend(parts);
        return std::borrow::Cow::Owned(display);
    }
    path.into()
}

/// The regular user-facing spelling of a path, without changing the I/O path.
pub fn display(path: &Path) -> String {
    #[cfg(windows)]
    let display = display_path(path);
    #[cfg(windows)]
    let path = display.as_ref();
    path.display().to_string()
}

/// Resolve the conventional Windows profile roots from caller-supplied environment values.
#[cfg(windows)]
pub fn windows_data_dir(
    override_dir: Option<&std::ffi::OsStr>,
    roaming: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    override_dir
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| profile_child(roaming, ""))
}

/// Logs below the Windows local (non-roaming) profile.
#[cfg(windows)]
pub fn windows_log_dir(local: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    profile_child(local, "Logs")
}

/// Cache below the Windows local (non-roaming) profile.
#[cfg(windows)]
pub fn windows_cache_dir(local: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    profile_child(local, "Cache")
}

#[cfg(windows)]
fn profile_child(base: Option<&std::ffi::OsStr>, child: &str) -> Option<PathBuf> {
    let root = Path::new(base.filter(|p| !p.is_empty())?).join("Velocity");
    Some(if child.is_empty() {
        root
    } else {
        root.join(child)
    })
}

/// Resolve the Linux data/profile root (`$VELOCITY_DATA_DIR`, `$XDG_DATA_HOME/velocity`,
/// or `~/.local/share/velocity`). Relative XDG base paths are ignored per the XDG spec.
#[cfg(unix)]
pub fn linux_data_dir(
    override_dir: Option<&std::ffi::OsStr>,
    xdg_data_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    override_dir
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| xdg_child(xdg_data_home, home, ".local/share", "velocity"))
}

/// Resolve the Linux configuration directory (`$XDG_CONFIG_HOME/velocity` or
/// `~/.config/velocity`). Relative XDG base paths are ignored per the XDG spec.
#[cfg(unix)]
pub fn linux_config_dir(
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    xdg_child(xdg_config_home, home, ".config", "velocity")
}

/// Resolve the Linux cache directory (`$XDG_CACHE_HOME/velocity` or `~/.cache/velocity`).
/// Relative XDG base paths are ignored per the XDG spec.
#[cfg(unix)]
pub fn linux_cache_dir(
    xdg_cache_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    xdg_child(xdg_cache_home, home, ".cache", "velocity")
}

/// Resolve the Linux diagnostic/crash log directory (`$VELOCITY_LOG_DIR`,
/// `$XDG_CACHE_HOME/velocity/logs`, or `~/.cache/velocity/logs`).
#[cfg(unix)]
pub fn linux_log_dir(
    override_dir: Option<&std::ffi::OsStr>,
    xdg_cache_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    override_dir
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| linux_cache_dir(xdg_cache_home, home).map(|dir| dir.join("logs")))
}

#[cfg(unix)]
fn xdg_child(
    xdg_base: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
    fallback_rel: &str,
    child: &str,
) -> Option<PathBuf> {
    let base = xdg_base
        .filter(|p| !p.is_empty() && Path::new(p).is_absolute())
        .map(PathBuf::from)
        .or_else(|| {
            let home = Path::new(home.filter(|p| !p.is_empty())?);
            Some(home.join(fallback_rel))
        })?;
    Some(base.join(child))
}

#[cfg(all(test, unix))]
mod linux_tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn xdg_directories_respect_overrides_fallbacks_and_ignore_relative_bases() {
        let home = Some(OsStr::new("/home/alice"));
        assert_eq!(
            linux_data_dir(None, None, home).as_deref(),
            Some(Path::new("/home/alice/.local/share/velocity")),
        );
        assert_eq!(
            linux_data_dir(None, Some(OsStr::new("/srv/xdg/data")), home).as_deref(),
            Some(Path::new("/srv/xdg/data/velocity")),
        );
        assert_eq!(
            linux_data_dir(
                Some(OsStr::new("/custom/velocity-profile")),
                Some(OsStr::new("/srv/xdg/data")),
                home,
            )
            .as_deref(),
            Some(Path::new("/custom/velocity-profile")),
        );
        // Empty override falls through to XDG / HOME.
        assert_eq!(
            linux_data_dir(
                Some(OsStr::new("")),
                Some(OsStr::new("/srv/xdg/data")),
                home
            )
            .as_deref(),
            Some(Path::new("/srv/xdg/data/velocity")),
        );
        // Relative XDG_* paths are invalid per the XDG Base Directory Specification.
        assert_eq!(
            linux_data_dir(None, Some(OsStr::new("relative/data")), home).as_deref(),
            Some(Path::new("/home/alice/.local/share/velocity")),
        );
        assert_eq!(linux_data_dir(None, None, None), None);
        assert_eq!(
            linux_data_dir(None, Some(OsStr::new("")), Some(OsStr::new(""))),
            None
        );

        assert_eq!(
            linux_config_dir(None, home).as_deref(),
            Some(Path::new("/home/alice/.config/velocity")),
        );
        assert_eq!(
            linux_config_dir(Some(OsStr::new("/etc/xdg-user")), home).as_deref(),
            Some(Path::new("/etc/xdg-user/velocity")),
        );
        assert_eq!(
            linux_config_dir(Some(OsStr::new("relative/config")), home).as_deref(),
            Some(Path::new("/home/alice/.config/velocity")),
        );

        assert_eq!(
            linux_cache_dir(None, home).as_deref(),
            Some(Path::new("/home/alice/.cache/velocity")),
        );
        assert_eq!(
            linux_cache_dir(Some(OsStr::new("/var/tmp/xdg-cache")), home).as_deref(),
            Some(Path::new("/var/tmp/xdg-cache/velocity")),
        );
        assert_eq!(
            linux_cache_dir(Some(OsStr::new("relative/cache")), home).as_deref(),
            Some(Path::new("/home/alice/.cache/velocity")),
        );

        assert_eq!(
            linux_log_dir(None, None, home).as_deref(),
            Some(Path::new("/home/alice/.cache/velocity/logs")),
        );
        assert_eq!(
            linux_log_dir(None, Some(OsStr::new("/var/tmp/xdg-cache")), None).as_deref(),
            Some(Path::new("/var/tmp/xdg-cache/velocity/logs")),
        );
        assert_eq!(
            linux_log_dir(Some(OsStr::new("/tmp/vel-logs")), None, None).as_deref(),
            Some(Path::new("/tmp/vel-logs")),
        );
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn profile_and_win32_spellings() {
        assert_eq!(
            windows_data_dir(None, Some(OsStr::new(r"C:\Profile\Roaming"))).unwrap(),
            Path::new(r"C:\Profile\Roaming\Velocity"),
        );
        assert_eq!(
            windows_data_dir(Some(OsStr::new(r"D:\Custom")), None).unwrap(),
            Path::new(r"D:\Custom"),
        );
        let local = Some(OsStr::new(r"C:\Profile\Local"));
        assert_eq!(
            windows_log_dir(local).unwrap(),
            Path::new(r"C:\Profile\Local\Velocity\Logs")
        );
        assert_eq!(
            windows_cache_dir(local).unwrap(),
            Path::new(r"C:\Profile\Local\Velocity\Cache")
        );
        assert!(equal(Path::new(r"\\?\C:\Work\A"), Path::new("c:/work/a")));
        assert!(!equal(Path::new(r"C:\Work\A"), Path::new(r"D:\Work\A")));
        assert!(equal(
            Path::new("C:/Work/\u{00c4}.txt"),
            Path::new("c:/work/\u{00e4}.TXT"),
        ));
        assert!(equal(
            Path::new(r"\\?\UNC\Server\Share\A"),
            Path::new(r"\\server\share\a")
        ));
        assert_eq!(
            display(Path::new(r"\\?\UNC\Server\Share\A")),
            r"\\Server\Share\A"
        );
    }
}
