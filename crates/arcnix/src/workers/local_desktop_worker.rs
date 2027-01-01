use std::path::PathBuf;
use std::sync::atomic::Ordering;

use anyhow::{Result, ensure};
use arcnix_core::config::model::FileEntry;
use arcnix_core::connection::file_capabilities::{
    BoundedFileReader, DirectoryReader, DocumentDestinationWriter, DocumentReader, DocumentWriter,
    EntryKind, FileEntryCreator, FileRenamer,
};
use arcnix_core::connection::local_desktop::{Target, join};
use arcnix_core::desktop::desktop_customization::DesktopItems;
use arcnix_core::desktop::settings_capabilities::{
    DesktopPreferencesReader, DesktopPreferencesWriter, HostClockReader, LocalDesktopPreferences,
};
use arcnix_core::observability::host_capabilities::DiskInventoryReader;
use arcnix_core::observability::metrics::ResourceReader;

use super::worker::{Action, FileFailure, Update, create_named_entry};
use crate::server_apps_worker::{Action as AppAction, Reply};

pub(super) struct Session {
    pub target: Target,
    pub home: String,
    pub prefs: PathBuf,
}

fn message<T>(result: Result<T>) -> Result<T, String> {
    result.map_err(|e| format!("{e:#}"))
}

impl Session {
    fn apps(&self, action: AppAction, active: &dyn Fn() -> bool) -> Result<Reply> {
        let target = &self.target;
        Ok(match action {
            AppAction::Git(request) => Reply::Git(crate::code_editor::source_control::native(
                target, *request, active,
            )?),
            AppAction::SystemPower(action) => {
                target.system_power(action)?;
                Reply::Operated
            }
            AppAction::Discover => Reply::Applications(Default::default()),
            AppAction::Clock => Reply::Clock(target.read_host_clock()?),
            AppAction::DeviceInfo => Reply::DeviceInfo(target.device_info()?),
            AppAction::EditorSearch(request) => {
                Reply::EditorSearch(crate::code_editor::search::run(target, *request, active)?)
            }
            AppAction::Disks => Reply::Disks(target.read_disk_inventory()?),
            AppAction::ShellHistory(_) => {
                ensure!(
                    matches!(target, Target::Native),
                    "Shell history is available for this computer's own shells"
                );
                Reply::ShellHistory(arcnix_core::connection::shell_history::read_local(
                    std::path::Path::new(&self.home),
                )?)
            }
            AppAction::ReadTimeZone => {
                Reply::TimeZone(arcnix_core::desktop::desktop_time_zone::TimeZones {
                    system: false,
                    name: None,
                    choices: Vec::new(),
                })
            }
            AppAction::FileLocations => Reply::FileLocations(target.locations(&self.home)?),
            AppAction::RemoveWallpaperCache(request) => {
                request.remove_cached()?;
                Reply::WallpaperRemoved
            }
            AppAction::ReadWallpaper(request) => Reply::Wallpaper(request.local(target)?),
            AppAction::ReadImage(path, _) => {
                let image =
                    arcnix_core::desktop::desktop_customization::read_image(&path, |limit| {
                        target.read_file_while(&path, limit, active)
                    })?;
                ensure!(active(), "File read canceled");
                Reply::Image(image.try_into()?)
            }
            AppAction::FileItem(path) => Reply::FileItem(target.metadata(&path)?),
            AppAction::PickerEntries(paths) => {
                let mut entries = Vec::new();
                for path in paths {
                    if let Ok(m) = target.metadata(&path)
                        && !m.symlink
                    {
                        entries.push(FileEntry {
                            hidden_attribute: m.hidden_attribute,
                            name: arcnix_core::files::file_associations::filename(&path).into(),
                            path,
                            is_dir: m.directory,
                            is_symlink: false,
                            size: m.size,
                            modified: m.modified,
                            permissions: m.mode,
                        });
                    }
                }
                Reply::PickerEntries(entries)
            }
            AppAction::DesktopItems => {
                let location = target
                    .locations(&self.home)?
                    .into_iter()
                    .find(|loc| loc.name == "Desktop");
                let exists = location.is_some();
                let path = location.map_or_else(|| join(&self.home, "Desktop"), |loc| loc.path);
                let mut entries = if exists {
                    target.list_entries(&path)?.entries
                } else {
                    Vec::new()
                };
                entries.retain(|e| !e.is_hidden() && !e.name.chars().any(char::is_control));
                entries.truncate(128);
                Reply::DesktopItems(DesktopItems {
                    home: self.home.clone(),
                    path,
                    exists,
                    entries,
                })
            }
            AppAction::ReadPreferences => {
                Reply::Preferences(LocalDesktopPreferences(&self.prefs).read_desktop_preferences()?)
            }
            AppAction::WritePreferences(pending) => Reply::SavedPreferences(
                LocalDesktopPreferences(&self.prefs).save_desktop_preferences(&pending)?,
            ),
            _ => anyhow::bail!("This action is unavailable on the local desktop"),
        })
    }

