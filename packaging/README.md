# Distribution manifests

These files describe one release for winget and Scoop. Bump them from
the release's checksum file:

```sh
python3 scripts/update-packaging.py <version> <SHA256SUMS>
```

## winget (Windows)

`winget/` holds the three manifests for `mini-zoro.Velocity` (version, installer,
en-US locale). The installer is Inno Setup, installs per user, and the silent
switches are set.

Validate and submit from Windows:

```bat
winget validate --manifest packaging\winget
wingetcreate.exe submit --token <GitHub PAT> packaging\winget
```

Until the manifest is accepted, users install the setup from the release page.
After acceptance: `winget install mini-zoro.Velocity`.

## Scoop (Windows)

`scoop/velocity.json` uses the portable ZIP, extracts the `Velocity` folder,
exposes `vel.exe` and creates a Start menu shortcut. Submit it to
`ScoopInstaller/Extras` as `bucket/velocity.json` (or keep it in a personal
bucket). After acceptance: `scoop install velocity`.

## Checks

- winget and Scoop manifests are plain YAML and JSON; their validators run on
  Windows.
