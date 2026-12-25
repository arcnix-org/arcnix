use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use crate::{python, run};

pub const TAG: &str = concat!("v", env!("CARGO_PKG_VERSION"));

pub fn validate(tag: &str) -> Result<()> {
    ensure!(tag == TAG, "expected workspace tag {TAG}, got {tag}");
    python(&["tools/check_release.py", tag])
}

pub fn tests() -> Result<()> {
    python(&[
        "-m",
        "unittest",
        "discover",
        "-s",
        "tools",
        "-p",
        "test_*release*.py",
    ])
}

fn read_line(program: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("could not start {program}"))?;
    ensure!(
        output.status.success(),
        "{program} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn options<'a>(host: &'a str, args: &[&'a str]) -> Result<(&'a str, &'a str)> {
    let mut target = None;
    let mut tag = None;
    for pair in args.chunks(2) {
        match pair {
            ["--target", value] if target.is_none() => target = Some(*value),
            ["--tag", value] if tag.is_none() => tag = Some(*value),
            _ => bail!("expected [--target TRIPLE] [--tag TAG]"),
        }
    }
    let target = target.unwrap_or(host);
    ensure!(
        target == host,
        "native packaging requires {host}, got {target}"
    );
    Ok((target, tag.unwrap_or(TAG)))
}

/// Both native builds and release tests use the same feature selection as the packager.
pub fn cargo(command: &[&str], target: &str) -> Result<()> {
    let features = read_line(
        if cfg!(windows) { "python" } else { "python3" },
        &["tools/release_targets.py", "--features", target],
    )?;
    let mut args = command.to_vec();
    args.extend(["--locked", "--target", target]);
    if !features.is_empty() {
        args.extend(["--features", &features]);
    }
    run("cargo", &args)
}

pub fn native(action: &str, args: &[&str]) -> Result<()> {
    let host = read_line("rustc", &["--print", "host-tuple"])?;
    let (target, tag) = options(&host, args)?;
    validate(tag)?;
    if action == "smoke" {
        return python(&["tools/release_artifacts.py", "smoke", target, tag]);
    }
    python(&["tools/release_artifacts.py", "preflight", target])?;
    cargo(
        &["build", "--release", "-p", "arcnix", "--bin", "arcnix"],
        target,
    )?;
    python(&["tools/package_release.py", "--target", target, "--tag", tag])
}

pub fn dist() -> Result<()> {
    validate(TAG)?;
    let commit = read_line("git", &["rev-parse", "HEAD"])?;
    python(&["tools/release_artifacts.py", "dist", TAG, &commit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_defaults_and_explicit_matrix_inputs() {
        assert_eq!(options("host", &[]).unwrap(), ("host", TAG));
        assert_eq!(
            options("host", &["--tag", TAG, "--target", "host"]).unwrap(),
            ("host", TAG)
        );
    }

    #[test]
    fn reject_cross_packaging_or_ambiguous_arguments() {
        for args in [
            &["--target", "other"][..],
            &["--tag"],
            &["--tag", TAG, "--tag", TAG],
            &["--unknown", "x"],
        ] {
            assert!(options("host", args).is_err());
        }
        assert!(validate("refs/heads/main").is_err());
    }
}
