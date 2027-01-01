use std::env;
use std::path::Path;
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail, ensure};

mod release;

const HELP: &str = "\
Usage: cargo xtask <task>

  check                  Run fmt, clippy, test and doc
  fmt                    Check formatting with the pinned nightly
  clippy                 Lint all workspace targets
  test [--target TRIPLE] Test the workspace
  test-native            Test the Windows native desktop
  doc                    Check core documentation
  ci                     Run tools and check (portable subset of CI)
  tools                  Test release scripts and editor requests, plus Linux helpers on Linux
  e2e                    Run the Linux loopback SFTP scenarios (requires Paramiko and jq)
  build                  Build the debug desktop binary
  release-check [TAG]    Validate a release tag and run publisher tests
  release-test --target TRIPLE
                         Test the workspace with the release features
  matrix                 Print the release matrix as JSON
  package [--target TRIPLE] [--tag TAG]
                         Build and package the native release into dist/
  smoke [--target TRIPLE] [--tag TAG]
                         Verify the native package (Windows installs and uninstalls both scopes!)
  dist                   Generate manifest and SHA256SUMS for all packages at HEAD, offline

Release defaults are the Rust host and workspace version. No task publishes assets.";

fn run(program: &str, args: &[&str]) -> Result<()> {
    eprintln!("+ {program} {}", args.join(" "));
    let status = Command::new(program)
        .args(args)
        .status()
        .with_context(|| format!("could not start {program}"))?;
    ensure!(
        status.success(),
        "{program} {} failed ({status})",
        args.join(" ")
    );
    Ok(())
}

fn python(args: &[&str]) -> Result<()> {
    run(if cfg!(windows) { "python" } else { "python3" }, args)
}

fn workspace_tests(target: Option<&str>) -> Result<()> {
    let mut args = vec!["test", "--workspace", "--locked"];
    if let Some(target) = target {
        args.extend(["--target", target]);
    }
    run("cargo", &args)
}

fn tools() -> Result<()> {
    python(&[
        "-m",
        "py_compile",
        "tools/check_release.py",
        "tools/package_release.py",
    ])?;
    release::tests()?;
    if cfg!(target_os = "linux") {
        python(&["tools/redis_e2e_verify.py", "--helper-only"])?;
        python(&["tools/file_helper_check.py"])?;
        python(&["-B", "tools/apt_mirror_test.py"])?;
    }
    for script in ["glitty.js", "terminal.js", "devet-events.js"] {
        run(
            "node",
            &["--check", &format!("crates/arcnix/assets/{script}")],
        )?;
    }
    Ok(())
}

fn task(args: &[&str]) -> Result<()> {
    match args {
        [] | ["--help" | "-h" | "help"] => println!("{HELP}"),
        ["check"] => {
            for step in ["fmt", "clippy", "test", "doc"] {
                task(&[step])?;
            }
        }
        ["fmt"] => run(
            "cargo",
            &["+nightly-2026-11-04", "fmt", "--all", "--", "--check"],
        )?,
        ["clippy"] => run(
            "cargo",
            &[
                "clippy",
                "--workspace",
                "--all-targets",
                "--locked",
                "--",
                "-D",
                "warnings",
            ],
        )?,
        ["test"] => workspace_tests(None)?,
        ["test-native"] => {
            ensure!(cfg!(windows), "test-native requires a Windows host");
            run(
                "cargo",
                &[
                    "test",
                    "--locked",
                    "-p",
                    "arcnix",
                    "--bin",
                    "arcnix",
                    "--features",
                    "native-desktop",
                ],
            )?;
        }
        ["test", "--target", target] if !target.starts_with('-') && !target.is_empty() => {
            workspace_tests(Some(target))?
        }
        ["doc"] => run(
            "cargo",
            &["doc", "-p", "arcnix-core", "--no-deps", "--locked"],
        )?,
        ["ci"] => {
            tools()?;
            task(&["check"])?;
        }
        ["tools"] => tools()?,
        ["e2e"] if cfg!(target_os = "linux") => run("bash", &["tools/sftp_e2e.sh"])?,
        ["e2e"] => bail!("loopback SFTP requires Linux"),
        ["build"] => run(
            "cargo",
            &["build", "--locked", "-p", "arcnix", "--bin", "arcnix"],
        )?,
        ["release-check", tags @ ..] if tags.len() <= 1 => {
            release::validate(tags.first().copied().unwrap_or(release::TAG))?;
            release::tests()?;
        }
        ["release-test", "--target", target] => release::cargo(&["test", "--workspace"], target)?,
        ["matrix"] => python(&["tools/release_targets.py"])?,
        [action @ ("package" | "smoke"), opts @ ..] => release::native(action, opts)?,
        ["dist"] => release::dist()?,
        _ => bail!("invalid arguments: {}\n\n{HELP}", args.join(" ")),
    }
    Ok(())
}

fn execute() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    env::set_current_dir(root).context("cannot enter workspace root")?;
    let args: Vec<_> = env::args().skip(1).collect();
    task(&args.iter().map(String::as_str).collect::<Vec<_>>())
}

fn main() -> ExitCode {
    match execute() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("xtask: {error:#}");
            ExitCode::FAILURE
        }
    }
}
