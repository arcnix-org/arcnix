//! Stable releases from one pinned HTTPS repository. Asset digests come from
//! GitHub's authenticated API. Verify the manifest before using its package names.
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use reqwest::Url;
use reqwest::blocking::Client;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const API: &str = "https://api.github.com/repos/arcnix-org/arcnix/releases/latest";
const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
pub const MAX_ASSET: u64 = 200 * 1024 * 1024;
#[derive(Clone)]
pub struct Source {
    api: Url,
    loopback: bool,
}
impl Source {
    pub fn github() -> Self {
        Self {
            api: Url::parse(API).expect("fixed update URL"),
            loopback: false,
        }
    }
    pub fn loopback(value: &str) -> Result<Self> {
        let api = Url::parse(value)?;
        ensure!(
            api.scheme() == "http"
                && api.username().is_empty()
                && api.password().is_none()
                && api
                    .host_str()
                    .and_then(|s| s.parse::<std::net::IpAddr>().ok())
                    .is_some_and(|ip| ip.is_loopback()),
            "Update fixtures require a literal loopback HTTP address"
        );
        Ok(Self {
            api,
            loopback: true,
        })
    }
    pub fn is_fixture(&self) -> bool {
        self.loopback
    }
    fn allowed(&self, url: &Url) -> bool {
        if self.loopback {
            return url.scheme() == "http"
                && url.host_str() == self.api.host_str()
                && url.port() == self.api.port()
                && url.username().is_empty()
                && url.password().is_none();
        }
        url.scheme() == "https"
            && url.port_or_known_default() == Some(443)
            && url.username().is_empty()
            && url.password().is_none()
            && matches!(
                url.host_str(),
                Some(
                    "api.github.com"
                        | "github.com"
                        | "release-assets.githubusercontent.com"
                        | "objects.githubusercontent.com"
                )
            )
    }
    fn client(&self) -> Result<Client> {
        let source = self.clone();
        Ok(Client::builder()
            .user_agent(concat!("Arcnix/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .https_only(!self.loopback)
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() < 5 && source.allowed(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.error("Update redirect is not trusted")
                }
            }))
            .build()?)
    }
    fn download_client(&self) -> Result<reqwest::Client> {
        let source = self.clone();
        Ok(reqwest::Client::builder()
            .user_agent(concat!("Arcnix/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(3600))
            .https_only(!self.loopback)
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() < 5 && source.allowed(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.error("Update redirect is not trusted")
                }
            }))
            .build()?)
    }
}
// Keep the same future alive while polling cancellation; a stalled server must
// never trap the download task inside a blocking socket read.
async fn cancellable<F: std::future::Future>(
    future: F,
    check: &impl Fn() -> Result<()>,
) -> Result<F::Output> {
    let mut future = std::pin::pin!(future);
    loop {
        check()?;
        if let Ok(output) = tokio::time::timeout(Duration::from_millis(100), future.as_mut()).await
        {
            return Ok(output);
        }
    }
}
#[derive(Clone, Debug)]
pub struct Asset {
    pub url: String,
    pub size: u64,
    pub digest: String,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Package {
    #[default]
    Portable,
    WindowsSetup,
}

#[derive(Clone, Debug)]
pub struct Release {
    pub package: Package,
    pub version: String,
    pub notes: String,
    pub page: String,
    pub asset: Option<Asset>,
    pub reason: String,
}
#[derive(Clone, Debug)]
pub enum Check {
    Current,
    NoRelease,
    Available(Release),
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Prepared {
    #[serde(default)]
    pub package: Package,
    pub executable: PathBuf,
    pub digest: String,
    pub version: String,
}
#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    html_url: String,
    assets: Vec<ApiAsset>,
}
#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    size: u64,
    digest: Option<String>,
    state: String,
}

