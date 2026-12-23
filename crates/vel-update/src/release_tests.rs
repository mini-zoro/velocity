use super::*;
use ed25519_dalek::{Signer, SigningKey};
use std::{
    io::{BufRead, BufReader, Cursor, Write},
    net::TcpListener,
    path::PathBuf,
};

fn v(s: &str) -> Version {
    Version::parse(s).unwrap()
}

#[test]
fn semver_and_release_channels() {
    let mut release: Release = serde_json::from_str(
        r#"{
        "tag_name":"v0.10.0","draft":false,"prerelease":false,"assets":[],"body":"ignored"
    }"#,
    )
    .unwrap();
    assert_eq!(
        candidate(&release, &v("0.9.19")).unwrap(),
        Some(v("0.10.0"))
    );
    assert_eq!(candidate(&release, &v("0.10.0+local")).unwrap(), None);
    assert_eq!(candidate(&release, &v("1.0.0")).unwrap(), None);
    release.draft = true;
    assert_eq!(candidate(&release, &v("0.9.19")).unwrap(), None);
    release.draft = false;
    release.prerelease = true;
    assert_eq!(candidate(&release, &v("0.9.19")).unwrap(), None);
    release.prerelease = false;
    release.tag_name = "v99.0.0-rc.1".into();
    assert_eq!(candidate(&release, &v("0.9.19")).unwrap(), None);
    release.tag_name = "v99.0".into();
    assert_eq!(
        candidate(&release, &v("0.9.19")).unwrap_err().reason,
        Reason::Release
    );
}

#[test]
fn asset_names_and_origins_are_exact() {
    let mut release = Release {
        tag_name: "v0.2.0".into(),
        draft: false,
        prerelease: false,
        assets: vec![],
        body: None,
    };
    for name in [
        "Velocity-0.2.0-windows-x64.zip",
        "Velocity-0.2.0-universal.app.zip",
        "Velocity-0.2.0-windows-x64-setup.exe",
        "Velocity-0.2.0-universal.dmg",
        "Velocity-0.2.0-linux-x86_64.tar.gz",
        "Velocity-0.2.0-linux-aarch64.tar.gz",
    ] {
        release.assets.push(Asset {
            name: name.into(),
            browser_download_url: format!("{RELEASES}/download/v0.2.0/{name}"),
        });
    }
    for (platform, suffix) in [
        (Platform::Mac, "universal.app.zip"),
        (Platform::Windows, "windows-x64.zip"),
        (Platform::Linux, "linux-x86_64.tar.gz"),
        (Platform::LinuxArm64, "linux-aarch64.tar.gz"),
    ] {
        let client = Client::new("0.1.3", platform).unwrap();
        let name = platform.asset(&v("0.2.0"));
        assert!(
            client
                .asset_url(Source::GitHub, &release, &name)
                .unwrap()
                .ends_with(suffix)
        );
        let mut bad = release.clone();
        bad.assets
            .push(bad.assets.iter().find(|a| a.name == name).unwrap().clone());
        assert!(client.asset_url(Source::GitHub, &bad, &name).is_err());
        let mut bad = release.clone();
        bad.assets
            .iter_mut()
            .find(|a| a.name == name)
            .unwrap()
            .browser_download_url = "https://unrelated.example/asset".into();
        assert!(client.asset_url(Source::GitHub, &bad, &name).is_err());
    }
    assert!(allowed_redirect(
        Source::GitHub,
        "https://release-assets.githubusercontent.com/download?token=abc"
    ));
    assert!(allowed_redirect(
        Source::Cnb,
        "https://asset.cnb.cool/assets/t/01ef8u5t4hvmiTXes3PYWkQQmZB"
    ));
    assert!(!allowed_redirect(
        Source::GitHub,
        "https://asset.cnb.cool/assets/t/01ef8u5t4hvmiTXes3PYWkQQmZB"
    ));
    assert!(!allowed_redirect(
        Source::Cnb,
        "https://release-assets.githubusercontent.com/download?token=abc"
    ));
    for (source, url) in [
        (Source::GitHub, "https://github.com/another/repo"),
        (
            Source::GitHub,
            "http://release-assets.githubusercontent.com/download",
        ),
        (
            Source::GitHub,
            "https://release-assets.githubusercontent.com.evil.example/download",
        ),
        (
            Source::GitHub,
            "https://objects.githubusercontent.com@evil.example/download",
        ),
        (Source::Cnb, "http://asset.cnb.cool/assets/t/abc"),
        (
            Source::Cnb,
            "https://asset.cnb.cool.evil.example/assets/t/abc",
        ),
        (
            Source::Cnb,
            "https://asset.cnb.cool@evil.example/assets/t/abc",
        ),
    ] {
        assert!(!allowed_redirect(source, url));
    }
}

