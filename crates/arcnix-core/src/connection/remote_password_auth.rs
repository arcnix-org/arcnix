//! Password accounts may use either SSH password or PAM keyboard-interactive.
use anyhow::{Context, Result, bail, ensure};
use ssh2::{ErrorCode, KeyboardInteractivePrompt, Prompt, Session};

pub(super) fn authenticate(session: &Session, username: &str, password: &str) -> Result<()> {
    let methods = session
        .auth_methods(username)
        .context("Cannot query SSH authentication methods")?
        .to_owned();
    if session.authenticated() {
        return Ok(());
    }
    let supports = |method| methods.split(',').any(|candidate| candidate == method);
    if supports("password") {
        match session.userauth_password(username, password) {
            Ok(()) => return Ok(()),
            Err(error) => {
                // A transport failure must not trigger another credential attempt.
                if error.code() != ErrorCode::Session(-18) || !supports("keyboard-interactive") {
                    return Err(error).context("SSH password authentication failed");
                }
            }
        }
    } else if !supports("keyboard-interactive") {
        bail!(
            "SSH server does not offer password or keyboard-interactive authentication; check its authentication policy"
        );
    }

    let mut prompt = PasswordPrompt {
        password,
        answered: false,
        unsupported: false,
    };
    let result = session.userauth_keyboard_interactive(username, &mut prompt);
    ensure!(
        !prompt.unsupported,
        "SSH server requires additional interactive authentication; automatic password login supports one hidden password prompt only"
    );
    result.context("SSH keyboard-interactive password authentication failed")
}

struct PasswordPrompt<'a> {
    password: &'a str,
    answered: bool,
    unsupported: bool,
}

impl KeyboardInteractivePrompt for PasswordPrompt<'_> {
    fn prompt(&mut self, _: &str, _: &str, prompts: &[Prompt<'_>]) -> Vec<String> {
        // Empty informational rounds are permitted. Never repeat the password
        // into a second challenge or send it to an echoed/multi-factor prompt.
        if prompts.is_empty() {
            return Vec::new();
        }
        if !self.unsupported && !self.answered && prompts.len() == 1 && !prompts[0].echo {
            self.answered = true;
            return vec![self.password.to_owned()];
        }
        self.unsupported = true;
        vec![String::new(); prompts.len()]
    }
}
