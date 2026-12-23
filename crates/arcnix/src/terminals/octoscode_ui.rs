//! Opening Octoscode on the connected server (Octos M3a): what the server has, what Octoscode is
//! and is not, and its command in a new terminal tab for the person to start.
//!
//! Octoscode works on the server by itself. Nothing here gives it the copilot's rights or limits:
//! the dialog says so before it opens, and says that its provider key is its own. Arcnix hands it a
//! command line and nothing else.
use arcnix_core::software::octoscode::{Backend, Found, Program};
use arcnix_core::software::octoscode_install::{Installation, Refusal};

use crate::i18n::desktop as i18n;
use crate::i18n::desktop::btn;
use crate::server_apps_worker::{Action as AppAction, Reply};
use crate::*;

/// Whether this build offers Octoscode (the `octoscode` feature, Octos M3a). Off in every release
/// until it is accepted. No copilot gate turns it on, and it turns none of them on.
pub(crate) const AVAILABLE: bool = cfg!(feature = "octoscode");

const RUNS: &str = "Octoscode is a separate agent that runs on this server, with all the rights of the account you are signed in with.";
const RUNS_AS_ROOT: &str = "Octoscode is a separate agent that runs on this server. This account is root, so it can change anything here.";
const RUNS_UNKNOWN: &str = "Octoscode is a separate agent that runs on this server, with all the rights of the account you are signed in with. Arcnix could not check whether that is root.";
const APPROVALS: &str = "Arcnix does not supervise it. Copilot's approvals, redaction and activity log do not apply. Octoscode follows its own permission mode, which you change there with /permissions. In Full Access it does not ask before it acts.";
const CREDENTIALS: &str = "It uses its own AI provider key, which you enter in Octoscode and which is kept on this server. Arcnix never sends the key saved on this computer.";
const STAYS: &str = "Octoscode starts an Octos server in the background here. It can keep running after you close the terminal, until you end the octos process.";

const LOOKING: &str = "Looking for Octoscode on this server…";
const CHECKING: &str = "Checking the versions…";
const NOT_CHECKED: &str = "Arcnix has not run these programs. Check versions runs each of them once, with --version only.";
const NOT_FOUND: &str = "Octoscode was not found for this account. Arcnix looked where the account's login shell finds programs, and in the usual install folders.";
const NO_BACKEND: &str = "The Octos server that Octoscode needs was not found. Octoscode would normally download it when it starts; Arcnix turns that off, so it will stop with an error unless its settings name another server.";
const OLD_BACKEND: &str =
    "The Octos server found is too old for Octoscode. Update it on the server first.";
const START: &str =
    "Arcnix types this command into a new terminal tab. Press Enter there to start Octoscode.";

const INSTALLS: &str = "Arcnix can install the missing programs for this account, in its home folder. They are fixed versions from the publisher's releases on GitHub, checked against the SHA-256 digests in the script. This server downloads up to 110 MB.";
const INSTALL_LIMITS: &str = "The script needs no administrator access, starts no service, changes no shell profile and replaces nothing. It does not set up an AI provider key.";
const INSTALL_START: &str = "Read the script first. Arcnix saves it as a private file in the home folder and types a line into a new terminal tab. The line checks that the file is still this script, then runs it. Press Enter there to install, then open this dialog again.";
const NO_PLATFORM: &str = "Arcnix has no Octoscode installation for this system. Install it on the server as its publisher describes.";
const NO_GLIBC: &str = "Arcnix cannot install the missing programs here: the published packages need a newer system, such as Ubuntu 24.04 or Debian 13.";

#[derive(Clone, Default)]
pub(crate) struct View {
    pending: Option<u64>,
    /// The pending request is a version check.
    checking: bool,
    found: Option<Found>,
    directory: String,
    /// The person asked to see the installation.
    installing: bool,
    /// The line that runs the saved script, until its tab is open.
    installer: Option<String>,
    error: String,
}

/// Only on a connected server: Octoscode on this computer needs no help from Arcnix.
pub(crate) fn offered(s: &State) -> bool {
    AVAILABLE && on_server(s)
}

fn on_server(s: &State) -> bool {
    s.connected && s.local_desktop.is_none() && s.terminal_available()
}

fn showing(s: &State) -> bool {
    s.dialog == Some(Dialog::Octoscode)
}

