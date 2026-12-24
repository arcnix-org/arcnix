"""Package a native release binary using Cargo's actual target directory."""
import argparse
import json
from pathlib import Path
import plistlib
import shutil
import subprocess
import tarfile
import tempfile
import zipfile
from libmpv_runtime import stage as stage_libmpv
from release_targets import BY_TRIPLE


ROOT = Path(__file__).resolve().parents[1]


def macos_bundle(binary, directory, version):
    bundle = directory / "Arcnix.app"
    contents = bundle / "Contents"
    executable = contents / "MacOS" / "arcnix"
    resources = contents / "Resources"
    executable.parent.mkdir(parents=True)
    resources.mkdir()
    shutil.copy2(binary, executable)
    executable.chmod(0o755)
    with (contents / "Info.plist").open("wb") as stream:
        plistlib.dump({
            "CFBundleIdentifier": "com.taidge.arcnix",
            "CFBundleName": "Arcnix",
            "CFBundleDisplayName": "Arcnix",
            "CFBundleExecutable": "arcnix",
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": version.split("-")[0],
            "CFBundleVersion": version.split("-")[0],
            "CFBundleIconFile": "arcnix.icns",
            "LSMinimumSystemVersion": "13.0",
            "NSAppleEventsUsageDescription":
                "A command you run in Arcnix's terminal, or opening the Trash, controls another app.",
            "NSHighResolutionCapable": True,
            "NSPrincipalClass": "NSApplication",
        }, stream)
    iconset = directory / "arcnix.iconset"
    iconset.mkdir()
    source = ROOT / "crates/arcnix/assets/arcnix.png"
    for size in (16, 32, 128, 256, 512):
        for scale in (1, 2):
            pixels = size * scale
            if pixels > 512:
                continue
            suffix = "@2x" if scale == 2 else ""
            image = iconset / f"icon_{size}x{size}{suffix}.png"
            subprocess.run(
                ["sips", "-z", str(pixels), str(pixels), str(source), "--out", str(image)],
                check=True, stdout=subprocess.DEVNULL,
            )
    subprocess.run(
        ["iconutil", "-c", "icns", str(iconset), "-o", str(resources / "arcnix.icns")],
        check=True,
    )
    # The iconset is a build intermediate, outside the application bundle.
    # The hardened runtime keeps other programs of the same user from running their code inside
    # Arcnix, where they could use what the Keychain allows Arcnix. No entitlement weakens it.
    subprocess.run([
        "codesign", "--force", "--sign", "-", "--options", "runtime",
        "--entitlements", str(ROOT / "packaging/macos/entitlements.plist"), str(bundle),
    ], check=True)
    return bundle


def check_features(binary, row):
    """The binary itself says what it was built with, so a wrong build is never packaged."""
    found = subprocess.run([str(binary), "--build-features"], check=True, stdout=subprocess.PIPE, text=True)
    if found.stdout.split() != sorted(row.features):
        raise SystemExit(f"{row.platform} releases are built with {sorted(row.features)}, "
                         f"not with {found.stdout.split()}")


def archive_permissions(info):
    info.mode = 0o755 if info.isdir() or info.name.endswith("/arcnix") else 0o644
    return info


def macos_disk_image(staging, archive):
    (staging / "Applications").symlink_to("/Applications", target_is_directory=True)
    with tempfile.TemporaryDirectory(prefix=".arcnix-dmg-", dir=archive.parent) as temporary:
        image = Path(temporary) / archive.name
        subprocess.run([
            "hdiutil", "create", "-volname", "Arcnix", "-fs", "HFS+",
            "-format", "UDZO", "-srcfolder", str(staging), str(image),
        ], check=True)
        image.replace(archive)


def windows_installer(staging, output, installer, version):
    compiler = shutil.which("ISCC.exe")
    if not compiler:
        raise SystemExit("Windows packaging requires Inno Setup (ISCC.exe on PATH).")
    file_version = version.split("+", 1)[0].split("-", 1)[0]
    subprocess.run([
        compiler,
        f"/DStage={staging}",
        f"/DAppVersion={version}",
        f"/DFileVersion={file_version}",
        f"/O{output}",
        f"/F{Path(installer).stem}",
        str(ROOT / "packaging/windows/arcnix.iss"),
    ], check=True)


def package(binary, target, tag, output, version):
    row = BY_TRIPLE[target]
    check_features(binary, row)
    platform = row.platform
    stem = f"arcnix-{tag}-{platform}"
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="arcnix-package-") as temporary:
        directory = Path(temporary)
        staging = directory / stem
        staging.mkdir()
        if target.endswith("-apple-darwin"):
            bundle = macos_bundle(binary, directory, version)
            shutil.move(str(bundle), staging / bundle.name)
        else:
            executable = staging / binary.name
            shutil.copy2(binary, executable)
            executable.chmod(0o755)
        for name in ("LICENSE", "README.md", "README.zh-CN.md"):
            shutil.copy2(ROOT / name, staging / name)
        vendor = ROOT / "crates/arcnix/assets/vendor"
        for name in ("xterm", "addon-fit", "phosphor"):
            licenses = staging / "LICENSES" / name
            licenses.mkdir(parents=True)
            shutil.copy2(vendor / name / "LICENSE", licenses / "LICENSE")
        shutil.copytree(vendor / "workbench", staging / "LICENSES/workbench",
                        ignore=shutil.ignore_patterns("workbench.gz"))
        shutil.copy2(vendor / "README.md", staging / "LICENSES/README.md")
        if target.endswith("-apple-darwin"):
            archive = output / row.filename(tag, "disk-image")
            macos_disk_image(staging, archive)
        elif "installer" in row.kinds:
            stage_libmpv(staging)
            # All Windows distributions use the identical self-contained executable.
            # ZIP supports a PE prefix, so the normal updater can replace one file.
            with zipfile.ZipFile(executable, "a", zipfile.ZIP_DEFLATED) as payload:
                for member in ("libmpv-2.dll", "LICENSES/libmpv/LICENSE.LGPL", "LICENSES/libmpv/SOURCE.txt"):
                    payload.write(staging / member, member)
            (staging / "libmpv-2.dll").unlink()
            windows_installer(staging, output, row.filename(tag, "installer"), version)
            archive = output / row.filename(tag, "portable")
            with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as stream:
                for path in sorted(staging.rglob("*")):
                    if path.is_file():
                        stream.write(path, path.relative_to(directory).as_posix())
        else:
            archive = output / row.filename(tag, "tarball")
            with tarfile.open(archive, "w:gz") as stream:
                stream.add(staging, arcname=stem, filter=archive_permissions)
    return archive


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", choices=BY_TRIPLE, required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--output", type=Path, default=ROOT / "dist")
    args = parser.parse_args()
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
        cwd=ROOT, text=True,
    ))
    version = next(item["version"] for item in metadata["packages"] if item["name"] == "arcnix")
    if args.tag != f"v{version}":
        parser.error(f"Tag {args.tag} does not match arcnix version {version}")
    name = "arcnix.exe" if "installer" in BY_TRIPLE[args.target].kinds else "arcnix"
    binary = Path(metadata["target_directory"]) / args.target / "release" / name
    if not binary.is_file():
        parser.error(f"Release binary not found: {binary}")
    print(package(binary, args.target, args.tag, args.output.resolve(), version))


if __name__ == "__main__":
    main()