    pub fn dispatch(
        &mut self,
        action: Action,
        active: &dyn Fn() -> bool,
    ) -> std::ops::ControlFlow<Update, Action> {
        let target = &self.target;
        let file_result = |r: anyhow::Result<_>| r.map_err(|error| FileFailure::from_error(&error));
        std::ops::ControlFlow::Break(match action {
            #[cfg(target_os = "macos")]
            Action::CopilotFile {
                path,
                read,
                guard: Some(guard),
            } => {
                use arcnix_core::automation::copilot::local_files;
                Update::CopilotFile(message(if read {
                    local_files::attachment_file(
                        &guard,
                        &path,
                        super::worker::COPILOT_FILE_LIMIT,
                        active,
                    )
                } else {
                    local_files::attachment_path(&guard, &path)
                        .map(|checked| checked.map(|()| Vec::new()))
                }))
            }
            Action::MetricsSample(gpu) => Update::Metrics(message(target.sample_monitor(gpu))),
            Action::Keepalive => Update::Alive,
            Action::Remote(path) => match target.list_entries(&path) {
                Ok(listing) => Update::Remote(listing),
                Err(error) => Update::BrowseError {
                    remote: true,
                    message: format!("{error:#}"),
                },
            },
            Action::Children { remote: true, path } => Update::Children {
                result: message(target.list_entries(&path)),
                parent: path,
                remote: true,
            },
            Action::CreateEntry {
                remote: true,
                parent,
                default_name,
                exact,
                directory,
            } => {
                match create_named_entry(&default_name, exact, |name| {
                    target.try_create_named(&parent, name, EntryKind::from_directory(directory))
                }) {
                    Ok(name) => Update::Created {
                        remote: true,
                        name,
                        directory,
                    },
                    Err(error) => Update::Error(format!("{error:#}")),
                }
            }
            Action::Delete {
                remote: true,
                mut targets,
                cancel,
                sudo,
            } => Update::Deleted {
                remote: true,
                result: (|| -> Result<usize> {
                    ensure!(
                        sudo.is_none() && matches!(target, Target::Native),
                        "Deletion is unavailable for this host"
                    );
                    for item in &mut targets {
                        ensure!(!item.symlink, "Cannot delete a link");
                        #[cfg(windows)]
                        {
                            let path =
                                arcnix_core::connection::local_desktop::windows_host::physical(
                                    &item.path,
                                )?;
                            item.path = path
                                .into_os_string()
                                .into_string()
                                .map_err(|_| anyhow::anyhow!("Invalid path"))?;
                        }
                    }
                    arcnix_core::files::local::delete_with_progress(
                        &targets,
                        || {
                            ensure!(
                                active() && !cancel.load(Ordering::Relaxed),
                                "Deletion canceled"
                            );
                            Ok(())
                        },
                        |_| {},
                    )
                })()
                .map_err(|e| FileFailure::from_error(&e)),
            },
            Action::RemoteRename(from, to) => match target.rename_entry(&from, &to) {
                Ok(()) => Update::Renamed {
                    remote: true,
                    name: arcnix_core::files::file_associations::filename(&to).into(),
                },
                Err(error) => Update::Error(format!("{error:#}")),
            },
            Action::ResolveFileAlias(path) => {
                Update::FileAlias(message(target.resolve_alias(&path)))
            }
            Action::FileMetadata(path) => {
                Update::FileMetadata(message(target.file_properties(&path)))
            }
            Action::TextRead { path, cancel, sudo } => Update::TextFile(file_result((|| {
                ensure!(sudo.is_none(), "Local editing uses the current account");
                target.read_document(&path, &|| {
                    ensure!(!cancel.load(Ordering::Acquire), "Read cancelled");
                    Ok(())
                })
            })(
            ))),
            Action::TextSave {
                document,
                content,
                cancel,
                sudo,
            } => Update::TextFile(file_result((|| {
                ensure!(sudo.is_none(), "Local editing uses the current account");
                target.save_document(&document, &content, &|| {
                    ensure!(!cancel.load(Ordering::Acquire), "Save cancelled");
                    Ok(())
                })
            })())),
            Action::TextSaveAs {
                path,
                bytes,
                replace,
                cancel,
            } => Update::TextFile(file_result(target.write_document_destination(
                &path,
                &bytes,
                replace,
                &|| {
                    ensure!(!cancel.load(Ordering::Acquire), "Save cancelled");
                    Ok(())
                },
            ))),
            Action::ServerApps(action) => {
                Update::ServerApps(Box::new(message(self.apps(action, active))))
            }
            other => return std::ops::ControlFlow::Continue(other),
        })
    }
}
