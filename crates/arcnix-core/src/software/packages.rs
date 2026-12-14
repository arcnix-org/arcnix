//! Typed, noninteractive APT operations. Only a confirmed plan may be executed.
use std::collections::{BTreeMap, HashMap, HashSet};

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
pub struct PackagePage {
    pub rows: Vec<Package>,
    pub truncated: bool,
    pub cursor: Option<PageCursor>,
}

#[derive(Debug)]
pub struct InventoryChanged;

impl std::fmt::Display for InventoryChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Package inventory changed. Refresh the list.")
    }
}

impl std::error::Error for InventoryChanged {}

/// Bound to the submitted query and the full ordered output of each producer.
/// Replaying either direction rejects a changed inventory before publishing rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageCursor {
    query: Option<String>,
    index: usize,
    revision: String,
}

impl PageCursor {
    pub fn number(&self) -> usize {
        self.index + 1
    }
    pub fn query(&self) -> Option<&str> {
        self.query.as_deref()
    }
    /// Retain the visible page and its query so the user can reload from the start.
    pub fn invalidate(&mut self) {
        self.revision.clear();
    }
    pub fn adjacent(&self, forward: bool) -> Option<Self> {
        if self.revision.is_empty() {
            return None;
        }
        let index = if forward {
            self.index.checked_add(1)?
        } else {
            self.index.checked_sub(1)?
        };
        Some(Self {
            index,
            ..self.clone()
        })
    }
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
// Only the visible names cross the wire for the version lookup. Search and
// installed requests ask for one extra valid name to distinguish an exact fit.
fn page_command(mode: &str, limit: usize, offset: usize, arguments: &str) -> String {
    let marker = if mode == "search" {
        "search"
    } else {
        "installed"
    };
    format!(
        "# arcnix:packages:{marker}\nbash -c {} arcnix {mode} {limit} {offset} {arguments}",
        quote(include_str!("apt_page.sh"))
    )
}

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
    Ok(inventory_while(session, env, None, None, &|| true)?.rows)
}

pub fn search(
    session: &RemoteSession,
    env: &SystemEnvironment,
    query: &str,
) -> Result<Vec<Package>> {
    Ok(inventory_while(session, env, Some(query), None, &|| true)?.rows)
}

#[derive(Default)]
struct Lines(Vec<u8>);

impl Lines {
    fn push(&mut self, bytes: &[u8], consume: &mut dyn FnMut(&str) -> Result<()>) -> Result<()> {
        for part in bytes.split_inclusive(|&b| b == b'\n') {
            ensure!(
                self.0.len() + part.len() <= 64 * 1024,
                "Package record exceeds 64 KiB"
            );
            self.0.extend_from_slice(part);
            if part.ends_with(b"\n") {
                self.finish(consume)?;
            }
        }
        Ok(())
    }
    fn finish(&mut self, consume: &mut dyn FnMut(&str) -> Result<()>) -> Result<()> {
        if !self.0.is_empty() {
            consume(String::from_utf8_lossy(&self.0).trim_end_matches(['\r', '\n']))?;
            self.0.clear();
        }
        Ok(())
    }
}

pub(crate) fn inventory_while(
    session: &RemoteSession,
    env: &SystemEnvironment,
    query: Option<&str>,
    cursor: Option<&PageCursor>,
    active: &dyn Fn() -> bool,
) -> Result<PackagePage> {
    require_apt(env)?;
    inventory(query, cursor, |command, consume| {
        let mut lines = Lines::default();
        session.read_command_while(command, active, |bytes| lines.push(bytes, consume))?;
        lines.finish(consume)
    })
}

