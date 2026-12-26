use arcnix_core::automation::ai_agent::Ticket;
use arcnix_core::connection::remote::RemoteSession;
use arcnix_core::desktop::settings_capabilities::{
    DesktopPreferencesReader, DesktopPreferencesWriter, HostClockReader, SystemTimeZoneReader,
    SystemTimeZoneWriter,
};
use arcnix_core::desktop::{desktop_customization, desktop_time_zone, server_apps, sync};
use arcnix_core::observability::host_capabilities::{
    DiskInventoryReader, NetworkInventoryReader, ProcessInventoryReader,
};
use arcnix_core::software::docker;
use arcnix_core::software::software_capabilities::{
    ComposeProjectReader, ContainerController, ContainerInventoryReader, SoftwareCatalogReader,
};

pub enum Action {
    Discover,
    Clock,
    DeviceInfo,
    SystemUpdate,
    SystemPower(arcnix_core::connection::host::PowerAction),
    ReadTimeZone,
    SetTimeZone(String),
    FileLocations,
    FileItem(String),
    ReadImage(String, crate::media::ReadInterest),
    ReadWallpaper(arcnix_core::desktop::wallpaper_cache::Request),
    RemoveWallpaperCache(arcnix_core::desktop::wallpaper_cache::Request),
    PickerEntries(Vec<String>),
    PickerTrash,
    CheckDesktopPaths(Vec<String>),
    DesktopItems,
    SoftwareInventory,
    Disks,
    NetworkSettings,
    Processes,
    /// A read-only tool call from the assistant's agent.
    AgentTool(arcnix_core::automation::ai_agent::Tool, Ticket),
    /// The server's system, for the assistant's agent.
    AgentSystem(Ticket),
    /// Recent commands from the account's shell history files.
    ShellHistory(std::sync::Arc<std::sync::atomic::AtomicBool>),
    /// Reads one Linux process for its details dialog.
    ProcessDetails(u32),
    /// Signals the process its details showed. The sudo password goes on
    /// standard input; this enum is never logged.
    ProcessSignal {
        target: Box<arcnix_core::observability::process_actions::Target>,
        administrator: bool,
        sudo: zeroize::Zeroizing<String>,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
    SoftwareQuery {
        source: arcnix_core::software::software_install::Source,
        query: Option<String>,
    },
    ComposeList,
    /// Whether the server has Octoscode, and where. Runs nothing it finds, and changes nothing.
    Octoscode,
    /// Puts the reviewed installation script in a file for the person to run. Installs nothing.
    OctoscodeInstaller(Box<arcnix_core::software::octoscode_install::Installation>),
    /// Runs `--version` of the programs that were found and shown.
    OctoscodeVersions(Box<arcnix_core::software::octoscode::Found>),
    ReadPreferences,
    #[cfg(windows)]
    ReadCookies(String),
    #[cfg(windows)]
    WriteCookies(String, sync::Revision, Vec<u8>),
    WritePreferences(Box<sync::Pending<server_apps::DesktopPreferences>>),
    DockerSnapshot,
    DockerImages,
    DockerStats(String),
    DockerInspect(String),
    DockerVolume(String),
    DockerLogs(String, u16),
    DockerOperate(String, docker::Operation),
    DockerDaemon,
    DockerMirrorTest(String),
    DockerImageConfig(String),
    DockerDiskUsage,
    DockerRemoveImage {
        target: String,
        id: String,
    },
    DockerPrune(docker::Prune),
    DockerLogins,
    /// The password goes to `docker login` on standard input. This enum is
    /// never printed, so it doesn't reach logs.
    DockerLogin {
        registry: String,
        username: String,
        password: zeroize::Zeroizing<String>,
    },
    DockerLogout(String),
    DockerNetworks,
    NginxRead,
    /// A command from `nginx::logs_command`.
    NginxLogs(String),
    /// A command from `nginx::certificates_command`.
    NginxCertificates(String),
    RedisRead(std::collections::BTreeMap<String, arcnix_core::software::redis::Auth>),
    RedisScan {
        endpoint: arcnix_core::software::redis::Endpoint,
        auth: Option<arcnix_core::software::redis::Auth>,
        db: u8,
        cursor: String,
        pattern: String,
    },
    RedisReadKey {
        endpoint: arcnix_core::software::redis::Endpoint,
        auth: Option<arcnix_core::software::redis::Auth>,
        db: u8,
        key: String,
    },
    RedisDiagnostics {
        endpoint: arcnix_core::software::redis::Endpoint,
        auth: Option<arcnix_core::software::redis::Auth>,
    },
    RedisWrite {
        mode: arcnix_core::software::redis::WriteMode,
        endpoint: arcnix_core::software::redis::Endpoint,
        auth: Option<arcnix_core::software::redis::Auth>,
        db: u8,
        op: arcnix_core::software::redis::WriteOp,
    },
    /// Reads Fail2ban, applying `change` first when given. The sudo password
    /// goes on standard input; this enum is never printed.
    Fail2ban {
        change: Option<arcnix_core::software::fail2ban::Change>,
        sudo: zeroize::Zeroizing<String>,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
    CaddyRead,
    /// Formats a Caddyfile with the instance's `caddy fmt`.
    CaddyFormat {
        instance: Box<arcnix_core::software::caddy::Instance>,
        text: String,
    },
    CaddyCertificates(String),
    /// Reads UFW, or applies a change behind its restore timer.
    Firewall {
        change: Option<arcnix_core::software::firewall::Change>,
        sudo: zeroize::Zeroizing<String>,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
    ScheduleRead,
    /// Other users' crontabs, through sudo.
    ScheduleSpool {
        sudo: zeroize::Zeroizing<String>,
        implementation: arcnix_core::automation::scheduled_jobs::Implementation,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
    /// Edits the account's crontab or an Arcnix timer, then reads the
    /// schedule again. The sudo password goes on standard input; this enum
    /// is never printed.
    ScheduleChange {
        change: arcnix_core::automation::schedule_changes::Change,
        sudo: zeroize::Zeroizing<String>,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
    /// Checks an `OnCalendar=` expression with the server's systemd.
    ScheduleCalendar(String),
}
pub enum Reply {
    Applications(server_apps::Applications),
    Clock(server_apps::ClockSample),
    DeviceInfo(arcnix_core::desktop::device_info::DeviceInfo),
    SystemUpdate(arcnix_core::software::system_update::Snapshot),
    TimeZone(desktop_time_zone::TimeZones),
    FileLocations(Vec<arcnix_core::connection::remote::FileLocation>),
    FileItem(arcnix_core::files::permissions::Metadata),
    Image(crate::image_viewer::Picture),
    Wallpaper(arcnix_core::desktop::wallpaper_cache::Cached),
    WallpaperRemoved,
    PickerEntries(Vec<arcnix_core::config::model::FileEntry>),
    MissingDesktopPaths {
        paths: Vec<String>,
        unchecked: usize,
    },
    DesktopItems(desktop_customization::DesktopItems),
    SoftwareInventory(arcnix_core::software::software_catalog::Inventory),
    Disks(arcnix_core::observability::disks::Snapshot),
    NetworkSettings(
        arcnix_core::connection::host::HostOs,
        arcnix_core::observability::network::Snapshot,
    ),
    Processes(Vec<arcnix_core::observability::processes::Process>),
    AgentTool(String),
    AgentSystem(arcnix_core::connection::host::HostOs),
    AgentStopped,
    ShellHistory(Vec<String>),
    Octoscode(Box<arcnix_core::software::octoscode::Found>),
    /// The line that runs the installation script.
    OctoscodeInstaller(String),
    ProcessDetails(Box<arcnix_core::observability::process_actions::Details>),
    ProcessSignal(arcnix_core::observability::process_actions::Outcome),
    SoftwarePackages(Vec<arcnix_core::software::packages::Package>),
    ComposeProjects(arcnix_core::software::compose_apps::Projects),
    Preferences(server_apps::DesktopPreferences),
    #[cfg(windows)]
    Cookies(sync::Snapshot),
    #[cfg(windows)]
    CookiesSaved(bool),
    SavedPreferences(server_apps::DesktopPreferences),
    Snapshot(docker::Snapshot),
    Images(Vec<docker::Image>),
    ContainerStats(docker::Stats),
    Container(docker::ContainerDetails),
    Volume(docker::VolumeDetails),
    Logs(String),
    Operated,
    DockerDaemon(arcnix_core::software::docker_daemon::Daemon),
    MirrorTest(arcnix_core::software::docker_daemon::MirrorTest),
    ImageConfig(arcnix_core::software::docker::ImageConfig),
    DiskUsage(Vec<docker::Usage>),
    Cleaned(String),
    Logins(Vec<docker::Login>),
    LoggedIn(String),
    Networks(Vec<docker::Network>),
    Nginx(arcnix_core::software::nginx::Reading),
    NginxLogs(String),
    NginxCertificates(arcnix_core::software::nginx::Certificates),
    Redis(arcnix_core::software::redis::Reading),
    RedisKeys(arcnix_core::software::redis::ScanPage),
    RedisKeyValue(arcnix_core::software::redis::KeyValue),
    RedisDiagnostics(arcnix_core::software::redis::Diagnostics),
    RedisWritten,
    Fail2ban(arcnix_core::software::fail2ban::Reading),
    Caddy(arcnix_core::software::caddy::Reading),
    CaddyFormatted(String),
    CaddyCertificates(arcnix_core::software::nginx::Certificates),
    Firewall(arcnix_core::software::firewall::Reading),
    Schedule(arcnix_core::automation::scheduled_jobs::Reading),
    ScheduleSpool(arcnix_core::automation::scheduled_jobs::Spool),
    /// sudo's answer to the change (it ran only when granted), and the
    /// schedule read afterwards, or why that read failed. A failed read
    /// doesn't undo the change, so it isn't reported as the change failing.
    ScheduleChanged(
        arcnix_core::automation::administrator::Access,
        Result<arcnix_core::automation::scheduled_jobs::Reading, String>,
    ),
    ScheduleCalendar(arcnix_core::automation::schedule_changes::Calendar),
}
/// Applies a firewall change on a thread of its own. It opens its own SSH
/// connection to read and apply, and opens another one, a fresh handshake,
/// to confirm, so the worker's session is never held for the minutes a slow
/// confirmation or rollback can take.
pub fn firewall_change(
    profile: &arcnix_core::config::model::ServerProfile,
    fingerprint: &str,
    secret: &str,
    change: &arcnix_core::software::firewall::Change,
    sudo: &str,
    cancel: &std::sync::atomic::AtomicBool,
) -> anyhow::Result<Reply> {
    let open = || {
        arcnix_core::connection::remote::PendingConnection::open_for_known_host(
            profile,
            fingerprint,
        )?
        .authenticate(secret, fingerprint)
    };
    let session = open()?;
    Ok(Reply::Firewall(arcnix_core::software::firewall::change(
        &session,
        change,
        Some(sudo).filter(|password| !password.is_empty()),
        profile.connection.unwrap_or_default().timeout_seconds,
        cancel,
        &open,
    )?))
}

/// Reads UFW; the server's connection timeout sets the restore window shown.
pub fn firewall_read(
    session: &RemoteSession,
    sudo: &str,
    timeout_seconds: u32,
    cancel: &std::sync::atomic::AtomicBool,
) -> anyhow::Result<Reply> {
    Ok(Reply::Firewall(arcnix_core::software::firewall::read(
        session,
        Some(sudo).filter(|password| !password.is_empty()),
        timeout_seconds,
        cancel,
    )?))
}

pub fn handle(
    session: &RemoteSession,
    action: Action,
    active: &dyn Fn() -> bool,
) -> anyhow::Result<Reply> {
    Ok(match action {
        // The worker runs these itself: they need the connection details.
        Action::Firewall { .. } => anyhow::bail!("Connect a server first"),
        Action::SystemPower(action) => {
            session.system_power(action)?;
            Reply::Operated
        }
        Action::SoftwareInventory => Reply::SoftwareInventory(session.read_software_catalog()?),
        Action::SoftwareQuery { source, query } => {
            Reply::SoftwarePackages(session.query_software_source(source, query.as_deref())?)
        }
        Action::ComposeList => Reply::ComposeProjects(session.read_compose_projects()?),
        Action::Disks => Reply::Disks(session.read_disk_inventory()?),
        Action::NetworkSettings => {
            Reply::NetworkSettings(session.host_os()?, session.read_network_inventory()?)
        }
        Action::Processes => Reply::Processes(session.read_process_inventory()?),
        Action::AgentTool(_, ticket) | Action::AgentSystem(ticket) if ticket.cancelled() => {
            Reply::AgentStopped
        }
        Action::AgentTool(tool, _) => {
            Reply::AgentTool(arcnix_core::automation::ai_agent::run(session, &tool)?)
        }
        Action::AgentSystem(_) => Reply::AgentSystem(session.host_os()?),
        Action::ShellHistory(cancel) => Reply::ShellHistory(
            arcnix_core::connection::shell_history::read_remote(session, &cancel)?,
        ),
        Action::ProcessDetails(pid) => Reply::ProcessDetails(Box::new(
            arcnix_core::observability::process_actions::describe(
                session,
                pid,
                &std::sync::atomic::AtomicBool::new(false),
            )?,
        )),
        Action::ProcessSignal {
            target,
            administrator,
            sudo,
            cancel,
        } => Reply::ProcessSignal(arcnix_core::observability::process_actions::send(
            session,
            &target,
            administrator,
            (!sudo.is_empty()).then_some(sudo.as_str()),
            &cancel,
        )?),
        Action::Discover => Reply::Applications(server_apps::discover(session)?),
        Action::Clock => Reply::Clock(session.read_host_clock()?),
        Action::DeviceInfo => Reply::DeviceInfo(
            arcnix_core::desktop::device_info::DeviceInfo::read_remote(session)?,
        ),
        Action::Octoscode => {
            Reply::Octoscode(Box::new(arcnix_core::software::octoscode::find(session)?))
        }
        Action::OctoscodeInstaller(installation) => Reply::OctoscodeInstaller(
            arcnix_core::software::octoscode_install::stage(session, &installation)?,
        ),
        Action::OctoscodeVersions(found) => Reply::Octoscode(Box::new(
            arcnix_core::software::octoscode::check(session, &found)?,
        )),
        Action::SystemUpdate => {
            Reply::SystemUpdate(arcnix_core::software::system_update::read(session)?)
        }
        Action::ReadTimeZone => Reply::TimeZone(session.read_system_time_zone()?),
        Action::SetTimeZone(zone) => Reply::TimeZone(session.change_system_time_zone(&zone)?),
        Action::FileLocations => Reply::FileLocations(session.file_locations()?),
        Action::RemoveWallpaperCache(request) => {
            request.remove_cached()?;
            Reply::WallpaperRemoved
        }
        Action::ReadWallpaper(request) => Reply::Wallpaper(request.remote(session)?),
        Action::ReadImage(path, _) => {
            let image = desktop_customization::read_wallpaper(session, &path, active)?;
            anyhow::ensure!(active(), "File read canceled");
            Reply::Image(image.try_into()?)
        }
        Action::FileItem(path) => Reply::FileItem(session.file_metadata(&path)?),
        Action::PickerEntries(paths) => Reply::PickerEntries(picker_entries(
            session,
            paths.into_iter().map(|path| {
                let name = arcnix_core::files::file_associations::filename(&path).to_owned();
                (name, path)
            }),
        )?),
        Action::PickerTrash => Reply::PickerEntries(picker_entries(
            session,
            session
                .recycle(&arcnix_core::files::recycle::Operation::List, || Ok(()))?
                .into_iter()
                .filter_map(|item| {
                    let name =
                        arcnix_core::files::file_associations::filename(&item.original).to_owned();
                    Some((name, item.payload?.path))
                }),
        )?),
        Action::CheckDesktopPaths(paths) => {
            let (paths, unchecked) = session.find_missing_desktop_paths(paths)?;
            Reply::MissingDesktopPaths { paths, unchecked }
        }
        Action::DesktopItems => Reply::DesktopItems(desktop_customization::items(session)?),
        #[cfg(windows)]
        Action::ReadCookies(client) => {
            Reply::Cookies(sync::Document::Cookies(&client).read(session)?)
        }
        #[cfg(windows)]
        Action::WriteCookies(client, base, data) => {
            Reply::CookiesSaved(sync::Document::Cookies(&client).commit(session, &base, &data)?)
        }
        Action::ReadPreferences => Reply::Preferences(session.read_desktop_preferences()?),
        Action::WritePreferences(pending) => {
            Reply::SavedPreferences(session.save_desktop_preferences(&pending)?)
        }
        Action::DockerSnapshot => Reply::Snapshot(session.read_containers()?),
        Action::DockerImages => Reply::Images(session.read_container_images()?),
        Action::DockerStats(id) => Reply::ContainerStats(session.read_container_stats(&id)?),
        Action::DockerInspect(id) => Reply::Container(session.inspect_container(&id)?),
        Action::DockerVolume(name) => Reply::Volume(session.inspect_container_volume(&name)?),
        Action::DockerLogs(id, lines) => Reply::Logs(session.read_container_logs(&id, lines)?),
        Action::DockerDaemon => {
            Reply::DockerDaemon(arcnix_core::software::docker_daemon::read(session)?)
        }
        Action::DockerMirrorTest(mirror) => Reply::MirrorTest(
            arcnix_core::software::docker_daemon::test_mirror(session, &mirror)?,
        ),
        Action::DockerImageConfig(image) => Reply::ImageConfig(
            arcnix_core::software::docker::image_config(session, &image)?,
        ),
        Action::DockerDiskUsage => Reply::DiskUsage(docker::disk_usage(session)?),
        Action::DockerRemoveImage { target, id } => {
            Reply::Cleaned(docker::remove_image(session, &target, &id)?)
        }
        Action::DockerPrune(prune) => Reply::Cleaned(docker::prune(session, prune)?),
        Action::DockerLogins => Reply::Logins(docker::logins(session)?),
        Action::DockerLogin {
            registry,
            username,
            password,
        } => Reply::LoggedIn(docker::login(session, &registry, &username, &password)?),
        Action::DockerLogout(registry) => Reply::LoggedIn(docker::logout(session, &registry)?),
        Action::DockerNetworks => Reply::Networks(docker::networks(session)?),
        Action::NginxRead => Reply::Nginx(arcnix_core::software::nginx::read(session)?),
        Action::CaddyRead => Reply::Caddy(arcnix_core::software::caddy::read(session)?),
        Action::CaddyFormat { instance, text } => Reply::CaddyFormatted(
            arcnix_core::software::caddy::format(session, &instance, &text)?,
        ),
        Action::CaddyCertificates(command) => Reply::CaddyCertificates(
            arcnix_core::software::nginx::read_certificates(session, &command)?,
        ),
        Action::ScheduleRead => {
            Reply::Schedule(arcnix_core::automation::scheduled_jobs::read(session)?)
        }
        Action::ScheduleSpool {
            sudo,
            implementation,
            cancel,
        } => Reply::ScheduleSpool(arcnix_core::automation::scheduled_jobs::read_spool(
            session,
            Some(sudo.as_str()).filter(|p| !p.is_empty()),
            implementation,
            &cancel,
        )?),
        Action::ScheduleChange {
            change,
            sudo,
            cancel,
        } => {
            let access = arcnix_core::automation::schedule_changes::change(
                session,
                &change,
                Some(sudo.as_str()).filter(|p| !p.is_empty()),
                &cancel,
            )?;
            let reading = arcnix_core::automation::scheduled_jobs::read(session)
                .map_err(|error| format!("{error:#}"));
            Reply::ScheduleChanged(access, reading)
        }
        Action::ScheduleCalendar(calendar) => Reply::ScheduleCalendar(
            arcnix_core::automation::schedule_changes::check_calendar(session, &calendar)?,
        ),
        Action::NginxLogs(command) => {
            Reply::NginxLogs(arcnix_core::software::nginx::read_logs(session, &command)?)
        }
        Action::NginxCertificates(command) => Reply::NginxCertificates(
            arcnix_core::software::nginx::read_certificates(session, &command)?,
        ),
        Action::RedisRead(auth) => {
            Reply::Redis(arcnix_core::software::redis::read(session, &auth)?)
        }
        Action::RedisScan {
            endpoint,
            auth,
            db,
            cursor,
            pattern,
        } => Reply::RedisKeys(arcnix_core::software::redis::scan_keys(
            session,
            &endpoint,
            auth.as_ref(),
            db,
            &cursor,
            &pattern,
        )?),
        Action::RedisReadKey {
            endpoint,
            auth,
            db,
            key,
        } => Reply::RedisKeyValue(arcnix_core::software::redis::read_key(
            session,
            &endpoint,
            auth.as_ref(),
            db,
            &key,
        )?),
        Action::RedisDiagnostics { endpoint, auth } => Reply::RedisDiagnostics(
            arcnix_core::software::redis::read_diagnostics(session, &endpoint, auth.as_ref())?,
        ),
        Action::RedisWrite {
            mode,
            endpoint,
            auth,
            db,
            op,
        } => {
            arcnix_core::software::redis::write_key(
                session,
                &endpoint,
                auth.as_ref(),
                db,
                mode,
                &op,
            )?;
            Reply::RedisWritten
        }
        Action::Fail2ban {
            change,
            sudo,
            cancel,
        } => Reply::Fail2ban(arcnix_core::software::fail2ban::read(
            session,
            change.as_ref(),
            (!sudo.is_empty()).then_some(sudo.as_str()),
            &cancel,
        )?),
        Action::DockerOperate(id, operation) => {
            session.apply_container_operation(&id, &operation)?;
            Reply::Operated
        }
    })
}

fn picker_entries(
    session: &RemoteSession,
    paths: impl IntoIterator<Item = (String, String)>,
) -> anyhow::Result<Vec<arcnix_core::config::model::FileEntry>> {
    let mut entries = Vec::new();
    for (name, path) in paths {
        match session.file_metadata(&path) {
            Ok(meta) if !meta.symlink => entries.push(arcnix_core::config::model::FileEntry {
                hidden_attribute: meta.hidden_attribute,
                name,
                path,
                is_dir: meta.directory,
                is_symlink: false,
                size: meta.size,
                modified: meta.modified,
                permissions: meta.mode,
            }),
            Err(error) if arcnix_core::connection::transport_error::is_connection_error(&error) => {
                return Err(error);
            }
            _ => {}
        }
    }
    Ok(entries)
}
