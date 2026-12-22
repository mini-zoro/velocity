use crate::{CNB_RELEASES, Error, Platform, RELEASES, Reason, Result, verify};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use vel_packages::https::{HttpsClient, Response};

/// How often an automatic check runs after the launch check.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(2 * 60 * 60);
const REPO: &str = "mini-zoro/velocity";
const GITHUB_API: &str = "https://api.github.com/repos/mini-zoro/velocity/releases/latest";
const CNB_ORIGIN: &str = "https://cnb.cool";
const CNB_API: &str = "https://cnb.cool/mini-zoro/velocity/-/releases/latest";
const CNB_ACCEPT: &str = "application/vnd.cnb.web+json";
const METADATA_LIMIT: u64 = 1024 * 1024;
pub(crate) const ARCHIVE_LIMIT: u64 = 512 * 1024 * 1024;

/// A concrete release host used to check and download an update.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    GitHub,
    Cnb,
}

impl Source {
    pub const fn releases_url(self) -> &'static str {
        match self {
            Self::GitHub => RELEASES,
            Self::Cnb => CNB_RELEASES,
        }
    }
}

/// Configured release source strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateSource {
    /// Checks the preferred source first, falling back to the other on network errors
    /// or if the primary mirror has no published releases yet.
    Auto {
        prefer_cnb: bool,
    },
    GitHub,
    Cnb,
}

impl Default for UpdateSource {
    fn default() -> Self {
        Self::Auto { prefer_cnb: false }
    }
}

impl UpdateSource {
    pub fn from_setting(setting: &str, prefer_cnb: bool) -> Self {
        match setting {
            "github" => Self::GitHub,
            "cnb" => Self::Cnb,
            _ => Self::Auto { prefer_cnb },
        }
    }

    pub const fn primary(self) -> Source {
        match self {
            Self::GitHub | Self::Auto { prefer_cnb: false } => Source::GitHub,
            Self::Cnb | Self::Auto { prefer_cnb: true } => Source::Cnb,
        }
    }