fn inventory(
    query: Option<&str>,
    cursor: Option<&PageCursor>,
    mut read: impl FnMut(&str, &mut dyn FnMut(&str) -> Result<()>) -> Result<()>,
) -> Result<PackagePage> {
    let index = cursor.map_or(0, |c| c.index);
    let size = if query.is_some() {
        SEARCH_LIMIT
    } else {
        INSTALLED_LIMIT
    };
    let offset = index.checked_mul(size).context("Package page overflow")?;
    let mut revision = String::new();
    let mut page = read_page(query, offset, |command, consume| {
        let mut digest = None;
        read(command, &mut |line| {
            if let Some(hash) = line.strip_suffix("  -")
                && hash.len() == 64
                && hash.bytes().all(|c| c.is_ascii_hexdigit())
            {
                digest = Some(hash.to_owned());
                return Ok(());
            }
            consume(line)
        })?;
        if !command.starts_with(INSTALLED_COMMAND) {
            // Join only the full inventory digests, never page-specific summaries.
            revision.push_str(digest.as_deref().unwrap_or(""));
            revision.push('/');
        }
        Ok(())
    })?;
    if let Some(cursor) = cursor {
        ensure!(
            cursor.query() == query && revision == cursor.revision && !page.rows.is_empty(),
            InventoryChanged
        );
    }
    if (page.truncated || cursor.is_some())
        && revision.split_terminator('/').all(|hash| hash.len() == 64)
    {
        page.cursor = Some(PageCursor {
            query: query.map(str::to_owned),
            index,
            revision,
        });
    }
    Ok(page)
}