fn signed(asset: &[u8], name: &str, key: &SigningKey) -> (Vec<u8>, Vec<u8>) {
    let hex: String = verify::digest(asset)
        .unwrap()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let sums = format!("{hex}  {name}\n").into_bytes();
    let sig = key.sign(&sums).to_bytes().to_vec();
    (sums, sig)
}

#[test]
fn installer_offer_needs_the_signed_installer_asset() {
    let key = SigningKey::from_bytes(&[7; 32]);
    let keys = [key.verifying_key().to_bytes()];
    let version = v("0.2.0");
    let setup = "Velocity-0.2.0-windows-x64-setup.exe";
    let hex = |bytes: &[u8]| -> String {
        verify::digest(bytes)
            .unwrap()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let sums = format!(
        "{}  Velocity-0.2.0-windows-x64.zip\n{}  {setup}\n",
        hex(b"zip"),
        hex(b"setup")
    )
    .into_bytes();
    let signature = key.sign(&sums).to_bytes().to_vec();
    let mut release = Release {
        tag_name: "v0.2.0".into(),
        draft: false,
        prerelease: false,
        assets: vec![Asset {
            name: setup.into(),
            browser_download_url: format!("{RELEASES}/download/v0.2.0/{setup}"),
        }],
        body: None,
    };
    let windows = Client::new("0.1.3", Platform::Windows).unwrap();
    let (url, digest) = *windows
        .installer_asset(Source::GitHub, &release, &version, &sums, &signature, &keys)
        .unwrap();
    assert!(url.ends_with(setup));
    assert_eq!(digest, verify::digest(&b"setup"[..]).unwrap());
    let mac = Client::new("0.1.3", Platform::Mac).unwrap();
    assert!(
        mac.installer_asset(Source::GitHub, &release, &version, &sums, &signature, &keys)
            .is_none()
    );
    for linux in [Platform::Linux, Platform::LinuxArm64] {
        let client = Client::new("0.1.3", linux).unwrap();
        assert!(
            client
                .installer_asset(Source::GitHub, &release, &version, &sums, &signature, &keys)
                .is_none()
        );
    }
    let unlisted = format!("{}  Velocity-0.2.0-windows-x64.zip\n", hex(b"zip")).into_bytes();
    let unlisted_signature = key.sign(&unlisted).to_bytes().to_vec();
    assert!(
        windows
            .installer_asset(
                Source::GitHub,
                &release,
                &version,
                &unlisted,
                &unlisted_signature,
                &keys
            )
            .is_none()
    );
    release.assets.clear();
    assert!(
        windows
            .installer_asset(Source::GitHub, &release, &version, &sums, &signature, &keys)
            .is_none()
    );
}

#[test]
fn fail_closed_verification() {
    let key = SigningKey::from_bytes(&[7; 32]);
    let public = key.verifying_key().to_bytes();
    let asset = "fixture.zip";
    let bytes = b"the authentic archive";
    let (mut sums, sig) = signed(bytes, asset, &key);
    let expected = verify::signed_digest(&sums, &sig, &[public], asset).unwrap();
    verify::check_digest(&bytes[..], &expected).unwrap();
    assert_eq!(
        verify::check_digest(&b"tampered"[..], &expected)
            .unwrap_err()
            .reason,
        Reason::Checksum
    );
    assert_eq!(
        verify::signed_digest(&sums, &[], &[public], asset)
            .unwrap_err()
            .reason,
        Reason::MissingSignature
    );
    let wrong_key = SigningKey::from_bytes(&[8; 32]).verifying_key().to_bytes();
    assert_eq!(
        verify::signed_digest(&sums, &sig, &[wrong_key], asset)
            .unwrap_err()
            .reason,
        Reason::Signature
    );
    assert!(verify::signed_digest(&sums, &sig, &[wrong_key, public], asset).is_ok());
    assert_eq!(
        verify::signed_digest(&sums, &sig, &[public], "wrong.zip")
            .unwrap_err()
            .reason,
        Reason::Checksum
    );
    sums[0] = if sums[0] == b'a' { b'b' } else { b'a' };
    assert_eq!(
        verify::signed_digest(&sums, &sig, &[public], asset)
            .unwrap_err()
            .reason,
        Reason::Signature
    );
    sums.extend(sums.clone());
    let sig = key.sign(&sums).to_bytes();
    assert_eq!(
        verify::signed_digest(&sums, &sig, &[public], asset)
            .unwrap_err()
            .reason,
        Reason::Checksum
    );
}

fn portable_zip(version: &str) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (path, bytes) in super::super::install::tests::portable_files(version) {
        writer
            .start_file(
                format!("Velocity/{path}"),
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        writer.write_all(&bytes).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

const RELEASE_BODY: &str = "\
## Install
* Download the installer

## What's Changed
* Make launch faster by @alice in https://github.com/mini-zoro/velocity/pull/1
* Version 0.2.0 by @alice in https://github.com/mini-zoro/velocity/pull/8
* Keep workspace state by @bob in https://github.com/mini-zoro/velocity/pull/2
* Render line numbers by @carol in https://github.com/mini-zoro/velocity/pull/3
* Restore tab order by @dave in https://github.com/mini-zoro/velocity/pull/4
* Show status by @eve in https://github.com/mini-zoro/velocity/pull/5
* Speed up scrolling by @alice in https://github.com/mini-zoro/velocity/pull/6
* Use the system accent by @bob in https://github.com/mini-zoro/velocity/pull/7

**Full Changelog**: https://github.com/mini-zoro/velocity/compare/v0.1.0...v0.2.0

## New Contributors
* @alice made their first contribution
";

#[test]
fn release_notes_only_show_bounded_whats_changed_bullets() {
    let summary = summarize(RELEASE_BODY);
    assert_eq!(
        summary.bullets,
        [
            "Make launch faster",
            "Keep workspace state",
            "Render line numbers",
            "Restore tab order",
            "Show status"
        ]
    );
    assert_eq!(summary.remaining, 2);
    assert!(summarize("## Install\n* Read this").bullets.is_empty());

    let oversized = summarize(&format!("## What's Changed\n* {}", "更新".repeat(500)));
    assert_eq!(oversized.bullets[0].chars().count(), 90);
    assert!(oversized.bullets[0].ends_with('…'));
}

#[test]
fn legacy_state_keeps_etag_and_loads_without_prompt_or_release_body() {
    let data = tempfile::tempdir().unwrap();
    let dir = crate::install::updates_dir(data.path()).unwrap();
    fs::write(
        dir.join("check.json"),
        r#"{"last_check":100,"skipped":"0.2.0","cached":["old-etag",{"tag_name":"v0.2.0","draft":false,"prerelease":false,"assets":[]}]}"#,
    ).unwrap();
    let version = v("0.2.0");
    let state = State::load(data.path());
    assert_eq!(state.prompted_at(&version), None);
    assert!(
        state
            .cached
            .as_ref()
            .unwrap()
            .1
            .as_ref()
            .unwrap()
            .body
            .is_none()
    );
    let now = UNIX_EPOCH + Duration::from_secs(500);
    State::record_prompt(data.path(), &version, now).unwrap();
    let state = State::load(data.path());
    assert_eq!(state.prompted_at(&version), Some(now));
    assert_eq!(state.prompted_at(&v("0.2.1")), None);
    assert_eq!(state.last_check, Some(100));
    assert_eq!(state.skipped, Some(version));
    assert_eq!(state.cached.unwrap().0, "old-etag");
}

#[test]
fn transient_network_failures_retry_and_other_failures_do_not() {
    let mut attempts = 0;
    let value: Result<u8> = retrying(|| {
        attempts += 1;
        if attempts < 3 {
            Err(Error::new(Reason::Network, "connection reset"))
        } else {
            Ok(7)
        }
    });
    assert_eq!(value.unwrap(), 7);
    assert_eq!(attempts, 3);

    let mut attempts = 0;
    let value: Result<u8> = retrying(|| {
        attempts += 1;
        Err(Error::new(Reason::Checksum, "bad checksum"))
    });
    assert_eq!(value.unwrap_err().reason, Reason::Checksum);
    assert_eq!(attempts, 1);
}

#[test]
fn loopback_latest_etag_schedule_skip_and_stage() {
    let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let name = "Velocity-0.2.0-windows-x64.zip";
    let key = SigningKey::from_bytes(&[7; 32]);
    let zip = portable_zip("0.2.0");
    let (sums, sig) = signed(&zip, name, &key);
    let asset = |name: &str| format!("/download/v0.2.0/{name}");
    let assets = [name, "SHA256SUMS", "SHA256SUMS.sig"].map(|name| {
        serde_json::json!({"name":name,"browser_download_url":format!("{base}{}", asset(name))})
    });
    let release = serde_json::json!({
        "tag_name":"v0.2.0","draft":false,"prerelease":false,"assets":assets,"body":RELEASE_BODY
    });
    let requests = [
        (
            "/latest".to_owned(),
            false,
            200,
            release.to_string().into_bytes(),
        ),
        (asset("SHA256SUMS"), false, 200, sums.clone()),
        (asset("SHA256SUMS.sig"), false, 200, sig.clone()),
        (asset(name), false, 200, zip),
        ("/latest".into(), true, 304, Vec::new()),
        (asset("SHA256SUMS"), false, 200, sums.clone()),
        (asset("SHA256SUMS.sig"), false, 200, sig.clone()),
        ("/latest".into(), true, 304, Vec::new()),
        (asset("SHA256SUMS"), false, 200, sums),
        (asset("SHA256SUMS.sig"), false, 200, sig),
        ("/latest".into(), true, 304, Vec::new()),
    ];
    let thread = std::thread::spawn(move || {
        server.set_nonblocking(true).unwrap();
        for (path, etag, status, bytes) in requests {
            // Hang guard only: the client connects as soon as it is scheduled.
            let deadline = std::time::Instant::now() + Duration::from_secs(120);
            let mut client = loop {
                match server.accept() {
                    Ok((client, _)) => break client,
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(2))
                    }
                    Err(e) => panic!("awaiting {path}: {e}"),
                }
            };
            // BSD/macOS hands the accepted socket the listener's O_NONBLOCK flag (Linux
            // does not), so a read here would fail with EAGAIN before the request arrives.
            client.set_nonblocking(false).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let headers = BufReader::new(&client)
                .lines()
                .map(|l| l.unwrap())
                .take_while(|line| !line.is_empty())
                .collect::<Vec<_>>();
            assert_eq!(headers.first().unwrap(), &format!("GET {path} HTTP/1.1"));
            let headers = headers.join("\n").to_ascii_lowercase();
            assert!(headers.contains("user-agent: velocity/0.1.3"));
            assert_eq!(headers.contains("if-none-match: w/\"v2\""), etag);
            assert!(
                !headers.contains("authorization:")
                    && !headers.contains("cookie:")
                    && !headers.contains("referer:")
            );
            let validator = if path == "/latest" {
                "ETag: W/\"v2\"\r\n"
            } else {
                ""
            };
            write!(client, "HTTP/1.1 {status} Response\r\nContent-Length: {}\r\n{validator}Connection: close\r\n\r\n", bytes.len()).unwrap();
            client.write_all(&bytes).unwrap();
        }
    });
    let data = tempfile::tempdir().unwrap();
    let installed = tempfile::tempdir().unwrap();
    let mut client = Client::new("0.1.3", Platform::Windows).unwrap();
    client.fixture = Some((base, key.verifying_key().to_bytes()));
    let now = UNIX_EPOCH + Duration::from_secs(100_000);
    let mut state = State::load(data.path());
    let Outcome::Available(offer) = client.check(data.path(), &mut state, now, false).unwrap()
    else {
        panic!("expected verified release")
    };
    assert_eq!(offer.summary.bullets[0], "Make launch faster");
    let files = super::super::install::tests::portable_files("0.1.3");
    let portable = installed.path().join("Velocity");
    for (path, bytes) in files {
        let path: PathBuf = portable.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    let install =
        crate::Install::detect(&portable.join("velocity.exe"), Platform::Windows, "0.1.3").unwrap();
    let _staged = install.stage(&client, data.path(), offer).unwrap();
    let mut state = State::load(data.path());
    assert_eq!(state.due_in(now), CHECK_INTERVAL);
    let before = now + CHECK_INTERVAL - Duration::from_secs(1);
    assert!(matches!(
        client
            .check(data.path(), &mut state, before, false)
            .unwrap(),
        Outcome::NotDue
    ));
    assert!(matches!(
        client
            .check(data.path(), &mut state, now + CHECK_INTERVAL, false)
            .unwrap(),
        Outcome::Available(_)
    ));
    State::skip(data.path(), v("0.2.0")).unwrap();
    let mut state = State::load(data.path());
    assert!(
        matches!(client.check(data.path(), &mut state, now + CHECK_INTERVAL, true).unwrap(), Outcome::Available(offer) if offer.version == v("0.2.0") && offer.summary.remaining == 2)
    );
    assert!(
        matches!(client.check(data.path(), &mut state, now + CHECK_INTERVAL * 2, false).unwrap(), Outcome::Skipped(version) if version == v("0.2.0"))
    );
    thread.join().unwrap();
}

struct LoopbackResponse {
    path: String,
    accept: Option<&'static str>,
    status: u16,
    location: Option<String>,
    bytes: Vec<u8>,
}

fn spawn_loopback(
    server: TcpListener,
    requests: Vec<LoopbackResponse>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        server.set_nonblocking(true).unwrap();
        for LoopbackResponse {
            path,
            accept,
            status,
            location,
            bytes,
        } in requests
        {
            let deadline = std::time::Instant::now() + Duration::from_secs(120);
            let mut client = loop {
                match server.accept() {
                    Ok((client, _)) => break client,
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(2))
                    }
                    Err(e) => panic!("awaiting {path}: {e}"),
                }
            };
            client.set_nonblocking(false).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let headers = BufReader::new(&client)
                .lines()
                .map(|l| l.unwrap())
                .take_while(|line| !line.is_empty())
                .collect::<Vec<_>>();
            assert_eq!(headers.first().unwrap(), &format!("GET {path} HTTP/1.1"));
            let lower = headers.join("\n").to_ascii_lowercase();
            assert!(lower.contains("user-agent: velocity/0.1.3"));
            if let Some(expected_accept) = accept {
                assert!(
                    lower.contains(&format!("accept: {}", expected_accept.to_ascii_lowercase())),
                    "missing accept header in {lower}"
                );
            }
            assert!(
                !lower.contains("authorization:")
                    && !lower.contains("cookie:")
                    && !lower.contains("referer:")
            );
            let location_header = location
                .map(|url| format!("Location: {url}\r\n"))
                .unwrap_or_default();
            write!(
                client,
                "HTTP/1.1 {status} Response\r\nContent-Length: {}\r\n{location_header}Connection: close\r\n\r\n",
                bytes.len()
            )
            .unwrap();
            client.write_all(&bytes).unwrap();
        }
    })
}

