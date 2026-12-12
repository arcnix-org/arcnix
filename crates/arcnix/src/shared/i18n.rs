//! Rust-side reactive localization; server output and user data are not rewritten.
use std::cell::Cell;

use arcnix_core::config::model::Language;
use glory::prelude::*;
thread_local! { static LANGUAGE: Cell<Option<Cage<Language>>> = const { Cell::new(None) }; }
pub fn init(scope: &Scope, language: Language) {
    LANGUAGE.with(|slot| slot.set(Some(scope.cage(language))));
}
pub fn set_language(language: Language) {
    LANGUAGE.with(|slot| {
        if let Some(state) = slot.get() {
            state.revise(|current| *current = language);
        }
    });
}
pub fn bind(value: impl Into<Vary<String>>) -> Vary<String> {
    let value = value.into();
    LANGUAGE.with(|slot| match slot.get() {
        Some(language) => language
            .map(move |language| translate_for(&value.get(), *language))
            .into(),
        None => Vary::Value(translate_for(&value.get(), Language::English)),
    })
}
pub fn translate(value: &str) -> String {
    let language = LANGUAGE.with(|slot| slot.get().map(|l| l.get()).unwrap_or_default());
    translate_for(value, language)
}

/// Shared file controls follow the language of their active workspace.
pub(crate) fn workspace_language(s: &crate::State) -> Language {
    if crate::server_desktop::visible(s) {
        crate::desktop_system_settings::language(s)
    } else {
        s.config.settings.language
    }
}

pub(crate) fn workspace_label(state: Cage<crate::State>, label: &'static str) -> Vary<String> {
    state
        .map(move |s| translate_for(label, workspace_language(s)))
        .with_partial_eq()
        .into()
}

pub fn bind_in(desktop: bool, value: impl Into<Vary<String>>) -> Vary<String> {
    if desktop {
        self::desktop::bind(value)
    } else {
        bind(value)
    }
}

pub(crate) mod desktop {
    use super::*;
    use crate::icons::{self, Icon};

    thread_local! { static LANGUAGE: Cell<Option<Cage<Language>>> = const { Cell::new(None) }; }

    pub fn init(scope: &Scope, state: Cage<crate::State>) {
        let selected = state
            .map(crate::desktop_system_settings::language)
            .with_partial_eq();
        let language = scope.cage(selected.get());
        scope.effect(move || {
            let next = selected.get();
            if language.get() != next {
                language.revise(|language| *language = next);
            }
        });
        LANGUAGE.with(|slot| slot.set(Some(language)));
    }

    pub fn bind(value: impl Into<Vary<String>>) -> Vary<String> {
        let value = value.into();
        LANGUAGE.with(|slot| match slot.get() {
            Some(language) => language
                .map(move |language| translate_for(&value.get(), *language))
                .into(),
            None => super::bind(value),
        })
    }

    pub fn translate(value: &str) -> String {
        LANGUAGE.with(|slot| {
            slot.get().map_or_else(
                || super::translate(value),
                |language| translate_for(value, language.get()),
            )
        })
    }

    pub fn btn(label: impl Into<String>, action: impl FnMut() + 'static) -> sapid::Button {
        sapid::button()
            .label(bind(label.into()))
            .class("button")
            .on_press(action)
    }

    pub fn icon_action(name: impl Into<String>, icon: Icon) -> sapid::ActionIcon {
        let name = name.into();
        icons::icon_action(name.clone(), icon).name(translate(&name))
    }

    pub fn close_action(name: impl Into<String>) -> sapid::CloseButton {
        let name = name.into();
        icons::close_action(name.clone()).name(translate(&name))
    }

