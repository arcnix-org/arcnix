//! Isolated WebKitGTK pages, embedded through GTK on both Wayland and X11.
//! Only the desktop chrome has an IPC bridge. All page traffic uses SSH SOCKS5.
use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::task::Waker;

use anyhow::{Context, Result};
use arcnix_core::desktop::browser::{CertificateException, CertificateProblem};
use glory::wry::shell::NativeWindow;
use gtk::gio::prelude::TlsCertificateExt;
use gtk::gio::{IOErrorEnum, TlsError};
use gtk::prelude::*;
use tao::platform::unix::WindowExtUnix;
use webkit2gtk::{LoadEvent, SettingsExt, WebContextExt, WebResourceExt, WebViewExt};
use wry::{
    ProxyConfig, ProxyEndpoint, WebContext, WebView, WebViewBuilder, WebViewBuilderExtUnix,
    WebViewExtUnix,
};

use crate::browser_downloads::{FinishedDownload, PendingDownloads};
use crate::web_browser::{self, Command, Proxy, Viewport};
use crate::*;

/// Give WebKit an allowed certificate, if a page has refused it in this
/// context. Returns whether it was applied.
fn allow(
    pages: &BTreeMap<u64, Page>,
    applied: &mut Vec<CertificateException>,
    exception: &CertificateException,
) -> bool {
    let Some((problem, pem)) = pages
        .values()
        .filter_map(|page| page.refused.as_ref())
        .find(|(problem, _)| problem.exception() == *exception)
    else {
        return false;
    };
    let Ok(certificate) = gtk::gio::TlsCertificate::from_pem(pem) else {
        return false;
    };
    let Some(context) = pages
        .values()
        .next()
        .and_then(|page| WebViewExt::context(&page.web.webview()))
    else {
        return false;
    };
    context.allow_tls_certificate_for_host(&certificate, &problem.host);
    if problem.host.contains(':') {
        // An IPv6 address: allow the form with brackets too, as WebKit may
        // compare against the URL's host as written.
        context.allow_tls_certificate_for_host(&certificate, &format!("[{}]", problem.host));
    }
    applied.push(exception.clone());
    true
}

struct Page {
    web: WebView,
    attempt: Option<(u64, String)>,
    certificate_error: bool,
    /// The certificate WebKit last refused for this page, kept so Continue
    /// anyway can allow that exact certificate.
    /// The PEM text rebuilds the certificate, which cannot cross threads.
    refused: Option<(CertificateProblem, String)>,
}

struct Refused {
    uri: String,
    der: Vec<u8>,
    /// Rebuilds the certificate, which cannot cross threads.
    pem: String,
    subject: String,
    issuer: String,
}

enum Event {
    Location(String, bool, bool),
    Title(String),
    Started,
    Finished,
    Failed(String, gtk::glib::Error),
    /// A refused certificate.
    Certificate(Refused),
    ResourceFailed(String),
    DownloadStarted {
        download: u64,
        name: String,
    },
    DownloadFinished {
        download: u64,
        result: FinishedDownload,
    },
    Focus,
}

#[derive(Clone)]
struct Events {
    id: u64,
    tx: Sender<(u64, Event)>,
    wake: Waker,
}
impl Events {
    fn send(&self, event: Event) {
        if self.tx.send((self.id, event)).is_ok() {
            self.wake.wake_by_ref();
        }
    }
}

pub(crate) struct Host {
    ui: Ui,
    wake: Option<Waker>,
    tx: Sender<(u64, Event)>,
    rx: Receiver<(u64, Event)>,
    session: Option<(u16, String)>,
    context: Option<WebContext>,
    downloads_registered: bool,
    pending_downloads: PendingDownloads,
    pages: BTreeMap<u64, Page>,
    html: BTreeMap<u64, (u64, WebView)>,
    container: Option<gtk::Fixed>,
    /// Exceptions given to the current WebKit context, which forgets them
    /// when it is replaced.
    applied: Vec<CertificateException>,
}