pub fn check(source: &Source, current: &str) -> Result<Check> {
    check_package(source, current, Package::Portable)
}
pub fn check_package(source: &Source, current: &str, package: Package) -> Result<Check> {
    let client = source.client()?;
    let response = client
        .get(source.api.clone())
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(Check::NoRelease);
    }
    if response.status() == reqwest::StatusCode::FORBIDDEN
        || response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        bail!("Update service rate limit reached; try again later");
    }
    let bytes = read_bounded(response, 2 * 1024 * 1024)?;
    let package = cfg!(all(windows, target_arch = "x86_64")).then_some(package);
    parse(source, current, &bytes, package, |asset| {
        read_bounded(client.get(asset.url.as_str()).send()?, asset.size)
    })
}

fn read_bounded(response: reqwest::blocking::Response, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    response
        .error_for_status()?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= limit,
        "Update response exceeds size limit"
    );
    Ok(bytes)
}

#[derive(Deserialize)]
struct Manifest {
    schema: u32,
    version: String,
    commit: String,
    packages: Vec<ManifestPackage>,
}

#[derive(Deserialize)]
struct ManifestPackage {
    platform: String,
    target: String,
    kind: String,
    name: String,
    size: u64,
    sha256: String,
}

fn github_asset(
    source: &Source,
    assets: &[ApiAsset],
    version: &str,
    name: &str,
    limit: u64,
) -> Result<Asset> {
    let mut matching = assets.iter().filter(|a| a.name == name);
    let asset = matching.next().context("Missing release asset")?;
    ensure!(matching.next().is_none(), "Duplicate release asset");
    let url = Url::parse(&asset.browser_download_url)?;
    ensure!(
        source.allowed(&url)
            && (source.loopback
                || asset.browser_download_url
                    == format!("{REPOSITORY}/releases/download/v{version}/{name}")),
        "Update asset is not from the expected release"
    );
    ensure!(
        asset.state == "uploaded" && (1..=limit).contains(&asset.size),
        "Invalid update asset size or state"
    );
    let digest = asset
        .digest
        .as_deref()
        .and_then(|s| s.strip_prefix("sha256:"))
        .filter(|s| valid_digest(s))
        .context("Release asset has no SHA-256 digest")?;
    Ok(Asset {
        url: asset.browser_download_url.clone(),
        size: asset.size,
        digest: digest.to_ascii_lowercase(),
    })
}

fn select_windows_asset(
    source: &Source,
    assets: &[ApiAsset],
    version: &str,
    package: Package,
    fetch: impl FnOnce(&Asset) -> Result<Vec<u8>>,
) -> Result<Asset> {
    let manifest = github_asset(source, assets, version, "release-manifest.json", 64 * 1024)?;
    let bytes = fetch(&manifest)?;
    ensure!(
        bytes.len() as u64 == manifest.size
            && format!("{:x}", Sha256::digest(&bytes)) == manifest.digest,
        "Release manifest checksum or size mismatch"
    );
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    ensure!(
        manifest.schema == 1
            && manifest.version == version
            && manifest.commit.len() == 40
            && manifest.commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid release manifest"
    );
    let (kind, extension) = match package {
        Package::Portable => ("portable", ".zip"),
        Package::WindowsSetup => ("installer", ".exe"),
    };
    let mut matching = manifest
        .packages
        .iter()
        .filter(|p| p.platform == "windows-amd64" && p.kind == kind);
    let row = matching.next().context("Missing Windows update package")?;
    ensure!(
        matching.next().is_none()
            && manifest
                .packages
                .iter()
                .filter(|p| p.name == row.name)
                .count()
                == 1,
        "Ambiguous Windows update package"
    );
    ensure!(
        row.target == "x86_64-pc-windows-msvc"
            && row.name.ends_with(extension)
            && row
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
        "Invalid Windows update package"
    );
    let asset = github_asset(source, assets, version, &row.name, MAX_ASSET)?;
    ensure!(
        asset.size == row.size && asset.digest == row.sha256,
        "Package disagrees with the release manifest"
    );
    Ok(asset)
}