/// The command to open it, or `None` while there is nothing to open.
fn command(s: &State) -> Option<String> {
    let found = s.octoscode.found.as_ref()?;
    if found.backend() == Backend::Old {
        return None;
    }
    found.command().ok()
}

/// The folder to start in; `Err` when what was typed is not one.
fn directory(s: &State) -> Result<Option<String>, &'static str> {
    let typed = s.octoscode.directory.trim();
    if typed.is_empty() {
        Ok(None)
    } else if terminal::directory_supported(typed) {
        Ok(Some(typed.to_owned()))
    } else {
        Err("Enter the folder's full path, starting with /")
    }
}

/// Whether the dialog offers to open it: not while an installation is reviewed.
fn opens(s: &State) -> bool {
    !s.octoscode.installing && command(s).is_some()
}

fn ready(s: &State) -> bool {
    on_server(s) && s.octoscode.pending.is_none() && opens(s)
}

/// The installation shown for review.
fn installation(s: &State) -> Option<Installation> {
    if !s.octoscode.installing {
        return None;
    }
    s.octoscode.found.as_ref()?.installation().ok()
}

fn installable(s: &State) -> bool {
    let found = s.octoscode.found.as_ref();
    !s.octoscode.installing && found.is_some_and(|found| found.installation().is_ok())
}

/// Why nothing can be installed here, when something is missing.
fn refusal(s: &State) -> Option<&'static str> {
    match s.octoscode.found.as_ref()?.installation() {
        Err(Refusal::Platform) => Some(NO_PLATFORM),
        Err(Refusal::Glibc) => Some(NO_GLIBC),
        Err(Refusal::Nothing) | Ok(_) => None,
    }
}

fn describe(name: &str, program: &Program) -> String {
    match &program.version {
        Some(version) => format!("{name} {version} · {}", program.path),
        None => format!("{name} · {}", program.path),
    }
}

/// Whether something was found and not run yet.
fn unchecked(s: &State) -> bool {
    let found = s.octoscode.found.as_ref();
    found
        .is_some_and(|found| !found.checked && (found.octoscode.is_some() || found.octos.is_some()))
}

/// What the account can do, as the server said it.
fn rights(s: &State) -> &'static str {
    match s.octoscode.found.as_ref().map(|found| found.root) {
        Some(Some(true)) => RUNS_AS_ROOT,
        Some(None) => RUNS_UNKNOWN,
        Some(Some(false)) | None => RUNS,
    }
}

/// What stands in the way, or may.
fn problem(s: &State) -> Option<&'static str> {
    let found = s.octoscode.found.as_ref()?;
    if found.octoscode.is_none() {
        return Some(NOT_FOUND);
    }
    match found.backend() {
        Backend::Missing => Some(NO_BACKEND),
        Backend::Old => Some(OLD_BACKEND),
        Backend::Ready | Backend::Unknown => None,
    }
}

impl Ui {
    pub(crate) fn open_octoscode(&self) {
        let opened = self.state.revise(|s| {
            if !on_server(s) || s.dialog.is_some() {
                return false;
            }
            s.octoscode = View {
                directory: s.terminal.current_directory().unwrap_or_default(),
                ..View::default()
            };
            true
        });
        if opened {
            self.open_dialog(Dialog::Octoscode);
            self.find_octoscode();
        }
    }

    fn find_octoscode(&self) {
        if !self
            .state
            .with(|s| on_server(s) && s.octoscode.pending.is_none())
        {
            return;
        }
        let result = self.submit_worker(Action::ServerApps(AppAction::Octoscode));
        self.state.revise(|s| {
            let view = &mut s.octoscode;
            view.found = None;
            view.installing = false;
            view.checking = false;
            view.pending = result.ok();
            view.error = result.err().map_or("", |(_, message)| message).into();
        });
    }

    /// Runs `--version` of the programs that are shown. Only the person asks for it.
    fn check_octoscode(&self) {
        let found = self.state.with(|s| {
            (showing(s) && on_server(s) && s.octoscode.pending.is_none() && unchecked(s))
                .then(|| s.octoscode.found.clone())
                .flatten()
        });
        let Some(found) = found else {
            return;
        };
        let action = AppAction::OctoscodeVersions(Box::new(found));
        let result = self.submit_worker(Action::ServerApps(action));
        self.state.revise(|s| {
            let view = &mut s.octoscode;
            view.pending = result.ok();
            view.checking = true;
            view.error = result.err().map_or("", |(_, message)| message).into();
        });
    }