impl Host {
    pub fn new(ui: Ui) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            ui,
            wake: None,
            tx,
            rx,
            session: None,
            context: None,
            downloads_registered: false,
            pending_downloads: PendingDownloads::default(),
            pages: BTreeMap::new(),
            html: BTreeMap::new(),
            container: None,
            applied: Vec::new(),
        }
    }
    pub fn set_wake(&mut self, wake: Waker) {
        self.wake = Some(wake);
    }
    pub fn hide(&mut self) {
        for page in self.pages.values() {
            let _ = page.web.set_visible(false);
        }
        for (_, web) in self.html.values() {
            let _ = web.set_visible(false);
        }
    }
    pub fn close(&mut self) {
        self.hide();
        self.pages.clear();
        self.html.clear();
        self.context = None;
        self.downloads_registered = false;
        self.pending_downloads = PendingDownloads::default();
        self.session = None;
        self.ui.state.revise(|s| s.web_browser.downloads.clear());
    }
    pub fn poll(&mut self, window: &NativeWindow) {
        if let Err(error) = self.update(window) {
            self.hide();
            self.ui.state.revise(|s| {
                if let Some(tab) = s
                    .web_browser
                    .selected()
                    .map(|t| t.id)
                    .and_then(|id| s.web_browser.tab_mut(id))
                {
                    tab.loading = false;
                    tab.error = Some(format!("Unable to open the isolated browser: {error:#}"));
                }
            });
        }
    }
    fn update(&mut self, window: &NativeWindow) -> Result<()> {
        while let Ok((id, event)) = self.rx.try_recv() {
            self.event(id, event);
        }
        let (ids, session, ports, previews) = self.ui.state.with(|s| {
            let session = match &s.web_browser.proxy {
                Proxy::Ready { port, key, .. } => Some((*port, key.clone())),
                _ => None,
            };
            (
                s.web_browser
                    .tabs
                    .iter()
                    .map(|t| t.id)
                    .collect::<HashSet<_>>(),
                session,
                web_browser::native_viewports(s),
                web_browser::html_viewports(s),
            )
        });
        self.pages.retain(|id, _| ids.contains(id));
        self.html.retain(|id, _| ids.contains(id));
        for (id, page) in &self.pages {
            if !ports.contains_key(id) {
                page.web.set_visible(false)?;
            }
        }
        for (id, (_, web)) in &self.html {
            if !previews.iter().any(|p| p.0 == *id) {
                web.set_visible(false)?;
            }
        }
        if self.container.is_none() {
            self.container = Some(container(window)?);
        }
        let container = self.container.as_ref().unwrap();
        for (id, serial, source, viewport) in previews {
            if self.html.get(&id).is_none_or(|(old, _)| *old != serial) {
                self.html.remove(&id);
                let web = html_view(container, source)?;
                self.html.insert(id, (serial, web));
            }
            if let Some((_, web)) = self.html.get(&id) {
                position(web, &viewport)?;
            }
        }
        let Some(session) = session else {
            self.pages.clear();
            self.context = None;
            self.downloads_registered = false;
            self.pending_downloads = PendingDownloads::default();
            self.session = None;
            self.ui.state.revise(|s| s.web_browser.downloads.clear());
            return Ok(());
        };
        if self.session.as_ref() != Some(&session) {
            self.pages.clear();
            self.context = None;
            self.downloads_registered = false;
            self.pending_downloads = PendingDownloads::default();
            self.ui.state.revise(|s| s.web_browser.downloads.clear());
            let directory = self
                .ui
                .store
                .path()
                .with_file_name("browser-data")
                .join(&session.1);
            std::fs::create_dir_all(&directory)?;
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
            self.context = Some(WebContext::new(Some(directory)));
            self.applied.clear();
            self.session = Some(session.clone());
        }
        let Some(wake) = &self.wake else {
            return Ok(());
        };
        // Before any queued load, so a page reloaded with Continue anyway is allowed.
        let pending: Vec<CertificateException> = self.ui.state.with(|s| {
            web_browser::certificate_exceptions(s)
                .iter()
                .filter(|exception| !self.applied.contains(exception))
                .cloned()
                .collect()
        });
        for exception in pending {
            allow(&self.pages, &mut self.applied, &exception);
        }
        let commands = self
            .ui
            .state
            .revise(|s| std::mem::take(&mut s.web_browser.commands));
        for (id, command) in commands {
            if !ids.contains(&id) {
                continue;
            }
            if !self.pages.contains_key(&id) {
                let events = Events {
                    id,
                    tx: self.tx.clone(),
                    wake: wake.clone(),
                };
                let attach_downloads =
                    (!self.downloads_registered).then(|| self.pending_downloads.clone());
                let web = page_view(
                    container,
                    self.context.as_mut().unwrap(),
                    session.0,
                    events,
                    attach_downloads,
                )?;
                self.downloads_registered = true;
                self.pages.insert(
                    id,
                    Page {
                        web,
                        attempt: None,
                        certificate_error: false,
                        refused: None,
                    },
                );
            }
            let page = self.pages.get_mut(&id).unwrap();
            match command {
                Command::Load(url, attempt) => {
                    page.certificate_error = false;
                    page.attempt = attempt.map(|id| (id, url.clone()));
                    page.web.load_url(&url)?;
                }
                Command::Back => {
                    page.attempt = None;
                    page.web.webview().go_back();
                }
                Command::Forward => {
                    page.attempt = None;
                    page.web.webview().go_forward();
                }
                Command::Reload => {
                    page.attempt = None;
                    page.web.webview().reload();
                }
                Command::Stop => {
                    page.attempt = None;
                    page.web.webview().stop_loading();
                }
            }
        }
        for (id, viewport) in ports {
            if let Some(page) = self.pages.get(&id) {
                position(&page.web, &viewport)?;
            }
        }
        Ok(())
    }
    fn event(&mut self, id: u64, event: Event) {
        match event {
            Event::DownloadStarted { download, name } => {
                self.ui
                    .state
                    .revise(|s| s.web_browser.download_started(download, None, name));
                return;
            }
            Event::DownloadFinished { download, result } => {
                self.ui
                    .state
                    .revise(|s| s.web_browser.download_finished(download, result));
                return;
            }
            _ => {}
        }
        if matches!(event, Event::Focus) {
            if let Some(page) = self.ui.state.with(|s| {
                web_browser::visible_tabs(s)
                    .find(|(_, tab, _)| tab.id == id)
                    .map(|(window, ..)| {
                        window_tabs::page(
                            arcnix_core::desktop::server_apps::DesktopApp::Browser,
                            window,
                        )
                    })
                    .filter(|page| *page != s.workspace_page)
            }) {
                self.ui.focus_desktop_app(page);
            }
            return;
        }
        let refused = match &event {
            Event::Certificate(refused) => CertificateProblem::new(
                &refused.uri,
                &refused.der,
                &refused.subject,
                &refused.issuer,
            ),
            _ => None,
        };
        if let (Event::Certificate(Refused { uri, pem, .. }), Some(problem)) = (&event, &refused) {
            if let Some(page) = self.pages.get_mut(&id) {
                page.refused = Some((problem.clone(), pem.clone()));
            }
            // Allowed earlier in this run, but this WebKit context is new (a
            // reconnect): allow it again and reload instead of asking.
            let exception = problem.exception();
            if !self.applied.contains(&exception)
                && self
                    .ui
                    .state
                    .with(|s| web_browser::certificate_exceptions(s).contains(&exception))
                && allow(&self.pages, &mut self.applied, &exception)
                && let Some(page) = self.pages.get_mut(&id)
            {
                // A certificate error happened: never fall back to plain HTTP.
                page.attempt = None;
                self.ui.state.revise(|s| {
                    if let Some(tab) = s.web_browser.tab_mut(id) {
                        tab.http_fallback = None;
                    }
                });
                if page.web.load_url(uri).is_ok() {
                    return;
                }
            }
        }
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        self.ui.state.revise(|s| match event {
            Event::Focus | Event::DownloadStarted { .. } | Event::DownloadFinished { .. } => {}
            Event::Location(url, back, forward) => {
                s.web_browser.update_location(id, url, back, forward)
            }
            Event::Title(title) => {
                if let Some(tab) = s.web_browser.tab_mut(id) {
                    tab.title = title
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(256)
                        .collect();
                }
            }
            Event::Started => {
                page.certificate_error = false;
                if let Some(tab) = s.web_browser.tab_mut(id) {
                    tab.clear_diagnostic();
                    tab.loading = true;
                    tab.error = None;
                    tab.certificate = None;
                }
            }
            Event::Finished => {
                page.attempt = None;
                if let Some(tab) = s.web_browser.tab_mut(id) {
                    tab.loading = false;
                    tab.http_fallback = None;
                }
            }
            Event::ResourceFailed(destination) => {
                if let Proxy::Ready { control, .. } = &s.web_browser.proxy
                    && control.was_refused(&destination)
                    && let Some(tab) = s.web_browser.tab_mut(id)
                {
                    tab.resources_blocked = true;
                }
            }
            Event::Certificate(..) => {
                page.certificate_error = true;
                page.attempt = None;
                if let Some(tab) = s.web_browser.tab_mut(id) {
                    tab.http_fallback = None;
                    tab.loading = false;
                    tab.error = Some(web_browser::CERTIFICATE_ERROR.into());
                    tab.certificate = refused;
                }
            }
            Event::Failed(url, error) => {
                if error.matches(IOErrorEnum::Cancelled)
                    || error.matches(webkit2gtk::NetworkError::Cancelled)
                    || error.matches(webkit2gtk::PolicyError::FrameLoadInterruptedByPolicyChange)
                {
                    page.attempt = None;
                    if let Some(tab) = s.web_browser.tab_mut(id) {
                        tab.loading = false;
                        tab.http_fallback = None;
                    }
                    return;
                }
                if page.certificate_error {
                    return;
                }
                let fallback = page
                    .attempt
                    .take()
                    .filter(|(_, requested)| requested == &url)
                    .filter(|_| retry_http(&error))
                    .and_then(|(attempt, _)| {
                        s.web_browser
                            .tab(id)?
                            .http_fallback
                            .as_ref()
                            .filter(|(current, _)| *current == attempt)
                            .map(|(_, url)| url.clone())
                    });
                if let Some(url) = fallback {
                    s.web_browser.load_tab(id, url, None);
                } else if let Some(tab) = s.web_browser.tab_mut(id) {
                    tab.loading = false;
                    tab.error = Some(format!("Unable to load this website: {error}"));
                }
            }
        });
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // Drop the native views before their shared WebContext, including when
        // a parked SSH session is discarded without another poll.
        self.close();
    }
}