pub fn is_newer_stable_version(candidate: &str, current: &str) -> Result<bool> {
    let version = Version::parse(candidate)?;
    ensure!(
        version.pre.is_empty() && version.build.is_empty(),
        "Only stable version tags can be installed"
    );
    let installed = Version::parse(current)?;
    Ok((version.major, version.minor, version.patch)
        > (installed.major, installed.minor, installed.patch))
}
fn parse(
    source: &Source,
    current: &str,
    bytes: &[u8],
    package: Option<Package>,
    fetch: impl FnOnce(&Asset) -> Result<Vec<u8>>,
) -> Result<Check> {
    let release: ApiRelease = serde_json::from_slice(bytes)?;
    ensure!(
        !release.draft && !release.prerelease,
        "Only published stable releases can be installed"
    );
    let version = release
        .tag_name
        .strip_prefix('v')
        .context("Release tag must start with v")?;
    if !is_newer_stable_version(version, current)? {
        return Ok(Check::Current);
    }
    ensure!(release.assets.len() <= 100, "Too many update assets");
    let page = Url::parse(&release.html_url)?;
    ensure!(
        source.allowed(&page)
            && (source.loopback
                || page.as_str() == format!("{REPOSITORY}/releases/tag/v{version}")),
        "Release page is not trusted"
    );
    // Keep the release page available, but discard any previously prepared
    // automatic update if this release can no longer be verified.
    let (asset, reason) = match package {
        Some(package) => {
            match select_windows_asset(source, &release.assets, version, package, fetch) {
                Ok(asset) => (Some(asset), String::new()),
                Err(error) => (None, format!("Automatic update unavailable: {error}")),
            }
        }
        None => (None, String::new()),
    };
    Ok(Check::Available(Release {
        package: package.unwrap_or_default(),
        version: version.to_string(),
        notes: release
            .body
            .unwrap_or_default()
            .chars()
            .take(32768)
            .collect(),
        page: page.into(),
        asset,
        reason,
    }))
}
pub fn valid_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}
pub fn digest(path: &Path) -> Result<String> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_file() && !metadata.is_symlink() && metadata.len() <= MAX_ASSET,
        "Update file must be a bounded regular file"
    );
    let mut file = fs::File::open(path)?;
    copy_hashed(&mut file, std::io::sink(), metadata.len(), &|| Ok(()))
}
pub fn validate_executable(path: &Path) -> Result<()> {
    let mut file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut dos = [0u8; 64];
    file.read_exact(&mut dos)?;
    ensure!(&dos[..2] == b"MZ", "Update is not a Windows executable");
    let offset = u32::from_le_bytes(dos[60..64].try_into().expect("fixed slice")) as u64;
    ensure!(
        offset >= 64 && offset.checked_add(24).is_some_and(|n| n <= size),
        "Invalid executable header"
    );
    file.seek(SeekFrom::Start(offset))?;
    let mut pe = [0u8; 24];
    file.read_exact(&mut pe)?;
    ensure!(
        &pe[..4] == b"PE\0\0" && u16::from_le_bytes([pe[4], pe[5]]) == 0x8664,
        "Update architecture must be Windows x64"
    );
    Ok(())
}
// Never unpack paths supplied by the archive. The release packager puts exactly
// one application at this version-specific path; all other entries are ignored.
fn read_portable_executable(
    archive: fs::File,
    version: &str,
    output: impl Write,
    check: &impl Fn() -> Result<()>,
) -> Result<String> {
    let path = format!("arcnix-v{version}-windows-amd64/arcnix.exe");
    let mut zip = zip::ZipArchive::new(archive).context("Invalid portable update ZIP")?;
    let mut entry = zip
        .by_name(&path)
        .context("Portable ZIP is missing arcnix.exe")?;
    let size = entry.size();
    ensure!(
        entry.is_file() && !entry.is_symlink() && size > 0 && size <= MAX_ASSET,
        "Invalid executable in portable ZIP"
    );
    copy_hashed(&mut entry, output, size, check)
}

