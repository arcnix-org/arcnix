//! The Octos runtime as a managed local component (design: Runtime management, Package).
//!
//! Packages are built from a pinned, unmodified Octos commit in `arcnix-org/octos-build` (owner
//! decision 2) and published as release `octos-<version>-<build>`. This module pins each platform's
//! file, size and SHA-256, downloads and checks the package, and activates it under
//! `apps/octos/runtime/<version>/`. Installs are serialized across processes by
//! `apps/octos/install.lock`, as for pgAdmin.
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Component as PathPart, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use semver::Version;
use serde::Deserialize;

use crate::software::updates::{self, Asset, Source};

/// The Octos version this client's runtime contract was checked against.
pub const VERSION: &str = "2.1.0";
/// The pinned Octos commit the package is built from.
pub const COMMIT: &str = "2bf49c1df1b751bf3816768f5e5d46540c7b7241";
/// The build of [`VERSION`] this client installs.
pub const BUILD: u32 = 1;

const MANIFEST: &str = "component.json";
const MAX_FILES: usize = 16;
const MAX_UNPACKED: u64 = 512 * 1024 * 1024;

/// Release `octos-<version>-<build>` of `arcnix-org/octos-build`.
const PACKAGES: &str = "https://github.com/arcnix-org/octos-build/releases/download/octos-2.1.0-1";

/// (OS, architecture, package platform, file, size, SHA-256) for each published platform, as the
/// release's `arcnix-pin.txt` gives them. Only platforms with a published package are listed:
/// others have none to download, and only debug builds install one there, from [`local_package`].
type PlatformPackage = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    u64,
    &'static str,
);
const PLATFORMS: &[PlatformPackage] = &[(
    "macos",
    "aarch64",
    "macos-arm64",
    "octos-2.1.0-1-macos-arm64.zip",
    52585127,
    "0b8869ea73e5f168c71fd43cd92dcffe419d2c9ac3d284aeda793ecfb8913057",
)];

/// The package platform names `octos-build` uses, for the targets Arcnix releases.
const PLATFORM_NAMES: [(&str, &str, &str); 5] = [
    ("macos", "aarch64", "macos-arm64"),
    ("macos", "x86_64", "macos-x64"),
    ("windows", "x86_64", "windows-x64"),
    ("linux", "x86_64", "linux-x64"),
    ("linux", "aarch64", "linux-arm64"),
];

/// This computer's package platform, such as `macos-arm64`.
pub fn platform() -> Option<&'static str> {
    PLATFORM_NAMES
        .iter()
        .find(|(os, arch, _)| *os == std::env::consts::OS && *arch == std::env::consts::ARCH)
        .map(|(.., name)| *name)
}

/// The published package for this platform, if one has been pinned.
pub fn package() -> Option<Asset> {
    let platform = platform()?;
    PLATFORMS
        .iter()
        .find(|(_, _, name, ..)| *name == platform)
        .map(|(.., file, size, digest)| Asset {
            url: format!("{PACKAGES}/{file}"),
            size: *size,
            digest: (*digest).to_owned(),
        })
}

/// A package on this computer, for testing before one is published. Development builds only.
pub fn local_package() -> Option<PathBuf> {
    std::env::var_os("ARCNIX_OCTOS_PACKAGE")
        .filter(|_| cfg!(debug_assertions))
        .map(PathBuf::from)
}

