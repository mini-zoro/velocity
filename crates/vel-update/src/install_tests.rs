use super::*;

pub(crate) fn portable_files(version: &str) -> [(&'static str, Vec<u8>); 4] {
    [
        ("velocity.exe", b"fake gui".to_vec()),
        ("vel.exe", b"fake cli".to_vec()),
        ("README-Windows.txt", b"example readme".to_vec()),
        (
            "Resources/build-info.json",
            serde_json::json!({"version":version,"target":"x86_64-pc-windows-msvc"})
                .to_string()
                .into_bytes(),
        ),
    ]
}

fn portable(path: &Path, version: &str) {
    for (name, bytes) in portable_files(version) {
        let file = path.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, bytes).unwrap();
    }
}

#[test]
fn windows_swap_rolls_back_and_never_overwrites_old() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("Velocity with spaces");
    let staged = tmp.path().join("stage/Velocity");
    let old = old_path(&target).unwrap();
    assert_eq!(old, tmp.path().join("Velocity with spaces.old"));
    portable(&target, "0.1.3");
    portable(&staged, "0.2.0");
    let (before, after) = (Version::new(0, 1, 3), Version::new(0, 2, 0));
    fs::create_dir(&old).unwrap();
    assert!(swap(&target, &staged, &old, Platform::Windows).is_err());
    validate_portable(&target, &before).unwrap();
    fs::remove_dir(&old).unwrap();
    assert!(swap(&target, &tmp.path().join("absent"), &old, Platform::Windows).is_err());
    validate_portable(&target, &before).unwrap();
    assert!(!old.exists());
    let assert_swapped = || {
        validate_portable(&target, &after).unwrap();
        validate_portable(&old, &before).unwrap();
    };
    assert!(
        trial_replace(&target, &staged, &old, Platform::Windows, || {
            assert_swapped();
            false
        })
        .is_err()
    );
    validate_portable(&target, &before).unwrap();
    validate_portable(&staged, &after).unwrap();
    assert!(!old.exists());
    trial_replace(&target, &staged, &old, Platform::Windows, || {
        assert_swapped();
        true
    })
    .unwrap();
    validate_portable(&target, &after).unwrap();
    assert!(!old.exists());
}

fn installed(path: &Path, version: &str) {
    portable(path, version);
    fs::write(path.join("unins000.exe"), b"uninstaller").unwrap();
    fs::write(path.join("unins000.dat"), b"uninstall log").unwrap();
}

fn offer(installer: bool) -> Offer {
    Offer {
        version: Version::new(0, 2, 0),
        summary: Default::default(),
        source: crate::Source::GitHub,
        platform: Platform::Windows,
        asset_url: String::new(),
        digest: [0; 32],
        installer: installer.then(|| Box::new((String::new(), [0; 32]))),
        proof: (Vec::new(), Vec::new()),
    }
}

#[test]
fn windows_installer_and_nonportable_paths_fall_back() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("Velocity");
    portable(&target, "0.1.3");
    let inspect = || Install::detect(&target.join("velocity.exe"), Platform::Windows, "0.1.3");
    assert_eq!(inspect().unwrap().layout, Layout::Portable);
    for extra in [
        "unins001.dat",
        "unins000.msg",
        "uninstall.exe",
        "a project.txt",
    ] {
        fs::write(target.join(extra), b"keep this").unwrap();
        assert_eq!(inspect().unwrap_err().reason, Reason::ManualInstall);
        assert!(target.join(extra).exists());
        fs::remove_file(target.join(extra)).unwrap();
    }
    // Setup's uninstaller marks a copy that its installer updates.
    installed(&target, "0.1.3");
    let install = inspect().unwrap();
    assert_eq!(install.layout, Layout::Installer);
    install.accepts(&offer(true)).unwrap();
    assert_eq!(
        install.accepts(&offer(false)).unwrap_err().reason,
        Reason::ManualInstall
    );
    // A release candidate is the ZIP payload only.
    assert!(validate_portable(&target, &Version::new(0, 1, 3)).is_err());
    fs::write(target.join("a project.txt"), b"keep this").unwrap();
    assert_eq!(inspect().unwrap_err().reason, Reason::ManualInstall);
    for path in [
        "/Velocity/file",
        "Velocity/../file",
        "Velocity/dir\\other",
        "Velocity/file:stream",
        "Velocity/COM1.txt",
        "Velocity/a./b",
    ] {
        assert!(zip_path(path, Platform::Windows).is_err());
    }
    zip_path(
        "Velocity/Resources/Packages/Default (Windows).sublime-keymap",
        Platform::Windows,
    )
    .unwrap();
}

