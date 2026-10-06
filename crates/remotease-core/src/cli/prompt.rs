//! dialoguer wrappers with the spec's non-TTY contract: prompts only
//! run on a real terminal — piped invocations fail with a "flag
//! required" error naming the flag to pass, so scripts get a clear
//! message instead of a hung read.

use std::io::IsTerminal;

use anyhow::Result;

/// stdin is interactive. Gate for every prompt.
fn tty() -> Result<()> {
    if std::io::stdin().is_terminal() {
        Ok(())
    } else {
        anyhow::bail!(
            "interactive input needed but stdin is not a terminal — \
             pass the value as a flag or use --yes"
        )
    }
}

/// One-line text prompt, optionally with a default.
pub fn input(label: &str, default: Option<&str>) -> Result<String> {
    tty()?;
    let theme = dialoguer::theme::ColorfulTheme::default();
    let mut b = dialoguer::Input::with_theme(&theme).with_prompt(label);
    if let Some(d) = default {
        b = b.default(d.to_string());
    }
    b.allow_empty(false).interact_text().map_err(Into::into)
}

/// Hidden secret prompt — the value never echoes and never lands in
/// shell history or the process list.
pub fn password(label: &str) -> Result<String> {
    tty()?;
    dialoguer::Password::with_theme(&dialoguer::theme::ColorfulTheme::default())
        .with_prompt(label)
        .allow_empty_password(false)
        .interact()
        .map_err(Into::into)
}

/// `Approve? [y/N]` — destructive gates ask before acting unless `-y`.
pub fn confirm(label: &str, default_yes: bool) -> Result<bool> {
    tty()?;
    dialoguer::Confirm::with_theme(&dialoguer::theme::ColorfulTheme::default())
        .with_prompt(label)
        .default(default_yes)
        .interact()
        .map_err(Into::into)
}

/// Arrow-key picker over display labels; returns the chosen index.
pub fn select(label: &str, items: &[String]) -> Result<usize> {
    tty()?;
    dialoguer::Select::with_theme(&dialoguer::theme::ColorfulTheme::default())
        .with_prompt(label)
        .items(items)
        .default(0)
        .interact()
        .map_err(Into::into)
}