/// The installed runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Component {
    executable: PathBuf,
}
impl Component {
    /// The `octos` executable, the only one the copilot runs.
    pub fn executable(&self) -> &Path {
        &self.executable
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: String,
    commit: String,
    build: u32,
    platform: String,
    octos: String,
}

fn relative(value: &str) -> Result<&Path> {
    let path = Path::new(value);
    ensure!(
        !value.is_empty()
            && path
                .components()
                .all(|part| matches!(part, PathPart::Normal(_))),
        "Invalid path in the copilot runtime package"
    );
    Ok(path)
}

fn read_component(directory: &Path) -> Result<Component> {
    let mut manifest = Vec::new();
    fs::File::open(directory.join(MANIFEST))?
        .take(4096)
        .read_to_end(&mut manifest)?;
    let manifest: Manifest =
        serde_json::from_slice(&manifest).context("Invalid copilot runtime package manifest")?;
    ensure!(
        (
            manifest.version.as_str(),
            manifest.commit.as_str(),
            manifest.build
        ) == (VERSION, COMMIT, BUILD),
        "This client runs Octos {VERSION} build {BUILD} ({}), not {} build {} ({})",
        &COMMIT[..8],
        manifest.version,
        manifest.build,
        manifest.commit.get(..8).unwrap_or(&manifest.commit),
    );
    ensure!(
        Some(manifest.platform.as_str()) == platform(),
        "The copilot runtime package is for {}",
        manifest.platform
    );
    let executable = directory.join(relative(&manifest.octos)?);
    let metadata =
        fs::symlink_metadata(&executable).context("The copilot runtime is incomplete")?;
    ensure!(metadata.is_file(), "The copilot runtime is incomplete");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            metadata.permissions().mode() & 0o100 != 0,
            "The copilot runtime cannot be run"
        );
    }
    Ok(Component { executable })
}

/// Where versions are installed: `apps/octos/runtime/`.
fn versions(base: &Path) -> PathBuf {
    base.join("runtime")
}

pub fn installed(base: &Path) -> Option<Component> {
    read_component(&versions(base).join(VERSION)).ok()
}

/// Serializes installs across app processes. The lock file stays in place so all contenders lock
/// the same file.
fn install_once(
    base: &Path,
    check: &impl Fn() -> Result<()>,
    install: impl FnOnce(&Stage) -> Result<Component>,
) -> Result<Component> {
    check()?;
    if let Some(component) = installed(base) {
        return Ok(component);
    }
    fs::create_dir_all(versions(base))?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(base.join("install.lock"))?;
    loop {
        check()?;
        match lock.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(100)),
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    if let Some(component) = installed(base) {
        return Ok(component);
    }
    install(&Stage::new(base)?)
}

/// Downloads, verifies, unpacks and activates the runtime.
pub fn install(
    base: &Path,
    source: &Source,
    asset: &Asset,
    check: impl Fn() -> Result<()>,
    progress: impl FnMut(u64, u64),
) -> Result<Component> {
    install_once(base, &check, |stage| {
        let archive = updates::download(
            source,
            asset,
            &stage.0.join("package.zip"),
            &check,
            progress,
        )?;
        activate(base, stage, archive, &check)
    })
}

/// Installs a package already on this computer. Development builds only: the caller vouches for
/// the file because there is no published digest.
pub fn install_local(
    base: &Path,
    package: &Path,
    check: impl Fn() -> Result<()>,
) -> Result<Component> {
    install_once(base, &check, |stage| {
        activate(base, stage, fs::File::open(package)?, &check)
    })
}

