use std::net::SocketAddr;
use std::time::{Duration, Instant};

use arcnix_core::config::model::ServerProfile;

use crate::terminal_worker::{Action as Term, Event};
use crate::worker::{self, Action, Request, Response, Update};
fn receive(rx: &async_channel::Receiver<Response>, seconds: u64) -> anyhow::Result<Response> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        match rx.try_recv() {
            Ok(value) => return Ok(value),
            Err(async_channel::TryRecvError::Closed) => anyhow::bail!("worker stopped"),
            Err(_) => {}
        }
        anyhow::ensure!(Instant::now() < deadline, "worker response timed out");
        std::thread::sleep(Duration::from_millis(3));
    }
}
#[test]
#[ignore = "requires loopback SSH fixture"]
fn terminal_remains_responsive_during_sftp_and_rejects_old_epochs() -> anyhow::Result<()> {
    let address: SocketAddr = std::env::var("ARCNIX_TEST_SSH_ADDR")?.parse()?;
    anyhow::ensure!(address.ip().is_loopback(), "fixture must be loopback");
    let (tx, rx) = worker::start();
    let mut serial = 0;
    let mut send = |epoch, action| {
        serial += 1;
        tx.send(Request {
            epoch,
            serial,
            action,
        })
        .map_err(anyhow::Error::from)
    };
    send(
        77,
        Action::Probe(
            ServerProfile {
                host: address.ip().to_string(),
                port: address.port(),
                username: "arcnix".into(),
                ..Default::default()
            }
            .into(),
            None,
        ),
    )?;
    let fingerprint = match receive(&rx, 5)?.update {
        Update::Fingerprint(f) => f,
        _ => anyhow::bail!("fingerprint expected"),
    };
    send(
        77,
        Action::Authenticate {
            login: crate::worker::Login::Manual {
                secret: zeroize::Zeroizing::new("arcnix-test".into()),
                remember: false,
            },
            fingerprint,
        },
    )?;
    assert!(matches!(receive(&rx, 5)?.update, Update::Connected(..)));
    send(
        77,
        Action::Terminal(Term::Open {
            id: 9,
            columns: 80,
            rows: 24,
            grid: None,
            shell: None,
        }),
    )?;
    let mut output = String::new();
    loop {
        match receive(&rx, 5)?.update {
            Update::Terminal(Event::Started { id, .. }) => assert_eq!(id, 9),
            Update::Terminal(Event::Output { id, bytes }) => {
                output.push_str(&String::from_utf8_lossy(&bytes));
                send(
                    77,
                    Action::Terminal(Term::Consumed {
                        id,
                        bytes: bytes.len(),
                    }),
                )?;
                if output.contains("Arcnix terminal fixture") {
                    break;
                }
            }
            Update::Terminal(Event::Failed { message, .. }) => anyhow::bail!("{message}"),
            _ => {}
        }
    }
    send(77, Action::Remote("/__fixture_delay__".into()))?;
    std::thread::sleep(Duration::from_millis(30));
    send(
        77,
        Action::Terminal(Term::Input {
            id: 9,
            bytes: b"pwd\r".to_vec(),
        }),
    )?;
    let start = Instant::now();
    loop {
        match receive(&rx, 3)?.update {
            Update::Terminal(Event::Output { id, bytes }) => {
                output.push_str(&String::from_utf8_lossy(&bytes));
                send(
                    77,
                    Action::Terminal(Term::Consumed {
                        id,
                        bytes: bytes.len(),
                    }),
                )?;
                if output.contains("/fixture") {
                    break;
                }
            }
            Update::Remote(..) => anyhow::bail!("terminal input waited for SFTP"),
            Update::Terminal(Event::Failed { message, .. }) => anyhow::bail!("{message}"),
            _ => {}
        }
    }
    anyhow::ensure!(
        start.elapsed() < Duration::from_secs(1),
        "terminal was blocked by SFTP"
    );
    send(78, Action::Disconnect)?;
    send(
        77,
        Action::Terminal(Term::Input {
            id: 9,
            bytes: b"echo STALE-INPUT\r".to_vec(),
        }),
    )?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Ok(response) = rx.try_recv()
            && let Update::Terminal(Event::Output { bytes, .. }) = response.update
        {
            assert!(!String::from_utf8_lossy(&bytes).contains("STALE-INPUT"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[test]
#[ignore = "requires loopback SSH fixture"]
fn terminal_here_preserves_other_sessions_and_literal_working_directories() -> anyhow::Result<()> {
    use std::collections::HashMap;

    use arcnix_core::connection::remote::PendingConnection;

    let address: SocketAddr = std::env::var("ARCNIX_TEST_SSH_ADDR")?.parse()?;
    anyhow::ensure!(address.ip().is_loopback(), "fixture must be loopback");
    let profile = ServerProfile {
        host: address.ip().to_string(),
        port: address.port(),
        username: "arcnix".into(),
        ..Default::default()
    };
    let (tx, rx) = worker::start();
    let mut serial = 0;
    let mut send = |epoch, action| -> anyhow::Result<()> {
        serial += 1;
        tx.send(Request {
            epoch,
            serial,
            action,
        })?;
        Ok(())
    };
    send(91, Action::Probe(profile.clone().into(), None))?;
    let fingerprint = match receive(&rx, 5)?.update {
        Update::Fingerprint(fingerprint) => fingerprint,
        _ => anyhow::bail!("fingerprint expected"),
    };
    let remote = PendingConnection::open_for_known_host(&profile, &fingerprint)?
        .authenticate("arcnix-test", &fingerprint)?;
    let directory = format!(
        "/terminal here-中文 a'$(touch marker);{}",
        arcnix_core::config::model::new_id()
    );
    remote.mkdir(&directory)?;
    send(
        91,
        Action::Authenticate {
            login: crate::worker::Login::Manual {
                secret: zeroize::Zeroizing::new("arcnix-test".into()),
                remember: false,
            },
            fingerprint,
        },
    )?;
    assert!(matches!(receive(&rx, 5)?.update, Update::Connected(..)));
    let mut output = HashMap::<u64, Vec<u8>>::new();
    let mut wait_for = |id,
                        needle: &str,
                        send: &mut dyn FnMut(u64, Action) -> anyhow::Result<()>|
     -> anyhow::Result<()> {
        if output
            .get(&id)
            .is_some_and(|bytes| String::from_utf8_lossy(bytes).contains(needle))
        {
            return Ok(());
        }
        loop {
            match receive(&rx, 5)?.update {
                Update::Terminal(Event::Output { id: source, bytes }) => {
                    output.entry(source).or_default().extend_from_slice(&bytes);
                    send(
                        91,
                        Action::Terminal(Term::Consumed {
                            id: source,
                            bytes: bytes.len(),
                        }),
                    )?;
                    if source == id
                        && output
                            .get(&id)
                            .is_some_and(|bytes| String::from_utf8_lossy(bytes).contains(needle))
                    {
                        return Ok(());
                    }
                }
                Update::Terminal(Event::Failed {
                    id: source,
                    message,
                }) if source == id => anyhow::bail!("{message}"),
                Update::ConnectionLost(message) => anyhow::bail!("{message}"),
                _ => {}
            }
        }
    };
    send(
        91,
        Action::Terminal(Term::Open {
            id: 11,
            columns: 80,
            rows: 24,
            grid: None,
            shell: None,
        }),
    )?;
    wait_for(11, "Arcnix terminal fixture", &mut send)?;
    send(
        91,
        Action::Terminal(Term::Input {
            id: 11,
            bytes: b"echo ORIGINAL-BEFORE\r".to_vec(),
        }),
    )?;
    wait_for(11, "ORIGINAL-BEFORE", &mut send)?;
    send(
        91,
        Action::Terminal(Term::OpenHere {
            id: 12,
            columns: 80,
            rows: 24,
            directory: directory.clone(),
            grid: None,
            shell: None,
        }),
    )?;
    send(
        91,
        Action::Terminal(Term::Input {
            id: 11,
            bytes: b"echo ORIGINAL-DURING\r".to_vec(),
        }),
    )?;
    wait_for(11, "ORIGINAL-DURING", &mut send)?;
    wait_for(12, "Arcnix terminal fixture", &mut send)?;
    send(
        91,
        Action::Terminal(Term::Input {
            id: 12,
            bytes: b"pwd\r".to_vec(),
        }),
    )?;
    wait_for(12, &directory, &mut send)?;
    send(
        91,
        Action::Terminal(Term::Input {
            id: 11,
            bytes: b"pwd\r".to_vec(),
        }),
    )?;
    wait_for(11, "/fixture", &mut send)?;
    send(91, Action::Terminal(Term::Close { id: 12 }))?;
    send(
        91,
        Action::Terminal(Term::Input {
            id: 11,
            bytes: b"echo ORIGINAL-AFTER-CLOSE\r".to_vec(),
        }),
    )?;
    wait_for(11, "ORIGINAL-AFTER-CLOSE", &mut send)?;
    send(92, Action::Disconnect)?;
    send(
        91,
        Action::Terminal(Term::Input {
            id: 11,
            bytes: b"echo STALE-HERE-INPUT\r".to_vec(),
        }),
    )?;
    let deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < deadline {
        if let Ok(response) = rx.try_recv()
            && let Update::Terminal(Event::Output { bytes, .. }) = response.update
        {
            assert!(!String::from_utf8_lossy(&bytes).contains("STALE-HERE-INPUT"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

/// The published Octoscode over real SSH, in the disposable VM of tools/copilot_command_vm.py: it
/// is installed by the reviewed script, and started where the page answers 400 ms late. Without the
/// session's colours the answer lands in its composer, as the owner saw. With them it does not, and
/// what is typed does.
#[test]
#[ignore = "requires tools/copilot_command_vm.py, and downloads the published packages"]
fn octoscode_starts_with_an_empty_composer() -> anyhow::Result<()> {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    use anyhow::{Context as _, ensure};
    use arcnix_core::connection::remote::PendingConnection;
    use arcnix_core::software::{octoscode, octoscode_install};

    use super::terminal_colors::{Colors, Question};
    use super::terminal_worker::{Command, InputPort, Target, start};

    if std::env::var("ARCNIX_TEST_OCTOSCODE_DOWNLOAD").as_deref() != Ok("1") {
        eprintln!("skipped: ARCNIX_TEST_OCTOSCODE_DOWNLOAD is not 1");
        return Ok(());
    }
    let ready = std::fs::read(std::env::var("ARCNIX_TEST_COMMAND_VM")?)?;
    let ready: serde_json::Value = serde_json::from_slice(&ready)?;
    let text = |value: &serde_json::Value| value.as_str().map(str::to_owned).context("ready file");
    let addr: std::net::SocketAddrV4 = text(&ready["address"])?.parse()?;
    ensure!(addr.ip().is_private(), "Only a local VM");
    let profile = ServerProfile {
        id: "octoscode-colors".into(),
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "denied".into(),
        auth: arcnix_core::config::model::AuthMethod::Password,
        ..Default::default()
    };
    let secret = text(&ready["accounts"]["denied"])?;
    let pending = PendingConnection::open(&profile)?;
    let fingerprint = pending.fingerprint().to_owned();
    let remote = pending.authenticate(&secret, &fingerprint)?;
    let left = "find \"$HOME\" -mindepth 1 -maxdepth 1 | sort";
    let before = remote.exec(left)?.stdout;
    // Also not .octoscode, which the first of these names covers.
    ensure!(!before.contains("/.octos") && !before.contains("/.local"));
    let installation = octoscode::find(&remote)?.installation();
    let line = octoscode_install::stage(&remote, &installation.ok().context("not offered")?)?;

    let (events, rx) = async_channel::unbounded();
    let worker = start(events, Arc::new(AtomicU64::new(1)));
    worker.send(Command::Attach {
        epoch: 1,
        target: Target::Ssh {
            profile: Box::new(profile),
            fingerprint,
            secret: secret.into(),
        },
    })?;
    // A tab of its own for each start, with xterm's part played here.
    let tab = |id: u64, colors: Option<Colors>| -> anyhow::Result<InputPort> {
        let action = Term::Open {
            id,
            columns: 120,
            rows: 40,
            grid: None,
            shell: None,
        };
        worker.send(Command::Request {
            epoch: 1,
            serial: id,
            action,
        })?;
        // Another tab may still have something to say.
        let input = loop {
            match receive(&rx, 15)?.update {
                Update::Terminal(Event::Started { id: tab, input }) if tab == id => break input,
                Update::Terminal(Event::Failed { message, .. }) => anyhow::bail!("{message}"),
                _ => {}
            }
        };
        ensure!(input.write(b"unset HISTFILE\r"));
        if let Some(colors) = colors {
            input.show_in(colors);
        }
        Ok(input)
    };
    let light = Colors::of(Default::default(), false);
    // Reads until `until` is in the text, or for `seconds`; answers colours late.
    let watch =
        |tab: u64, port: &InputPort, until: &str, seconds: u64| -> anyhow::Result<(String, bool)> {
            let deadline = Instant::now() + Duration::from_secs(seconds);
            let (mut raw, mut late, mut places, mut asked) = (String::new(), None, 0, false);
            while Instant::now() < deadline {
                if let Ok(response) = rx.try_recv() {
                    match response.update {
                        Update::Terminal(Event::Output { id, bytes }) if id == tab => {
                            raw.push_str(&String::from_utf8_lossy(&bytes));
                            let bytes = bytes.len();
                            let action = Term::Consumed { id, bytes };
                            worker.send(Command::Request {
                                epoch: 1,
                                serial: 0,
                                action,
                            })?;
                        }
                        Update::Terminal(Event::Failed { message, .. }) => {
                            anyhow::bail!("{message}")
                        }
                        _ => {}
                    }
                    while raw.matches("\x1b[6n").count() > places {
                        places += 1;
                        ensure!(port.write(b"\x1b[1;1R"));
                    }
                    if !asked && raw.contains("\x1b]11;?") {
                        asked = true;
                        late = Some(Instant::now() + Duration::from_millis(400));
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(3));
                }
                if late.is_some_and(|at| Instant::now() >= at) {
                    late = None;
                    for question in [Question::Foreground, Question::Background] {
                        ensure!(port.write(light.answer(question).as_bytes()));
                    }
                }
                if plain(&raw).contains(until) {
                    break;
                }
            }
            Ok((plain(&raw), asked))
        };
    let result = (|| {
        let port = tab(1, None)?;
        ensure!(port.write(format!("{line}\r").as_bytes()));
        let (said, _) = watch(1, &port, "Installed Octoscode", 300)?;
        ensure!(said.contains("Installed Octoscode"), "{said}");
        let command = octoscode::find(&remote)?.command();
        let command = command.ok().context("no command")?;
        let mut starts = Vec::new();
        for (id, colors) in [(2, None), (3, Some(light))] {
            let port = tab(id, colors)?;
            // Its own stand-in for a model: no server and no key. The logo plays before the
            // question.
            ensure!(port.write(format!("{command} --mode mock --no-splash\r").as_bytes()));
            let (opened, asked) = watch(id, &port, "never shown", 5)?;
            ensure!(port.write(b"typed 10;rgb:"));
            let (typed, _) = watch(id, &port, "typed 10;rgb:", 5)?;
            starts.push((opened, asked, typed));
            worker.send(Command::Request {
                epoch: 1,
                serial: 0,
                action: Term::Close { id },
            })?;
        }
        Ok(starts)
    })();
    // Only what this test put there: neither folder was there before.
    std::thread::sleep(Duration::from_millis(500));
    remote.exec("pkill -u \"$(id -u)\" -x octoscode; rm -rf \"$HOME/.octos\" \"$HOME/.octoscode\" \"$HOME/.local/bin/octoscode\"; rmdir \"$HOME/.local/bin\" \"$HOME/.local\"")?;
    let after = remote.exec(left)?.stdout;
    let starts = result?;
    let answer = "10;rgb:2525/3333/414111;rgb:eded/f1f1/f5f5";
    let (opened, asked, _) = &starts[0];
    assert!(*asked && opened.contains(answer), "{opened}");
    let (opened, asked, typed) = &starts[1];
    assert!(!asked, "the page was asked too");
    assert!(!opened.contains("rgb:"), "{opened}");
    assert!(typed.contains("typed 10;rgb:"), "{typed}");
    assert_eq!(after, before, "nothing else is left");
    Ok(())
}

/// The text of terminal output, without its escape sequences.
fn plain(raw: &str) -> String {
    let (mut text, mut rest) = (String::new(), raw);
    while let Some((before, after)) = rest.split_once('\x1b') {
        text.push_str(before);
        rest = match after.as_bytes().first() {
            Some(b'[') => {
                let end = after[1..].find(|c: char| ('@'..='~').contains(&c));
                end.map_or("", |end| &after[end + 2..])
            }
            Some(b']') => {
                let end = after.find(['\x07', '\x1b']);
                end.map_or("", |end| after[end..].trim_start_matches('\x07'))
            }
            _ => after.get(1..).unwrap_or(""),
        };
    }
    text + rest
}