    /// Types the command into a new tab in the chosen folder. Only the person starts it.
    fn start_octoscode(&self) {
        let start = self.state.revise(|s| {
            if !showing(s) || !ready(s) {
                return None;
            }
            match directory(s) {
                Ok(directory) => Some((command(s)?, directory)),
                Err(error) => {
                    s.dialog_error = i18n::translate(error);
                    None
                }
            }
        });
        if let Some((command, directory)) = start {
            self.terminal_with_command_in(command, directory);
        }
    }

    /// Saves the script that is shown, and nothing else. It is the one on the screen: what the
    /// server answered cannot change in between without closing the review.
    fn save_octoscode_installer(&self) {
        let installation = self.state.with(|s| {
            (showing(s) && on_server(s) && s.octoscode.pending.is_none())
                .then(|| installation(s))
                .flatten()
        });
        let Some(installation) = installation else {
            return;
        };
        let action = AppAction::OctoscodeInstaller(Box::new(installation));
        let result = self.submit_worker(Action::ServerApps(action));
        self.state.revise(|s| {
            let view = &mut s.octoscode;
            view.checking = false;
            view.pending = result.ok();
            view.error = result.err().map_or("", |(_, message)| message).into();
        });
    }

    /// Types the line that runs the saved script into a new tab. Only the person starts it.
    pub(crate) fn show_octoscode_installer(&self) {
        let line = self.state.revise(|s| {
            let line = s.octoscode.installer.take();
            line.filter(|_| showing(s) && on_server(s))
        });
        if let Some(line) = line {
            self.terminal_with_command(line);
        }
    }
}

/// Takes the reply this server's dialog waits for, and says whether the installer is ready to be
/// shown; other replies are handed back.
pub(crate) fn apply(
    session: &mut SessionMut<'_>,
    serial: u64,
    result: std::result::Result<Reply, String>,
) -> std::result::Result<bool, Box<std::result::Result<Reply, String>>> {
    if session.octoscode.pending != Some(serial) {
        return match result {
            Ok(Reply::Octoscode(_) | Reply::OctoscodeInstaller(_)) => Ok(false),
            other => Err(Box::new(other)),
        };
    }
    let view = &mut *session.octoscode;
    view.pending = None;
    match result {
        Ok(Reply::Octoscode(found)) => view.found = Some(*found),
        Ok(Reply::OctoscodeInstaller(line)) => {
            view.installer = Some(line);
            return Ok(true);
        }
        Ok(_) => view.error = "Invalid Octoscode response".into(),
        Err(error) => view.error = error,
    }
    Ok(false)
}

pub(crate) fn dialog(ui: Ui) -> impl Widget {
    let state = ui.state;
    when(state.map(showing), move || {
        modal(ui.clone(), "Octoscode", body(&ui), buttons(&ui))
    })
}