#[test]
fn installer_update_keeps_the_previous_copy_until_startup_confirms() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("Velocity with spaces");
    let backup = old_path(&target).unwrap();
    let displaced = tmp.path().join("displaced");
    let (before, after) = (Version::new(0, 1, 3), Version::new(0, 2, 0));
    let previous = || {
        assert_eq!(
            validate_target(&target, Platform::Windows, &before).unwrap(),
            Layout::Installer
        );
        assert_eq!(fs::read(target.join("velocity.exe")).unwrap(), b"fake gui");
        assert!(!backup.exists() && !displaced.exists());
    };
    let upgrade = || {
        portable(&target, "0.2.0");
        fs::write(target.join("velocity.exe"), b"new gui").unwrap();
        Ok(())
    };
    installed(&target, "0.1.3");

    // An existing backup is never overwritten.
    fs::create_dir(&backup).unwrap();
    assert!(installer_replace(&target, &backup, &displaced, &after, upgrade, || true).is_err());
    fs::remove_dir(&backup).unwrap();
    previous();

    // Setup fails after changing files: the copy comes back.
    let failed = || {
        fs::write(target.join("velocity.exe"), b"half written").unwrap();
        Err(Error::new(Reason::Staging, "installer exited with 1"))
    };
    let error = installer_replace(&target, &backup, &displaced, &after, failed, || {
        panic!("a failed install is not started")
    })
    .unwrap_err();
    assert_eq!(error.reason, Reason::Staging);
    previous();

    // Setup succeeds but leaves something that is not an installed copy.
    let stray = || {
        portable(&target, "0.2.0");
        fs::remove_file(target.join("unins000.exe")).unwrap();
        fs::remove_file(target.join("unins000.dat")).unwrap();
        Ok(())
    };
    assert!(installer_replace(&target, &backup, &displaced, &after, stray, || true).is_err());
    previous();

    // The new version does not confirm startup.
    assert!(installer_replace(&target, &backup, &displaced, &after, upgrade, || false).is_err());
    previous();

    // Success removes the copy only after the new version confirms.
    installer_replace(&target, &backup, &displaced, &after, upgrade, || {
        assert!(backup.exists());
        true
    })
    .unwrap();
    assert_eq!(
        validate_target(&target, Platform::Windows, &after).unwrap(),
        Layout::Installer
    );
    assert_eq!(fs::read(target.join("velocity.exe")).unwrap(), b"new gui");
    assert!(target.join("unins000.dat").exists());
    assert!(!backup.exists());
}

#[test]
fn installer_paths_drop_the_verbatim_prefix() {
    for (path, expected) in [
        (
            r"\\?\C:\Users\a b\AppData\Local\Programs\Velocity",
            r"C:\Users\a b\AppData\Local\Programs\Velocity",
        ),
        (r"\\?\UNC\server\share\Velocity", r"\\server\share\Velocity"),
        (r"C:\Velocity", r"C:\Velocity"),
    ] {
        assert_eq!(setup_path(Path::new(path)), expected);
    }
}