fn copy_hashed(
    input: &mut impl Read,
    mut output: impl Write,
    size: u64,
    check: &impl Fn() -> Result<()>,
) -> Result<String> {
    let mut hash = Sha256::new();
    let mut written = 0u64;
    let mut buffer = [0u8; 65536];
    loop {
        check()?;
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        written += n as u64;
        ensure!(written <= size, "Update file exceeds the expected size");
        output.write_all(&buffer[..n])?;
        hash.update(&buffer[..n]);
    }
    ensure!(written == size, "Incomplete update file");
    Ok(format!("{:x}", hash.finalize()))
}

fn cached_update(
    root: &Path,
    release: &Release,
    asset: &Asset,
    check: &impl Fn() -> Result<()>,
) -> Option<Prepared> {
    let receipt = root.join("ready.json");
    let metadata = fs::symlink_metadata(&receipt).ok()?;
    if !metadata.is_file() || metadata.is_symlink() || metadata.len() > 32768 {
        return None;
    }
    let cached: Prepared = serde_json::from_slice(&fs::read(receipt).ok()?).ok()?;
    let stage = cached.executable.parent()?;
    if cached.package != release.package
        || cached.version != release.version
        || stage.parent()? != root
        || fs::canonicalize(stage).ok()? != stage
    {
        return None;
    }
    if release.package == Package::WindowsSetup {
        let metadata = fs::symlink_metadata(&cached.executable).ok()?;
        if cached.executable.file_name()? != "setup.exe"
            || !metadata.is_file()
            || metadata.len() != asset.size
            || cached.digest != asset.digest
        {
            return None;
        }
        let mut file = fs::File::open(&cached.executable).ok()?;
        return (copy_hashed(&mut file, std::io::sink(), asset.size, check).ok()? == asset.digest)
            .then_some(cached);
    }
    if cached.executable.file_name()? != "candidate.exe" {
        return None;
    }
    let archive_path = stage.join("portable.zip");
    let metadata = fs::symlink_metadata(&archive_path).ok()?;
    if !metadata.is_file() || metadata.len() != asset.size {
        return None;
    }
    let mut archive = fs::File::open(archive_path).ok()?;
    if copy_hashed(&mut archive, std::io::sink(), asset.size, check).ok()? != asset.digest {
        return None;
    }
    archive.rewind().ok()?;
    let expected =
        read_portable_executable(archive, &release.version, std::io::sink(), check).ok()?;
    if cached.digest != expected
        || digest(&cached.executable).ok()? != expected
        || validate_executable(&cached.executable).is_err()
    {
        return None;
    }
    Some(cached)
}
/// Download one size- and digest-pinned asset to a new file.
async fn fetch(
    source: &Source,
    asset: &Asset,
    path: &Path,
    check: &impl Fn() -> Result<()>,
    progress: &mut impl FnMut(u64, u64),
) -> Result<fs::File> {
    let url = Url::parse(&asset.url)?;
    ensure!(source.allowed(&url), "Update URL is not trusted");
    let mut response = cancellable(source.download_client()?.get(url).send(), check)
        .await??
        .error_for_status()?;
    if let Some(size) = response.content_length() {
        ensure!(
            size == asset.size,
            "Download length differs from release metadata"
        );
    }
    let mut output = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(path)?;
    let mut hash = Sha256::new();
    let mut done = 0u64;
    progress(0, asset.size);
    loop {
        let Some(chunk) = cancellable(response.chunk(), check).await?? else {
            break;
        };
        done += chunk.len() as u64;
        ensure!(
            done <= asset.size && done <= MAX_ASSET,
            "Download exceeds expected size"
        );
        output.write_all(&chunk)?;
        hash.update(&chunk);
        progress(done, asset.size);
    }
    ensure!(done == asset.size, "Update download was incomplete");
    ensure!(
        format!("{:x}", hash.finalize()) == asset.digest,
        "Update checksum mismatch; file will not be installed"
    );
    output.sync_all()?;
    Ok(output)
}

pub(crate) fn download(
    source: &Source,
    asset: &Asset,
    path: &Path,
    check: impl Fn() -> Result<()>,
    mut progress: impl FnMut(u64, u64),
) -> Result<fs::File> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(fetch(source, asset, path, &check, &mut progress))
}