fn body(ui: &Ui) -> impl Widget + use<> {
    let state = ui.state;
    let ui = ui.clone();
    let line = move |read: fn(&State) -> Option<String>| {
        when(state.map(move |s| read(s).is_some()), move || {
            text()
                .class("octoscode-program")
                .selectable(true)
                .content(state.map(move |s| read(s).unwrap_or_default()))
        })
    };
    col().class("form-stack octoscode").fill((
        text()
            .class("section-title")
            .content(state.map(|s| match selected_profile(s) {
                Some(profile) => format!("{} @ {}", profile.username, profile.name),
                None => String::new(),
            })),
        when(state.map(|s| s.octoscode.pending.is_some()), move || {
            text().class("subtle").content(i18n::bind(state.map(|s| {
                let checking = s.octoscode.checking;
                (if checking { CHECKING } else { LOOKING }).to_owned()
            })))
        }),
        when(state.map(|s| !s.octoscode.error.is_empty()), move || {
            text()
                .class("error")
                .content(i18n::bind(state.map(|s| s.octoscode.error.clone())))
        }),
        line(|s| {
            let program = s.octoscode.found.as_ref()?.octoscode.as_ref()?;
            Some(describe("Octoscode", program))
        }),
        line(|s| {
            let program = s.octoscode.found.as_ref()?.octos.as_ref()?;
            Some(describe("Octos", program))
        }),
        when(state.map(unchecked), || {
            text().class("hint").content(i18n::bind(NOT_CHECKED))
        }),
        when(state.map(|s| problem(s).is_some()), move || {
            text().class("octoscode-problem").content(i18n::bind(
                state.map(|s| problem(s).unwrap_or_default().to_owned()),
            ))
        }),
        col().class("octoscode-facts").fill((
            text().content(i18n::bind(state.map(|s| rights(s).to_owned()))),
            text().content(i18n::bind(APPROVALS)),
            text().content(i18n::bind(CREDENTIALS)),
            text().content(i18n::bind(STAYS)),
        )),
        when(state.map(|s| refusal(s).is_some()), move || {
            text().class("octoscode-problem").content(i18n::bind(
                state.map(|s| refusal(s).unwrap_or_default().to_owned()),
            ))
        }),
        when(state.map(|s| installation(s).is_some()), move || {
            col().class("form-stack").fill((
                text().content(i18n::bind(INSTALLS)),
                text().content(i18n::bind(INSTALL_LIMITS)),
                text()
                    .class("fingerprint octoscode-script")
                    .selectable(true)
                    .content(state.map(|s| {
                        installation(s)
                            .map(|shown| shown.script)
                            .unwrap_or_default()
                    })),
                text().class("hint").content(i18n::bind(INSTALL_START)),
            ))
        }),
        when(state.map(opens), move || {
            col().class("form-stack").fill((
                field(
                    "Folder to start in (empty for the home folder)",
                    &ui,
                    |s| s.octoscode.directory.clone(),
                    |s, value| s.octoscode.directory = value,
                ),
                text()
                    .class("fingerprint octoscode-command")
                    .selectable(true)
                    .content(state.map(|s| command(s).unwrap_or_default())),
                text().class("hint").content(i18n::bind(START)),
            ))
        }),
    ))
}

fn buttons(ui: &Ui) -> impl IntoChildren + use<> {
    let state = ui.state;
    let (cancel, again, start) = (ui.clone(), ui.clone(), ui.clone());
    let (install, check) = (ui.clone(), ui.clone());
    (
        when(state.map(installable), move || {
            btn("Review installation", move || {
                state.revise(|s| s.octoscode.installing = true);
            })
        }),
        when(state.map(unchecked), move || {
            let check = check.clone();
            btn("Check versions", move || check.check_octoscode())
                .enabled(state.map(|s| on_server(s) && s.octoscode.pending.is_none()))
        }),
        btn("Look again", move || again.find_octoscode())
            .enabled(state.map(|s| on_server(s) && s.octoscode.pending.is_none())),
        btn("Cancel", move || cancel.close_dialog()),
        when(state.map(|s| installation(s).is_some()), move || {
            let install = install.clone();
            btn("Put in terminal", move || {
                install.save_octoscode_installer()
            })
            .class("button primary")
            .enabled(state.map(|s| on_server(s) && s.octoscode.pending.is_none()))
        }),
        when(state.map(|s| !s.octoscode.installing), move || {
            let start = start.clone();
            btn("Open in terminal", move || start.start_octoscode())
                .class("button primary")
                .enabled(state.map(ready))
        }),
    )
}

#[cfg(test)]
mod tests {
    use arcnix_core::software::octoscode::Program;

    use super::*;
    use crate::automation::copilot_panel::tests::Bench;

    fn program(path: &str, version: &str) -> Option<Program> {
        Some(Program {
            path: path.into(),
            version: version.parse().ok(),
        })
    }

    fn installed() -> Found {
        Found {
            root: Some(false),
            system: "Linux".into(),
            machine: "x86_64".into(),
            glibc: Some((2, 39)),
            checked: true,
            octoscode: program("/home/arcnix/.cargo/bin/octoscode", "0.3.1"),
            octos: program("/home/arcnix/.octos/bin/octos", "2.0.3"),
        }
    }

    /// The dialog, open, with what the server answered.
    fn bench(found: Found) -> Bench {
        let bench = Bench::new();
        // Without the modal around it: the test renderer has no focus to trap.
        bench.mount(col().fill((body(&bench.ui), row().fill(buttons(&bench.ui)))));
        bench.ui.open_octoscode();
        answer(&bench, Ok(found));
        bench
    }

    fn answer(bench: &Bench, found: Result<Found, String>) {
        bench.ui.state.revise(|s| {
            s.octoscode.error.clear();
            s.octoscode.pending = Some(7);
            let reply = found.map(|found| Reply::Octoscode(Box::new(found)));
            assert!(matches!(apply(&mut s.session_mut(), 7, reply), Ok(false)));
        });
    }

