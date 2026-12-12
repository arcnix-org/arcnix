//! Structured file information and explicit POSIX permission editing.
//! Changes to the selected items' modes use SFTP. Recursive and ownership
//! changes run through the server's file helper: they are counted first and
//! applied after the user confirms.
use arcnix_core::files::permissions::{self, Change, Counts, Metadata, ModeChange};

use crate::*;

#[derive(Clone)]
pub(crate) struct Editor {
    remote: bool,
    entries: Vec<FileEntry>,
    epoch: u64,
    metadata_request: Option<u64>,
    metadata: Option<Metadata>,
    mode: String,
    dirty: bool,
    blocked: bool,
    error: String,
    saved: bool,
    pending: Option<u64>,
    cancel: Option<Arc<AtomicBool>>,
    /// Apply to everything inside the selected folders.
    recursive: bool,
    scheme: Scheme,
    /// The file mode when files and folders get separate modes.
    file_mode: String,
    symbolic: String,
    owner: String,
    group: String,
    /// A successful count for the current change.
    preview: Option<Counts>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scheme {
    /// The matrix mode for files and folders alike.
    Same,
    /// The matrix mode for folders, `file_mode` for files.
    Separate,
    Symbolic,
}
impl Editor {
    pub(crate) fn is_running(&self) -> bool {
        self.pending.is_some()
    }
}
pub(crate) fn open(ui: &Ui, remote: bool) {
    let entries = ui.state.with(|s| file_context::chosen(s, remote));
    if entries.is_empty() || ui.state.with(|s| s.file_pending.is_some()) {
        return;
    }
    let common = entries[0].permissions.map(|m| m & 0o7777).filter(|mode| {
        entries
            .iter()
            .all(|e| e.permissions.map(|m| m & 0o7777) == Some(*mode))
    });
    let request = if remote && entries.len() == 1 {
        Some(ui.send(Action::FileMetadata(entries[0].path.clone())))
    } else {
        None
    };
    ui.state.revise(|s| {
        s.properties = Some(Editor {
            remote,
            entries,
            epoch: s.epoch,
            metadata_request: request,
            metadata: None,
            mode: common.map(|m| format!("{m:04o}")).unwrap_or_default(),
            dirty: false,
            blocked: false,
            error: String::new(),
            saved: false,
            pending: None,
            cancel: None,
            recursive: false,
            scheme: Scheme::Same,
            file_mode: String::new(),
            symbolic: String::new(),
            owner: String::new(),
            group: String::new(),
            preview: None,
        })
    });
    ui.open_dialog(Dialog::FileProperties);
}
pub(crate) fn running(s: &State) -> bool {
    s.properties.as_ref().is_some_and(|p| p.pending.is_some())
        && s.dialog == Some(Dialog::FileProperties)
}
pub(crate) fn cancel(properties: Option<&Editor>) {
    if let Some(cancel) = properties.and_then(|p| p.cancel.as_ref()) {
        cancel.store(true, Ordering::Relaxed);
    }
}
pub(crate) fn dismiss(ui: &Ui) -> bool {
    if !ui.state.with(running) {
        return false;
    }
    ui.state.revise(|s| {
        cancel(s.properties.as_ref());
        s.dialog = None;
    });
    true
}
pub(crate) fn metadata(ui: &Ui, serial: u64, result: std::result::Result<Metadata, String>) {
    ui.state.revise(|s| {
        let Some(p) = s
            .properties
            .as_mut()
            .filter(|p| p.metadata_request == Some(serial))
        else {
            return;
        };
        p.metadata_request = None;
        match result {
            Ok(info) => {
                p.mode = info.mode.map(|m| format!("{m:04o}")).unwrap_or_default();
                let entry = &mut p.entries[0];
                entry.permissions = info.mode;
                entry.is_symlink = info.symlink;
                entry.is_dir = info.directory;
                entry.size = info.size;
                entry.modified = info.modified;
                p.metadata = Some(info);
            }
            Err(error) => {
                p.error = error;
                p.blocked = true;
            }
        }
    });
}
fn editable(s: &State) -> bool {
    s.local_desktop.is_none()
        && s.connected
        && s.sftp_available
        && !s.system_task_running
        && s.file_pending.is_none()
        && s.deletion.is_none()
        && s.transfer_attempts.is_empty()
        && s.properties.as_ref().is_some_and(|p| {
            p.remote
                && p.epoch == s.epoch
                && !p.blocked
                && p.metadata_request.is_none()
                && p.entries
                    .iter()
                    .all(|e| !e.is_symlink && e.permissions.is_some())
        })
}
/// The ownership change entered in the dialog; empty fields keep it.
fn ownership(p: &Editor) -> (Option<String>, Option<String>) {
    let field = |value: &str| (!value.trim().is_empty()).then(|| value.trim().to_owned());
    (field(&p.owner), field(&p.group))
}

/// Whether the change needs the file helper instead of SFTP.
fn uses_helper(p: &Editor) -> bool {
    let (owner, group) = ownership(p);
    p.recursive || owner.is_some() || group.is_some()
}

fn change(p: &Editor) -> std::result::Result<Change, String> {
    let mode = || permissions::parse(&p.mode).map_err(|e| e.to_string());
    let modes = match (p.recursive, p.scheme) {
        (true, Scheme::Symbolic) => ModeChange::Symbolic {
            expression: p.symbolic.trim().to_owned(),
        },
        (true, Scheme::Separate) => ModeChange::Set {
            file: Some(permissions::parse(&p.file_mode).map_err(|e| e.to_string())?),
            folder: Some(mode()?),
        },
        // Modes change only after an edit, so an ownership-only change
        // leaves them alone, recursive or not.
        _ if p.dirty => {
            let mode = mode()?;
            ModeChange::Set {
                // Set-id and sticky bits mean something else on files; applied
                // to a whole tree they belong to folders only.
                file: Some(if p.recursive { mode & !0o7000 } else { mode }),
                folder: Some(mode),
            }
        }
        _ => ModeChange::Keep,
    };
    let (owner, group) = ownership(p);
    let change = Change {
        recursive: p.recursive,
        modes,
        owner,
        group,
    };
    change.validate().map_err(|e| e.to_string())?;
    Ok(change)
}

fn targets(p: &Editor) -> Vec<arcnix_core::files::deletion::Target> {
    p.entries
        .iter()
        .map(|e| arcnix_core::files::deletion::Target {
            path: e.path.clone(),
            directory: e.is_dir,
            symlink: false,
            size: e.size,
            modified: e.modified,
        })
        .collect()
}

/// Counts the entries first; once counted, applies the change.
fn save_with_helper(ui: &Ui) {
    let cancel = Arc::new(AtomicBool::new(false));
    let action = ui.state.with(|s| {
        let p = s.properties.as_ref().filter(|_| editable(s))?;
        Some(Action::ChangePermissions {
            targets: targets(p),
            change: change(p).ok()?,
            preview: p.preview.is_none(),
            cancel: cancel.clone(),
        })
    });
    if let Some(action) = action {
        let serial = ui.send(action);
        ui.state.revise(|s| {
            s.file_pending = Some(serial);
            if let Some(p) = &mut s.properties {
                p.pending = Some(serial);
                p.cancel = Some(cancel);
                p.error.clear();
                p.saved = false;
            }
        });
    }
}

pub(crate) fn previewed(ui: &Ui, serial: u64, result: std::result::Result<Counts, String>) {
    ui.state.revise(|s| {
        let Some(p) = s.properties.as_mut().filter(|p| p.pending == Some(serial)) else {
            return;
        };
        p.pending = None;
        p.cancel = None;
        s.file_pending = None;
        match result {
            Ok(counts) => p.preview = Some(counts),
            Err(error) => p.error = error,
        }
        if s.dialog != Some(Dialog::FileProperties) {
            s.properties = None;
        }
    });
    ui.schedule();
}

pub(crate) fn offer_admin(
    ui: &Ui,
    serial: u64,
    retry: arcnix_core::connection::remote::PermissionsRetry,
) {
    let shown = ui.state.revise(|s| {
        let p = s
            .properties
            .as_mut()
            .filter(|p| p.pending == Some(serial))?;
        p.pending = None;
        p.cancel = None;
        s.file_pending = None;
        if s.dialog != Some(Dialog::FileProperties) {
            s.properties = None;
            return Some(());
        }
        file_elevation::show(s, file_elevation::Retry::Permissions(retry));
        Some(())
    });
    if shown.is_some() {
        ui.schedule();
    }
}

pub(crate) fn retry_as_admin(
    ui: &Ui,
    retry: arcnix_core::connection::remote::PermissionsRetry,
    password: zeroize::Zeroizing<String>,
) {
    let cancel = Arc::new(AtomicBool::new(false));
    let serial = ui.send(Action::ChangePermissionsAsAdmin(
        retry,
        password,
        cancel.clone(),
    ));
    ui.state.revise(|s| {
        s.file_pending = Some(serial);
        if let Some(p) = &mut s.properties {
            p.pending = Some(serial);
            p.cancel = Some(cancel);
            p.error.clear();
        }
    });
}

fn save(ui: &Ui) {
    if ui
        .state
        .with(|s| s.properties.as_ref().is_some_and(uses_helper))
    {
        return save_with_helper(ui);
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let action = ui.state.with(|s| {
        if !editable(s) {
            return None;
        }
        let p = s.properties.as_ref()?;
        let mode = permissions::parse(&p.mode).ok()?;
        Some(Action::Permissions {
            targets: p
                .entries
                .iter()
                .map(|e| permissions::Target {
                    path: e.path.clone(),
                    mode: e.permissions.unwrap_or(0) & 0o7777,
                    directory: e.is_dir,
                })
                .collect(),
            mode,
            cancel: cancel.clone(),
        })
    });
    if let Some(action) = action {
        let serial = ui.send(action);
        ui.state.revise(|s| {
            s.file_pending = Some(serial);
            if let Some(p) = &mut s.properties {
                p.pending = Some(serial);
                p.cancel = Some(cancel);
                p.error.clear();
                p.saved = false;
            }
        });
    }
}
pub(crate) fn finished(ui: &Ui, serial: u64, result: std::result::Result<usize, String>) {
    let current = ui.state.revise(|s| {
        let p = s
            .properties
            .as_mut()
            .filter(|p| p.pending == Some(serial))?;
        let current = p.epoch == s.epoch;
        p.pending = None;
        p.cancel = None;
        s.file_pending = None;
        match &result {
            Ok(_) => {
                let applied = change(p).ok();
                for entry in &mut p.entries {
                    entry.permissions = match applied.as_ref().map(|c| &c.modes) {
                        Some(ModeChange::Set { file, folder }) => {
                            (if entry.is_dir { *folder } else { *file }).or(entry.permissions)
                        }
                        Some(ModeChange::Symbolic { expression }) => entry
                            .permissions
                            .zip(permissions::parse_symbolic(expression).ok())
                            .map(|(mode, clauses)| {
                                permissions::apply_symbolic(mode & 0o7777, entry.is_dir, &clauses)
                            }),
                        _ => entry.permissions,
                    };
                }
                if let Some(mode) = p.entries[0].permissions.filter(|_| p.entries.len() == 1) {
                    p.mode = format!("{:04o}", mode & 0o7777);
                }
                p.dirty = false;
                p.saved = true;
                p.preview = None;
                p.owner.clear();
                p.group.clear();
            }
            Err(error) => {
                p.error = error.clone();
                p.blocked = true;
            }
        }
        if s.dialog != Some(Dialog::FileProperties) {
            s.properties = None;
        }
        Some(current)
    });
    if let Some(current) = current {
        match result {
            Ok(count) => {
                ui.log(format!("已更新 {count} 项权限"));
                // Show the new owner and group of a single item.
                let path = ui.state.with(|s| {
                    s.properties
                        .as_ref()
                        .filter(|p| p.remote && p.entries.len() == 1)
                        .map(|p| p.entries[0].path.clone())
                });
                if let Some(path) = path {
                    let request = ui.send(Action::FileMetadata(path));
                    ui.state.revise(|s| {
                        if let Some(p) = &mut s.properties {
                            p.metadata_request = Some(request);
                        }
                    });
                }
            }
            Err(error) => ui.error(format!("更新权限失败：{error}")),
        }
        if current && ui.state.with(|s| s.connected) {
            ui.refresh(true);
        }
        ui.schedule();
    }
}
fn change_bit(ui: &Ui, bit: u32) {
    if !ui.state.with(editable) {
        return;
    }
    ui.state.revise(|s| {
        if let Some(p) = &mut s.properties
            && let Ok(mode) = permissions::parse(&p.mode)
        {
            p.mode = format!("{:04o}", mode ^ bit);
            p.dirty = true;
            p.saved = false;
            p.preview = None;
        }
    });
}
fn bit(ui: Ui, bit: u32, owner: &'static str, capability: &'static str) -> impl Widget {
    let state = ui.state;
    sapid::checkbox()
        .class("permission-check")
        .name(state.map(move |s| {
            let language = i18n::workspace_language(s);
            format!(
                "{} {}",
                i18n::translate_for(owner, language),
                i18n::translate_for(capability, language)
            )
        }))
        .checked(state.map(move |s| {
            s.properties
                .as_ref()
                .and_then(|p| permissions::parse(&p.mode).ok())
                .is_some_and(|m| m & bit != 0)
        }))
        .enabled(state.map(|s| {
            editable(s)
                && s.properties
                    .as_ref()
                    .is_some_and(|p| permissions::parse(&p.mode).is_ok())
        }))
        .on_checked_change(move |_| change_bit(&ui, bit))
}
fn detail(
    ui: &Ui,
    label: &'static str,
    value: impl Fn(&Editor, arcnix_core::config::model::Language) -> String + 'static,
) -> impl Widget {
    row().class("property-detail").fill((
        text()
            .class("property-label")
            .content(i18n::workspace_label(ui.state, label)),
        text()
            .class("property-value")
            .selectable(true)
            .content(ui.state.map(move |s| {
                s.properties
                    .as_ref()
                    .map(|p| value(p, i18n::workspace_language(s)))
                    .unwrap_or_default()
            })),
    ))
}
fn account(id: Option<u32>, name: Option<&str>) -> String {
    match (id, name) {
        (Some(id), Some(name)) => format!("{name} ({id})"),
        (Some(id), None) => id.to_string(),
        _ => "—".into(),
    }
}

fn permission_row_label(
    state: Cage<State>,
    label: &'static str,
    name: fn(&Metadata) -> Option<&str>,
) -> impl Widget {
    text().content(state.map(move |s| {
        let label = i18n::translate_for(label, i18n::workspace_language(s));
        match s
            .properties
            .as_ref()
            .and_then(|p| p.metadata.as_ref())
            .and_then(name)
        {
            Some(name) => format!("{label} · {name}"),
            None => label,
        }
    }))
}

/// Updates the editor and drops a count made for the previous change.
fn edit(ui: &Ui, apply: impl FnOnce(&mut Editor)) {
    ui.state.revise(|s| {
        if let Some(p) = &mut s.properties {
            apply(p);
            p.saved = false;
            p.preview = None;
            p.error.clear();
        }
    });
}

fn text_field(
    ui: Ui,
    label: &'static str,
    placeholder: &'static str,
    read: fn(&Editor) -> String,
    write: fn(&mut Editor, String),
) -> impl Widget {
    let state = ui.state;
    row().class("permission-mode-row").fill((
        text().content(i18n::workspace_label(state, label)),
        sapid::text_field()
            .unstyled()
            .class("permission-text")
            .name(i18n::workspace_label(state, label))
            .placeholder(i18n::workspace_label(state, placeholder))
            .value(state.map(move |s| s.properties.as_ref().map(read).unwrap_or_default()))
            .enabled(state.map(editable))
            .on_value_change(move |value| edit(&ui, |p| write(p, value))),
    ))
}

/// "Apply to enclosed items", how modes change, and ownership.
fn scope_controls(ui: Ui) -> impl Widget {
    let state = ui.state;
    let toggle = ui.clone();
    let scheme = ui.clone();
    col().class("permission-scope").fill((
        when(
            state.map(|s| {
                s.properties
                    .as_ref()
                    .is_some_and(|p| p.entries.iter().any(|e| e.is_dir))
            }),
            move || {
                let toggle = toggle.clone();
                sapid::checkbox()
                    .class("permission-check")
                    .label(i18n::workspace_label(state, "应用到文件夹内的所有项目"))
                    .checked(state.map(|s| s.properties.as_ref().is_some_and(|p| p.recursive)))
                    .enabled(state.map(editable))
                    .on_checked_change(move |_| edit(&toggle, |p| p.recursive = !p.recursive))
            },
        ),
        when(
            state.map(|s| s.properties.as_ref().is_some_and(|p| p.recursive)),
            move || {
                let scheme = scheme.clone();
                let separate = scheme.clone();
                let symbolic = scheme.clone();
                fragment((
                    sapid::segmented_control("permission-scheme")
                        .class("permission-scheme")
                        .with_item_borders(false)
                        .label(i18n::workspace_label(state, "修改方式"))
                        .segments(
                            [
                                (Scheme::Same, "统一权限"),
                                (Scheme::Separate, "文件与文件夹分开"),
                                (Scheme::Symbolic, "按位修改"),
                            ]
                            .into_iter()
                            .enumerate()
                            .map(|(index, (_, label))| {
                                sapid::segment(index.to_string())
                                    .label(i18n::workspace_label(state, label))
                            }),
                        )
                        .value(
                            state
                                .map(|s| {
                                    match s.properties.as_ref().map(|p| p.scheme) {
                                        Some(Scheme::Separate) => "1",
                                        Some(Scheme::Symbolic) => "2",
                                        _ => "0",
                                    }
                                    .to_owned()
                                })
                                .with_partial_eq(),
                        )
                        .enabled(state.map(editable))
                        .on_value_change(move |key: String| {
                            let next = match key.as_str() {
                                "1" => Scheme::Separate,
                                "2" => Scheme::Symbolic,
                                _ => Scheme::Same,
                            };
                            edit(&scheme, |p| {
                                p.scheme = next;
                                if next == Scheme::Separate && p.file_mode.is_empty() {
                                    // Files rarely need the execute or special bits folders use.
                                    p.file_mode = permissions::parse(&p.mode)
                                        .map(|m| format!("{:04o}", m & 0o666))
                                        .unwrap_or_default();
                                }
                            })
                        }),
                    when(
                        state.map(|s| {
                            s.properties
                                .as_ref()
                                .is_some_and(|p| p.scheme == Scheme::Separate)
                        }),
                        move || {
                            text_field(
                                separate.clone(),
                                "文件权限（八进制）",
                                "0644",
                                |p| p.file_mode.clone(),
                                |p, v| p.file_mode = v,
                            )
                        },
                    ),
                    when(
                        state.map(|s| {
                            s.properties
                                .as_ref()
                                .is_some_and(|p| p.scheme == Scheme::Symbolic)
                        }),
                        move || {
                            text_field(
                                symbolic.clone(),
                                "按位修改",
                                "u+x,go-w",
                                |p| p.symbolic.clone(),
                                |p, v| p.symbolic = v,
                            )
                        },
                    ),
                ))
            },
        ),
        text_field(
            ui.clone(),
            "新所有者",
            "不修改",
            |p| p.owner.clone(),
            |p, v| p.owner = v,
        ),
        text_field(
            ui,
            "新组",
            "不修改",
            |p| p.group.clone(),
            |p, v| p.group = v,
        ),
    ))
}

/// What the next press of the save button does, for its label and feedback.
fn preview_text(p: &Editor, language: arcnix_core::config::model::Language) -> String {
    match &p.preview {
        Some(counts) => {
            let mut text = i18n::translate_for(
                &format!(
                    "将修改 {} 个文件夹和 {} 个文件",
                    counts.folders, counts.files
                ),
                language,
            );
            if counts.skipped > 0 {
                text.push_str(&i18n::translate_for(
                    &format!("；跳过 {} 个链接或特殊项目", counts.skipped),
                    language,
                ));
            }
            text
        }
        None => String::new(),
    }
}

fn paths(p: &Editor) -> String {
    p.entries
        .iter()
        .take(100)
        .map(|e| {
            if p.remote {
                e.path.clone()
            } else {
                local_display(Path::new(&e.path))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}
pub(crate) fn dialogs(ui: Ui) -> impl Widget {
    let state = ui.state;
    when(
        state.map(|s| s.dialog == Some(Dialog::FileProperties)),
        move || {
            let copy = ui.clone();
            let apply = ui.clone();
            let mode_ui = ui.clone();
            modal(ui.clone(), "属性", col().class("properties-layout").fill((
            row().class("property-identity").fill((
                text().class(state.map(|s| match s.properties.as_ref() {
                    Some(properties) if properties.entries.len() == 1 => file_browser::entry_icon_class(s, &properties.entries[0], properties.remote),
                    _ => "action-glyph file-entry-icon glyph-file".to_owned(),
                })).content(""),
                col().fill((
                    text().class("property-name").content(state.map(|s| s.properties.as_ref().map(|p| if p.entries.len() == 1 { p.entries[0].name.clone() } else { i18n::translate_for(&format!("已选 {} 项", p.entries.len()), i18n::workspace_language(s)) }).unwrap_or_default())),
                    text().class("subtle").content(state.map(|s| s.properties.as_ref().map(|p| if p.entries.len() == 1 { file_browser::file_kind(&p.entries[0], i18n::workspace_language(s)) } else { i18n::translate_for("多个项目", i18n::workspace_language(s)) }).unwrap_or_default())),
                )),
                icon_action("复制所选路径", Icon::Copy).name(state.with(|s| i18n::translate_for("复制所选路径", i18n::workspace_language(s)))).on_press(move || {
                    if let Some(value) = copy.state.with(|s| s.properties.as_ref().map(paths)) && let Err(error) = clipboard::copy(&value) { copy.error(format!("复制路径失败：{error:#}")); }
                }),
            )),
            col().class("property-details").fill((
                detail(&ui, "路径", |p, _| paths(p)),
                detail(&ui, "大小", |p, language| { if p.entries.iter().all(|e| e.is_dir) { return i18n::translate_for("未统计", language); } let bytes = p.entries.iter().filter(|e| !e.is_dir && !e.is_symlink).fold(0u64, |a,e| a.saturating_add(e.size)); format!("{} ({bytes} {})", size(bytes), i18n::translate_for("字节", language)) }),
                detail(&ui, "修改时间", |p, _| if p.entries.len() == 1 { file_browser::timestamp(p.entries[0].modified) } else { "—".into() }),
                when(state.map(|s| s.properties.as_ref().is_some_and(|p| p.remote)), { let ui = ui.clone(); move || fragment((
                    detail(&ui, "所有者 / 组", |p, _| p.metadata.as_ref().map(|m| format!("{} / {}", account(m.uid, m.owner_name.as_deref()), account(m.gid, m.group_name.as_deref()))).unwrap_or_else(|| "—".into())),
                    detail(&ui, "权限预览", |p, language| permissions::parse(&p.mode).map(|m| format!("{m:04o} · {}", permissions::symbolic(m))).unwrap_or_else(|_| i18n::translate_for("混合权限", language))),
                )) }),
                when(state.map(|s| s.properties.as_ref().is_some_and(|p| p.entries.iter().any(|e| e.is_dir) || p.entries.len() > 100)), move || text().class("subtle").content(i18n::workspace_label(state, "文件夹大小未递归统计，最多显示 100 条路径。"))),
            )),
            when(state.map(|s| s.properties.as_ref().is_some_and(|p| p.remote)), { let ui = ui.clone(); move || col().class("permissions-panel").fill((
                text().class("section-title").content(i18n::workspace_label(state, "权限")),
                text().class("subtle").content(state.map(|s| i18n::translate_for(if s.properties.as_ref().is_some_and(|p| p.recursive) { "修改所选项目及其中的所有内容；不跟随符号链接，也不进入其他文件系统。" } else { "仅修改所选项目，不递归修改文件夹内容。符号链接不支持权限修改。" }, i18n::workspace_language(s)))),
                row().class("permission-matrix").fill((
                    fragment((text().content(""), text().class("permission-column-label").content(i18n::workspace_label(state, "读取")), text().class("permission-column-label").content(i18n::workspace_label(state, "写入")), text().class("permission-column-label").content(i18n::workspace_label(state, "执行")))),
                    fragment((permission_row_label(state, "所有者", |m| m.owner_name.as_deref()), bit(ui.clone(), 0o400, "所有者", "读取"), bit(ui.clone(), 0o200, "所有者", "写入"), bit(ui.clone(), 0o100, "所有者", "执行"))),
                    fragment((permission_row_label(state, "组", |m| m.group_name.as_deref()), bit(ui.clone(), 0o040, "组", "读取"), bit(ui.clone(), 0o020, "组", "写入"), bit(ui.clone(), 0o010, "组", "执行"))),
                    fragment((text().content(i18n::workspace_label(state, "其他用户")), bit(ui.clone(), 0o004, "其他用户", "读取"), bit(ui.clone(), 0o002, "其他用户", "写入"), bit(ui.clone(), 0o001, "其他用户", "执行"))),
                )),
                row().class("permission-mode-row").fill((
                    text().content(i18n::workspace_label(state, "八进制权限")),
                    input().class("permission-mode").name(i18n::workspace_label(state, "八进制权限")).value(state.map(|s| s.properties.as_ref().map(|p| p.mode.clone()).unwrap_or_default()))
                        .enabled(state.map(editable)).on(value_changed, { let mode_ui = mode_ui.clone(); move |event| if let Event::ValueChanged { value, .. } = event { mode_ui.state.revise(|s| if let Some(p) = &mut s.properties { p.mode = value; p.dirty = true; p.saved = false; p.preview = None; }); } }),
                    text().class("subtle").content("000–7777"),
                )),
                text().class("subtle").content(i18n::workspace_label(state, "特殊位通过四位八进制值设置；读写执行勾选会保留特殊位。")),
                scope_controls(ui.clone()),
            )) }).otherwise(move || text().class("subtle").content(i18n::workspace_label(state, "本地 Windows 权限由系统 ACL 管理；此处仅查看基本信息。"))),
            text().class("property-feedback").content(state.map(|s| s.properties.as_ref().map(|p| {
                let tr = |label: &str| i18n::translate_for(label, i18n::workspace_language(s));
                if p.pending.is_some() && uses_helper(p) && p.preview.is_none() { tr("正在统计受影响的项目…") }
                else if p.pending.is_some() { tr("正在保存权限…") }
                else if p.metadata_request.is_some() { tr("正在读取属性…") }
                else if !p.error.is_empty() { tr(&p.error) }
                else if p.saved { tr("权限已保存") }
                else if p.preview.is_some() { preview_text(p, i18n::workspace_language(s)) }
                else if uses_helper(p) { change(p).err().map(|e| tr(&e)).unwrap_or_default() }
                else if p.dirty { permissions::parse(&p.mode).err().map(|e| tr(&e.to_string())).unwrap_or_default() }
                else { String::new() }
            }).unwrap_or_default())),
        )),
            when(state.map(|s| s.properties.as_ref().is_some_and(|p| p.remote)), move || {
                let apply = apply.clone(); sapid::button().class("button primary").label(state.map(|s| i18n::translate_for(match s.properties.as_ref() { Some(p) if uses_helper(p) && p.preview.is_some() => "应用更改", Some(p) if uses_helper(p) => "统计受影响的项目", _ => "保存权限" }, i18n::workspace_language(s))))
                    .enabled(state.map(|s| editable(s) && s.properties.as_ref().is_some_and(|p| if uses_helper(p) { change(p).is_ok() } else { p.dirty && permissions::parse(&p.mode).is_ok() })))
                    .on_press(move || save(&apply))
            })
        )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor(mode: &str, dirty: bool, recursive: bool, owner: &str) -> Editor {
        Editor {
            remote: true,
            entries: Vec::new(),
            epoch: 0,
            metadata_request: None,
            metadata: None,
            mode: mode.into(),
            dirty,
            blocked: false,
            error: String::new(),
            saved: false,
            pending: None,
            cancel: None,
            recursive,
            scheme: Scheme::Same,
            file_mode: String::new(),
            symbolic: String::new(),
            owner: owner.into(),
            group: String::new(),
            preview: None,
        }
    }

    #[test]
    fn refused_disconnect_does_not_cancel_a_pending_permissions_change() {
        let mut session = ServerSession::new(String::new());
        let mut properties = editor("755", true, true, "owner");
        let cancel = Arc::new(AtomicBool::new(false));
        properties.cancel = Some(cancel.clone());
        properties.pending = Some(1);
        session.properties = Some(properties);
        session.system_task_running = true;
        assert!(session.session_mut().begin_disconnect().is_err());
        assert!(!cancel.load(Ordering::Relaxed));
        session.system_task_running = false;
        session.session_mut().begin_disconnect().unwrap();
        assert!(cancel.load(Ordering::Relaxed));
    }

    #[test]
    fn ownership_only_changes_keep_modes_even_recursively() {
        let change = change(&editor("0755", false, true, "www-data")).unwrap();
        assert_eq!(change.modes, ModeChange::Keep);
        assert_eq!(change.owner.as_deref(), Some("www-data"));
        assert!(uses_helper(&editor("0755", false, false, "www-data")));
        assert!(!uses_helper(&editor("0755", true, false, "")));
        // Nothing edited: nothing to change.
        assert!(super::change(&editor("0755", false, true, "")).is_err());
    }

    #[test]
    fn recursive_same_mode_keeps_special_bits_on_folders_only() {
        let change = change(&editor("2775", true, true, "")).unwrap();
        assert_eq!(
            change.modes,
            ModeChange::Set {
                file: Some(0o775),
                folder: Some(0o2775)
            }
        );
        // The selected items alone get exactly the mode entered.
        let change = super::change(&editor("4755", true, false, "")).unwrap();
        assert_eq!(
            change.modes,
            ModeChange::Set {
                file: Some(0o4755),
                folder: Some(0o4755)
            }
        );
    }
}
