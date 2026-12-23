//! FreeDesktop.org Trash Specification 1.0 implementation.
//!
//! Moves items into `$XDG_DATA_HOME/Trash` (or mount-local `$topdir/.Trash/$uid` /
//! `$topdir/.Trash-$uid`) after atomically claiming a matching `.trashinfo` file
//! with `O_CREAT | O_EXCL`. Never falls back to permanent deletion (`unlink`).
use std::{
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
};

/// Move `path` to the FreeDesktop Trash without following a terminal symlink.
pub(super) fn trash_file(path: &Path) -> Result<(), String> {
    let absolute = make_lexical_absolute(path)?;
    if absolute == Path::new("/") {
        return Err("cannot move the root directory to Trash".into());
    }
    let meta =
        fs::symlink_metadata(&absolute).map_err(|e| format!("{}: {e}", absolute.display()))?;
    let file_name = absolute.file_name().ok_or_else(|| {
        format!(
            "cannot trash path without file name: {}",
            absolute.display()
        )
    })?;

    let home_trash = home_trash_dir()?;
    let target_trash = select_trash_dir(&absolute, meta.dev(), &home_trash)?;
    if absolute.starts_with(&target_trash) {
        return Err("item is already inside the Trash directory".into());
    }
    trash_into_dir(&absolute, file_name, &target_trash, None)
}

fn make_lexical_absolute(path: &Path) -> Result<PathBuf, String> {
    let base = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in base.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    if let Some(parent) = normalized.parent()
        && !parent.as_os_str().is_empty()
        && let Ok(canonical_parent) = fs::canonicalize(parent)
        && let Some(name) = normalized.file_name()
    {
        return Ok(canonical_parent.join(name));
    }
    Ok(normalized)
}

fn home_trash_dir() -> Result<PathBuf, String> {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        let dir = PathBuf::from(xdg);
        if dir.is_absolute() {
            return Ok(dir.join("Trash"));
        }
    }
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .ok_or("neither XDG_DATA_HOME nor HOME is set for FreeDesktop Trash")?;
    Ok(PathBuf::from(home).join(".local/share/Trash"))
}

fn ensure_trash_subdirs(trash_root: &Path) -> Result<(PathBuf, PathBuf), String> {
    let files = trash_root.join("files");
    let info = trash_root.join("info");
    for dir in [trash_root, &files, &info] {
        if !dir.exists() {
            fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
    }
    Ok((files, info))
}

fn select_trash_dir(target: &Path, target_dev: u64, home_trash: &Path) -> Result<PathBuf, String> {
    ensure_trash_subdirs(home_trash)?;
    let home_dev = fs::metadata(home_trash)
        .map_err(|e| format!("{}: {e}", home_trash.display()))?
        .dev();
    if home_dev == target_dev {
        return Ok(home_trash.to_path_buf());
    }

    // Different mount point: walk ancestors to locate the mount topdir.
    let topdir = mount_topdir(target, target_dev);
    // SAFETY: `geteuid` takes no arguments and always succeeds on Linux.
    let uid = unsafe { libc::geteuid() };

    // Spec option (1): `$topdir/.Trash/$uid` if `.Trash` is a real directory with sticky bit.
    let shared = topdir.join(".Trash");
    if let Ok(shared_meta) = fs::symlink_metadata(&shared)
        && shared_meta.file_type().is_dir()
        && (shared_meta.mode() & 0o1000 != 0)
    {
        let user_dir = shared.join(uid.to_string());
        if ensure_trash_subdirs(&user_dir).is_ok() {
            return Ok(user_dir);
        }
    }

    // Spec option (2): `$topdir/.Trash-$uid`.
    let personal = topdir.join(format!(".Trash-{uid}"));
    if ensure_trash_subdirs(&personal).is_ok() {
        return Ok(personal);
    }

    Ok(home_trash.to_path_buf())
}

fn mount_topdir(target: &Path, dev: u64) -> PathBuf {
    let mut current = target
        .parent()
        .unwrap_or_else(|| Path::new("/"))
        .to_path_buf();
    loop {
        let Some(parent) = current.parent() else {
            return current;
        };
        match fs::symlink_metadata(parent) {
            Ok(meta) if meta.dev() == dev => current = parent.to_path_buf(),
            _ => return current,
        }
    }
}

fn trash_into_dir(
    source: &Path,
    file_name: &OsStr,
    trash_root: &Path,
    topdir_for_relative: Option<&Path>,
) -> Result<(), String> {
    let (files_dir, info_dir) = ensure_trash_subdirs(trash_root)?;
    let recorded_path = topdir_for_relative
        .and_then(|top| source.strip_prefix(top).ok())
        .unwrap_or(source);
    let encoded_path = encode_trash_path(recorded_path.as_os_str().as_bytes());
    let deletion_date = current_deletion_date();
    let payload = format!("[Trash Info]\nPath={encoded_path}\nDeletionDate={deletion_date}\n");

    let (stem, ext) = split_name(file_name);
    for attempt in 0..10_000u32 {
        let candidate = if attempt == 0 {
            file_name.to_os_string()
        } else {
            let mut next = stem.to_os_string();
            next.push(format!(".{attempt}"));
            if let Some(ext) = ext {
                next.push(".");
                next.push(ext);
            }
            next
        };
        let dest_file = files_dir.join(&candidate);
        if fs::symlink_metadata(&dest_file).is_ok() {
            continue;
        }
        let mut info_name = candidate;
        info_name.push(".trashinfo");
        let info_path = info_dir.join(info_name);

        // Claim the `.trashinfo` slot exclusively first, as required by the specification.
        let mut info_file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&info_path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("{}: {err}", info_path.display())),
        };

        if let Err(err) = info_file
            .write_all(payload.as_bytes())
            .and_then(|()| info_file.sync_all())
        {
            let _ = fs::remove_file(&info_path);
            return Err(format!("{}: {err}", info_path.display()));
        }
        drop(info_file);

        match fs::rename(source, &dest_file) {
            Ok(()) => return Ok(()),
            Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
                // Cross-filesystem fallback to home trash for regular files only: copy and
                // fsync completely before removing source; never touch source on failure.
                if let Err(copy_err) = copy_regular_cross_device(source, &dest_file) {
                    let _ = fs::remove_file(&info_path);
                    return Err(copy_err);
                }
                return Ok(());
            }
            Err(err) => {
                let _ = fs::remove_file(&info_path);
                return Err(format!("{}: {err}", source.display()));
            }
        }
    }
    Err("could not allocate a unique Trash entry after 10000 attempts".into())
}