    pub(crate) const fn order(self) -> &'static [Source] {
        match self {
            Self::GitHub => &[Source::GitHub],
            Self::Cnb => &[Source::Cnb],
            Self::Auto { prefer_cnb: false } => &[Source::GitHub, Source::Cnb],
            Self::Auto { prefer_cnb: true } => &[Source::Cnb, Source::GitHub],
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
    #[serde(default)]
    body: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

#[derive(Deserialize)]
struct CnbRelease {
    tag_ref: String,
    #[serde(default)]
    is_draft: bool,
    #[serde(default)]
    is_prerelease: bool,
    #[serde(default)]
    assets: Vec<CnbAsset>,
    #[serde(default)]
    body: Option<String>,
}

#[derive(Deserialize)]
struct CnbAsset {
    name: String,
    path: String,
}

#[derive(Clone, Debug)]
pub struct Offer {
    pub version: Version,
    pub summary: Summary,
    pub source: Source,
    pub(crate) platform: Platform,
    pub(crate) asset_url: String,
    pub(crate) digest: [u8; 32],
    /// Windows only: the signed installer for copies installed by Setup.
    pub(crate) installer: Option<Box<(String, [u8; 32])>>,
    pub(crate) proof: (Vec<u8>, Vec<u8>),
}

#[derive(Clone, Debug, Default)]
pub struct Summary {
    pub bullets: Vec<String>,
    pub remaining: usize,
}

fn summarize(body: &str) -> Summary {
    let mut summary = Summary::default();
    let lines = body
        .lines()
        .map(str::trim)
        .skip_while(|line| !matches!(*line, "## What's Changed" | "## What’s Changed"))
        .skip(1)
        .take_while(|line| !line.starts_with("# ") && !line.starts_with("## "));
    for line in lines {
        let Some(bullet) = line.strip_prefix("* ").or_else(|| line.strip_prefix("- ")) else {
            continue;
        };
        let title = bullet
            .rsplit_once(" by @")
            .filter(|(_, suffix)| {
                suffix.split_once(" in ").is_some_and(|(login, url)| {
                    !login.is_empty()
                        && !login.contains(char::is_whitespace)
                        && url.starts_with("https://")
                        && !url.contains(char::is_whitespace)
                })
            })
            .map_or(bullet, |(title, _)| title)
            .trim();
        // The release's own version bump says nothing about what changed.
        if title.is_empty()
            || title
                .strip_prefix("Version ")
                .is_some_and(|version| Version::parse(version).is_ok())
        {
            continue;
        }
        if summary.bullets.len() == 5 {
            summary.remaining += 1;
            continue;
        }
        // Leave room for the translated heading, bullets and overflow count.
        let mut chars = title.chars().filter(|ch| !ch.is_control());
        let mut title: String = chars.by_ref().take(89).collect();
        if let Some(last) = chars.next() {
            title.push(if chars.next().is_some() { '…' } else { last });
        }
        summary.bullets.push(title);
    }
    summary
}

impl Offer {
    pub fn notes(&self) -> String {
        format!(
            "{}/tag/v{}",
            self.source.releases_url(),
            self.version.to_string().replace('+', "%2B")
        )
    }

    /// An offline offer for downstream presentation tests, not a verified download.
    #[cfg(feature = "test-fixtures")]
    pub fn test_offer(version: &str, body: &str) -> Self {
        Self {
            version: Version::parse(version).unwrap(),
            summary: summarize(body),
            source: Source::GitHub,
            platform: Platform::current(),
            asset_url: String::new(),
            digest: [0; 32],
            installer: None,
            proof: (Vec::new(), Vec::new()),
        }
    }
}

#[derive(Debug)]
pub enum Outcome {
    NotDue,
    Current,
    Skipped(Version),
    Available(Offer),
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct State {
    last_check: Option<u64>,
    skipped: Option<Version>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompted: Option<(Version, u64)>,
    // The ETag and its response are one unit: a 304 must not erase a pending release.
    cached: Option<(String, Option<Release>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cached_cnb: Option<(String, Option<Release>)>,
}

fn timestamp(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

impl State {
    pub fn load(data: &Path) -> Self {
        fs::File::open(data.join("Updates/check.json"))
            .ok()
            .and_then(|f| serde_json::from_reader(io::Read::take(f, 2 * METADATA_LIMIT)).ok())
            .unwrap_or_default()
    }

    fn save(&self, data: &Path) -> Result<()> {
        let save = || -> io::Result<()> {
            let dir = crate::install::updates_dir(data)?;
            let mut file = tempfile::NamedTempFile::new_in(&dir)?;
            serde_json::to_writer(&mut file, self)?;
            file.as_file().sync_all()?;
            file.persist(dir.join("check.json"))?;
            Ok(())
        };
        save().map_err(|e| Error::new(Reason::State, e))
    }

    pub fn due_in(&self, now: SystemTime) -> Duration {
        self.last_check.map_or(Duration::ZERO, |last| {
            let now = timestamp(now);
            // A wall-clock rollback must not permanently disable checks.
            if last > now {
                Duration::ZERO
            } else {
                CHECK_INTERVAL.saturating_sub(Duration::from_secs(now - last))
            }
        })
    }

    pub fn skip(data: &Path, version: Version) -> Result<()> {
        let mut state = Self::load(data);
        state.skipped = Some(version);
        state.save(data)
    }

    pub fn prompted_at(&self, version: &Version) -> Option<SystemTime> {
        let (last_version, at) = self.prompted.as_ref()?;
        (last_version == version)
            .then(|| UNIX_EPOCH.checked_add(Duration::from_secs(*at)))
            .flatten()
    }

    pub fn record_prompt(data: &Path, version: &Version, now: SystemTime) -> Result<()> {
        let mut state = Self::load(data);
        state.prompted = Some((version.clone(), timestamp(now)));
        state.save(data)
    }

    fn cached_for(&self, source: Source) -> Option<&(String, Option<Release>)> {
        match source {
            Source::GitHub => self.cached.as_ref(),
            Source::Cnb => self.cached_cnb.as_ref(),
        }
    }

    fn set_cached(&mut self, source: Source, value: Option<(String, Option<Release>)>) {
        match source {
            Source::GitHub => self.cached = value,
            Source::Cnb => self.cached_cnb = value,
        }
    }
}

enum SourceOutcome {
    Found(Outcome),
    EmptyMirror,
}

#[derive(Debug)]
pub struct Client {
    current: Version,
    platform: Platform,
    source: UpdateSource,
    #[cfg(test)]
    fixture: Option<(String, [u8; 32])>,
}

impl Client {
    /// Serves releases and assets from a loopback test server with its own key.
    #[cfg(test)]
    pub(crate) fn with_fixture(mut self, base: String, key: [u8; 32]) -> Self {
        self.fixture = Some((base, key));
        self
    }

    pub fn new(current: &str, platform: Platform) -> Result<Self> {
        Ok(Self {
            current: Version::parse(current).map_err(|e| Error::new(Reason::Release, e))?,
            platform,
            source: UpdateSource::default(),
            #[cfg(test)]
            fixture: None,
        })
    }

    pub fn with_source(mut self, source: UpdateSource) -> Self {
        self.source = source;
        self
    }

    pub fn check(
        &self,
        data: &Path,
        state: &mut State,
        now: SystemTime,
        manual: bool,
    ) -> Result<Outcome> {
        self.check_inner(data, state, now, manual, false)
    }

    /// Checks even when the persisted interval has not elapsed. The first
    /// automatic check after launch uses this so every new session looks for
    /// updates, while later checks respect the interval.
    pub fn check_forced(
        &self,
        data: &Path,
        state: &mut State,
        now: SystemTime,
        manual: bool,
    ) -> Result<Outcome> {
        self.check_inner(data, state, now, manual, true)
    }

    fn check_inner(
        &self,
        data: &Path,
        state: &mut State,
        now: SystemTime,
        manual: bool,
        force: bool,
    ) -> Result<Outcome> {
        if !manual && !force && !state.due_in(now).is_zero() {
            return Ok(Outcome::NotDue);
        }
        state.last_check = Some(timestamp(now));
        // Record attempts, not just successes: offline launches must not retry on every tick.
        state.save(data)?;
        let result = self.check_release(state, manual);
        // Save the new validator even for an unavailable/unsigned candidate.
        state.save(data)?;
        result
    }

    fn check_release(&self, state: &mut State, manual: bool) -> Result<Outcome> {
        let order = self.source.order();
        let mut saw_empty = false;
        let mut last_network = None;
        for (index, &source) in order.iter().enumerate() {
            let has_fallback = index + 1 < order.len();
            match self.check_source(source, state, manual, has_fallback) {
                Ok(SourceOutcome::Found(outcome)) => return Ok(outcome),
                Ok(SourceOutcome::EmptyMirror) => saw_empty = true,
                Err(error) if has_fallback && error.reason == Reason::Network => {
                    last_network = Some(error);
                }
                Err(error) if saw_empty && error.reason == Reason::Network => {
                    return Ok(Outcome::Current);
                }
                Err(error) => return Err(error),
            }
        }
        if saw_empty {
            Ok(Outcome::Current)
        } else {
            Err(last_network.expect("update source order is non-empty"))
        }
    }

    fn check_source(
        &self,
        source: Source,
        state: &mut State,
        manual: bool,
        has_fallback: bool,
    ) -> Result<SourceOutcome> {
        let endpoint = self.latest_endpoint(source);
        let accept = (source == Source::Cnb).then_some(CNB_ACCEPT);
        let etag = state.cached_for(source).map(|(tag, _)| tag.as_str());
        let timeout = if has_fallback {
            Duration::from_secs(10)
        } else {
            Duration::from_secs(30)
        };
        let fetch = || {
            let mut body = Vec::new();
            let response = self.get(&endpoint, accept, etag, &mut body, METADATA_LIMIT, timeout)?;
            Ok((response, body))
        };
        let (response, body) = if has_fallback {
            fetch()?
        } else {
            retrying(fetch)?
        };
        let release = match response.status {
            304 => state
                .cached_for(source)
                .ok_or_else(invalid_release)?
                .1
                .clone(),
            200 => {
                let release = self.parse_release(source, &body)?;
                state.set_cached(
                    source,
                    response.etag.map(|tag| (tag, Some(release.clone()))),
                );
                Some(release)
            }
            404 => {
                state.set_cached(source, response.etag.map(|tag| (tag, None)));
                return Ok(SourceOutcome::EmptyMirror);
            }
            _ => return Err(Error::new(Reason::Network, response.status)),
        };
        let Some(release) = release else {
            return Ok(SourceOutcome::Found(Outcome::Current));
        };
        let Some(version) = candidate(&release, &self.current)? else {
            return Ok(SourceOutcome::Found(Outcome::Current));
        };
        if !manual
            && state
                .skipped
                .as_ref()
                .is_some_and(|v| v.cmp_precedence(&version).is_eq())
        {
            return Ok(SourceOutcome::Found(Outcome::Skipped(version)));
        }
        let asset = self.platform.asset(&version);
        let sig_url = self
            .asset_url(source, &release, "SHA256SUMS.sig")
            .map_err(|_| {
                Error::new(
                    Reason::MissingSignature,
                    "release has no usable SHA256SUMS.sig",
                )
            })?;
        let sums_url = self
            .asset_url(source, &release, "SHA256SUMS")
            .map_err(|_| Error::new(Reason::Checksum, "release has no usable SHA256SUMS"))?;
        let asset_url = self.asset_url(source, &release, &asset)?;
        let keys = self.keys()?;
        let sums = retrying(|| {
            let mut buffer = Vec::new();
            self.download(source, &sums_url, &mut buffer, 64 * 1024)?;
            Ok(buffer)
        })?;
        let signature = retrying(|| {
            let mut buffer = Vec::new();
            self.download(source, &sig_url, &mut buffer, 1024)?;
            Ok(buffer)
        })
        .map_err(|e| {
            if e.reason == Reason::MissingSignature {
                e
            } else {
                Error::new(Reason::Signature, "could not retrieve SHA256SUMS.sig")
            }
        })?;
        let digest = verify::signed_digest(&sums, &signature, &keys, &asset)?;
        let installer = self.installer_asset(source, &release, &version, &sums, &signature, &keys);
        Ok(SourceOutcome::Found(Outcome::Available(Offer {
            version,
            summary: summarize(release.body.as_deref().unwrap_or_default()),
            source,
            platform: self.platform,
            asset_url,
            digest,
            installer,
            proof: (sums, signature),
        })))
    }

    fn latest_endpoint(&self, source: Source) -> String {
        #[cfg(test)]
        if let Some((base, _)) = &self.fixture {
            return match source {
                Source::GitHub => format!("{base}/latest"),
                Source::Cnb => format!("{base}/cnb/latest"),
            };
        }
        match source {
            Source::GitHub => GITHUB_API.to_owned(),
            Source::Cnb => CNB_API.to_owned(),
        }
    }

    fn cnb_origin(&self) -> &str {
        #[cfg(test)]
        if let Some((base, _)) = &self.fixture {
            return base;
        }
        CNB_ORIGIN
    }

    fn parse_release(&self, source: Source, body: &[u8]) -> Result<Release> {
        match source {
            Source::GitHub => {
                serde_json::from_slice::<Release>(body).map_err(|_| invalid_release())
            }
            Source::Cnb => {
                let cnb =
                    serde_json::from_slice::<CnbRelease>(body).map_err(|_| invalid_release())?;
                let tag_name = cnb
                    .tag_ref
                    .strip_prefix("refs/tags/")
                    .ok_or_else(invalid_release)?
                    .to_owned();
                let origin = self.cnb_origin();
                let mut assets = Vec::with_capacity(cnb.assets.len());
                for asset in cnb.assets {
                    if !asset.path.starts_with('/') {
                        return Err(invalid_release());
                    }
                    assets.push(Asset {
                        name: asset.name,
                        browser_download_url: format!("{origin}{}", asset.path),
                    });
                }
                Ok(Release {
                    tag_name,
                    draft: cnb.is_draft,
                    prerelease: cnb.is_prerelease,
                    assets,
                    body: cnb.body,
                })
            }
        }
    }

    fn keys(&self) -> Result<Vec<[u8; 32]>> {
        #[cfg(test)]
        if let Some((_, key)) = self.fixture {
            return Ok(vec![key]);
        }
        verify::trusted_keys()
    }

    /// The installer's URL and signed digest. A release without one still offers the
    /// portable ZIP; only a Setup-installed copy then falls back to a manual install.
    fn installer_asset(
        &self,
        source: Source,
        release: &Release,
        version: &Version,
        sums: &[u8],
        signature: &[u8],
        keys: &[[u8; 32]],
    ) -> Option<Box<(String, [u8; 32])>> {
        let name = self.platform.installer(version)?;
        let url = self.asset_url(source, release, &name).ok()?;
        let digest = verify::signed_digest(sums, signature, keys, &name).ok()?;
        Some(Box::new((url, digest)))
    }

    fn asset_url(&self, source: Source, release: &Release, name: &str) -> Result<String> {
        let base = format!("{}/download", source.releases_url());
        #[cfg(test)]
        let base = self
            .fixture
            .as_ref()
            .map_or(base, |(base, _)| match source {
                Source::GitHub => format!("{base}/download"),
                Source::Cnb => format!("{base}/{REPO}/-/releases/download"),
            });
        let mut matching = release.assets.iter().filter(|asset| asset.name == name);
        let asset = matching.next().ok_or_else(invalid_release)?;
        let expected = format!("{base}/{}/{name}", release.tag_name);
        if matching.next().is_some()
            || (asset.browser_download_url != expected
                && asset.browser_download_url != expected.replace('+', "%2B"))
        {
            return Err(invalid_release());
        }
        Ok(asset.browser_download_url.clone())
    }

    fn get(
        &self,
        url: &str,
        accept: Option<&str>,
        etag: Option<&str>,
        destination: &mut impl io::Write,
        max_bytes: u64,
        timeout: Duration,
    ) -> Result<Response> {
        let client = HttpsClient {
            timeout,
            ..Default::default()
        };
        let agent = format!("Velocity/{}", self.current);
        let map_error = |error| Error::new(Reason::Network, error);
        #[cfg(test)]
        if self.fixture.is_some() {
            return client
                .get_loopback_with_accept(url, &agent, accept, etag, destination, max_bytes)
                .map_err(map_error);
        }
        client
            .get_with_accept(url, &agent, accept, etag, destination, max_bytes)
            .map_err(map_error)
    }

    pub(crate) fn download(
        &self,
        source: Source,
        url: &str,
        destination: &mut impl io::Write,
        max_bytes: u64,
    ) -> Result<()> {
        let mut current = url.to_owned();
        for _ in 0..=3 {
            let response = self.get(
                &current,
                None,
                None,
                destination,
                max_bytes,
                Duration::from_secs(180),
            )?;
            match response.status {
                200 => return Ok(()),
                301 | 302 | 303 | 307 | 308 => {
                    current = response
                        .location
                        .filter(|location| self.redirect_allowed(source, location))
                        .ok_or_else(invalid_release)?;
                }
                404 if url.ends_with("/SHA256SUMS.sig") => {
                    return Err(Error::new(
                        Reason::MissingSignature,
                        "signature download returned 404",
                    ));
                }
                _ => return Err(Error::new(Reason::Network, response.status)),
            }
        }
        Err(invalid_release())
    }

    fn redirect_allowed(&self, source: Source, url: &str) -> bool {
        #[cfg(test)]
        if let Some((base, _)) = &self.fixture
            && url.starts_with(&format!("{base}/redirect/"))
        {
            return true;
        }
        allowed_redirect(source, url)
    }
}

fn allowed_redirect(source: Source, url: &str) -> bool {
    let prefixes: &[&str] = match source {
        Source::GitHub => &[
            "https://release-assets.githubusercontent.com/",
            "https://objects.githubusercontent.com/",
        ],
        Source::Cnb => &["https://asset.cnb.cool/"],
    };
    prefixes.iter().any(|base| url.starts_with(base))
        && url
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && b != b'\\' && b != b'#')
}

/// Retries transient transport failures (a dropped socket, a slow handshake
/// through a VPN or proxy). Release data, verification and local failures are
/// not retried, so a bad release fails once.
fn retrying<T>(mut attempt: impl FnMut() -> Result<T>) -> Result<T> {
    let mut last = None;
    for wait_ms in [0, 400, 1200] {
        if wait_ms > 0 {
            std::thread::sleep(Duration::from_millis(wait_ms));
        }
        match attempt() {
            Ok(value) => return Ok(value),
            Err(error) if error.reason == Reason::Network => last = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(last.expect("retrying always attempts once"))
}

fn invalid_release() -> Error {
    Error::new(
        Reason::Release,
        format_args!("invalid {REPO} release metadata"),
    )
}

fn candidate(release: &Release, current: &Version) -> Result<Option<Version>> {
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let tag = release
        .tag_name
        .strip_prefix('v')
        .filter(|tag| tag.len() <= 80)
        .ok_or_else(invalid_release)?;
    let version = Version::parse(tag).map_err(|_| invalid_release())?;
    Ok((version.pre.is_empty() && version.cmp_precedence(current).is_gt()).then_some(version))
}

#[cfg(test)]
#[path = "release_tests.rs"]
mod tests;