    fn has(bench: &Bench, text: &str) -> bool {
        bench.texts().iter().any(|shown| shown == text)
    }

    /// What it is, who asks before it acts and whose key it uses are said whatever was found, and
    /// the command waits in a new tab for the person's Enter.
    #[test]
    fn it_opens_in_a_new_tab_and_waits_for_enter() {
        let bench = bench(installed());
        for text in [
            "Octoscode 0.3.1 · /home/arcnix/.cargo/bin/octoscode",
            "Octos 2.0.3 · /home/arcnix/.octos/bin/octos",
            RUNS,
            APPROVALS,
            CREDENTIALS,
            STAYS,
            START,
        ] {
            assert!(has(&bench, text), "{text}");
        }
        let command = "env OCTOSCODE_NO_AUTO_INSTALL=1 '/home/arcnix/.cargo/bin/octoscode'";
        assert!(has(&bench, command));

        let state = bench.ui.state;
        state.revise(|s| s.octoscode.directory = "project".into());
        bench.press("Open in terminal");
        state.with(|s| {
            assert!(showing(s) && !s.dialog_error.is_empty(), "not a full path");
            assert_eq!(s.terminal.session_count(), 0);
        });
        state.revise(|s| s.octoscode.directory = " /srv/my project ".into());
        bench.press("Open in terminal");
        state.with(|s| {
            assert!(!showing(s));
            assert_eq!(s.terminal.session_count(), 1);
            assert_eq!(
                s.terminal.staged(),
                (command, Some("/srv/my project"), false),
                "typed, not submitted"
            );
        });
    }

    #[test]
    fn what_stands_in_the_way_is_said() {
        let bench = bench(Found {
            octoscode: None,
            ..installed()
        });
        assert!(has(&bench, NOT_FOUND) && has(&bench, APPROVALS));
        assert!(!bench.offers("Open in terminal") && bench.offers("Look again"));
        answer(
            &bench,
            Ok(Found {
                octos: None,
                ..installed()
            }),
        );
        assert!(has(&bench, NO_BACKEND) && bench.offers("Open in terminal"));
        answer(
            &bench,
            Ok(Found {
                octos: program("/o/octos", "1.0.0"),
                ..installed()
            }),
        );
        assert!(has(&bench, OLD_BACKEND) && !bench.offers("Open in terminal"));
        for (root, said) in [
            (Some(true), RUNS_AS_ROOT),
            (None, RUNS_UNKNOWN),
            (Some(false), RUNS),
        ] {
            answer(
                &bench,
                Ok(Found {
                    root,
                    ..installed()
                }),
            );
            assert!(has(&bench, said));
        }
        bench.ui.state.revise(|s| s.octoscode.found = None);
        answer(&bench, Err("Connection lost".into()));
        assert!(has(&bench, "Connection lost") && !bench.offers("Open in terminal"));
    }

    /// What was found is shown without being run. Its versions are read once the person asks, and
    /// opening it does not need them.
    #[test]
    fn versions_are_checked_only_when_asked() {
        let mut found = installed();
        found.checked = false;
        for program in [&mut found.octoscode, &mut found.octos] {
            program.as_mut().unwrap().version = None;
        }
        let bench = bench(found);
        let state = bench.ui.state;
        assert!(has(&bench, "Octoscode · /home/arcnix/.cargo/bin/octoscode"));
        assert!(has(&bench, NOT_CHECKED) && bench.offers("Open in terminal"));
        state.with(|s| assert!(s.octoscode.pending.is_none(), "nothing asks by itself"));

        bench.press("Check versions");
        state.with(|s| assert!(s.octoscode.checking && s.octoscode.found.is_some()));
        answer(&bench, Ok(installed()));
        assert!(!has(&bench, NOT_CHECKED) && !bench.offers("Check versions"));
        assert!(has(
            &bench,
            "Octoscode 0.3.1 · /home/arcnix/.cargo/bin/octoscode"
        ));
        bench.press("Look again");
        state.with(|s| assert!(!s.octoscode.checking));
    }

