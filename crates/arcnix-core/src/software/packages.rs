//! Typed, noninteractive APT operations. Only a confirmed plan may be executed.
use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, bail, ensure};

use crate::connection::remote::RemoteSession;

pub const SEARCH_LIMIT: usize = 200;
pub const INSTALLED_LIMIT: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageManager {
    Apt,
    Dnf,
    Yum,
    Zypper,
    Apk,
    Pacman,
    Homebrew,
    WinGet,
    Unknown,
}
impl PackageManager {
    pub fn label(self) -> &'static str {
        match self {
            Self::Apt => "APT",
            Self::Dnf => "DNF",
            Self::Yum => "YUM",
            Self::Zypper => "Zypper",
            Self::Apk => "APK",
            Self::Pacman => "Pacman",
            Self::Homebrew => "Homebrew",
            Self::WinGet => "WinGet",
            Self::Unknown => "未识别",
        }
    }
    pub fn supported(self) -> bool {
        self == Self::Apt
    }

    pub fn uses_native_terminal(self) -> bool {
        matches!(self, Self::Homebrew | Self::WinGet)
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemEnvironment {
    pub distribution: String,
    pub os_id: String,
    pub os_version: String,
    pub architecture: String,
    pub manager: PackageManager,
    pub is_root: bool,
    pub sudo_available: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub name: String,
    pub version: String,
    pub summary: String,
    pub installed: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageAction {
    Install(Vec<String>),
    RefreshIndex,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackagePlan {
    pub action: PackageAction,
    pub command: String,
    pub preview: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Execution {
    pub command: String,
    pub use_stdin_password: bool,
}

pub const DETECT_COMMAND: &str = "# arcnix:packages:detect\nprintf 'ARCNIX_OS_BEGIN\\n'; cat /etc/os-release 2>/dev/null; printf '\\nARCNIX_OS_END\\nARCNIX_MANAGER\\t'; if command -v apt-get >/dev/null 2>&1 && command -v apt-cache >/dev/null 2>&1 && command -v dpkg-query >/dev/null 2>&1; then printf 'apt\\n'; elif command -v dnf >/dev/null 2>&1; then printf 'dnf\\n'; elif command -v yum >/dev/null 2>&1; then printf 'yum\\n'; elif command -v zypper >/dev/null 2>&1; then printf 'zypper\\n'; elif command -v apk >/dev/null 2>&1; then printf 'apk\\n'; elif command -v pacman >/dev/null 2>&1; then printf 'pacman\\n'; else printf 'unknown\\n'; fi; printf 'ARCNIX_UID\\t'; id -u; printf 'ARCNIX_SUDO\\t'; if command -v sudo >/dev/null 2>&1; then printf '1\\n'; else printf '0\\n'; fi; printf 'ARCNIX_ARCH\\t'; dpkg --print-architecture 2>/dev/null || printf '\\n'";
pub const INSTALLED_COMMAND: &str = "# arcnix:packages:installed\nLC_ALL=C dpkg-query -W -f='${binary:Package}\\t${Version}\\t${db:Status-Abbrev}\\t${binary:Summary}\\n'";

fn output(session: &RemoteSession, command: &str) -> Result<String> {
    let result = session.exec(command)?;
    ensure!(
        result.exit_code == 0,
        "远程命令失败（退出码 {}）：{}{}",
        result.exit_code,
        result.stdout.trim(),
        result.stderr.trim()
    );
    Ok(result.stdout)
}
fn require_apt(env: &SystemEnvironment) -> Result<()> {
    ensure!(
        env.manager.supported(),
        "已识别 {}，当前版本仅支持 Debian/Ubuntu 的 APT 操作",
        env.manager.label()
    );
    Ok(())
}
pub fn detect(session: &RemoteSession) -> Result<SystemEnvironment> {
    parse_environment(&output(session, DETECT_COMMAND)?)
}
pub fn parse_environment(text: &str) -> Result<SystemEnvironment> {
    let (_, rest) = text
        .split_once("ARCNIX_OS_BEGIN\n")
        .context("服务器系统识别输出不完整")?;
    let (os, fields) = rest
        .split_once("ARCNIX_OS_END\n")
        .context("服务器系统识别输出不完整")?;
    let get = |key: &str| {
        fields
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .context("服务器系统识别缺少字段")
    };
    let manager = match get("ARCNIX_MANAGER\t")? {
        "apt" => PackageManager::Apt,
        "dnf" => PackageManager::Dnf,
        "yum" => PackageManager::Yum,
        "zypper" => PackageManager::Zypper,
        "apk" => PackageManager::Apk,
        "pacman" => PackageManager::Pacman,
        _ => PackageManager::Unknown,
    };
    let uid: u32 = get("ARCNIX_UID\t")?.parse().context("服务器用户编号无效")?;
    let sudo_available = match get("ARCNIX_SUDO\t")? {
        "1" => true,
        "0" => false,
        _ => bail!("sudo 识别结果无效"),
    };
    let distribution = os
        .lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="))
        .unwrap_or("Linux（发行版未知）")
        .trim_matches(['\"', '\''])
        .chars()
        .filter(|c| !c.is_control())
        .take(256)
        .collect();
    let os_value = |key: &str| {
        os.lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap_or("")
            .trim_matches(['\"', '\''])
            .chars()
            .take(64)
            .collect::<String>()
    };
    let architecture = fields
        .lines()
        .find_map(|line| line.strip_prefix("ARCNIX_ARCH\t"))
        .unwrap_or("")
        .chars()
        .take(64)
        .collect();
    Ok(SystemEnvironment {
        distribution,
        os_id: os_value("ID="),
        os_version: os_value("VERSION_ID="),
        architecture,
        manager,
        is_root: uid == 0,
        sudo_available,
    })
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
pub fn validate_package(name: &str) -> Result<()> {
    ensure!(
        name.len() >= 2 && name.len() <= 128 && name.is_ascii(),
        "软件包名称须为 2–128 个 ASCII 字符"
    );
    let mut parts = name.split(':');
    let base = parts.next().unwrap_or("");
    ensure!(
        base.len() >= 2
            && base
                .as_bytes()
                .first()
                .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && base
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"+.-".contains(&c))
            && !base.ends_with('-'),
        "软件包名称无效；不接受选项、路径、版本表达式或移除后缀"
    );
    if let Some(arch) = parts.next() {
        ensure!(
            !arch.is_empty()
                && arch
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                && parts.next().is_none(),
            "软件包架构无效"
        );
    }
    Ok(())
}
fn normalize_names(names: &[String]) -> Result<Vec<String>> {
    ensure!(
        !names.is_empty() && names.len() <= 20,
        "每次请选择 1–20 个软件包"
    );
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for name in names {
        validate_package(name)?;
        if seen.insert(name.clone()) {
            result.push(name.clone());
        }
    }
    Ok(result)
}
fn args(names: &[String]) -> String {
    names.iter().map(|s| quote(s)).collect::<Vec<_>>().join(" ")
}
fn literal_query(query: &str) -> Result<String> {
    ensure!(
        (2..=64).contains(&query.len())
            && query.is_ascii()
            && query
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"+.-".contains(&c)),
        "请输入 2–64 个字母、数字或 +.- 作为软件包关键词"
    );
    Ok(query
        .chars()
        .flat_map(|c| {
            if "+.".contains(c) {
                vec!['\\', c]
            } else {
                vec![c]
            }
        })
        .collect())
}
// Search already has summaries from apt-cache. Keep dpkg output below the
// SSH command limit for large inventories by asking only for version and status.
const VERSION_COMMAND: &str = "# arcnix:packages:installed\nLC_ALL=C dpkg-query -W -f='${binary:Package}\\t${Version}\\t${db:Status-Abbrev}\\n'";

fn installed_rows(text: &str) -> impl Iterator<Item = (&str, &str, &str)> {
    text.lines().filter_map(|line| {
        let mut fields = line.splitn(4, '\t');
        let name = fields.next()?;
        let version = fields.next()?;
        let status = fields.next()?;
        if validate_package(name).is_err()
            || status.as_bytes().get(1) != Some(&b'i')
            || status.as_bytes().get(2).is_some_and(|c| *c != b' ')
        {
            return None;
        }
        Some((name, version, fields.next().unwrap_or("")))
    })
}
pub fn parse_installed(text: &str) -> Vec<Package> {
    installed_rows(text)
        .map(|(name, version, summary)| Package {
            name: name.into(),
            version: version.into(),
            summary: summary.into(),
            installed: true,
        })
        .collect()
}
pub fn installed(session: &RemoteSession, env: &SystemEnvironment) -> Result<Vec<Package>> {
    require_apt(env)?;
    installed_page(&output(session, VERSION_COMMAND)?, |command| {
        output(session, command)
    })
}

fn installed_page(
    inventory: &str,
    mut fetch: impl FnMut(&str) -> Result<String>,
) -> Result<Vec<Package>> {
    let mut names: Vec<_> = installed_rows(inventory).map(|(name, ..)| name).collect();
    names.sort_unstable();
    names.dedup();
    names.truncate(INSTALLED_LIMIT);
    let mut rows = Vec::new();
    let mut remaining = names.as_slice();
    // Only request descriptions for visible packages. Keep each SSH request
    // below 32 KiB even for long architecture-qualified names.
    while !remaining.is_empty() {
        let mut command = format!("{INSTALLED_COMMAND} --");
        let mut count = 0;
        for name in remaining {
            if command.len() + name.len() + 3 > 30 * 1024 {
                break;
            }
            command.push(' ');
            command.push_str(&quote(name));
            count += 1;
        }
        ensure!(count > 0, "Package name exceeds command limit");
        let (batch, rest) = remaining.split_at(count);
        rows.extend(
            parse_installed(&fetch(&command)?)
                .into_iter()
                .filter(|p| batch.binary_search(&p.name.as_str()).is_ok()),
        );
        remaining = rest;
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    rows.dedup_by(|a, b| a.name == b.name);
    Ok(rows)
}
pub fn search(
    session: &RemoteSession,
    env: &SystemEnvironment,
    query: &str,
) -> Result<Vec<Package>> {
    require_apt(env)?;
    let query = literal_query(query.trim())?;
    let command = format!(
        "# arcnix:packages:search\nLC_ALL=C apt-cache --names-only search -- {}",
        quote(&query)
    );
    let results = output(session, &command)?;
    search_rows(&results, || output(session, VERSION_COMMAND))
}

fn search_rows(results: &str, versions: impl FnOnce() -> Result<String>) -> Result<Vec<Package>> {
    let mut rows = Vec::new();
    let mut index = HashMap::new();
    for line in results.lines() {
        let Some((name, summary)) = line.split_once(" - ") else {
            continue;
        };
        if validate_package(name).is_err() || index.contains_key(name) {
            continue;
        }
        index.insert(name, rows.len());
        rows.push(Package {
            name: name.into(),
            summary: summary.into(),
            version: String::new(),
            installed: false,
        });
        if rows.len() == SEARCH_LIMIT {
            break;
        }
    }
    if rows.is_empty() {
        return Ok(rows);
    }
    for (name, version, _) in installed_rows(&versions()?) {
        if let Some(&i) = index.get(name) {
            rows[i].installed = true;
            rows[i].version = version.into();
        }
        // Use the first architecture match until an exact match is available.
        if let Some((base, _)) = name.split_once(':')
            && let Some(&i) = index.get(base)
            && !rows[i].installed
        {
            rows[i].installed = true;
            rows[i].version = version.into();
        }
    }
    Ok(rows)
}

fn verify_exact_packages(text: &str, names: &[String]) -> Result<()> {
    let records = text
        .split("\n\n")
        .map(|paragraph| {
            let field = |prefix: &str| paragraph.lines().find_map(|line| line.strip_prefix(prefix));
            (field("Package: "), field("Architecture: "))
        })
        .collect::<Vec<_>>();
    for requested in names {
        let (base, arch) = requested
            .split_once(':')
            .map_or((requested.as_str(), None), |(n, a)| (n, Some(a)));
        ensure!(
            records
                .iter()
                .any(|(n, a)| *n == Some(base) && arch.is_none_or(|expected| *a == Some(expected))),
            "未找到精确软件包 {requested}，拒绝 APT 通配/正则回退"
        );
    }
    Ok(())
}
fn validate_simulation(text: &str) -> Result<()> {
    ensure!(
        !text
            .lines()
            .any(|line| line.trim_start().starts_with("Remv ")),
        "安装预览涉及移除现有软件包，已拒绝执行"
    );
    Ok(())
}
pub fn verify_available(session: &RemoteSession, names: &[String]) -> Result<()> {
    let names = normalize_names(names)?;
    let metadata = output(
        session,
        &format!(
            "# arcnix:packages:verify\nLC_ALL=C apt-cache --no-all-versions show -- {}",
            args(&names)
        ),
    )?;
    verify_exact_packages(&metadata, &names)
}
pub fn preview(
    session: &RemoteSession,
    env: &SystemEnvironment,
    action: PackageAction,
) -> Result<PackagePlan> {
    require_apt(env)?;
    let (action,preview)=match action {
        PackageAction::Install(names)=>{
            let names=normalize_names(&names)?;
            verify_available(session,&names)?;
            let preview=output(session,&format!("# arcnix:packages:preview\nLC_ALL=C apt-get --simulate --no-remove install -- {}",args(&names)))?;
            validate_simulation(&preview)?;
            (PackageAction::Install(names),preview)
        },
        PackageAction::RefreshIndex=>(PackageAction::RefreshIndex,"更新 APT 软件源索引，以读取最新可用软件包信息。不会升级已安装的软件包。\n此操作需要网络与管理员权限。".into()),
    };
    let mut plan = PackagePlan {
        action,
        command: String::new(),
        preview,
    };
    plan.command = build_execution(env, &plan, false)?.command;
    Ok(plan)
}
pub fn build_execution(
    env: &SystemEnvironment,
    plan: &PackagePlan,
    use_password: bool,
) -> Result<Execution> {
    require_apt(env)?;
    ensure!(
        env.is_root || env.sudo_available,
        "当前账户不是 root，且服务器未提供 sudo"
    );
    let (marker, operation) = match &plan.action {
        PackageAction::Install(names) => {
            let names = normalize_names(names)?;
            (
                "install",
                format!(
                    "apt-get -y --no-remove -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold install -- {}",
                    args(&names)
                ),
            )
        }
        PackageAction::RefreshIndex => (
            "update",
            "apt-get -o APT::Update::Error-Mode=any update".into(),
        ),
    };
    let sudo = if env.is_root {
        ""
    } else if use_password {
        "sudo -S -p '' -- "
    } else {
        "sudo -n -- "
    };
    Ok(Execution {
        command: format!(
            "# arcnix:packages:{marker}\n{sudo}env LC_ALL=C DEBIAN_FRONTEND=noninteractive {operation}"
        ),
        use_stdin_password: !env.is_root && use_password,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn env() -> SystemEnvironment {
        SystemEnvironment {
            os_id: "ubuntu".into(),
            os_version: "24.04".into(),
            architecture: "amd64".into(),
            distribution: "Ubuntu".into(),
            manager: PackageManager::Apt,
            is_root: false,
            sudo_available: true,
        }
    }
    #[test]
    fn rejects_shell_and_apt_option_injection() {
        for name in [
            "-y",
            "nginx-",
            "foo=1",
            "foo/stable",
            "a;id",
            "$(id)",
            "a b",
            "foo*",
            "foo:amd64:all",
            "Apt",
            ".foo",
            "a\nxx",
        ] {
            assert!(validate_package(name).is_err(), "{name}");
        }
        for name in ["nginx", "g++", "libc6:amd64", "libfoo.1", "python3-pip"] {
            assert!(validate_package(name).is_ok(), "{name}");
        }
        assert!(literal_query("nginx;id").is_err());
        assert_eq!(literal_query("g++").unwrap(), "g\\+\\+");
    }
    #[test]
    fn exact_metadata_blocks_regex_fallback_and_wrong_architecture() {
        let text = "Package: libfoo1\nArchitecture: amd64\n\nPackage: nginx\nArchitecture: amd64\n";
        assert!(verify_exact_packages(text, &["libfoo.1".into()]).is_err());
        assert!(verify_exact_packages(text, &["nginx:arm64".into()]).is_err());
        assert!(verify_exact_packages(text, &["nginx:amd64".into()]).is_ok());
    }
    #[test]
    fn execution_is_rebuilt_without_trusting_display_command_or_secret() {
        let plan = PackagePlan {
            action: PackageAction::Install(vec!["nginx".into()]),
            command: "rm -rf /".into(),
            preview: String::new(),
        };
        let execution = build_execution(&env(), &plan, false).unwrap();
        assert!(execution.command.contains("sudo -n -- env"));
        assert!(execution.command.contains("--no-remove"));
        assert!(!execution.command.contains("rm -rf"));
        assert!(!execution.use_stdin_password);
        let execution = build_execution(&env(), &plan, true).unwrap();
        assert!(execution.command.contains("sudo -S -p '' --"));
        assert!(execution.use_stdin_password);
        let mut root = env();
        root.is_root = true;
        let execution = build_execution(&root, &plan, true).unwrap();
        assert!(!execution.command.contains("sudo"));
        assert!(!execution.use_stdin_password);
    }
    #[test]
    fn unsupported_manager_and_no_privilege_cannot_install() {
        let plan = PackagePlan {
            action: PackageAction::RefreshIndex,
            command: String::new(),
            preview: String::new(),
        };
        let mut info = env();
        info.manager = PackageManager::Dnf;
        assert!(build_execution(&info, &plan, false).is_err());
        info.manager = PackageManager::Apt;
        info.sudo_available = false;
        assert!(build_execution(&info, &plan, false).is_err());
    }
    #[test]
    fn installed_page_fetches_only_the_sorted_visible_names() {
        let mut inventory = String::from("invalid*\t8\tii \nremoved\t8\trc \n");
        for i in (0..=INSTALLED_LIMIT).rev() {
            inventory.push_str(&format!("pkg{i:04}\t8\tii \n"));
        }
        let rows = installed_page(&inventory, |command| {
            let args = command.strip_prefix(INSTALLED_COMMAND).unwrap();
            assert!(args.starts_with(" -- 'pkg0000'"));
            assert!(args.ends_with("'pkg0999'"));
            assert_eq!(args.split_whitespace().count(), INSTALLED_LIMIT + 1);
            Ok("pkg0999\t8\tii \nother\t8\tii \npkg0000\t9\tii \ttext\n".into())
        })
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].summary, "text");
        assert!(
            installed_page("", |_| panic!("unbounded query"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn long_package_names_split_into_bounded_commands() {
        let inventory = (0..INSTALLED_LIMIT)
            .map(|i| format!("pkg{i:04}{}\t8\tii \n", "a".repeat(120)))
            .collect::<String>();
        let mut seen = Vec::new();
        installed_page(&inventory, |command| {
            assert!(command.len() <= 30 * 1024);
            let args = command
                .strip_prefix(INSTALLED_COMMAND)
                .unwrap()
                .strip_prefix(" -- ")
                .unwrap();
            seen.extend(
                args.split_whitespace()
                    .map(|s| s.trim_matches('\'').to_owned()),
            );
            Ok(String::new())
        })
        .unwrap();
        assert!(
            seen.iter()
                .map(String::as_str)
                .eq(installed_rows(&inventory).map(|(name, ..)| name))
        );
    }

    #[test]
    fn search_joins_only_matching_versions_and_prefers_exact_names() {
        let rows = search_rows(
            "libxy - main\nlibxy - duplicate\nlibxy:amd64 - arch\ncurl - transfer\nold - gone",
            || Ok("libxy:amd64\t1\tii \nlibxy\t2\tii \ncurl:arm64\t3\thi \nold\t4\trc \n".into()),
        )
        .unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].summary, "main");
        assert_eq!(
            rows.iter().map(|p| p.version.as_str()).collect::<Vec<_>>(),
            ["2", "1", "3", ""]
        );
        assert!(!rows[3].installed);
        assert!(
            search_rows("bad", || panic!("unexpected dpkg query"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn only_truly_installed_dpkg_states_are_listed() {
        let packages = parse_installed(
            "curl\t8.5\tii \tTransfer\nold\t1\trc \tRemoved\nheld\t2\thi \tHeld installed\nbad\t1\tiiR\tBroken\n",
        );
        assert_eq!(
            packages.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["curl", "held"]
        );
    }
    #[test]
    fn simulation_never_accepts_removal_and_install_sets_are_bounded() {
        assert!(validate_simulation("Inst nginx (1.2)\nConf nginx (1.2)\n").is_ok());
        assert!(validate_simulation("Inst nginx (1.2)\n Remv libc6 [1.2]\n").is_err());
        assert!(normalize_names(&[]).is_err());
        assert!(normalize_names(&vec!["nginx".into(); 21]).is_err());
        assert_eq!(
            normalize_names(&["nginx".into(), "nginx".into()]).unwrap(),
            ["nginx"]
        );
        assert!(validate_package("a:amd64").is_err());
    }
    #[test]
    fn parses_detected_system_without_executing_os_release() {
        let info=parse_environment("ARCNIX_OS_BEGIN\nPRETTY_NAME=\"Ubuntu $(do-not-run)\"\nARCNIX_OS_END\nARCNIX_MANAGER\tapt\nARCNIX_UID\t1000\nARCNIX_SUDO\t1\n").unwrap();
        assert_eq!(info.distribution, "Ubuntu $(do-not-run)");
        assert!(!info.is_root);
        assert!(info.sudo_available);
        assert!(parse_environment("unexpected output").is_err());
    }
}
