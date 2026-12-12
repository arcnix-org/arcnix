use anyhow::{Result, ensure};

use crate::automation::operations::Snippet;
use crate::automation::scripts::Template;
use crate::connection::remote::RemoteSession;
use crate::software::packages::{self, PackageManager, SystemEnvironment};

pub const SCRIPT_ID: &str = "builtin:system-update";

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub environment: SystemEnvironment,
    pub provider: Option<Provider>,
    pub archives: Vec<String>,
    pub archive_notice: &'static str,
    pub hosted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Debian,
    Ubuntu,
    Arch,
    Fedora,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Upgrade,
    Official,
    Tsinghua,
}

impl Operation {
    pub fn label(self) -> &'static str {
        match self {
            Self::Upgrade => "Update installed packages",
            Self::Official => "Use official archive",
            Self::Tsinghua => "Use Tsinghua mirror",
        }
    }
}

impl Provider {
    fn id(self) -> &'static str {
        match self {
            Self::Debian => "debian",
            Self::Ubuntu => "ubuntu",
            Self::Arch => "arch",
            Self::Fedora => "fedora",
        }
    }

    pub fn apt(self) -> bool {
        matches!(self, Self::Debian | Self::Ubuntu)
    }
}

fn mirror_command(provider: Provider, choice: &str) -> String {
    let helper = include_str!("apt_mirror.py").replace("\r\n", "\n");
    format!(
        "python3 -I - {} {choice} <<'ARCNIX_PY'\n{helper}\nARCNIX_PY",
        provider.id()
    )
}

pub fn read(remote: &RemoteSession) -> Result<Snapshot> {
    remote.require_linux_capability("Software Update")?;
    let environment = packages::detect(remote)?;
    let provider = match (environment.os_id.as_str(), environment.manager) {
        ("debian", PackageManager::Apt) => Some(Provider::Debian),
        ("ubuntu", PackageManager::Apt) => Some(Provider::Ubuntu),
        ("arch", PackageManager::Pacman) => Some(Provider::Arch),
        ("fedora", PackageManager::Dnf)
            if remote.exec("test ! -e /run/ostree-booted")?.exit_code == 0 =>
        {
            Some(Provider::Fedora)
        }
        _ => None,
    };
    let mut archives = Vec::new();
    let mut archive_notice = "No single supported main archive file was found.";
    if let Some(apt) = provider.filter(|p| p.apt()) {
        let output = remote.exec(&mirror_command(apt, "inspect"))?;
        if output.exit_code == 0 {
            archives = serde_json::from_str(&output.stdout)?;
        } else if output.exit_code == 127 {
            archive_notice = "Install Python 3 on the server to switch APT mirrors.";
        } else {
            archive_notice = "Could not read the APT source configuration.";
        }
    }
    let hosted = provider.is_some() && crate::automation::remote_tasks::preflight(remote).is_ok();
    Ok(Snapshot {
        environment,
        provider,
        archives,
        archive_notice,
        hosted,
    })
}

/// APT reports a separate percentage for acquisition and installation.
pub fn apt_progress(output: &str) -> Option<(f64, &str)> {
    output.lines().rev().find_map(|line| {
        let mut fields = line.splitn(4, ':');
        match fields.next()? {
            "dlstatus" | "pmstatus" => (),
            _ => return None,
        }
        let _package_or_count = fields.next()?;
        let percent = fields.next()?;
        let tail = fields.next()?;
        // A multiarch package identifier may include an architecture suffix.
        let (percent, description) = if let Ok(value) = percent.parse::<f64>() {
            (value, tail)
        } else {
            let (value, description) = tail.split_once(':')?;
            (value.parse().ok()?, description)
        };
        (0.0..=100.0)
            .contains(&percent)
            .then_some((percent, description))
    })
}

pub fn template(snapshot: &Snapshot, operation: Operation) -> Result<Template> {
    let provider = snapshot
        .provider
        .ok_or_else(|| anyhow::anyhow!("Unsupported distribution"))?;
    ensure!(
        snapshot.hosted && (snapshot.environment.is_root || snapshot.environment.sudo_available),
        "Administrator access and server-owned jobs are required"
    );
    let program = match operation {
        Operation::Upgrade => match provider {
            Provider::Debian | Provider::Ubuntu => concat!(
                "apt-get -o APT::Update::Error-Mode=any -o APT::Status-Fd=1 update\n",
                "DEBIAN_FRONTEND=noninteractive apt-get -o APT::Status-Fd=1 ",
                "-o Dpkg::Options::=--force-confold --with-new-pkgs --no-remove -y upgrade"
            ),
            Provider::Arch => "pacman --noconfirm -Syu",
            Provider::Fedora => "test ! -e /run/ostree-booted\ndnf --refresh -y upgrade",
        }
        .to_owned(),
        Operation::Official | Operation::Tsinghua => {
            ensure!(
                provider.apt() && !snapshot.archives.is_empty(),
                "No supported archive found"
            );
            mirror_command(
                provider,
                if operation == Operation::Official {
                    "official"
                } else {
                    "tuna"
                },
            )
        }
    };
    let snippet = Snippet {
        parameters: vec![],
        id: SCRIPT_ID.into(),
        name: operation.label().into(),
        description: snapshot.environment.distribution.clone(),
        command: format!(
            "set -eu\n. /etc/os-release\ntest \"$ID\" = {}\n{program}",
            provider.id()
        ),
        administrator: true,
    };
    snippet.validate()?;
    Ok(Template::custom(snippet))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_latest_valid_apt_phase() {
        let output = "dlstatus:2:99.5:Downloading\npmstatus:libc6:amd64:10:Unpacking: libc6\npmstatus:x:NaN:invalid";
        assert_eq!(apt_progress(output), Some((10.0, "Unpacking: libc6")));
        assert_eq!(apt_progress("dlstatus:1:101:invalid"), None);
        assert_eq!(apt_progress("Running transaction"), None);
    }

    #[test]
    fn reviewed_tasks_render_without_user_parameters() -> Result<()> {
        for provider in [
            Provider::Debian,
            Provider::Ubuntu,
            Provider::Arch,
            Provider::Fedora,
        ] {
            let snapshot = Snapshot {
                environment: SystemEnvironment {
                    distribution: provider.id().into(),
                    os_id: provider.id().into(),
                    os_version: String::new(),
                    architecture: String::new(),
                    manager: match provider {
                        Provider::Debian | Provider::Ubuntu => PackageManager::Apt,
                        Provider::Arch => PackageManager::Pacman,
                        Provider::Fedora => PackageManager::Dnf,
                    },
                    is_root: true,
                    sudo_available: false,
                },
                provider: Some(provider),
                archives: vec!["https://deb.debian.org/debian".into()],
                archive_notice: "",
                hosted: true,
            };
            for operation in [Operation::Upgrade, Operation::Official, Operation::Tsinghua] {
                let task = template(&snapshot, operation);
                if operation != Operation::Upgrade && !provider.apt() {
                    assert!(task.is_err());
                    continue;
                }
                let task = task?;
                let rendered = task.render(&Default::default())?;
                assert_eq!(rendered.command, task.snippet.command);
                assert!(rendered.administrator);
            }
        }
        Ok(())
    }
}
