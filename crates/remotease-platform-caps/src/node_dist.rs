//! Pinned Node.js dist coordinates for `cli.bootstrap` — the *only* place
//! download URLs and SHA256s live. `cli.bootstrap` downloads exactly these
//! artifacts from `nodejs.org/dist` and verifies them byte-for-byte before
//! anything is extracted; bump the pin by editing this table, never by
//! computing a "latest" at runtime.
//!
//! Hashes are from `https://nodejs.org/dist/v22.23.3/SHASUMS256.txt`.

/// The pinned standalone Node.js version `cli.bootstrap` installs.
pub const NODE_VERSION: &str = "22.23.3";

/// Archive formats the extractor understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    /// `.tar.gz` — every Unix dist.
    TarGz,
    /// `.zip` — the Windows dist.
    Zip,
}

/// One platform's pinned dist artifact.
#[derive(Debug, Clone, Copy)]
pub struct NodeDist {
    /// Always [`NODE_VERSION`] — the field exists so callers can't silently
    /// mix a plan with a different pin.
    pub version: &'static str,
    /// The plan's target name (`linux-x64`, `macos-arm64`, `windows-x64`,
    /// …) — a Remotease spelling, not the archive's.
    pub target: &'static str,
    /// Official `nodejs.org/dist` URL.
    pub url: &'static str,
    /// Expected SHA256 of the artifact, lowercase hex.
    pub sha256: &'static str,
    /// How to unpack the artifact.
    pub archive: ArchiveKind,
}

const DISTS: &[NodeDist] = &[
    NodeDist {
        version: NODE_VERSION,
        target: "linux-x64",
        url: "https://nodejs.org/dist/v22.23.3/node-v22.23.3-linux-x64.tar.gz",
        sha256: "1084aa36196bba4c3a5e69a1ee388a6e4ff729dad09445fbcd434b28fe3c24af",
        archive: ArchiveKind::TarGz,
    },
    NodeDist {
        version: NODE_VERSION,
        target: "linux-arm64",
        url: "https://nodejs.org/dist/v22.23.3/node-v22.23.3-linux-arm64.tar.gz",
        sha256: "5ced2d48d1d7198739b7f86804de0171aefb6823b684b12341d3321afc3cb0b2",
        archive: ArchiveKind::TarGz,
    },
    NodeDist {
        version: NODE_VERSION,
        target: "macos-arm64",
        url: "https://nodejs.org/dist/v22.23.3/node-v22.23.3-darwin-arm64.tar.gz",
        sha256: "23b25245dcfb9af7262f8ff142e9e2e0af025368117329e7a7458a51e5922f53",
        archive: ArchiveKind::TarGz,
    },
    NodeDist {
        version: NODE_VERSION,
        target: "macos-x64",
        url: "https://nodejs.org/dist/v22.23.3/node-v22.23.3-darwin-x64.tar.gz",
        sha256: "8a677b0219178efd6eb0e475457c4afb452b521a92f6e67845a73bd85727f2a8",
        archive: ArchiveKind::TarGz,
    },
    NodeDist {
        version: NODE_VERSION,
        target: "windows-x64",
        url: "https://nodejs.org/dist/v22.23.3/node-v22.23.3-win-x64.zip",
        sha256: "2b0ff57b049cda1bbcea2240eec20467018713c1efe1f7360c2681859b90ed71",
        archive: ArchiveKind::Zip,
    },
];

/// The Remotease target name for this build's platform.
fn host_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("linux-x64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        ("macos", "aarch64") => Some("macos-arm64"),
        ("macos", "x86_64") => Some("macos-x64"),
        ("windows", "x86_64") => Some("windows-x64"),
        _ => None,
    }
}

/// The pinned dist for the current host, or `None` on a target we don't
/// ship a pin for (`cli.bootstrap` fails cleanly there — no download,
/// no guess).
pub fn plan() -> Option<NodeDist> {
    host_target().and_then(plan_for)
}

/// The pinned dist for an explicit target name.
pub fn plan_for(target: &str) -> Option<NodeDist> {
    DISTS.iter().copied().find(|d| d.target == target)
}
