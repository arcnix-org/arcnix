use arcnix_core::software::compose_apps::{self, Project, Projects};

use crate::*;

#[derive(Clone, Default)]
pub(crate) struct ComposeState {
    projects: Option<Projects>,
    selected: String,
    pending: Option<u64>,
    error: String,
    preview: bool,
}
/// The names of the projects Arcnix manages, once they have been listed.
pub(crate) fn project_names(s: &State) -> Vec<String> {
    s.compose
        .projects
        .as_ref()
        .map(|p| {
            p.entries
                .iter()
                .map(|e| e.definition.name().to_owned())
                .collect()
        })
        .unwrap_or_default()
}
/// How many projects Arcnix manages, once they have been listed.
pub(crate) fn project_count(s: &State) -> Option<usize> {
    s.compose.projects.as_ref().map(|p| p.entries.len())
}
fn ready(s: &State) -> bool {
    s.connected && s.compose.pending.is_none()
}
fn selected(s: &State) -> Option<Project> {
    s.compose
        .projects
        .as_ref()?
        .entries
        .iter()
        .find(|p| p.definition.name() == s.compose.selected)
        .cloned()
}
impl Ui {
    pub(crate) fn open_compose_project(&self, name: String) {
        self.state.revise(|s| {
            s.docker.view = 3;
            s.compose.selected = name;
            s.compose.preview = false;
        });
        self.open_desktop_app(WorkspacePage::Docker);
        self.compose_refresh();
    }
    pub(crate) fn compose_enter(&self) {
        if self
            .state
            .with(|s| s.compose.projects.is_none() && s.compose.error.is_empty() && ready(s))
        {
            self.compose_refresh();
        }
    }
    pub(crate) fn compose_refresh(&self) {
        if !self.state.with(ready) {
            return;
        }
        let serial = self.send(Action::ServerApps(server_apps_worker::Action::ComposeList));
        self.state.revise(|s| {
            s.compose.pending = Some(serial);
            s.compose.error.clear();
        });
    }
    fn compose_action(&self, action: compose_apps::Action) {
        if let Some(p) = self.state.with(selected) {
            match compose_apps::action(&p, action) {
                Ok(t) => self.choose_server_script(t),
                Err(e) => self.state.revise(|s| s.compose.error = format!("{e:#}")),
            }
        }
    }
}
pub(crate) fn apply(
    session: &mut SessionMut<'_>,
    serial: u64,
    result: std::result::Result<server_apps_worker::Reply, String>,
) -> Option<std::result::Result<server_apps_worker::Reply, String>> {
    if session.compose.pending != Some(serial) {
        return match result {
            Ok(server_apps_worker::Reply::ComposeProjects(_)) => None,
            other => Some(other),
        };
    }
    session.compose.pending = None;
    match result {
        Ok(server_apps_worker::Reply::ComposeProjects(v)) => {
            if !v
                .entries
                .iter()
                .any(|p| p.definition.name() == session.compose.selected)
            {
                session.compose.selected = v
                    .entries
                    .first()
                    .map(|p| p.definition.name().to_owned())
                    .unwrap_or_default();
            }
            session.compose.projects = Some(v);
        }
        Err(e) => session.compose.error = e,
        _ => session.compose.error = "Invalid Compose project response".into(),
    }
    None
}
pub(crate) fn projects(ui: Ui) -> impl Widget {
    let state = ui.state;
    let apply = ui.clone();
    let stop = ui.clone();
    let restart = ui.clone();
    let remove = ui.clone();
    let folder = ui.clone();
    let idle = |s: &State| ready(s) && selected(s).is_some() && !scripts_ui::busy(s);
    col().class("compose-projects").fill((
        text()
            .class("error")
            .content(state.map(|s| s.compose.error.clone())),
        when(
            state.map(|s| {
                s.compose
                    .projects
                    .as_ref()
                    .is_some_and(|p| p.entries.is_empty())
            }),
            || {
                col().class("docker-empty").fill((
                    text()
                        .class("docker-empty-title")
                        .content(i18n::bind("No Compose projects")),
                    text().content(i18n::bind(
                        "Install an application with Docker Compose to manage it here.",
                    )),
                ))
            },
        ),
        col().class("compose-project-list docker-table").fill(
            each(state.map(|s| {
                s.compose
                    .projects
                    .as_ref()
                    .map(|p| p.entries.clone())
                    .unwrap_or_default()
            }))
            .key(|p| p.definition.name().to_owned())
            .children(move |item| {
                let p = item.value;
                sapid::button()
                    .class("compose-project-row")
                    .name(p.map(|p| p.definition.name().to_owned()))
                    .pressed(state.map(move |s| s.compose.selected == p.get().definition.name()))
                    .fill((
                        text()
                            .class("docker-resource-name")
                            .content(p.map(|p| p.definition.name().to_owned())),
                        text()
                            .class("docker-resource-image")
                            .content(p.map(|p| p.definition.image().to_owned())),
                        text()
                            .class("docker-chip")
                            .content(p.map(|p| p.definition.address())),
                    ))
                    .on_press(move || {
                        state.revise(|s| s.compose.selected = p.get().definition.name().to_owned())
                    })
            }),
        ),
        when(state.map(|s| selected(s).is_some()), move || {
            let apply = apply.clone();
            let update = apply.clone();
            let stop = stop.clone();
            let restart = restart.clone();
            let remove = remove.clone();
            let folder = folder.clone();
            col().class("compose-project-panel").fill((
                text().class("docker-detail-name").content(state.map(|s| {
                    selected(s)
                        .map(|p| p.definition.name().to_owned())
                        .unwrap_or_default()
                })),
                text()
                    .class("compose-project-path")
                    .selectable(true)
                    .content(state.map(|s| {
                        s.compose
                            .projects
                            .as_ref()
                            .and_then(|v| {
                                selected(s).map(|p| {
                                    format!("{}/{}/compose.yaml", v.root, p.definition.name())
                                })
                            })
                            .unwrap_or_default()
                    })),
                row().class("compose-actions").fill((
                    btn("Apply…", move || {
                        apply.compose_action(compose_apps::Action::Apply)
                    })
                    .class("button compact")
                    .enabled(state.map(idle)),
                    btn("Update…", move || {
                        update.compose_action(compose_apps::Action::Update)
                    })
                    .class("button compact")
                    .enabled(state.map(idle)),
                    btn("Stop project…", move || {
                        stop.compose_action(compose_apps::Action::Stop)
                    })
                    .class("button compact")
                    .enabled(state.map(idle)),
                    btn("Restart project…", move || {
                        restart.compose_action(compose_apps::Action::Restart)
                    })
                    .class("button compact")
                    .enabled(state.map(idle)),
                    text_action("Open folder", Icon::Folder)
                        .class("button with-icon compact")
                        .enabled(state.map(|s| s.sftp_available && selected(s).is_some()))
                        .on_press(move || {
                            let path = state.with(|s| {
                                s.compose.projects.as_ref().and_then(|v| {
                                    selected(s)
                                        .map(|p| format!("{}/{}", v.root, p.definition.name()))
                                })
                            });
                            if let Some(path) = path {
                                folder.open_desktop_app(WorkspacePage::Files(0));
                                file_browser::navigate(&folder, true, path);
                            }
                        }),
                    btn("Compose file", move || {
                        state.revise(|s| s.compose.preview = !s.compose.preview)
                    })
                    .class("button compact")
                    .pressed(state.map(|s| s.compose.preview)),
                    btn("Remove project…", move || {
                        remove.compose_action(compose_apps::Action::Remove)
                    })
                    .class("button compact docker-remove")
                    .enabled(state.map(idle)),
                )),
                when(state.map(|s| s.compose.preview), move || {
                    text()
                        .class("compose-preview")
                        .selectable(true)
                        .content(state.map(|s| selected(s).map(|p| p.yaml).unwrap_or_default()))
                }),
            ))
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parked_compose_reply_and_duplicate_error_stay_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(dir.path().join("config.json"));
        let mut state = State::new(AppConfig::default(), String::new(), String::new());
        let key = Some("A".to_owned());
        state.selected = Some("B".into());
        state.compose.pending = Some(50);

        let mut parked = ServerSession::new(String::new());
        parked.selected = key.clone();
        parked.compose.pending = Some(10);
        state.parked.insert(key.clone(), parked);

        assert!(matches!(
            state.apply_session_server_app_reply(
                &session_routing::Target::Parked,
                &key,
                10,
                Err("compose failed".into()),
                &store,
            ),
            Ok(server_apps_ui::SessionFollowUp::None)
        ));
        assert!(state.parked[&key].compose.pending.is_none());
        assert_eq!(state.parked[&key].compose.error, "compose failed");
        assert_eq!(state.compose.pending, Some(50));
        assert!(state.compose.error.is_empty());

        // Duplicate error after retry starts does not clobber the newer request.
        state.parked.get_mut(&key).unwrap().compose.pending = Some(11);
        state.parked.get_mut(&key).unwrap().compose.error.clear();
        assert!(
            state
                .apply_session_server_app_reply(
                    &session_routing::Target::Parked,
                    &key,
                    10,
                    Err("duplicate".into()),
                    &store,
                )
                .is_err()
        );
        assert_eq!(state.parked[&key].compose.pending, Some(11));
        assert!(state.parked[&key].compose.error.is_empty());
    }
}