#[test]
fn staging_an_installed_copy_downloads_the_verified_installer() {
    use std::io::{BufRead, BufReader, Write};
    let zip = {
        let mut writer = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        for (path, bytes) in portable_files("0.2.0") {
            writer
                .start_file(
                    format!("Velocity/{path}"),
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
            writer.write_all(&bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    };
    let setup = b"the authentic installer".to_vec();
    let server = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let served = [("/zip", zip.clone()), ("/setup", setup.clone())];
    let thread = std::thread::spawn(move || {
        for (path, bytes) in served {
            let (mut client, _) = server.accept().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let request = BufReader::new(&client)
                .lines()
                .map(|line| line.unwrap())
                .take_while(|line| !line.is_empty())
                .collect::<Vec<_>>();
            assert_eq!(request[0], format!("GET {path} HTTP/1.1"));
            write!(
                client,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            )
            .unwrap();
            client.write_all(&bytes).unwrap();
        }
    });
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("Velocity");
    installed(&target, "0.1.3");
    let data = tmp.path().join("data");
    let install =
        Install::detect(&target.join("velocity.exe"), Platform::Windows, "0.1.3").unwrap();
    let client = Client::new("0.1.3", Platform::Windows)
        .unwrap()
        .with_fixture(base.clone(), [0; 32]);
    let mut offer = offer(true);
    offer.asset_url = format!("{base}/zip");
    offer.digest = verify::digest(&zip[..]).unwrap();
    offer.installer = Some(Box::new((
        format!("{base}/setup"),
        verify::digest(&setup[..]).unwrap(),
    )));
    let staged = install.stage(&client, &data, offer).unwrap();
    assert_eq!(fs::read(staged.work.path().join(SETUP)).unwrap(), setup);
    thread.join().unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn macos_ditto_codesign_and_bundle_exchange() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let fixture = |path: &Path, version: &str, id: &str| {
        fs::create_dir_all(path.join("Contents/MacOS")).unwrap();
        fs::create_dir_all(path.join("Contents/Resources")).unwrap();
        fs::copy("/usr/bin/true", path.join("Contents/MacOS/velocity")).unwrap();
        fs::set_permissions(
            path.join("Contents/MacOS/velocity"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let contents = serde_json::json!({"version": version});
        fs::write(
            path.join("Contents/Resources/build-info.json"),
            contents.to_string(),
        )
        .unwrap();
        let mut plist = plist::Dictionary::new();
        for (key, value) in [
            ("CFBundleIdentifier", id),
            ("CFBundleExecutable", "velocity"),
            ("CFBundleShortVersionString", version),
            ("CFBundlePackageType", "APPL"),
        ] {
            plist.insert(key.into(), value.into());
        }
        plist::to_file_xml(path.join("Contents/Info.plist"), &plist).unwrap();
        mac_tool("/usr/bin/codesign", |cmd| {
            cmd.args(["--force", "--sign", "-"]).arg(path)
        })
        .unwrap();
    };
    let target = temp.path().join("Renamed Velocity.app");
    fixture(&target, "0.1.3", "dev.velocity.Velocity");
    assert!(Install::detect(&executable(&target, Platform::Mac), Platform::Mac, "0.1.3").is_ok());
    let bundle = temp.path().join("export/Velocity.app");
    fixture(&bundle, "0.2.0", "dev.velocity.Velocity");
    let archive = temp.path().join("release.zip");
    mac_tool("/usr/bin/ditto", |cmd| {
        cmd.args(["-c", "-k", "--keepParent"])
            .arg(&bundle)
            .arg(&archive)
    })
    .unwrap();
    let hash = verify::digest(File::open(&archive).unwrap()).unwrap();
    let (before, after) = (Version::new(0, 1, 3), Version::new(0, 2, 0));
    let candidate = extract(
        &archive,
        &temp.path().join("unpack"),
        Platform::Mac,
        &after,
        &hash,
    )
    .unwrap();
    assert!(validate_bundle(&candidate, &before).is_err());
    let old = old_path(&target).unwrap();
    swap(&target, &candidate, &old, Platform::Mac).unwrap();
    validate_bundle(&target, &after).unwrap();
    validate_bundle(&old, &before).unwrap();
    rollback(&target, &old, &candidate, Platform::Mac).unwrap();
    validate_bundle(&target, &before).unwrap();
    assert!(!old.exists());
    fixture(&bundle, "0.2.0", "another.bundle");
    assert!(validate_bundle(&bundle, &after).is_err());
}