fn read_page(
    query: Option<&str>,
    offset: usize,
    mut read: impl FnMut(&str, &mut dyn FnMut(&str) -> Result<()>) -> Result<()>,
) -> Result<PackagePage> {
    if let Some(query) = query {
        let query = literal_query(query.trim())?;
        let command = page_command("search", SEARCH_LIMIT + 1, offset, &quote(&query));
        let mut truncated = false;
        let mut rows = Vec::new();
        let mut index = HashMap::new();
        read(&command, &mut |line| {
            if let Some((name, summary)) = line.split_once(" - ")
                && validate_package(name).is_ok()
                && !index.contains_key(name)
            {
                if rows.len() == SEARCH_LIMIT {
                    truncated = true;
                    return Ok(());
                }
                index.insert(name.to_owned(), rows.len());
                rows.push(Package {
                    name: name.into(),
                    summary: summary.into(),
                    version: String::new(),
                    installed: false,
                });
            }
            Ok(())
        })?;
        if rows.is_empty() {
            return Ok(PackagePage {
                rows,
                truncated,
                cursor: None,
            });
        }
        let names = rows
            .iter()
            .map(|p| quote(&p.name))
            .collect::<Vec<_>>()
            .join(" ");
        let versions = page_command("versions", SEARCH_LIMIT, 0, &names);
        read(&versions, &mut |line| {
            if let Some((name, version, _)) = installed_rows(line).next() {
                if let Some(&i) = index.get(name) {
                    rows[i].installed = true;
                    rows[i].version = version.into();
                }
                if let Some((base, _)) = name.split_once(':')
                    && let Some(&i) = index.get(base)
                    && !rows[i].installed
                {
                    rows[i].installed = true;
                    rows[i].version = version.into();
                }
            }
            Ok(())
        })?;
        return Ok(PackagePage {
            rows,
            truncated,
            cursor: None,
        });
    }

    // Keep only the first page in lexical order, even for unsorted output.
    let mut page = BTreeMap::new();
    let mut truncated = false;
    let versions = page_command("installed", INSTALLED_LIMIT + 1, offset, "");
    read(&versions, &mut |line| {
        if let Some((name, version, _)) = installed_rows(line).next() {
            page.insert(name.to_owned(), version.to_owned());
            if page.len() > INSTALLED_LIMIT {
                page.pop_last();
                truncated = true;
            }
        }
        Ok(())
    })?;
    let mut names = page.keys().peekable();
    let mut rows = BTreeMap::new();
    while names.peek().is_some() {
        let mut command = format!("{INSTALLED_COMMAND} --");
        // Names have passed validate_package and are at most 128 bytes.
        while let Some(name) = names.next_if(|n| command.len() + n.len() + 3 <= 30 * 1024) {
            command.push(' ');
            command.push_str(&quote(name));
        }
        read(&command, &mut |line| {
            if let Some((name, version, summary)) = installed_rows(line).next()
                && let Some(expected) = page.get(name)
            {
                ensure!(expected == version, InventoryChanged);
                rows.insert(
                    name.to_owned(),
                    Package {
                        name: name.into(),
                        version: version.into(),
                        summary: summary.into(),
                        installed: true,
                    },
                );
            }
            Ok(())
        })?;
    }
    ensure!(rows.len() == page.len(), InventoryChanged);
    Ok(PackagePage {
        rows: rows.into_values().collect(),
        cursor: None,
        truncated,
    })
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
    fn continuation_checks_both_producers_and_can_return_to_first_page() -> Result<()> {
        let fetch = |cursor: Option<&PageCursor>, search: &str, versions: &str| {
            inventory(Some("pkg"), cursor, |cmd, line| {
                let digest = if cmd.starts_with("# arcnix:packages:search") {
                    if cmd.contains("arcnix search 201 200 ") {
                        line("pkg0200 - item")?;
                    } else {
                        for i in 0..=SEARCH_LIMIT {
                            line(&format!("pkg{i:04} - item"))?;
                        }
                    }
                    search
                } else {
                    versions
                };
                line(&format!("{}  -", digest.repeat(64)))
            })
        };
        let first = fetch(None, "a", "b")?;
        let current = first.cursor.as_ref().unwrap();
        assert!(current.adjacent(false).is_none());
        let next = current.adjacent(true);
        let last = fetch(next.as_ref(), "a", "b")?;
        assert!(!last.truncated);
        assert_eq!(last.rows[0].name, "pkg0200");
        let back = last.cursor.unwrap().adjacent(false);
        assert_eq!(fetch(back.as_ref(), "a", "b")?.rows, first.rows);
        assert!(
            fetch(next.as_ref(), "c", "b")
                .unwrap_err()
                .is::<InventoryChanged>()
        );
        assert!(
            fetch(next.as_ref(), "a", "c")
                .unwrap_err()
                .is::<InventoryChanged>()
        );
        let mut stale = next.unwrap();
        stale.invalidate();
        assert_eq!(stale.number(), 2);
        assert_eq!(stale.query(), Some("pkg"));
        assert!(stale.adjacent(false).is_none());
        assert!(stale.adjacent(true).is_none());
        assert!(
            fetch(None, "c", "b")?
                .cursor
                .unwrap()
                .adjacent(true)
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn bounded_inventory_sorts_and_batches_only_visible_names() -> Result<()> {
        let mut batches = 0;
        let page = inventory(None, None, |command, line| {
            if command == page_command("installed", INSTALLED_LIMIT + 1, 0, "") {
                line("invalid*\t8\tii ")?;
                line("removed\t8\trc ")?;
                for i in (0..10000).rev() {
                    line(&format!("pkg{i:05}{}\t8\tii ", "a".repeat(119)))?;
                }
            } else {
                batches += 1;
                assert!(command.len() <= 30 * 1024);
                let args = command
                    .strip_prefix(INSTALLED_COMMAND)
                    .unwrap()
                    .strip_prefix(" -- ")
                    .unwrap();
                for arg in args.split_whitespace() {
                    line(&format!("{}\t8\tii \ttext", arg.trim_matches('\'')))?;
                }
            }
            Ok(())
        })?;
        assert!(page.truncated);
        let rows = page.rows;
        assert!(batches > 1);
        assert_eq!(rows.len(), INSTALLED_LIMIT);
        assert!(rows[0].name.starts_with("pkg00000"));
        assert!(rows.last().unwrap().name.starts_with("pkg00999"));
        assert_eq!(rows[0].summary, "text");
        Ok(())
    }

    #[test]
    fn changed_or_missing_descriptions_require_a_refresh() {
        for changed in ["curl\t9\tii \tupdated", "curl\t8\trc \tremoved"] {
            assert!(
                inventory(None, None, |cmd, line| line(
                    if cmd == page_command("installed", INSTALLED_LIMIT + 1, 0, "") {
                        "curl\t8\tii "
                    } else {
                        changed
                    }
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn search_joins_only_matching_versions_and_prefers_exact_names() -> Result<()> {
        let rows = inventory(Some("libxy"), None, |cmd, line| {
            let text = if cmd.starts_with("# arcnix:packages:installed") {
                "libxy:amd64\t1\tii \nlibxy\t2\tii \ncurl:arm64\t3\thi \nold\t4\trc \n"
            } else {
                "libxy - main\nlibxy - duplicate\nlibxy:amd64 - arch\ncurl - transfer\nold - gone"
            };
            for l in text.lines() {
                line(l)?;
            }
            Ok(())
        })?;
        assert!(!rows.truncated);
        let rows = rows.rows;
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].summary, "main");
        assert_eq!(
            rows.iter().map(|p| p.version.as_str()).collect::<Vec<_>>(),
            ["2", "1", "3", ""]
        );
        assert!(!rows[3].installed);
        assert!(
            inventory(Some("none"), None, |cmd, _| {
                assert!(cmd.starts_with("# arcnix:packages:search"));
                Ok(())
            })?
            .rows
            .is_empty()
        );
        Ok(())
    }

    #[test]
    fn only_a_new_valid_name_beyond_the_page_marks_search_truncated() -> Result<()> {
        for extra in [false, true] {
            let page = inventory(Some("pkg"), None, |cmd, line| {
                if cmd.starts_with("# arcnix:packages:search") {
                    for i in 0..SEARCH_LIMIT {
                        line(&format!("pkg{i} - result"))?;
                    }
                    line("pkg0 - duplicate")?;
                    line("bad* - invalid")?;
                    if extra {
                        line("overflow - valid")?;
                    }
                } else {
                    assert!(cmd.len() <= 30 * 1024);
                    assert!(!cmd.contains("overflow"));
                }
                Ok(())
            })?;
            assert_eq!(page.rows.len(), SEARCH_LIMIT);
            assert_eq!(page.truncated, extra);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn remote_pages_preserve_order_architectures_and_late_failures() -> Result<()> {
        // Exercise the exact command sent to the login shell without touching system APT.
        let run = |mode: &str, args: &str, code: &str, offset: usize| -> Result<String> {
            let fixture = r#"
apt-cache() { printf '%s\n' 'bad* - ignored' 'zz - first' 'zz - duplicate' 'ab - second' 'xx - third'; return "$status"; }
dpkg-query() { printf 'zz\t1\tii \nab:arm64\t1\thi \naa\t2\trc \nac\t9\tiiR\nab\t3\tii \n'; return "$status"; }
export -f apt-cache dpkg-query
"#;
            let command = format!("{fixture}\n{}", page_command(mode, 2, offset, args));
            let result = std::process::Command::new("bash")
                .args(["-c", &command])
                .env("status", code)
                // A read-only inventory must not need a writable remote temp directory.
                .env("TMPDIR", "/dev/null")
                .output()?;
            assert_eq!(result.status.code(), Some(code.parse()?));
            let output = String::from_utf8(result.stdout)?;
            let (rows, hash) = output.trim_end_matches('\n').rsplit_once('\n').unwrap();
            assert_eq!(hash.strip_suffix("  -").unwrap().len(), 64);
            Ok(format!("{rows}\n"))
        };
        for status in ["0", "17"] {
            assert_eq!(run("search", "'zz'", status, 2)?, "xx - third\n");
            assert_eq!(run("installed", "", status, 2)?, "zz\t1\tii \n");
            assert_eq!(
                run("search", "'zz'", status, 0)?,
                "zz - first\nab - second\n"
            );
            assert_eq!(
                run("installed", "", status, 0)?,
                "ab\t3\tii \nab:arm64\t1\thi \n"
            );
            assert_eq!(
                run("versions", "'ab'", status, 0)?,
                "ab:arm64\t1\thi \nab\t3\tii \n"
            );
            assert_eq!(
                run("versions", "'ab:arm64'", status, 0)?,
                "ab:arm64\t1\thi \n"
            );
        }
        Ok(())
    }

    #[test]
    fn package_lines_bound_partial_records_and_keep_split_utf8() -> Result<()> {
        let mut lines = Lines::default();
        let mut rows = Vec::new();
        let mut save = |line: &str| {
            rows.push(line.to_owned());
            Ok(())
        };
        for byte in "curl - \u{6587}\u{6863}\r\nlast".as_bytes() {
            lines.push(&[*byte], &mut save)?;
        }
        lines.finish(&mut save)?;
        assert_eq!(rows, ["curl - \u{6587}\u{6863}", "last"]);
        assert!(lines.push(&vec![b'x'; 65537], &mut |_| Ok(())).is_err());
        Ok(())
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