    /// Only for a connected server, for the search the dialog last asked for, and without anything
    /// of this computer's in the command.
    #[test]
    fn it_belongs_to_the_connected_server() {
        let bench = bench(installed());
        let state = bench.ui.state;
        state.revise(|s| {
            let late = Ok(Reply::Octoscode(Box::new(Found {
                octoscode: program("/other/octoscode", "9.9.9"),
                ..installed()
            })));
            assert!(matches!(apply(&mut s.session_mut(), 6, late), Ok(false)));
            assert!(!command(s).unwrap().contains("/other/"));
            let other = Err("not this dialog's".to_owned());
            assert!(apply(&mut s.session_mut(), 6, other).is_err());
        });
        state.with(|s| assert_eq!(offered(s), AVAILABLE));
        state.revise(|s| s.connected = false);
        assert!(!bench.offers("Open in terminal"));
        state.with(|s| assert!(!offered(s)));
        bench.ui.start_octoscode();
        state.with(|s| assert_eq!(s.terminal.session_count(), 0));
    }

    /// The whole script is read before anything is put on the server, and what is put in the tab
    /// waits for the person's Enter.
    #[test]
    fn an_installation_is_read_first_and_waits_for_enter() {
        let missing = Found {
            octoscode: None,
            octos: None,
            ..installed()
        };
        let bench = bench(missing.clone());
        let state = bench.ui.state;
        assert!(!bench.offers("Put in terminal"));
        bench.ui.save_octoscode_installer();
        state.with(|s| assert!(s.octoscode.pending.is_none(), "nothing unread is saved"));

        bench.press("Review installation");
        let script = missing.installation().unwrap().script;
        for text in [INSTALLS, INSTALL_LIMITS, INSTALL_START, &script, APPROVALS] {
            assert!(has(&bench, text), "{text}");
        }
        assert!(bench.offers("Put in terminal") && !bench.offers("Open in terminal"));

        let line = "sh '/home/arcnix/.arcnix-octoscode.x'";
        let ready = |line: &str| {
            state.revise(|s| {
                s.octoscode.pending = Some(8);
                let reply = Ok(Reply::OctoscodeInstaller(line.into()));
                assert!(matches!(apply(&mut s.session_mut(), 8, reply), Ok(true)));
            });
            bench.ui.show_octoscode_installer();
        };
        ready(line);
        state.with(|s| {
            assert!(!showing(s));
            assert_eq!(s.terminal.staged(), (line, None, false));
        });
        // One that arrives after the dialog was closed opens nothing.
        ready("sh '/home/arcnix/.arcnix-octoscode.y'");
        state.with(|s| {
            assert_eq!(s.terminal.session_count(), 1);
            assert!(s.octoscode.installer.is_none());
        });
    }

    #[test]
    fn an_installation_is_offered_only_where_it_can_run() {
        let bench = bench(installed());
        assert!(!bench.offers("Review installation"));
        for (system, glibc, said) in [
            ("Linux", Some((2, 35)), NO_GLIBC),
            ("Linux", None, NO_GLIBC),
            ("Darwin", None, NO_PLATFORM),
        ] {
            let found = Found {
                system: system.into(),
                glibc,
                octos: None,
                ..installed()
            };
            answer(&bench, Ok(found));
            assert!(has(&bench, said) && !bench.offers("Review installation"));
        }
        // A review ends with a new search: the script shown is always for the last answer.
        answer(
            &bench,
            Ok(Found {
                octos: None,
                ..installed()
            }),
        );
        bench.press("Review installation");
        assert!(bench.offers("Put in terminal"));
        bench.ui.state.revise(|s| s.octoscode.pending = None);
        bench.press("Look again");
        assert!(!bench.offers("Put in terminal"));
    }

    #[test]
    fn every_line_is_translated() {
        for text in [
            RUNS,
            RUNS_AS_ROOT,
            RUNS_UNKNOWN,
            APPROVALS,
            CREDENTIALS,
            STAYS,
            LOOKING,
            CHECKING,
            NOT_CHECKED,
            "Check versions",
            NOT_FOUND,
            NO_BACKEND,
            OLD_BACKEND,
            START,
            INSTALLS,
            INSTALL_LIMITS,
            INSTALL_START,
            NO_PLATFORM,
            NO_GLIBC,
            "Review installation",
            "Put in terminal",
            "Look again",
            "Folder to start in (empty for the home folder)",
            "Enter the folder's full path, starting with /",
            "Invalid Octoscode response",
        ] {
            let chinese = crate::i18n::translate_for(text, Language::SimplifiedChinese);
            assert_ne!(chinese, text, "not translated");
        }
    }
}
