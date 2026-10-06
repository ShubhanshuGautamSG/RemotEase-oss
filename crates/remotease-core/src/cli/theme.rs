//! Terminal theme: the palette and glyph set every surface shares —
//! commands, wizards, and the `dash` TUI. Glyph selection keys off the
//! terminal's Unicode ability so piped output and `TERM=dumb` get clean
//! ASCII (`[ok]`, `*`, `|`) instead of mojibake.

/// Whether the terminal can render the Unicode glyph set. Box-drawing
/// and dot glyphs render on every modern terminal; we fall back to
/// ASCII for `TERM=dumb`, non-UTF-8 locales, and — per the output
/// contract — anything that isn't a real terminal (pipes, files,
/// CI logs get `+---+` borders, not `┌─┐`).
pub fn unicode_ok() -> bool {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        return false;
    }
    let term = std::env::var("TERM").unwrap_or_default();
    if term == "dumb" {
        return false;
    }
    if cfg!(windows) {
        // Windows Terminal/ConPTY are UTF-8; legacy conhost mostly is
        // too on supported builds — but honor an explicit ascii request.
        return std::env::var_os("REMOTEASE_ASCII").is_none();
    }
    true
}

/// The glyph set — Unicode when [`unicode_ok`], ASCII otherwise.
#[derive(Clone, Copy)]
pub struct Glyphs {
    pub ok: &'static str,
    pub fail: &'static str,
    pub warn: &'static str,
    pub info: &'static str,
    pub running: &'static str,
    pub queued: &'static str,
    pub awaiting: &'static str,
    pub arrow: &'static str,
    pub bullet: &'static str,
    pub connector: &'static str,
}

pub const UNICODE: Glyphs = Glyphs {
    ok: "✓",
    fail: "✗",
    warn: "⚠",
    info: "ℹ",
    running: "●",
    queued: "○",
    awaiting: "◐",
    arrow: "→",
    bullet: "•",
    connector: "│",
};

pub const ASCII: Glyphs = Glyphs {
    ok: "[ok]",
    fail: "[x]",
    warn: "[!]",
    info: "[i]",
    running: "*",
    queued: ".",
    awaiting: "?",
    arrow: "->",
    bullet: "-",
    connector: "|",
};

pub fn glyphs() -> Glyphs {
    if unicode_ok() { UNICODE } else { ASCII }
}

/// Map a job state name to its glyph.
pub fn job_state_glyph(state: &str) -> &'static str {
    let g = glyphs();
    match state {
        "done" => g.ok,
        "failed" => g.fail,
        "running" => g.running,
        "awaiting" => g.awaiting,
        "queued" => g.queued,
        "interrupted" => g.warn,
        _ => g.bullet,
    }
}

/// Map a host lifecycle status to a glyph.
pub fn host_status_glyph(status: &str) -> &'static str {
    let g = glyphs();
    match status {
        "hardened" | "reachable" => g.ok,
        "unreachable" | "destroyed" => g.fail,
        "hardening" => g.running,
        _ => g.queued,
    }
}