/// The safe fallback is only for an initial bare address and transport failures.
/// Certificate failures and cancelled navigations must never downgrade HTTPS.
fn retry_http(error: &gtk::glib::Error) -> bool {
    error.matches(TlsError::NotTls)
        || [
            IOErrorEnum::ConnectionRefused,
            IOErrorEnum::TimedOut,
            IOErrorEnum::HostNotFound,
            IOErrorEnum::BrokenPipe,
        ]
        .into_iter()
        .any(|kind| error.matches(kind))
        || error.matches(webkit2gtk::NetworkError::Transport)
}

fn container(window: &NativeWindow) -> Result<gtk::Fixed> {
    let vbox = window
        .default_vbox()
        .context("Missing GTK desktop container")?;
    for child in vbox.children() {
        if let Ok(overlay) = child.downcast::<gtk::Overlay>() {
            for child in overlay.children() {
                if child.widget_name() == "arcnix-browser-layer" {
                    return child
                        .downcast::<gtk::Fixed>()
                        .map_err(|_| anyhow::anyhow!("Invalid browser layer"));
                }
            }
        }
    }
    let children = vbox.children();
    anyhow::ensure!(children.len() == 1, "Unexpected GTK desktop layout");
    let overlay = gtk::Overlay::new();
    vbox.remove(&children[0]);
    overlay.add(&children[0]);
    let fixed = gtk::Fixed::new();
    fixed.set_widget_name("arcnix-browser-layer");
    overlay.add_overlay(&fixed);
    vbox.pack_start(&overlay, true, true, 0);
    overlay.show_all();
    Ok(fixed)
}