#[test]
fn cnb_mirror_parses_web_json_verifies_signature_and_follows_redirect() {
    let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let name = "Velocity-0.2.0-windows-x64.zip";
    let key = SigningKey::from_bytes(&[9; 32]);
    let zip = portable_zip("0.2.0");
    let (sums, sig) = signed(&zip, name, &key);
    let cnb_path = |asset: &str| format!("/{REPO}/-/releases/download/v0.2.0/{asset}");
    let assets = [name, "SHA256SUMS", "SHA256SUMS.sig"].map(|asset| {
        serde_json::json!({
            "name": asset,
            "path": cnb_path(asset),
        })
    });
    let release = serde_json::json!({
        "tag_ref": "refs/tags/v0.2.0",
        "is_draft": false,
        "is_prerelease": false,
        "is_latest": true,
        "assets": assets,
        "body": RELEASE_BODY,
    });
    let redirect_zip = format!("{base}/redirect/zip");
    let thread = spawn_loopback(
        server,
        vec![
            LoopbackResponse {
                path: "/cnb/latest".into(),
                accept: Some(CNB_ACCEPT),
                status: 200,
                location: None,
                bytes: release.to_string().into_bytes(),
            },
            LoopbackResponse {
                path: cnb_path("SHA256SUMS"),
                accept: None,
                status: 200,
                location: None,
                bytes: sums,
            },
            LoopbackResponse {
                path: cnb_path("SHA256SUMS.sig"),
                accept: None,
                status: 200,
                location: None,
                bytes: sig,
            },
            LoopbackResponse {
                path: cnb_path(name),
                accept: None,
                status: 302,
                location: Some(redirect_zip),
                bytes: Vec::new(),
            },
            LoopbackResponse {
                path: "/redirect/zip".into(),
                accept: None,
                status: 200,
                location: None,
                bytes: zip,
            },
        ],
    );
    let data = tempfile::tempdir().unwrap();
    let installed = tempfile::tempdir().unwrap();
    let client = Client::new("0.1.3", Platform::Windows)
        .unwrap()
        .with_source(UpdateSource::Cnb)
        .with_fixture(base, key.verifying_key().to_bytes());
    let now = UNIX_EPOCH + Duration::from_secs(100_000);
    let mut state = State::load(data.path());
    let Outcome::Available(offer) = client.check(data.path(), &mut state, now, false).unwrap()
    else {
        panic!("expected verified CNB release")
    };
    assert_eq!(offer.source, Source::Cnb);
    assert_eq!(offer.notes(), format!("{CNB_RELEASES}/tag/v0.2.0"));
    assert_eq!(offer.summary.bullets[0], "Make launch faster");

    let portable = installed.path().join("Velocity");
    for (path, bytes) in super::super::install::tests::portable_files("0.1.3") {
        let path: PathBuf = portable.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    let install =
        crate::Install::detect(&portable.join("velocity.exe"), Platform::Windows, "0.1.3").unwrap();
    let _staged = install.stage(&client, data.path(), offer).unwrap();
    thread.join().unwrap();
}

#[test]
fn auto_source_falls_back_on_network_failure_and_empty_mirror() {
    let name = "Velocity-0.2.0-windows-x64.zip";
    let key = SigningKey::from_bytes(&[11; 32]);
    let zip = portable_zip("0.2.0");
    let (sums, sig) = signed(&zip, name, &key);
    let cnb_path = |asset: &str| format!("/{REPO}/-/releases/download/v0.2.0/{asset}");

    // 1. Auto (GitHub first): GitHub returns 503 -> falls back to CNB.
    {
        let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base = format!("http://{}", server.local_addr().unwrap());
        let assets = [name, "SHA256SUMS", "SHA256SUMS.sig"]
            .map(|asset| serde_json::json!({"name": asset, "path": cnb_path(asset)}));
        let cnb_release = serde_json::json!({
            "tag_ref": "refs/tags/v0.2.0",
            "is_draft": false,
            "is_prerelease": false,
            "assets": assets,
        });
        let thread = spawn_loopback(
            server,
            vec![
                LoopbackResponse {
                    path: "/latest".into(),
                    accept: None,
                    status: 503,
                    location: None,
                    bytes: Vec::new(),
                },
                LoopbackResponse {
                    path: "/cnb/latest".into(),
                    accept: Some(CNB_ACCEPT),
                    status: 200,
                    location: None,
                    bytes: cnb_release.to_string().into_bytes(),
                },
                LoopbackResponse {
                    path: cnb_path("SHA256SUMS"),
                    accept: None,
                    status: 200,
                    location: None,
                    bytes: sums.clone(),
                },
                LoopbackResponse {
                    path: cnb_path("SHA256SUMS.sig"),
                    accept: None,
                    status: 200,
                    location: None,
                    bytes: sig.clone(),
                },
            ],
        );
        let data = tempfile::tempdir().unwrap();
        let client = Client::new("0.1.3", Platform::Windows)
            .unwrap()
            .with_source(UpdateSource::Auto { prefer_cnb: false })
            .with_fixture(base, key.verifying_key().to_bytes());
        let mut state = State::load(data.path());
        let Outcome::Available(offer) = client
            .check(
                data.path(),
                &mut state,
                UNIX_EPOCH + Duration::from_secs(10),
                true,
            )
            .unwrap()
        else {
            panic!("expected CNB fallback offer")
        };
        assert_eq!(offer.source, Source::Cnb);
        thread.join().unwrap();
    }

    // 2. Auto (CNB first): CNB returns 404 (unseeded mirror) -> falls back to GitHub.
    {
        let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base = format!("http://{}", server.local_addr().unwrap());
        let gh_asset = |asset: &str| format!("/download/v0.2.0/{asset}");
        let assets = [name, "SHA256SUMS", "SHA256SUMS.sig"].map(|asset| {
            serde_json::json!({
                "name": asset,
                "browser_download_url": format!("{base}{}", gh_asset(asset))
            })
        });
        let gh_release = serde_json::json!({
            "tag_name": "v0.2.0",
            "draft": false,
            "prerelease": false,
            "assets": assets,
        });
        let thread = spawn_loopback(
            server,
            vec![
                LoopbackResponse {
                    path: "/cnb/latest".into(),
                    accept: Some(CNB_ACCEPT),
                    status: 404,
                    location: None,
                    bytes: Vec::new(),
                },
                LoopbackResponse {
                    path: "/latest".into(),
                    accept: None,
                    status: 200,
                    location: None,
                    bytes: gh_release.to_string().into_bytes(),
                },
                LoopbackResponse {
                    path: gh_asset("SHA256SUMS"),
                    accept: None,
                    status: 200,
                    location: None,
                    bytes: sums,
                },
                LoopbackResponse {
                    path: gh_asset("SHA256SUMS.sig"),
                    accept: None,
                    status: 200,
                    location: None,
                    bytes: sig,
                },
            ],
        );
        let data = tempfile::tempdir().unwrap();
        let client = Client::new("0.1.3", Platform::Windows)
            .unwrap()
            .with_source(UpdateSource::Auto { prefer_cnb: true })
            .with_fixture(base, key.verifying_key().to_bytes());
        let mut state = State::load(data.path());
        let Outcome::Available(offer) = client
            .check(
                data.path(),
                &mut state,
                UNIX_EPOCH + Duration::from_secs(10),
                true,
            )
            .unwrap()
        else {
            panic!("expected GitHub fallback offer")
        };
        assert_eq!(offer.source, Source::GitHub);
        thread.join().unwrap();
    }
}

#[test]
fn linux_platforms_select_arch_tarballs_and_require_manual_install() {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    assert_eq!(Platform::current(), Platform::Linux);
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    assert_eq!(Platform::current(), Platform::LinuxArm64);
    #[cfg(target_os = "macos")]
    assert_eq!(Platform::current(), Platform::Mac);
    #[cfg(windows)]
    assert_eq!(Platform::current(), Platform::Windows);

    assert!(Platform::Mac.supports_auto_replace());
    assert!(Platform::Windows.supports_auto_replace());
    assert!(!Platform::Linux.supports_auto_replace());
    assert!(!Platform::LinuxArm64.supports_auto_replace());

    for (platform, asset_name) in [
        (Platform::Linux, "Velocity-0.2.0-linux-x86_64.tar.gz"),
        (Platform::LinuxArm64, "Velocity-0.2.0-linux-aarch64.tar.gz"),
    ] {
        assert!(!platform.asset(&v("0.2.0")).ends_with("universal.app.zip"));
        assert_eq!(platform.asset(&v("0.2.0")), asset_name);

        let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base = format!("http://{}", server.local_addr().unwrap());
        let key = SigningKey::from_bytes(&[13; 32]);
        let tarball = b"fake linux tarball";
        let (sums, sig) = signed(tarball, asset_name, &key);
        let gh_asset = |name: &str| format!("/download/v0.2.0/{name}");
        let assets = [asset_name, "SHA256SUMS", "SHA256SUMS.sig"].map(|name| {
            serde_json::json!({
                "name": name,
                "browser_download_url": format!("{base}{}", gh_asset(name)),
            })
        });
        let release = serde_json::json!({
            "tag_name": "v0.2.0",
            "draft": false,
            "prerelease": false,
            "assets": assets,
            "body": RELEASE_BODY,
        });
        let thread = spawn_loopback(
            server,
            vec![
                LoopbackResponse {
                    path: "/latest".into(),
                    accept: None,
                    status: 200,
                    location: None,
                    bytes: release.to_string().into_bytes(),
                },
                LoopbackResponse {
                    path: gh_asset("SHA256SUMS"),
                    accept: None,
                    status: 200,
                    location: None,
                    bytes: sums,
                },
                LoopbackResponse {
                    path: gh_asset("SHA256SUMS.sig"),
                    accept: None,
                    status: 200,
                    location: None,
                    bytes: sig,
                },
            ],
        );
        let data = tempfile::tempdir().unwrap();
        let exe_dir = tempfile::tempdir().unwrap();
        let fake_exe = exe_dir.path().join("velocity");
        fs::write(&fake_exe, b"elf").unwrap();
        let client = Client::new("0.1.3", platform)
            .unwrap()
            .with_fixture(base, key.verifying_key().to_bytes());
        let mut state = State::load(data.path());
        let Outcome::Available(offer) = client
            .check(
                data.path(),
                &mut state,
                UNIX_EPOCH + Duration::from_secs(10),
                false,
            )
            .unwrap()
        else {
            panic!("expected Linux update offer");
        };
        assert_eq!(offer.platform, platform);
        assert!(offer.asset_url.ends_with(asset_name));
        assert_eq!(offer.notes(), format!("{RELEASES}/tag/v0.2.0"));
        assert!(offer.installer.is_none());
        let detect = crate::Install::detect(&fake_exe, platform, "0.1.3").unwrap_err();
        assert_eq!(detect.reason, Reason::ManualInstall);
        thread.join().unwrap();
    }
}