pub fn prepare(
    source: &Source,
    release: &Release,
    root: &Path,
    check: impl Fn() -> Result<()>,
    mut progress: impl FnMut(u64, u64),
) -> Result<Prepared> {
    let asset = release
        .asset
        .as_ref()
        .context("No verified automatic-update asset is available")?;
    let url = Url::parse(&asset.url)?;
    ensure!(source.allowed(&url), "Update URL is not trusted");
    check()?;
    fs::create_dir_all(root)?;
    let root = fs::canonicalize(root)?;
    if let Some(cached) = cached_update(&root, release, asset, &check) {
        check()?;
        progress(asset.size, asset.size);
        return Ok(cached);
    }
    let stage = root.join(crate::config::model::new_id());
    fs::create_dir(&stage)?;
    let archive = stage.join("portable.zip");
    let candidate = stage.join(match release.package {
        Package::Portable => "candidate.exe",
        Package::WindowsSetup => "setup.exe",
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let temporary_receipt = root.join(format!("ready-{}.tmp", crate::config::model::new_id()));
    let result = runtime.block_on(async {
        let executable_digest = if release.package == Package::WindowsSetup {
            fetch(source, asset, &candidate, &check, &mut progress).await?;
            asset.digest.clone()
        } else {
            let mut output = fetch(source, asset, &archive, &check, &mut progress).await?;
            output.rewind()?;
            check()?;
            let mut executable = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&candidate)?;
            let digest =
                read_portable_executable(output, &release.version, &mut executable, &check)?;
            executable.sync_all()?;
            drop(executable);
            validate_executable(&candidate)?;
            digest
        };
        check()?;
        let prepared = Prepared {
            package: release.package,
            executable: candidate.clone(),
            digest: executable_digest,
            version: release.version.clone(),
        };
        fs::write(&temporary_receipt, serde_json::to_vec(&prepared)?)?;
        fs::rename(&temporary_receipt, root.join("ready.json"))?;
        Ok(prepared)
    });
    if result.is_err() {
        let _ = fs::remove_file(&temporary_receipt);
        let _ = fs::remove_file(&archive);
        let _ = fs::remove_file(&candidate);
        let _ = fs::remove_dir(&stage);
    }
    result
}
#[cfg(test)]
mod tests {
    use super::*;
    fn response(tag: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({"tag_name":tag,"html_url":format!("{REPOSITORY}/releases/tag/{tag}"),"assets":[]})).unwrap()
    }
    #[test]
    fn refuses_downgrades_and_prereleases_and_cross_repository_assets() {
        let source = Source::github();
        assert!(matches!(
            parse(
                &source,
                "1.0.0",
                &response("v0.9.0"),
                None,
                |_| unreachable!()
            )
            .unwrap(),
            Check::Current
        ));
        assert!(
            parse(
                &source,
                "1.0.0",
                &response("v1.1.0-beta.1"),
                None,
                |_| unreachable!()
            )
            .is_err()
        );
        let mut value: serde_json::Value = serde_json::from_slice(&response("v1.1.0")).unwrap();
        value["html_url"] = "https://example.com/update".into();
        assert!(
            parse(
                &source,
                "1.0.0",
                &serde_json::to_vec(&value).unwrap(),
                None,
                |_| unreachable!()
            )
            .is_err()
        );
        assert!(!valid_digest("deadbeef"));
        assert!(valid_digest(&"ab".repeat(32)));
    }
    fn manifest() -> serde_json::Value {
        let package = |name: &str, kind: &str| {
            serde_json::json!({
                "platform": "windows-amd64", "target": "x86_64-pc-windows-msvc",
                "name": name, "kind": kind, "size": 128, "sha256": "ab".repeat(32),
            })
        };
        serde_json::json!({
            "schema": 1, "version": "1.1.0", "commit": "d".repeat(40),
            "packages": [package("setup.exe","installer"),package("portable.zip","portable")],
        })
    }

    fn release_with_manifest(data: &[u8]) -> serde_json::Value {
        let mut release: serde_json::Value = serde_json::from_slice(&response("v1.1.0")).unwrap();
        let asset = |name: &str, size: usize, digest: String| {
            serde_json::json!({
                "name": name, "state":"uploaded", "size":size,"digest":format!("sha256:{digest}"),
                "browser_download_url":format!("{REPOSITORY}/releases/download/v1.1.0/{name}"),
            })
        };
        release["assets"] = serde_json::json!([
            asset(
                "release-manifest.json",
                data.len(),
                format!("{:x}", Sha256::digest(data))
            ),
            asset("portable.zip", 128, "ab".repeat(32)),
            asset("setup.exe", 128, "ab".repeat(32)),
            asset("arcnix-v1.1.0-windows-amd64.zip", 128, "cd".repeat(32)),
        ]);
        release
    }

    fn available(release: &serde_json::Value, data: &[u8], package: Option<Package>) -> Release {
        let Check::Available(release) = parse(
            &Source::github(),
            "1.0.0",
            &serde_json::to_vec(release).unwrap(),
            package,
            |asset| {
                assert!(package.is_some() && asset.url.ends_with("/release-manifest.json"));
                Ok(data.to_vec())
            },
        )
        .unwrap() else {
            panic!("expected an available release")
        };
        release
    }

    #[test]
    fn selects_only_manifest_packages_for_supported_platform_and_install_type() {
        let data = serde_json::to_vec(&manifest()).unwrap();
        let release = release_with_manifest(&data);
        for (package, name) in [
            (Package::Portable, "portable.zip"),
            (Package::WindowsSetup, "setup.exe"),
        ] {
            let asset = available(&release, &data, Some(package)).asset.unwrap();
            assert_eq!(
                asset.url,
                format!("{REPOSITORY}/releases/download/v1.1.0/{name}")
            );
            assert_eq!(asset.digest, "ab".repeat(32));
        }
        assert!(available(&release, &data, None).asset.is_none());
    }

    #[test]
    fn rejects_untrusted_or_missing_assets_without_guessing_names() {
        let data = serde_json::to_vec(&manifest()).unwrap();
        let release = release_with_manifest(&data);
        let reject = |value: &serde_json::Value, bytes: &[u8]| {
            let result = available(value, bytes, Some(Package::Portable));
            assert!(result.asset.is_none() && !result.reason.is_empty());
        };
        let mut corrupt = data.clone();
        corrupt[0] ^= 1;
        reject(&release, &corrupt);
        reject(&release, &data[1..]);
        for index in [0usize, 1] {
            for (key, value) in [
                ("size", serde_json::json!(0)),
                ("size", serde_json::json!(MAX_ASSET + 1)),
                ("digest", serde_json::Value::Null),
                ("state", "new".into()),
                (
                    "browser_download_url",
                    format!("{REPOSITORY}/releases/download/v1.0.0/other").into(),
                ),
            ] {
                let mut bad = release.clone();
                bad["assets"][index][key] = value;
                reject(&bad, &data);
            }
            let mut bad = release.clone();
            let assets = bad["assets"].as_array_mut().unwrap();
            assets.push(assets[index].clone());
            reject(&bad, &data);
            bad["assets"]
                .as_array_mut()
                .unwrap()
                .retain(|a| a != &release["assets"][index]);
            reject(&bad, &data);
        }
    }

    #[test]
    fn rejects_inconsistent_or_ambiguous_manifest_rows() {
        let reject = |value: serde_json::Value| {
            let data = serde_json::to_vec(&value).unwrap();
            assert!(
                available(
                    &release_with_manifest(&data),
                    &data,
                    Some(Package::Portable)
                )
                .asset
                .is_none()
            );
        };
        for (key, value) in [
            ("platform", "windows-arm64"),
            ("target", "aarch64-pc-windows-msvc"),
            ("kind", "installer"),
            ("sha256", &"cd".repeat(32)),
            ("name", "setup.exe"),
        ] {
            let mut bad = manifest();
            bad["packages"][1][key] = value.into();
            reject(bad);
        }
        let mut bad = manifest();
        bad["packages"][1]["size"] = 129.into();
        reject(bad);
        let mut bad = manifest();
        bad["version"] = "1.1.1".into();
        reject(bad);
        let mut bad = manifest();
        let packages = bad["packages"].as_array_mut().unwrap();
        packages.push(packages[1].clone());
        reject(bad);
    }
    fn payload() -> Vec<u8> {
        let mut data = vec![0u8; 256];
        data[..2].copy_from_slice(b"MZ");
        data[60..64].copy_from_slice(&64u32.to_le_bytes());
        data[64..68].copy_from_slice(b"PE\0\0");
        data[68..70].copy_from_slice(&0x8664u16.to_le_bytes());
        data
    }
    fn portable(path: &str, contents: &[u8]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file(path, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(contents).unwrap();
        zip.finish().unwrap().into_inner()
    }
    fn download_fixture(bytes: Vec<u8>, digest: String) -> (Source, Release) {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let size = bytes.len() as u64;
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let _ = socket.read(&mut request);
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                bytes.len()
            )
            .unwrap();
            let _ = socket.write_all(&bytes);
        });
        let source = Source::loopback(&format!("http://{address}/latest")).unwrap();
        let release = Release {
            package: Package::Portable,
            version: "9.9.9".into(),
            notes: String::new(),
            page: format!("http://{address}/release"),
            asset: Some(Asset {
                url: format!("http://{address}/candidate.zip"),
                size,
                digest,
            }),
            reason: String::new(),
        };
        (source, release)
    }
    #[test]
    fn verifies_downloads_reuses_verified_cache_and_cleans_corruption() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("arcnix-updates-{}", crate::config::model::new_id()));
        fs::create_dir(&root)?;
        let bytes = payload();
        let expected = format!("{:x}", Sha256::digest(&bytes));
        let zip = portable("arcnix-v9.9.9-windows-amd64/arcnix.exe", &bytes);
        let outer_digest = format!("{:x}", Sha256::digest(&zip));
        let (source, release) = download_fixture(zip, outer_digest);
        let prepared = prepare(&source, &release, &root, || Ok(()), |_, _| {})?;
        assert_eq!(digest(&prepared.executable)?, expected);
        let cached = prepare(&source, &release, &root, || Ok(()), |_, _| {})?;
        assert_eq!(cached.executable, prepared.executable);
        fs::write(&cached.executable, b"changed")?;
        assert!(
            cached_update(
                &fs::canonicalize(&root)?,
                &release,
                release.asset.as_ref().unwrap(),
                &|| Ok(())
            )
            .is_none()
        );
        let bad = root.join("bad");
        let wrong_zip = portable("outside/arcnix.exe", &bytes);
        let hash = format!("{:x}", Sha256::digest(&wrong_zip));
        let (source, release) = download_fixture(wrong_zip, hash);
        assert!(prepare(&source, &release, &bad, || Ok(()), |_, _| {}).is_err());
        assert_eq!(fs::read_dir(&bad)?.count(), 0);
        let (source, release) = download_fixture(payload(), "00".repeat(32));
        assert!(
            prepare(&source, &release, &bad, || Ok(()), |_, _| {})
                .unwrap_err()
                .to_string()
                .contains("checksum")
        );
        assert_eq!(fs::read_dir(&bad)?.count(), 0);
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn rejects_untrusted_and_non_loopback_sources() {
        for url in [
            "http://localhost/latest",
            "http://example.com/latest",
            "https://127.0.0.1/latest",
            "http://user:pass@127.0.0.1/latest",
        ] {
            assert!(Source::loopback(url).is_err());
        }
        let source = Source::github();
        for url in [
            "http://github.com/a",
            "https://example.com/file.exe",
            "https://github.com.evil.test/a",
        ] {
            assert!(!source.allowed(&Url::parse(url).unwrap()));
        }
    }
}
