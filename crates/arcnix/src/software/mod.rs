pub(crate) mod app_center_ui;
pub(crate) mod caddy_ui;
pub(crate) mod compose_ui;
pub(crate) mod docker_ui;
pub(crate) mod fail2ban_ui;
pub(crate) mod firewall_ui;
pub(crate) mod installation_ui;
pub(crate) mod nginx_ui;
mod package_browser;
pub(crate) mod pgadmin_native;
pub(crate) mod pgadmin_ui;
pub(crate) mod port_forwarding_ui;
pub(crate) mod redis_ui;
pub(crate) mod software_install_ui;

#[cfg(all(windows, feature = "native-desktop"))]
pub(crate) use package_browser::native_packages;
pub(crate) use package_browser::{
    Event, SoftwareState, apply_server_reply, event, on_connection_lost, packages,
};
