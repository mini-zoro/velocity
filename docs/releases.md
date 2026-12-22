# Release updates

Velocity checks for newer stable releases from GitHub Releases or its CNB mirror
(`https://cnb.cool/mini-zoro/velocity/-/releases`). With the default
`update_source: "auto"` setting, Simplified Chinese interfaces check CNB first
and other interfaces check GitHub first; if the primary source cannot be reached
due to a network error, Velocity falls back to the other mirror. Choose
**Settings › General › Update source** to pin `"github"` or `"cnb"` explicitly.
Every download from either mirror is verified against `SHA256SUMS` and its
detached Ed25519 signature (`SHA256SUMS.sig`) using the public key embedded in
Velocity.

It sends `User-Agent: Velocity/<version>` and a cached ETag, without
accounts, cookies or telemetry. Automatic checks run on an existing idle tick no
earlier than 30 seconds after launch, then every two hours. An available update
opens a dialog at launch; **Later** keeps the notice but does not open the dialog
again for that version until the next launch, and **Skip This Version** persists.
Turn off
**Settings › General › Automatically check for updates** to leave only manual
checks. **Later** dismisses the notice. **Skip This Version** persists in the
profile's `Updates/check.json`.

**Restart to Update** downloads, verifies and stages the replacement, then uses
normal Quit and Hot Exit. **Install on Quit** arms the same restart after staging
finishes; quitting before the download finishes or logging out does not apply it.
Use **Velocity › Quit Velocity** on macOS or **File › Exit** on Windows; on
Windows, closing the last editor window also quits the app.
The updater uses a one-time full Hot Exit checkpoint for the restart, without
changing the configured Hot Exit preferences. It does not install automatically
without one of these choices.

- **macOS:** The universal app ZIP is unpacked with `ditto`. The app ID,
  packaged version and strict code-signature check must all pass. The helper
  places the candidate on the bundle's volume, then atomically exchanges it
  with the old bundle. A read-only install (for example, one running from the
  DMG) links to the release instead.
- **Windows x64, portable ZIP:** The folder must have the original `Velocity`
  layout. The helper waits for the editor to exit and swaps the entire packaged
  folder. Keep projects outside that folder.
- **Windows x64, installer:** A copy installed by
  `Velocity-<version>-windows-x64-setup.exe` (the ZIP payload plus Inno Setup's
  `unins000.*` files) updates through the release's installer. The editor
  downloads the ZIP (for the new helper) and the installer, and checks both
  against the signed `SHA256SUMS`. After quit, the helper re-checks the
  installer, copies the installed folder to `<folder>.old`, and runs the
  installer with `/SILENT /SUPPRESSMSGBOXES /NORESTART /NOCANCEL` into the same
  folder. Only a progress window appears; the installer is per-user, so there is
  no elevation prompt, and it keeps the earlier PATH and task choices. If the
  installer fails or the new version does not confirm startup, the helper puts
  the copy back and starts the previous version. A release without an installer
  asset links to the release page for these copies. This needs an updater from
  0.1.14 or later; earlier versions link to the release page.
- **Windows x64, other layouts:** Extra top-level files and other unrecognized
  layouts link to the release for manual installation. The updater never
  modifies the registry or PATH itself.

Trial startup must confirm after opening the recovered session. If it exits or
does not confirm within two minutes, the helper restores and starts the prior
version. Power loss, locked files, or a killed helper can leave an adjacent
`Velocity.app.old` or `<portable folder>.old`. Exit Velocity before recovering
manually; check the version of both folders, then move the unsuccessful trial
aside and restore the previous folder to its original name. The updater does
not overwrite an existing `.old` folder.

## Publishing a release

1. Open a version PR. The script updates the workspace version in `Cargo.toml`
   and refreshes `Cargo.lock` on a branch from `main`.

   ```sh
   version=0.1.11
   scripts/release.sh "$version"
   ```