struct Stage(PathBuf);
impl Stage {
    fn new(base: &Path) -> Result<Self> {
        let path = versions(base).join(format!(".installing-{}", crate::config::model::new_id()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn activate(
    base: &Path,
    stage: &Stage,
    archive: fs::File,
    check: &impl Fn() -> Result<()>,
) -> Result<Component> {
    let unpacked = stage.0.join("package");
    unpack(archive, &unpacked, check)?;
    read_component(&unpacked)?;
    check()?;
    let target = versions(base).join(VERSION);
    if target.exists() {
        // Another build of this version, or a damaged one: replaced as a whole.
        fs::rename(&target, stage.0.join("replaced"))?;
    }
    fs::rename(&unpacked, &target)?;
    read_component(&target)
}

/// Deletes installed versions older than [`VERSION`]. Newer ones stay for the Arcnix that installed
/// them. The caller owns the copilot's lifecycle and has stopped its runtime, so no older version
/// is running.
pub fn remove_superseded(base: &Path) -> Result<()> {
    let current = Version::parse(VERSION).context("Invalid Octos version")?;
    let Ok(entries) = fs::read_dir(versions(base)) else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if Version::parse(&name).is_ok_and(|version| version < current) {
            // Moved aside first, so nothing sees a partly deleted version.
            let aside =
                versions(base).join(format!(".removing-{}", crate::config::model::new_id()));
            fs::rename(entry.path(), &aside)?;
            fs::remove_dir_all(aside)?;
        } else if name.starts_with(".removing-") {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

fn unpack(archive: fs::File, target: &Path, check: &impl Fn() -> Result<()>) -> Result<()> {
    let mut zip = zip::ZipArchive::new(archive).context("Invalid copilot runtime package")?;
    ensure!(
        zip.len() <= MAX_FILES,
        "The copilot runtime package has too many files"
    );
    fs::create_dir(target)?;
    let mut total = 0u64;
    for index in 0..zip.len() {
        check()?;
        let mut entry = zip.by_index(index)?;
        let path = target.join(relative(entry.name().trim_end_matches('/'))?);
        if entry.is_dir() {
            fs::create_dir_all(&path)?;
            continue;
        }
        ensure!(
            entry.is_file() && !entry.is_symlink(),
            "The copilot runtime package contains a link"
        );
        total = total.saturating_add(entry.size());
        ensure!(
            total <= MAX_UNPACKED,
            "The copilot runtime package is too large"
        );
        fs::create_dir_all(path.parent().context("Invalid package path")?)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let executable = entry.unix_mode().is_some_and(|mode| mode & 0o100 != 0);
            options.mode(if executable { 0o755 } else { 0o644 });
        }
        let mut file = options.open(&path)?;
        let size = entry.size();
        let copied = std::io::copy(&mut entry.by_ref().take(size + 1), &mut file)?;
        ensure!(copied == size, "The copilot runtime package is damaged");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn published_packages_match_this_build() {
        let tag = PACKAGES.rsplit('/').next().unwrap();
        assert_eq!(tag, format!("octos-{VERSION}-{BUILD}"));
        for (os, arch, name, file, size, digest) in PLATFORMS {
            assert!(
                PLATFORM_NAMES.contains(&(*os, *arch, *name)),
                "{os} {arch} {name}"
            );
            assert_eq!(*file, format!("{tag}-{name}.zip"));
            assert!(*size > 0 && *size <= updates::MAX_ASSET);
            assert!(updates::valid_digest(digest), "{digest}");
        }
    }

    /// Release `octos-2.1.0-1` (Dec 19, 2026): only macOS ARM64 is published. Its zip was checked
    /// against the release's SHA256SUMS and arcnix-pin.txt, GitHub's asset digest and the dry
    /// run's package. No other platform is pinned before its package is published.
    #[test]
    fn only_the_published_macos_arm64_package_is_pinned() {
        assert_eq!(
            PACKAGES,
            "https://github.com/arcnix-org/octos-build/releases/download/octos-2.1.0-1"
        );
        assert_eq!(
            PLATFORMS,
            [(
                "macos",
                "aarch64",
                "macos-arm64",
                "octos-2.1.0-1-macos-arm64.zip",
                52585127,
                "0b8869ea73e5f168c71fd43cd92dcffe419d2c9ac3d284aeda793ecfb8913057",
            )]
        );
        let published = super::package();
        if platform() == Some("macos-arm64") {
            let asset = published.expect("pinned");
            assert_eq!(
                asset.url,
                format!("{PACKAGES}/octos-2.1.0-1-macos-arm64.zip")
            );
            assert_eq!(asset.size, 52585127);
        } else {
            // Windows x64 and the rest: nothing to download until a package is published.
            assert!(published.is_none());
        }
    }

    /// The pinned package as Arcnix installs it: downloaded from the release, size and SHA-256
    /// checked, unpacked under `runtime/2.1.0/`, and its executable reports the pinned commit.
    /// Release-candidate check on macOS ARM64; it needs network access to GitHub.
    #[test]
    #[ignore = "downloads the published package from GitHub"]
    fn the_published_package_downloads_installs_and_runs() {
        let asset = super::package().expect("a package is published for this platform");
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().join("octos");
        let mut last = 0;
        let component = install(
            &base,
            &Source::github(),
            &asset,
            || Ok(()),
            |done, total| {
                assert_eq!(total, asset.size);
                last = done;
            },
        )
        .unwrap();
        assert_eq!(last, asset.size);
        assert_eq!(installed(&base).as_ref(), Some(&component));
        assert_eq!(
            names(&base.join("runtime").join(VERSION)),
            [
                "LICENSE",
                "THIRD-PARTY-LICENSES.txt",
                "bin",
                "component.json"
            ]
        );
        let output = std::process::Command::new(component.executable())
            .arg("--version")
            .env_clear()
            .output()
            .unwrap();
        let version = String::from_utf8(output.stdout).unwrap();
        assert!(
            version.starts_with(&format!("octos {VERSION} ({}", &COMMIT[..7])),
            "{version}"
        );
    }

    fn manifest(version: &str, commit: &str, build: u32, platform: &str, octos: &str) -> String {
        serde_json::json!({"version": version, "commit": commit, "build": build,
            "platform": platform, "octos": octos})
        .to_string()
    }

    fn current() -> String {
        manifest(VERSION, COMMIT, BUILD, platform().unwrap(), "bin/octos")
    }

    fn package(directory: &Path, entries: &[(&str, &str)]) -> PathBuf {
        let path = directory.join("package.zip");
        let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        for (name, content) in entries {
            let mode = if *name == "bin/octos" { 0o755 } else { 0o644 };
            zip.start_file(
                *name,
                zip::write::SimpleFileOptions::default().unix_permissions(mode),
            )
            .unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        path
    }

    const FILES: [(&str, &str); 3] = [
        ("bin/octos", "#!/bin/sh\n"),
        ("LICENSE", "Apache License"),
        ("THIRD-PARTY-LICENSES.txt", ""),
    ];

    fn install_entries(entries: &[(&str, &str)]) -> (tempfile::TempDir, Result<Component>) {
        let directory = tempfile::tempdir().unwrap();
        let package = package(directory.path(), entries);
        let result = install_local(&directory.path().join("octos"), &package, || Ok(()));
        (directory, result)
    }

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn installs_the_pinned_build_under_runtime_and_removes_its_staging_folder() {
        let manifest = current();
        let mut entries = vec![(MANIFEST, manifest.as_str())];
        entries.extend(FILES);
        let (directory, result) = install_entries(&entries);
        let component = result.unwrap();
        let base = directory.path().join("octos");
        assert_eq!(installed(&base), Some(component.clone()));
        assert_eq!(
            component.executable(),
            base.join("runtime").join(VERSION).join("bin/octos")
        );
        assert_eq!(names(&base), ["install.lock", "runtime"]);
        assert_eq!(names(&base.join("runtime")), [VERSION]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode();
            assert_ne!(mode(component.executable()) & 0o100, 0);
            assert_eq!(
                mode(&base.join("runtime").join(VERSION).join("LICENSE")) & 0o111,
                0
            );
        }
        // Installed once, the package is not read again.
        fs::remove_file(directory.path().join("package.zip")).unwrap();
        let again = install_local(&base, &directory.path().join("package.zip"), || Ok(()));
        assert_eq!(again.unwrap(), component);
    }

    #[test]
    fn refuses_another_build_platform_or_an_incomplete_or_escaping_package() {
        let other_platform = PLATFORM_NAMES
            .iter()
            .map(|(.., name)| *name)
            .find(|name| Some(*name) != platform())
            .unwrap();
        let refused = [
            manifest("2.0.9", COMMIT, BUILD, platform().unwrap(), "bin/octos"),
            manifest(
                VERSION,
                &"0".repeat(40),
                BUILD,
                platform().unwrap(),
                "bin/octos",
            ),
            manifest(VERSION, COMMIT, BUILD + 1, platform().unwrap(), "bin/octos"),
            manifest(VERSION, COMMIT, BUILD, other_platform, "bin/octos"),
            manifest(VERSION, COMMIT, BUILD, platform().unwrap(), "../octos"),
            manifest(VERSION, COMMIT, BUILD, platform().unwrap(), "bin/missing"),
            serde_json::json!({"version": VERSION, "commit": COMMIT, "build": BUILD,
                "platform": platform().unwrap(), "octos": "bin/octos", "extra": true})
            .to_string(),
        ];
        let current = current();
        let mut cases: Vec<(String, Vec<(&str, &str)>)> = refused
            .iter()
            .map(|manifest| (manifest.clone(), FILES.to_vec()))
            .collect();
        cases.push((
            current.clone(),
            [("../escaped", "")].into_iter().chain(FILES).collect(),
        ));
        cases.push((
            current.clone(),
            [("/absolute", "")].into_iter().chain(FILES).collect(),
        ));
        for (manifest, files) in &cases {
            let mut entries = vec![(MANIFEST, manifest.as_str())];
            entries.extend(files.iter().copied());
            let (directory, result) = install_entries(&entries);
            assert!(result.is_err(), "{manifest} {files:?}");
            let base = directory.path().join("octos");
            assert!(installed(&base).is_none());
            assert!(!directory.path().join("escaped").exists());
            assert_eq!(names(&base.join("runtime")), Vec::<String>::new());
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_executable_that_cannot_run_is_refused() {
        let manifest = current();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("package.zip");
        let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        for (name, content) in [(MANIFEST, manifest.as_str()), ("bin/octos", "")] {
            zip.start_file(
                name,
                zip::write::SimpleFileOptions::default().unix_permissions(0o644),
            )
            .unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        let error = install_local(&directory.path().join("octos"), &path, || Ok(())).unwrap_err();
        assert!(error.to_string().contains("cannot be run"), "{error}");
    }

    #[test]
    fn another_build_of_this_version_is_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().join("octos");
        let old = versions(&base).join(VERSION);
        fs::create_dir_all(old.join("bin")).unwrap();
        fs::write(
            old.join(MANIFEST),
            manifest(VERSION, COMMIT, BUILD + 1, platform().unwrap(), "bin/octos"),
        )
        .unwrap();
        assert!(installed(&base).is_none());
        let manifest = current();
        let mut entries = vec![(MANIFEST, manifest.as_str())];
        entries.extend(FILES);
        let package = package(directory.path(), &entries);
        let component = install_local(&base, &package, || Ok(())).unwrap();
        assert_eq!(installed(&base), Some(component));
        assert_eq!(names(&versions(&base)), [VERSION]);
    }

    #[test]
    fn older_versions_go_and_newer_ones_stay() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().join("octos");
        for name in [
            VERSION,
            "2.0.9",
            "1.9.0",
            "2.1.1",
            "9.0.0",
            ".removing-old",
            "notes",
        ] {
            fs::create_dir_all(versions(&base).join(name)).unwrap();
        }
        fs::write(versions(&base).join("1.0.0"), "a file, not a version").unwrap();
        remove_superseded(&base).unwrap();
        assert_eq!(
            names(&versions(&base)),
            ["1.0.0", VERSION, "2.1.1", "9.0.0", "notes"]
        );
        remove_superseded(&directory.path().join("missing")).unwrap();
    }

    #[test]
    fn a_cancelled_install_leaves_nothing() {
        let manifest = current();
        let mut entries = vec![(MANIFEST, manifest.as_str())];
        entries.extend(FILES);
        let directory = tempfile::tempdir().unwrap();
        let package = package(directory.path(), &entries);
        let base = directory.path().join("octos");
        let calls = std::cell::Cell::new(0);
        let error = install_local(&base, &package, || {
            calls.set(calls.get() + 1);
            if calls.get() > 3 {
                anyhow::bail!("Cancelled");
            }
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "Cancelled");
        assert!(installed(&base).is_none());
        assert_eq!(names(&versions(&base)), Vec::<String>::new());
    }
}