fn position(web: &WebView, viewport: &Viewport) -> Result<()> {
    let Some(area) = viewport.area else {
        web.set_visible(false)?;
        return Ok(());
    };
    // GTK child views do not share the DOM stacking order. Hide an occluded
    // surface instead of letting it paint over (or intercept) desktop controls.
    let shown = viewport
        .frame
        .is_some_and(|frame| area.intersect(frame) == Some(area))
        && viewport.clip.is_empty();
    if shown {
        web.set_bounds(wry::Rect {
            position: wry::dpi::PhysicalPosition::new(area.left, area.top).into(),
            size: wry::dpi::PhysicalSize::new(area.width() as u32, area.height() as u32).into(),
        })?;
    }
    web.set_visible(shown)?;
    Ok(())
}

fn page_view(
    container: &gtk::Fixed,
    context: &mut WebContext,
    port: u16,
    events: Events,
    downloads: Option<PendingDownloads>,
) -> Result<WebView> {
    let mut builder = WebViewBuilder::new_with_web_context(context)
        .with_visible(false)
        .with_focused(false)
        .with_devtools(false)
        .with_proxy_config(ProxyConfig::Socks5(ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: port.to_string(),
        }))
        .with_navigation_handler(|url| {
            url == "about:blank" || arcnix_core::desktop::browser::parse_address(&url).is_ok()
        })
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
        .with_permission_handler(|_| wry::PermissionResponse::Deny);
    // Wry attaches GTK download callbacks to the shared WebContext, so register once per session.
    if let Some(pending) = downloads {
        let started_events = events.clone();
        let completed_events = events.clone();
        let completed_pending = pending.clone();
        builder = builder
            .with_download_started_handler(move |url, path| {
                if !arcnix_core::desktop::browser::downloadable_address(&url) {
                    return false;
                }
                match pending.begin(url, path) {
                    Ok((download, name)) => {
                        started_events.send(Event::DownloadStarted { download, name });
                        true
                    }
                    Err(name) => {
                        started_events.send(Event::DownloadFinished {
                            download: 0,
                            result: FinishedDownload {
                                name,
                                path: std::path::PathBuf::new(),
                                success: false,
                            },
                        });
                        false
                    }
                }
            })
            .with_download_completed_handler(move |url, reported, success| {
                let done_events = completed_events.clone();
                completed_pending.complete(
                    &url,
                    reported.as_deref(),
                    success,
                    move |download, result| {
                        done_events.send(Event::DownloadFinished { download, result });
                    },
                );
            });
    }
    let web = builder.build_gtk(container)?;
    let native = web.webview();
    if let Some(settings) = WebViewExt::settings(&native) {
        settings.set_enable_webrtc(false);
        settings.set_enable_media_stream(false);
        settings.set_enable_dns_prefetching(false);
    }
    let location = events.clone();
    let focus = events.clone();
    native.connect_focus_in_event(move |_, _| {
        focus.send(Event::Focus);
        gtk::glib::Propagation::Proceed
    });
    native.connect_uri_notify(move |view| {
        location.send(Event::Location(
            view.uri().map(|u| u.to_string()).unwrap_or_default(),
            view.can_go_back(),
            view.can_go_forward(),
        ))
    });
    let title = events.clone();
    native.connect_title_notify(move |view| {
        title.send(Event::Title(
            view.title().map(|t| t.to_string()).unwrap_or_default(),
        ))
    });
    let loading = events.clone();
    native.connect_load_changed(move |view, kind| match kind {
        LoadEvent::Started => loading.send(Event::Started),
        LoadEvent::Finished => {
            loading.send(Event::Location(
                view.uri().map(|u| u.to_string()).unwrap_or_default(),
                view.can_go_back(),
                view.can_go_forward(),
            ));
            loading.send(Event::Finished);
        }
        _ => {}
    });
    let failure = events.clone();
    let resources = events.clone();
    native.connect_resource_load_started(move |_, resource, _| {
        let resources = resources.clone();
        resource.connect_failed(move |resource, _| {
            if let Some(uri) = resource.uri()
                && let Ok(destination) =
                    arcnix_core::connection::browser_proxy::forwarding_destination(&uri)
            {
                resources.send(Event::ResourceFailed(destination));
            }
        });
    });
    native.connect_load_failed(move |_, _, uri, error| {
        failure.send(Event::Failed(uri.into(), error.clone()));
        true
    });
    native.connect_load_failed_with_tls_errors(move |_, uri, certificate, _| {
        let der = certificate
            .certificate()
            .map(|der| der.to_vec())
            .unwrap_or_default();
        let pem = certificate
            .certificate_pem()
            .map(String::from)
            .unwrap_or_default();
        // GLib 2.70+ names the subject and issuer.
        let name = |property: &str| {
            certificate
                .find_property(property)
                .and_then(|_| certificate.property::<Option<String>>(property))
                .unwrap_or_default()
        };
        events.send(Event::Certificate(Refused {
            uri: uri.to_owned(),
            der,
            pem,
            subject: name("subject-name"),
            issuer: name("issuer-name"),
        }));
        true
    });
    Ok(web)
}