fn copy_regular_cross_device(source: &Path, dest: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(source).map_err(|e| e.to_string())?;
    if !meta.file_type().is_file() {
        return Err(
            "cross-filesystem Trash for directories or special files requires a mount Trash folder"
                .into(),
        );
    }
    let mut reader = fs::File::open(source).map_err(|e| e.to_string())?;
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(meta.mode() & 0o7777)
        .open(dest)
        .map_err(|e| e.to_string())?;
    if let Err(err) = std::io::copy(&mut reader, &mut writer).and_then(|_| writer.sync_all()) {
        drop(writer);
        let _ = fs::remove_file(dest);
        return Err(err.to_string());
    }
    drop(writer);
    fs::remove_file(source).map_err(|err| {
        // Source could not be unlinked; roll back the trash copy so no duplicate remains.
        let _ = fs::remove_file(dest);
        err.to_string()
    })
}

fn split_name(name: &OsStr) -> (&OsStr, Option<&OsStr>) {
    let path = Path::new(name);
    match (path.file_stem(), path.extension()) {
        (Some(stem), Some(ext)) if !stem.is_empty() => (stem, Some(ext)),
        _ => (name, None),
    }
}

/// Percent-encodes path bytes for `.trashinfo`'s `Path=` line per RFC 3986 + `/` literal.
fn encode_trash_path(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(char::from(b));
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn current_deletion_date() -> String {
    // SAFETY: `time(null)` and `localtime_r` use stack-local `time_t` and `tm` buffers.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
        if !libc::localtime_r(&now, tm.as_mut_ptr()).is_null() {
            let tm = tm.assume_init();
            return format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec
            );
        }
    }
    "1970-01-01T00:00:00".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_encoding_preserves_slashes_and_escapes_spaces_and_raw_bytes() {
        assert_eq!(
            encode_trash_path(b"/home/user/my file 100%.rs"),
            "/home/user/my%20file%20100%25.rs"
        );
        assert_eq!(encode_trash_path(b"/tmp/\xff\n"), "/tmp/%FF%0A");
    }

    #[test]
    fn trashing_files_handles_collisions_and_never_deletes_missing_items() {
        let root = std::env::temp_dir().join(format!(
            "velocity-trash-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let work = root.join("work");
        let trash = root.join("Trash");
        fs::create_dir_all(&work).unwrap();

        let first = work.join("notes.rs");
        fs::write(&first, "first content").unwrap();
        trash_into_dir(&first, OsStr::new("notes.rs"), &trash, None).unwrap();
        assert!(!first.exists());
        assert_eq!(
            fs::read_to_string(trash.join("files/notes.rs")).unwrap(),
            "first content"
        );
        let info = fs::read_to_string(trash.join("info/notes.rs.trashinfo")).unwrap();
        assert!(info.starts_with("[Trash Info]\nPath="));
        assert!(info.contains("notes.rs\nDeletionDate="));

        // Second file with the same name gets `notes.1.rs` and `notes.1.rs.trashinfo`.
        fs::write(&first, "second content").unwrap();
        trash_into_dir(&first, OsStr::new("notes.rs"), &trash, None).unwrap();
        assert!(!first.exists());
        assert_eq!(
            fs::read_to_string(trash.join("files/notes.1.rs")).unwrap(),
            "second content"
        );
        assert!(trash.join("info/notes.1.rs.trashinfo").is_file());

        // Missing file errors cleanly and creates no orphan `.trashinfo`.
        assert!(trash_into_dir(&first, OsStr::new("notes.rs"), &trash, None).is_err());
        assert!(!trash.join("info/notes.2.rs.trashinfo").exists());

        fs::remove_dir_all(&root).unwrap();
    }
}