    pub fn text_action(name: impl Into<String>, icon: Icon) -> sapid::Button {
        let name = name.into();
        sapid::button()
            .name(bind(name.clone()))
            .class("button with-icon")
            .fill((icons::glyph(icon), text().content(bind(name))))
    }
}
fn catalog() -> impl Iterator<Item = (&'static str, &'static str)> {
    let lines = include_str!("../../assets/translations.tsv").lines();
    #[cfg(windows)]
    let lines = lines.chain(include_str!("../../assets/translations-wsl.tsv").lines());
    lines.filter_map(|line| line.split_once('\t'))
}
fn parts(pattern: &str) -> (Vec<String>, Vec<String>) {
    let mut literals = Vec::new();
    let mut keys = Vec::new();
    let mut rest = pattern;
    let mut automatic = 0;
    while let Some(start) = rest.find('{') {
        let Some(end) = rest[start + 1..].find('}') else {
            break;
        };
        let end = start + 1 + end;
        literals.push(rest[..start].to_string());
        let raw = &rest[start + 1..end];
        let key = raw.split(':').next().unwrap_or("");
        keys.push(if key.is_empty() {
            let key = automatic.to_string();
            automatic += 1;
            key
        } else {
            key.to_string()
        });
        rest = &rest[end + 1..];
    }
    literals.push(rest.to_string());
    (literals, keys)
}
fn capture<'a>(text: &'a str, literals: &[String]) -> Option<Vec<&'a str>> {
    let mut rest = text.strip_prefix(literals.first()?.as_str())?;
    let mut captures = Vec::new();
    for (index, delimiter) in literals.iter().enumerate().skip(1) {
        if index == literals.len() - 1 {
            captures.push(rest.strip_suffix(delimiter.as_str())?);
            rest = "";
        } else {
            if delimiter.is_empty() {
                captures.push("");
                continue;
            }
            let end = rest.find(delimiter)?;
            captures.push(&rest[..end]);
            rest = &rest[end + delimiter.len()..];
        }
    }
    rest.is_empty().then_some(captures)
}
fn render(
    pattern: &str,
    keys: &[String],
    values: &[&str],
    language: Language,
    depth: u8,
) -> String {
    let (literals, target_keys) = parts(pattern);
    let mut result = literals[0].clone();
    for (index, key) in target_keys.iter().enumerate() {
        if let Some(at) = keys.iter().position(|source| source == key) {
            if matches!(
                key.as_str(),
                "label" | "direction" | "location" | "e" | "error" | "message" | "warning"
            ) || pattern.contains("logical processors")
                || pattern.contains("Last sampled")
                || pattern.contains("Last read")
                || pattern == "{} · {} items"
            {
                result.push_str(&translate_inner(values[at], language, depth + 1));
            } else {
                result.push_str(values[at]);
            }
        }
        result.push_str(&literals[index + 1]);
    }
    result
}
struct Pattern {
    literals: Vec<String>,
    keys: Vec<String>,
    target: &'static str,
}
struct Catalog {
    exact: std::collections::HashMap<&'static str, &'static str>,
    patterns: Vec<Pattern>,
}
fn selected_catalog(language: Language) -> &'static Catalog {
    static CATALOG: std::sync::OnceLock<[Catalog; 2]> = std::sync::OnceLock::new();
    let catalogs = CATALOG.get_or_init(|| {
        std::array::from_fn(|index| {
            let mut exact = std::collections::HashMap::new();
            let mut patterns = Vec::new();
            for (zh, en) in catalog() {
                let (source, target) = if index == 0 { (zh, en) } else { (en, zh) };
                if source.contains('{') {
                    let (literals, keys) = parts(source);
                    patterns.push(Pattern {
                        literals,
                        keys,
                        target,
                    });
                } else {
                    exact.entry(source).or_insert(target);
                }
            }
            patterns.sort_by_key(|pattern| {
                std::cmp::Reverse(pattern.literals.iter().map(String::len).sum::<usize>())
            });
            Catalog { exact, patterns }
        })
    });
    &catalogs[if language == Language::English { 0 } else { 1 }]
}
pub fn translate_for(value: &str, language: Language) -> String {
    translate_inner(value, language, 0)
}
fn translate_inner(value: &str, language: Language, depth: u8) -> String {
    if depth > 4 || value.is_empty() {
        return value.to_owned();
    }
    if language == Language::English
        && !value
            .chars()
            .any(|c| ('\u{3400}'..='\u{9fff}').contains(&c))
    {
        return value.to_owned();
    }
    let catalog = selected_catalog(language);
    if let Some(target) = catalog.exact.get(value) {
        return (*target).to_owned();
    }
    for pattern in &catalog.patterns {
        if let Some(values) = capture(value, &pattern.literals) {
            return render(pattern.target, &pattern.keys, &values, language, depth);
        }
    }
    let trimmed = value.trim();
    if trimmed.len() != value.len() {
        let start = value.find(trimmed).unwrap_or(0);
        return format!(
            "{}{}{}",
            &value[..start],
            translate_inner(trimmed, language, depth + 1),
            &value[start + trimmed.len()..]
        );
    }
    if value.contains('\n') {
        return value
            .split_inclusive('\n')
            .map(|line| translate_inner(line, language, depth + 1))
            .collect();
    }
    value.to_owned()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ssh_import_warning_preserves_option_names_in_both_languages() {
        let zh = "以下 OpenSSH 选项会被跳过（IdentitiesOnly, ServerAliveInterval）。";
        let en = "Arcnix skips these OpenSSH options (IdentitiesOnly, ServerAliveInterval).";
        assert_eq!(translate_for(zh, Language::English), en);
        assert_eq!(translate_for(en, Language::SimplifiedChinese), zh);
    }
    #[test]
    fn docker_cleanup_totals_are_translated() {
        assert_eq!(
            translate_for("Total reclaimed space: 1.91MB", Language::SimplifiedChinese),
            "共回收空间：1.91MB"
        );
    }
    #[test]
    fn host_key_replacement_texts_translate_with_their_values() {
        assert_eq!(
            translate_for(
                "“家里 NAS”（192.168.1.8:22）的 SSH 主机密钥与已信任的密钥不一致。",
                Language::English
            ),
            "The SSH host key of “家里 NAS” (192.168.1.8:22) does not match the trusted key."
        );
        assert_eq!(
            translate_for(
                "连接失败：SSH 主机密钥发生变化。已保存：SHA256:old；当前：SHA256:new。未尝试认证，请通过可信渠道核实服务器身份。",
                Language::English
            ),
            "Connection failed: SSH host key changed. Saved: SHA256:old; current: SHA256:new. Authentication was not attempted. Verify the server identity through a trusted channel."
        );
        assert_eq!(
            translate_for("当前（ssh-ed25519）", Language::English),
            "Current (ssh-ed25519)"
        );
    }
    #[test]
    fn translates_templates_preserving_values_and_reordering() {
        assert_eq!(
            translate_for("SFTP · 12 个项目", Language::English),
            "SFTP · 12 items"
        );
        assert_eq!(
            translate_for("生产主机的服务器操作", Language::English),
            "Actions for 生产主机"
        );
        assert_eq!(
            translate_for("Actions for 生产主机", Language::SimplifiedChinese),
            "生产主机的服务器操作"
        );
        assert_eq!(
            translate_for("服务器的服务器操作", Language::English),
            "Actions for 服务器"
        );
    }
    #[test]
    fn agent_tool_labels_translate() {
        assert_eq!(
            translate_for(
                "Read the last 50 log lines of nginx.service",
                Language::SimplifiedChinese
            ),
            "读取最近 50 行日志（nginx.service）"
        );
        assert_eq!(
            translate_for(
                "Read the status of ssh.service",
                Language::SimplifiedChinese
            ),
            "读取 ssh.service 的状态"
        );
    }
    #[test]
    fn bound_text_tracks_both_language_and_source_changes() {
        let app = glory::App::memory();
        let scope = app.scope();
        init(scope, Language::English);
        let source = scope.cage("上传".to_string());
        let bound = bind(source);
        assert_eq!(bound.get(), "Upload");
        set_language(Language::SimplifiedChinese);
        assert_eq!(bound.get(), "上传");
        source.revise(|value| *value = "下载".into());
        assert_eq!(bound.get(), "下载");
        set_language(Language::English);
        assert_eq!(bound.get(), "Download");
        LANGUAGE.with(|slot| slot.set(None));
    }
    #[test]
    fn leaves_external_content_and_paths_untouched() {
        for value in ["/var/log/中文.txt", "Accepted key for user", "hello 世界"] {
            assert_eq!(translate_for(value, Language::English), value);
        }
    }
    #[test]
    fn process_details_texts_translate_both_directions() {
        for (zh, en) in [
            ("进程详情", "Process details"),
            ("结束进程", "End process"),
            ("进程 4321 已结束", "Process 4321 ended"),
            (
                "读取详情后进程已发生变化，请刷新后重试",
                "The process changed since its details were read; refresh and try again",
            ),
        ] {
            assert_eq!(translate_for(en, Language::SimplifiedChinese), zh);
            assert_eq!(translate_for(zh, Language::English), en);
        }
    }
    #[test]
    fn port_forwarding_texts_translate_both_directions() {
        for (zh, en) in [
            ("端口映射", "Port forwarding"),
            ("本地转发 (-L)", "Local (-L)"),
            ("远程转发 (-R)", "Remote (-R)"),
            ("动态代理 (-D)", "SOCKS5 (-D)"),
            ("2 个运行中", "2 active"),
            (
                "本机正在监听 127.0.0.1:15432 · 1 个活动连接（共 5 次）",
                "Listening on this computer at 127.0.0.1:15432 · 1 active (5 total)",
            ),
            (
                "服务器正在监听 127.0.0.1:8080 · 1 个活动连接（共 2 次）",
                "Listening on SSH server at 127.0.0.1:8080 · 1 active (2 total)",
            ),
            (
                "本机 127.0.0.1:15432 -> 服务器 127.0.0.1:5432",
                "This computer 127.0.0.1:15432 -> Server 127.0.0.1:5432",
            ),
            (
                "服务器 127.0.0.1:8080 -> 本机 127.0.0.1:3000",
                "Server 127.0.0.1:8080 -> This computer 127.0.0.1:3000",
            ),
            (
                "删除端口映射规则“PostgreSQL”？此规则的运行中隧道将立即停止。",
                "Delete port forwarding rule “PostgreSQL”? Any active tunnel for this rule will stop immediately.",
            ),
        ] {
            assert_eq!(translate_for(en, Language::SimplifiedChinese), zh);
            assert_eq!(translate_for(zh, Language::English), en);
        }
    }
    #[test]
    fn local_terminal_texts_translate_both_directions() {
        for (zh, en) in [
            ("本机终端", "Local terminal"),
            ("新建本机终端", "New local terminal"),
            ("新建标签页使用", "New tab with"),
            ("命令提示符", "Command Prompt"),
            (
                "这台电脑上已找不到 Shell pwsh。",
                "The shell pwsh is no longer available on this computer.",
            ),
            (
                "已改为启动默认 Shell。",
                "Started the default shell instead.",
            ),
        ] {
            assert_eq!(translate_for(en, Language::SimplifiedChinese), zh);
            assert_eq!(translate_for(zh, Language::English), en);
        }
    }
    #[test]
    fn recovery_access_and_unconfirmed_request_labels_translate_both_directions() {
        for (zh, en) in [
            ("异机恢复…", "Recover on another server…"),
            ("仓库访问服务器", "Repository access server"),
            (
                "恢复演练请求；尚无执行证明",
                "Recovery drill request; no execution proof",
            ),
            ("执行服务器：", "Execution server:"),
        ] {
            assert_eq!(translate_for(en, Language::SimplifiedChinese), zh);
            assert_eq!(
                translate_for(zh, Language::English),
                if zh == "执行服务器：" {
                    "Executed on:"
                } else {
                    en
                }
            );
        }
    }
    #[test]
    fn typed_parameters_and_value_errors_translate_without_changing_names() {
        for (zh, en) in [
            ("配置参数", "Configure parameters"),
            ("载入选中预设", "Load selected preset"),
            ("预设已失效", "Stale preset"),
            ("绝对路径", "Absolute path"),
            (
                "请输入 1 到 65535 的端口号：server_port",
                "Enter a port from 1 to 65535: server_port",
            ),
            (
                "正在下载“OpenJDK21U.tar.gz”…",
                "Downloading “OpenJDK21U.tar.gz”…",
            ),
            ("正在下载 3 个文件…", "Downloading 3 files…"),
            ("打开下载文件夹", "Open download folder"),
            ("关闭下载提示", "Dismiss download notice"),
        ] {
            assert_eq!(translate_for(en, Language::SimplifiedChinese), zh);
            assert_eq!(translate_for(zh, Language::English), en);
        }
    }
}