fn html_view(container: &gtk::Fixed, source: Arc<str>) -> Result<WebView> {
    const URL: &str = "arcnixpreview://localhost/index.html";
    Ok(WebViewBuilder::new().with_visible(false).with_focused(false).with_incognito(true)
        .with_custom_protocol("arcnixpreview".into(), move |_, request| {
            let (status, body) = if request.method() == "GET" && request.uri().path() == "/index.html" { (200, source.as_bytes().to_vec()) } else { (404, Vec::new()) };
            wry::http::Response::builder().status(status)
                .header("Content-Type", "text/html; charset=utf-8")
                .header("Content-Security-Policy", "sandbox; default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'")
                .header("X-Content-Type-Options", "nosniff")
                .body(std::borrow::Cow::Owned(body)).expect("static preview headers")
        })
        .with_navigation_handler(|url| url == URL || url == "about:blank")
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
        .with_permission_handler(|_| wry::PermissionResponse::Deny)
        .with_download_started_handler(|_, _| false)
        .with_url(URL).build_gtk(container)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn certificates_and_cancellation_never_trigger_http_fallback() {
        assert!(
            gtk::glib::Error::new(
                webkit2gtk::PolicyError::FrameLoadInterruptedByPolicyChange,
                "Download policy"
            )
            .matches(webkit2gtk::PolicyError::FrameLoadInterruptedByPolicyChange)
        );
        for kind in [
            TlsError::BadCertificate,
            TlsError::CertificateRequired,
            TlsError::Handshake,
        ] {
            assert!(!retry_http(&gtk::glib::Error::new(kind, "TLS failure")));
        }
        assert!(!retry_http(&gtk::glib::Error::new(
            IOErrorEnum::Cancelled,
            "Cancelled"
        )));
        assert!(retry_http(&gtk::glib::Error::new(
            TlsError::NotTls,
            "HTTP-only endpoint"
        )));
        assert!(retry_http(&gtk::glib::Error::new(
            IOErrorEnum::ConnectionRefused,
            "No TLS listener"
        )));
    }
}