2. Review and merge the PR after its required checks pass. Use the merged PR to
   identify the release commit and wait for the **CI** (macOS) and **Windows**
   workflows from the push to `main` to report `success` on that SHA.

   ```sh
   pr=123  # Replace with the merged version PR number.
   sha=$(gh pr view "$pr" --json mergeCommit --jq '.mergeCommit.oid')
   gh run list --event push --branch main --commit "$sha" \
     --json workflowName,headSha,status,conclusion,url
   ```

3. Once both runs are green, tag that same commit. The **Release** workflow
   checks the tag and runs GUI end-to-end on the tagged commit before packaging.

   ```sh
   git fetch origin main
   git merge-base --is-ancestor "$sha" origin/main &&
     git tag -a "v$version" "$sha" -m "Velocity v$version" &&
     git push origin "refs/tags/v$version"
   ```

4. After the **Release** run succeeds, open the draft in GitHub Releases. Review
   the generated notes, confirm the macOS app ZIP and DMG, the Windows portable
   ZIP and installer, and verify `SHA256SUMS` and `SHA256SUMS.sig`. Test installing
   on both platforms and updating from the previous stable version. Then select
   **Publish release** in GitHub. Stable updates become available through
   `releases/latest` after publication, and `.github/workflows/sync-cnb.yml`
   mirrors the repository, tag, and signed assets to
   `https://cnb.cool/mini-zoro/velocity/-/releases` when the `CNB_TOKEN`
   repository secret (`repo-code:rw` and `repo-release:rw`) is configured.
   Manual runs of **Release** build Actions artifacts for inspection, and manual
   runs of **Sync to CNB** can backfill an already-published tag.

For transient failures, rerun the failed checks on the same SHA. Once main CI is
green, rerun the tag's **Release** workflow if needed. A successful rerun reuses
the existing draft for that tag. Keep published versions and tags fixed. If a
source change is required after tagging, prepare a new version through the same
process.

## Provision the signing key before the first updater release

The key was provisioned on 2026-11-26: one public key is embedded and the
repository secret is set. These steps are for a fresh fork or a rotation.
The publish job fails if the repository secret is absent or mismatches all
embedded keys. Older releases without `SHA256SUMS.sig` cannot be installed by
the updater. Users on builds without this updater must install the first
updater-enabled release manually.

1. Use OpenSSL 3 (set `OPENSSL` to its executable if the system version is older).
   From the repo, write the private key **outside the checkout** and retain a
   secure offline backup. The command prints the raw public key in hex:

   ```sh
   sh scripts/update-signing.sh generate "$HOME/velocity-update-signing.pem"
   ```

2. Add only that 64-digit public key on its own line in
   `crates/vel-update/src/public-keys.hex`. Review, commit and merge the change
   before tagging the release. Never commit the PEM.
3. In repository **Settings › Secrets and variables › Actions**, set the
   repository secret `VELOCITY_UPDATE_SIGNING_KEY` to the entire PEM, including
   the boundary lines. With authenticated GitHub CLI, the equivalent is:

   ```sh
   gh secret set VELOCITY_UPDATE_SIGNING_KEY --repo mini-zoro/velocity < "$HOME/velocity-update-signing.pem"
   ```

4. Release as described in [Publishing a release](#publishing-a-release). The
   draft job signs the combined checksums and attaches both checksum files.
   To reproduce the detached signature locally and verify it, with the same
   OpenSSL 3 binary:

   ```sh
   "${OPENSSL:-openssl}" pkey -in "$HOME/velocity-update-signing.pem" -pubout -out update-public.pem
   sh scripts/update-signing.sh sign "$HOME/velocity-update-signing.pem" SHA256SUMS SHA256SUMS.sig
   sh scripts/update-signing.sh verify update-public.pem SHA256SUMS SHA256SUMS.sig
   shasum -a 256 -c SHA256SUMS
   ```

### Rotation

Publish a bridge build embedding **both** public keys while the workflow still
signs with the previous key. After clients have installed the bridge, replace
the secret with the new private key and publish using the new key. A later
release can remove the previous public key. Clients that miss the bridge will
not automatically follow the rotation because the updater only checks the
latest release; they must install a current release manually. If a private key
is compromised, remove the secret and stop publishing under that key; distribute
a trusted replacement out of band rather than trusting a bridge signed by it.
