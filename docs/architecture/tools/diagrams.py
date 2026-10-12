#!/usr/bin/env python3
"""diagrams: keep a repo's system diagrams correct, rendered and current.

Layout (created by `init`, all under docs/architecture/):

    diagrams.conf      pinned D2 version + render settings + generators
    style.d2           house style (classes); authored diagrams import it
    src/*.d2           authored diagrams (architecture, data flow, sequences)
    generated/*.d2     produced from code by `gen` (never edit by hand)
    rendered/*.svg     produced by `render` (light + dark in one SVG)
    rendered/index.html  self-contained interactive viewer
    README.md          produced by `render`: every diagram, inline
    tools/diagrams.py  this file, vendored so CI needs nothing else

Commands:
    init               scaffold the layout + CI workflow in the current repo
    gen                run the configured generators into generated/
    render             gen + compile every diagram + viewer + README
    check              re-run gen + render in a scratch copy; exit 1 if the
                       committed outputs differ (stale diagrams)
    view               render, then print / open the viewer
    install-d2         download the pinned D2 release, verify its SHA-256,
                       install into ~/.local (no sudo)

Only the Python standard library is used (3.11+ for tomllib).
"""

from __future__ import annotations

import argparse
import hashlib
import html
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
from pathlib import Path

if sys.version_info < (3, 11):
    sys.exit("diagrams: needs Python 3.11+ (for tomllib)")

import tomllib  # noqa: E402  (after the version guard on purpose)

ARCH_DIR = Path("docs/architecture")

# SHA-256 of each pinned release asset, taken from the GitHub release's
# published asset digests (and cross-checked against its SHA256SUMS).
D2_SHA256 = {
    "v0.9.0": {
        "linux-amd64": "5669ddc46b99e942cc96078f4a4e36d5e62103348f4c05179ede27802fdd87a9",
        "linux-arm64": "ac2c028697199479acb321db1e3d68caee9f2ba492ed73caa3cd13f3829bf913",
        "macos-amd64": "cad39576a480d6bb02ea142fef1726647914b0d2da51ccc9b30b660a2b1babf0",
        "macos-arm64": "eaf6c0c143e56dd9fa97bfb6df25ea9c1ebce40245f056a0768cf1a6c15d3064",
    },
}

DEFAULT_CONF = """\
# diagrams.conf: read by tools/diagrams.py (KEY = value; # comments).
# The D2 version is pinned: rendering is byte-deterministic for a given
# version, which is what lets CI detect stale diagrams.
d2_version = v0.9.0
layout = elk
theme = 0
dark_theme = 200
pad = 48
# ELK spacing (only used when layout = elk): tighter than D2's defaults so
# diagrams stay readable without zooming.
elk_node_spacing = 50
elk_edge_spacing = 25

# Generators, one per line: NAME ARGS. Available:
#   cargo-deps PATH_TO_WORKSPACE_Cargo.toml   crate dependency graph
#   sql-erd    PATH_TO_MIGRATIONS_DIR          tables + foreign keys
# generator = cargo-deps Cargo.toml
# generator = sql-erd migrations
"""


def die(msg: str, code: int = 1) -> None:
    print(f"diagrams: {msg}", file=sys.stderr)
    sys.exit(code)


def repo_root() -> Path:
    try:
        out = subprocess.run(
            ["git", "rev-parse", "--show-toplevel"],
            capture_output=True,
            text=True,
            check=True,
        ).stdout.strip()
        return Path(out)
    except (subprocess.CalledProcessError, FileNotFoundError):
        return Path.cwd()


def read_conf(arch: Path) -> dict:
    conf: dict = {"generator": []}
    path = arch / "diagrams.conf"
    if not path.exists():
        die(f"{path} not found; run `diagrams init` first")
    for raw in path.read_text().splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        if "=" not in line:
            die(f"diagrams.conf: cannot parse {raw!r}")
        key, val = (p.strip() for p in line.split("=", 1))
        if key == "generator":
            conf["generator"].append(val)
        else:
            conf[key] = val
    for key in ("d2_version", "layout", "theme", "dark_theme", "pad"):
        if key not in conf:
            die(f"diagrams.conf: missing {key}")
    return conf


# --------------------------------------------------------------------- d2


def d2_binary(version: str) -> str:
    """Path of a D2 binary at exactly `version`, or exit with guidance."""
    candidates = [os.environ.get("D2_BIN"), shutil.which("d2"), str(Path.home() / ".local/bin/d2")]
    for cand in candidates:
        if not cand or not Path(cand).exists():
            continue
        try:
            got = subprocess.run([cand, "--version"], capture_output=True, text=True).stdout.strip()
        except OSError:
            continue
        if got == version:
            return cand
        print(f"diagrams: {cand} is {got}, need {version}", file=sys.stderr)
    die(f"D2 {version} not found. Run `python3 docs/architecture/tools/diagrams.py install-d2`.")
    return ""  # unreachable


def platform_key() -> str:
    system = {"Linux": "linux", "Darwin": "macos"}.get(platform.system())
    machine = {"x86_64": "amd64", "AMD64": "amd64", "aarch64": "arm64", "arm64": "arm64"}.get(
        platform.machine()
    )
    if not system or not machine:
        die(f"no pinned D2 build for {platform.system()} {platform.machine()}")
    return f"{system}-{machine}"


def cmd_install_d2(args: argparse.Namespace) -> None:
    root = repo_root()
    arch = root / ARCH_DIR
    version = read_conf(arch)["d2_version"] if (arch / "diagrams.conf").exists() else "v0.9.0"
    key = platform_key()
    expected = D2_SHA256.get(version, {}).get(key)
    if not expected:
        die(f"no pinned checksum for D2 {version} {key}; add it to D2_SHA256")
    prefix = Path(args.prefix).expanduser()
    dest = prefix / "opt" / f"d2-{version}"
    link = prefix / "bin" / "d2"
    if (dest / "bin" / "d2").exists():
        print(f"D2 {version} already installed at {dest}")
    else:
        url = f"https://github.com/terrastruct/d2/releases/download/{version}/d2-{version}-{key}.tar.gz"
        with tempfile.TemporaryDirectory() as tmp:
            tarball = Path(tmp) / "d2.tar.gz"
            print(f"downloading {url}")
            with urllib.request.urlopen(url, timeout=120) as resp, open(tarball, "wb") as fh:
                shutil.copyfileobj(resp, fh)
            got = hashlib.sha256(tarball.read_bytes()).hexdigest()
            if got != expected:
                die(f"checksum mismatch for {url}\n  expected {expected}\n  got      {got}")
            print(f"sha256 ok ({got})")
            extract = Path(tmp) / "x"
            with tarfile.open(tarball) as tar:
                tar.extractall(extract, filter="data")
            (top,) = [p for p in extract.iterdir() if p.is_dir()]
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copytree(top, dest)
    link.parent.mkdir(parents=True, exist_ok=True)
    if link.is_symlink() or link.exists():
        link.unlink()
    link.symlink_to(dest / "bin" / "d2")
    print(f"installed: {link} -> {dest / 'bin' / 'd2'}")


# --------------------------------------------------------------- generators


def d2_id(name: str) -> str:
    """A D2 key that is always safe to use unquoted inside double quotes."""
    return '"' + name.replace("\\", "\\\\").replace('"', '\\"') + '"'


def gen_cargo_deps(root: Path, manifest: str) -> tuple[str, str]:
    """Workspace crates and the path/workspace dependencies between them."""
    ws_path = root / manifest
    ws = tomllib.loads(ws_path.read_text())
    members = ws.get("workspace", {}).get("members", [])
    excludes = set(ws.get("workspace", {}).get("exclude", []))
    crate_dirs: list[Path] = []
    for pattern in members:
        for d in sorted(ws_path.parent.glob(pattern)):
            rel = d.relative_to(ws_path.parent).as_posix()
            if rel in excludes or not (d / "Cargo.toml").exists():
                continue
            crate_dirs.append(d)
    crates: dict[str, dict] = {}
    for d in crate_dirs:
        man = tomllib.loads((d / "Cargo.toml").read_text())
        pkg = man.get("package", {})
        name = pkg.get("name")
        if not name:
            continue
        deps: set[str] = set()
        for section in ("dependencies", "build-dependencies"):
            for dep_name, spec in man.get(section, {}).items():
                real = spec.get("package", dep_name) if isinstance(spec, dict) else dep_name
                deps.add(real)
        desc = pkg.get("description") if isinstance(pkg.get("description"), str) else ""
        crates[name] = {
            "deps": deps,
            "dir": d.relative_to(root).as_posix(),
            "desc": desc,
            "bin": (d / "src" / "main.rs").exists() or "bin" in man,
        }
    names = set(crates)
    lines = [
        "# title: Crate dependency graph",
        f"# summary: Generated from {manifest}. Workspace crates and the dependencies between them (dev-dependencies excluded).",
        "# group: Generated from code",
        "direction: down",
        "classes: {",
        "  bin: {style.font-size: 15; style.bold: true; style.border-radius: 6; style.multiple: true}",
        "  lib: {style.font-size: 14; style.border-radius: 6}",
        "}",
    ]
    for name in sorted(crates):
        c = crates[name]
        tip = c["desc"] or c["dir"]
        lines.append(
            f'{d2_id(name)}: {{class: {"bin" if c["bin"] else "lib"}; tooltip: {json.dumps(tip + " (" + c["dir"] + ")")}}}'
        )
    for name in sorted(crates):
        for dep in sorted(crates[name]["deps"] & names):
            lines.append(f"{d2_id(name)} -> {d2_id(dep)}")
    return "crate-dependencies", "\n".join(lines) + "\n"


SQL_CREATE = re.compile(
    r"CREATE\s+TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?[\"`\[]?(\w+)[\"`\]]?\s*\((.*?)\)\s*(?:WITHOUT\s+ROWID|STRICT|,|\s)*;",
    re.IGNORECASE | re.DOTALL,
)
SQL_ALTER_ADD = re.compile(
    r"ALTER\s+TABLE\s+[\"`\[]?(\w+)[\"`\]]?\s+ADD\s+(?:COLUMN\s+)?(.*?);",
    re.IGNORECASE | re.DOTALL,
)
SQL_RENAME = re.compile(
    r"ALTER\s+TABLE\s+[\"`\[]?(\w+)[\"`\]]?\s+RENAME\s+TO\s+[\"`\[]?(\w+)[\"`\]]?\s*;", re.IGNORECASE
)
SQL_DROP = re.compile(r"DROP\s+TABLE\s+(?:IF\s+EXISTS\s+)?[\"`\[]?(\w+)[\"`\]]?\s*;", re.IGNORECASE)
CONSTRAINT_WORDS = ("PRIMARY", "FOREIGN", "UNIQUE", "CHECK", "CONSTRAINT")


def split_top_level(body: str) -> list[str]:
    parts, depth, cur = [], 0, []
    for ch in body:
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        if ch == "," and depth == 0:
            parts.append("".join(cur).strip())
            cur = []
        else:
            cur.append(ch)
    if "".join(cur).strip():
        parts.append("".join(cur).strip())
    return parts


def strip_sql_comments(sql: str) -> str:
    sql = re.sub(r"/\*.*?\*/", " ", sql, flags=re.DOTALL)
    return re.sub(r"--[^\n]*", " ", sql)


def parse_column(part: str, table: dict) -> None:
    tokens = part.split()
    if not tokens:
        return
    col = tokens[0].strip('"`[]')
    rest = part[len(tokens[0]) :]
    ctype = tokens[1].upper() if len(tokens) > 1 and tokens[1].upper() not in CONSTRAINT_WORDS else ""
    ctype = re.sub(r"[^A-Z0-9_()]", "", ctype)
    cons = []
    if re.search(r"PRIMARY\s+KEY", rest, re.I):
        cons.append("primary_key")
    ref = re.search(r"REFERENCES\s+[\"`\[]?(\w+)[\"`\]]?\s*(?:\(\s*[\"`\[]?(\w+)[\"`\]]?\s*\))?", rest, re.I)
    if ref:
        cons.append("foreign_key")
        table["fks"].append((col, ref.group(1), ref.group(2) or "id"))
    if re.search(r"\bUNIQUE\b", rest, re.I):
        cons.append("unique")
    table["cols"][col] = {"type": ctype or "ANY", "cons": cons}


def gen_sql_erd(root: Path, migrations: str) -> tuple[str, str]:
    """Tables, columns, keys and foreign keys after applying every migration."""
    mig_dir = root / migrations
    files = sorted(mig_dir.glob("*.sql"))
    if not files:
        die(f"sql-erd: no .sql files in {mig_dir}")
    tables: dict[str, dict] = {}
    for f in files:
        sql = strip_sql_comments(f.read_text())
        events = []
        for m in SQL_CREATE.finditer(sql):
            events.append((m.start(), "create", m))
        for m in SQL_ALTER_ADD.finditer(sql):
            events.append((m.start(), "add", m))
        for m in SQL_RENAME.finditer(sql):
            events.append((m.start(), "rename", m))
        for m in SQL_DROP.finditer(sql):
            events.append((m.start(), "drop", m))
        for _, kind, m in sorted(events, key=lambda e: e[0]):
            if kind == "create":
                name = m.group(1)
                table = {"cols": {}, "fks": []}
                for part in split_top_level(m.group(2)):
                    head = part.split()[0].upper() if part.split() else ""
                    if head in ("PRIMARY", "CONSTRAINT") and re.search(r"PRIMARY\s+KEY", part, re.I):
                        for col in re.findall(r"(\w+)", re.search(r"\((.*?)\)", part).group(1)):
                            if col in table["cols"] and "primary_key" not in table["cols"][col]["cons"]:
                                table["cols"][col]["cons"].append("primary_key")
                    elif head in ("FOREIGN", "CONSTRAINT") and re.search(r"FOREIGN\s+KEY", part, re.I):
                        fk = re.search(
                            r"FOREIGN\s+KEY\s*\(\s*[\"`\[]?(\w+)[\"`\]]?\s*\)\s*REFERENCES\s+[\"`\[]?(\w+)[\"`\]]?\s*(?:\(\s*[\"`\[]?(\w+)[\"`\]]?\s*\))?",
                            part,
                            re.I,
                        )
                        if fk:
                            table["fks"].append((fk.group(1), fk.group(2), fk.group(3) or "id"))
                            if fk.group(1) in table["cols"]:
                                table["cols"][fk.group(1)]["cons"].append("foreign_key")
                    elif head in ("UNIQUE", "CHECK"):
                        continue
                    else:
                        parse_column(part, table)
                tables[name] = table
            elif kind == "add" and m.group(1) in tables:
                parse_column(m.group(2).strip(), tables[m.group(1)])
            elif kind == "rename" and m.group(1) in tables:
                tables[m.group(2)] = tables.pop(m.group(1))
            elif kind == "drop":
                tables.pop(m.group(1), None)
    lines = [
        "# title: Database schema",
        f"# summary: Generated from {migrations}/*.sql. The schema after every migration, with primary and foreign keys.",
        "# group: Generated from code",
    ]
    has_fks = any(t["fks"] for t in tables.values())
    if has_fks:
        lines.append("direction: right")
    else:
        # Nothing links the tables: a grid reads far better than the single
        # tall column an edge-less layout produces.
        cols = min(4, max(1, round(len(tables) ** 0.5 + 0.49)))
        lines += [f"grid-columns: {cols}", "grid-gap: 40"]
    for name in sorted(tables):
        lines.append(f"{d2_id(name)}: {{")
        lines.append("  shape: sql_table")
        for col, info in tables[name]["cols"].items():
            cons = info["cons"]
            con = ""
            if cons:
                con = (
                    f"; constraint: {cons[0]}"
                    if len(cons) == 1
                    else "; constraint: [" + "; ".join(dict.fromkeys(cons)) + "]"
                )
            # sql_table rows are `name: type {constraint: ...}`.
            row = f"  {d2_id(col)}: {json.dumps(info['type'].lower())}"
            if con:
                row += " {" + con.removeprefix("; ") + "}"
            lines.append(row)
        lines.append("}")
    for name in sorted(tables):
        for col, ref_table, ref_col in tables[name]["fks"]:
            if ref_table in tables:
                lines.append(f"{d2_id(name)}.{d2_id(col)} -> {d2_id(ref_table)}.{d2_id(ref_col)}")
    return "database-schema", "\n".join(lines) + "\n"


GENERATORS = {"cargo-deps": gen_cargo_deps, "sql-erd": gen_sql_erd}


def run_generators(root: Path, arch: Path, conf: dict) -> list[str]:
    out_dir = arch / "generated"
    out_dir.mkdir(parents=True, exist_ok=True)
    written = []
    for spec in conf["generator"]:
        name, _, arg = spec.partition(" ")
        fn = GENERATORS.get(name)
        if not fn:
            die(f"unknown generator {name!r} (known: {', '.join(GENERATORS)})")
        stem, text = fn(root, arg.strip())
        (out_dir / f"{stem}.d2").write_text(text)
        written.append(stem)
    # Drop outputs of generators that were removed from the config.
    for f in out_dir.glob("*.d2"):
        if f.stem not in written:
            f.unlink()
    return written


# --------------------------------------------------------------- rendering


def meta_of(path: Path) -> dict:
    meta = {"title": path.stem.replace("-", " ").title(), "summary": "", "group": "Architecture"}
    for line in path.read_text().splitlines():
        m = re.match(r"#\s*(title|summary|group)\s*:\s*(.+)", line)
        if m:
            meta[m.group(1)] = m.group(2).strip()
        elif line.strip() and not line.startswith("#"):
            break
    return meta


def sources(arch: Path) -> list[Path]:
    return sorted((arch / "src").glob("*.d2")) + sorted((arch / "generated").glob("*.d2"))


def d2_flags(conf: dict) -> list[str]:
    flags = [
        f"--layout={conf['layout']}",
        f"--theme={conf['theme']}",
        f"--dark-theme={conf['dark_theme']}",
        f"--pad={conf['pad']}",
    ]
    if conf["layout"] == "elk":
        flags += [
            f"--elk-nodeNodeBetweenLayers={conf.get('elk_node_spacing', 50)}",
            f"--elk-edgeNodeBetweenLayers={conf.get('elk_edge_spacing', 25)}",
            "--elk-padding=[top=40,left=30,bottom=30,right=30]",
        ]
    return flags + ["--omit-version"]


def compile_d2(d2: str, conf: dict, src: Path, out: Path, root: Path) -> None:
    res = subprocess.run(
        [d2, *d2_flags(conf), str(src), str(out)],
        capture_output=True,
        text=True,
        env={**os.environ, "D2_NO_COLOR": "1"},
    )
    if res.returncode != 0:
        die(f"d2 failed on {src.relative_to(root)}:\n{res.stderr or res.stdout}")


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def inputs_hash(arch: Path, conf: dict, src: Path) -> str:
    """Everything a rendered SVG depends on: the D2 version, the flags, the
    house style and the diagram source. Recorded at render time, re-derived
    by `check`. This is architecture-independent, unlike the SVG bytes (Go
    may round floats differently on arm64 vs amd64)."""
    style = arch / "style.d2"
    parts = [
        conf["d2_version"],
        " ".join(d2_flags(conf)),
        style.read_text() if style.exists() else "",
        src.read_text(),
    ]
    return sha256("\x00".join(parts).encode())


def check_names(srcs: list[Path]) -> None:
    if not srcs:
        die("no diagrams in src/ or generated/")
    stems = [s.stem for s in srcs]
    dupes = {s for s in stems if stems.count(s) > 1}
    if dupes:
        die(f"diagram names must be unique across src/ and generated/: {sorted(dupes)}")


def render_all(root: Path, arch: Path, conf: dict) -> None:
    d2 = d2_binary(conf["d2_version"])
    out = arch / "rendered"
    out.mkdir(parents=True, exist_ok=True)
    srcs = sources(arch)
    check_names(srcs)
    manifest = {"d2_version": conf["d2_version"], "diagrams": {}}
    for src in srcs:
        svg = out / f"{src.stem}.svg"
        compile_d2(d2, conf, src, svg, root)
        manifest["diagrams"][src.stem] = {
            "source": src.relative_to(arch).as_posix(),
            "inputs": inputs_hash(arch, conf, src),
            "svg": sha256(svg.read_bytes()),
        }
    stems = {s.stem for s in srcs}
    for stale in out.glob("*.svg"):
        if stale.stem not in stems:
            stale.unlink()
    (out / "manifest.json").write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n")
    write_site(arch)


def site_items(arch: Path) -> list[dict]:
    items = []
    for src in sources(arch):
        svg = arch / "rendered" / f"{src.stem}.svg"
        items.append(
            {
                **meta_of(src),
                "stem": src.stem,
                "svg": svg.read_text() if svg.exists() else "",
                "source": src.relative_to(arch).as_posix(),
            }
        )
    return items


def write_site(arch: Path) -> None:
    """index.html + README.md, built only from committed sources and SVGs,
    so they are byte-identical on every machine."""
    items = site_items(arch)
    (arch / "rendered" / "index.html").write_text(viewer_html(items))
    (arch / "README.md").write_text(readme_md(items))


GROUP_ORDER = ["Architecture", "Data flow", "Sequences", "Generated from code"]


def grouped(items: list[dict]) -> list[tuple[str, list[dict]]]:
    groups: dict[str, list[dict]] = {}
    for it in items:
        groups.setdefault(it["group"], []).append(it)
    order = [g for g in GROUP_ORDER if g in groups] + sorted(g for g in groups if g not in GROUP_ORDER)
    return [(g, groups[g]) for g in order]


def readme_md(items: list[dict]) -> str:
    out = [
        "# System architecture",
        "",
        "<!-- Generated by tools/diagrams.py render. Do not edit: change src/*.d2 or diagrams.conf. -->",
        "",
        "These diagrams are kept current on every merge to `main`: CI re-renders them and fails if anything is stale.",
        "Open [`rendered/index.html`](rendered/index.html) locally for the interactive viewer (zoom, pan, links, tooltips).",
        "",
    ]
    for group, its in grouped(items):
        out += [f"## {group}", ""]
        for it in its:
            out += [
                f"### {it['title']}",
                "",
                *([it["summary"], ""] if it["summary"] else []),
                f"![{it['title']}](rendered/{it['stem']}.svg)",
                "",
                f"<sub>Source: [`{it['source']}`]({it['source']})</sub>",
                "",
            ]
    return "\n".join(out).rstrip() + "\n"


def viewer_html(items: list[dict]) -> str:
    data = [
        {k: it[k] for k in ("stem", "title", "summary", "group", "source", "svg")} for it in items
    ]
    nav = []
    for group, its in grouped(items):
        nav.append(f'<p class="group">{html.escape(group)}</p>')
        for it in its:
            nav.append(
                f'<button class="item" data-stem="{html.escape(it["stem"])}">'
                f'<span class="t">{html.escape(it["title"])}</span></button>'
            )
    payload = json.dumps(data).replace("</", "<\\/")
    return VIEWER_TEMPLATE.replace("__NAV__", "\n".join(nav)).replace("__DATA__", payload)


VIEWER_TEMPLATE = """<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<title>System architecture</title>
<style>
:root {
  --bg: #f7f6f3; --panel: #ffffff; --fg: #1f2330; --muted: #646a7a;
  --line: #e4e2dc; --accent: #4f46e5; --accent-soft: #eef0ff; --canvas: #fbfbfa;
  --font: ui-sans-serif, system-ui, -apple-system, "Segoe UI", sans-serif;
}
@media (prefers-color-scheme: dark) {
  :root { --bg: #15161c; --panel: #1c1d25; --fg: #e8e8ee; --muted: #9a9cab;
          --line: #2c2e3a; --accent: #8b8cff; --accent-soft: #262a48; --canvas: #18191f; }
}
* { box-sizing: border-box; }
html, body { margin: 0; height: 100%; background: var(--bg); color: var(--fg); font: 14px/1.5 var(--font); }
.app { display: grid; grid-template-columns: 280px 1fr; height: 100%; }
aside { background: var(--panel); border-right: 1px solid var(--line); padding: 20px 14px; overflow: auto; }
h1 { font-size: 15px; margin: 0 6px 4px; letter-spacing: -0.01em; }
.sub { color: var(--muted); font-size: 12px; margin: 0 6px 14px; }
input[type=search] { width: 100%; padding: 8px 10px; border: 1px solid var(--line); border-radius: 8px;
  background: var(--bg); color: var(--fg); font: inherit; margin-bottom: 10px; }
.group { margin: 16px 6px 6px; font-size: 11px; text-transform: uppercase; letter-spacing: .08em; color: var(--muted); }
.item { display: block; width: 100%; text-align: left; border: 0; background: none; color: var(--fg);
  padding: 7px 10px; border-radius: 8px; font: inherit; cursor: pointer; }
.item:hover { background: var(--accent-soft); }
.item[aria-current=true] { background: var(--accent-soft); color: var(--accent); font-weight: 600; }
main { display: grid; grid-template-rows: auto 1fr; min-width: 0; }
header { display: flex; gap: 16px; align-items: flex-start; justify-content: space-between;
  padding: 18px 24px; border-bottom: 1px solid var(--line); background: var(--panel); }
header h2 { margin: 0; font-size: 18px; letter-spacing: -0.01em; }
header p { margin: 4px 0 0; color: var(--muted); max-width: 80ch; }
.src { font: 12px ui-monospace, SFMono-Regular, Menlo, monospace; color: var(--muted); }
.tools { display: flex; gap: 6px; flex-shrink: 0; }
.tools button { border: 1px solid var(--line); background: var(--bg); color: var(--fg); border-radius: 8px;
  padding: 6px 10px; font: inherit; cursor: pointer; min-width: 36px; }
.tools button:hover { border-color: var(--accent); }
.stage { position: relative; overflow: hidden; background: var(--canvas); cursor: grab; touch-action: none; }
.stage.dragging { cursor: grabbing; }
.stage > .pane { position: absolute; left: 0; top: 0; }
.stage svg { display: block; }
.hint { position: absolute; right: 14px; bottom: 12px; font-size: 12px; color: var(--muted);
  background: var(--panel); border: 1px solid var(--line); border-radius: 999px; padding: 4px 10px; }
@media (max-width: 760px) {
  .app { grid-template-columns: 1fr; grid-template-rows: auto 1fr; }
  aside { max-height: 38vh; border-right: 0; border-bottom: 1px solid var(--line); }
}
</style>
</head>
<body>
<div class="app">
  <aside>
    <h1>System architecture</h1>
    <p class="sub">Rendered from <code>docs/architecture</code>. Current as of this commit.</p>
    <input type="search" id="q" placeholder="Filter diagrams" aria-label="Filter diagrams">
    <nav id="nav">__NAV__</nav>
  </aside>
  <main>
    <header>
      <div><h2 id="title"></h2><p id="summary"></p><div class="src" id="source"></div></div>
      <div class="tools">
        <button id="zout" title="Zoom out" aria-label="Zoom out">&minus;</button>
        <button id="fit" title="Fit to screen (0)">Fit</button>
        <button id="one" title="Actual size (1)">100%</button>
        <button id="zin" title="Zoom in" aria-label="Zoom in">+</button>
        <button id="full" title="Full screen (f)">Full screen</button>
      </div>
    </header>
    <section class="stage" id="stage"><div class="pane" id="pane"></div>
      <span class="hint">Scroll to zoom · drag to pan · 0 fit · 1 actual size · hover for details</span></section>
  </main>
</div>
<script id="data" type="application/json">__DATA__</script>
<script>
(() => {
  const items = JSON.parse(document.getElementById('data').textContent);
  const byStem = Object.fromEntries(items.map(i => [i.stem, i]));
  const stage = document.getElementById('stage'), pane = document.getElementById('pane');
  // Zoom resizes the SVG itself (vector re-layout, crisp text at any size);
  // CSS transforms are used only to pan. Scaling with transform: scale()
  // rasterizes text at the shrunken size and mangles letter spacing.
  let s = 1, x = 0, y = 0, w = 0, h = 0, cur = null;
  const apply = () => {
    const svg = pane.querySelector('svg');
    if (svg) { svg.setAttribute('width', w * s); svg.setAttribute('height', h * s); }
    pane.style.transform = `translate(${x}px, ${y}px)`;
  };
  const measure = () => {
    const svg = pane.querySelector('svg'); if (!svg) return false;
    const vb = svg.viewBox.baseVal;
    w = (vb && vb.width) || svg.getBBox().width; h = (vb && vb.height) || svg.getBBox().height;
    return true;
  };
  const place = scale => {
    const r = stage.getBoundingClientRect(), m = 32;
    s = scale;
    x = w * s <= r.width - m * 2 ? (r.width - w * s) / 2 : m;
    y = h * s <= r.height - m * 2 ? (r.height - h * s) / 2 : m;
    apply();
  };
  const fitScale = () => { const r = stage.getBoundingClientRect(), m = 32; return Math.min((r.width - m * 2) / w, (r.height - m * 2) / h, 1.6); };
  // Overview: the whole diagram on screen.
  const fit = () => { if (measure()) place(fitScale()); };
  // Default: never open below a readable size; big diagrams start at the
  // top and are panned, "Fit" gives the overview.
  const readable = () => { if (measure()) place(Math.max(fitScale(), Math.min(0.8, 1.6))); };
  const actual = () => { if (measure()) place(1); };
  const show = stem => {
    const it = byStem[stem] || items[0]; if (!it) return; cur = it.stem;
    pane.innerHTML = it.svg;
    document.getElementById('title').textContent = it.title;
    document.getElementById('summary').textContent = it.summary;
    document.getElementById('source').textContent = 'docs/architecture/' + it.source;
    document.title = it.title + ' · System architecture';
    document.querySelectorAll('.item').forEach(b => b.setAttribute('aria-current', b.dataset.stem === cur));
    try { history.replaceState(null, '', '#' + cur); } catch (e) {}
    requestAnimationFrame(readable);
  };
  const zoomAt = (f, cx, cy) => { const ns = Math.min(Math.max(s * f, 0.1), 8); x = cx - (cx - x) * ns / s; y = cy - (cy - y) * ns / s; s = ns; apply(); };
  stage.addEventListener('wheel', e => { e.preventDefault(); const r = stage.getBoundingClientRect(); zoomAt(Math.exp(-e.deltaY * 0.0015), e.clientX - r.left, e.clientY - r.top); }, { passive: false });
  let drag = null;
  stage.addEventListener('pointerdown', e => { if (e.target.closest('a')) return; drag = { px: e.clientX, py: e.clientY, x, y }; stage.setPointerCapture(e.pointerId); stage.classList.add('dragging'); });
  stage.addEventListener('pointermove', e => { if (!drag) return; x = drag.x + e.clientX - drag.px; y = drag.y + e.clientY - drag.py; apply(); });
  const end = () => { drag = null; stage.classList.remove('dragging'); };
  stage.addEventListener('pointerup', end); stage.addEventListener('pointercancel', end);
  const center = f => { const r = stage.getBoundingClientRect(); zoomAt(f, r.width / 2, r.height / 2); };
  document.getElementById('zin').onclick = () => center(1.25);
  document.getElementById('zout').onclick = () => center(0.8);
  document.getElementById('fit').onclick = fit;
  document.getElementById('one').onclick = actual;
  document.getElementById('full').onclick = () => document.fullscreenElement ? document.exitFullscreen() : stage.requestFullscreen();
  document.getElementById('nav').addEventListener('click', e => { const b = e.target.closest('.item'); if (b) show(b.dataset.stem); });
  document.getElementById('q').addEventListener('input', e => {
    const q = e.target.value.toLowerCase();
    document.querySelectorAll('.item').forEach(b => { const it = byStem[b.dataset.stem]; b.hidden = q && !(it.title + ' ' + it.summary).toLowerCase().includes(q); });
  });
  addEventListener('keydown', e => {
    if (e.target.tagName === 'INPUT') return;
    if (e.key === '+' || e.key === '=') center(1.25);
    else if (e.key === '-') center(0.8);
    else if (e.key === '0') fit();
    else if (e.key === '1') actual();
    else if (e.key === 'f') document.getElementById('full').click();
  });
  addEventListener('resize', readable);
  show(decodeURIComponent(location.hash.slice(1)) || (items[0] && items[0].stem));
})();
</script>
</body>
</html>
"""


# ------------------------------------------------------------------ commands


def cmd_gen(_args: argparse.Namespace) -> None:
    root = repo_root()
    arch = root / ARCH_DIR
    written = run_generators(root, arch, read_conf(arch))
    print(f"generated: {', '.join(written) or '(no generators configured)'}")


def cmd_render(_args: argparse.Namespace) -> None:
    root = repo_root()
    arch = root / ARCH_DIR
    conf = read_conf(arch)
    run_generators(root, arch, conf)
    render_all(root, arch, conf)
    n = len(sources(arch))
    print(f"rendered {n} diagram(s) into {ARCH_DIR}/rendered/ (+ index.html, README.md)")


def cmd_check(_args: argparse.Namespace) -> None:
    """Fail if anything under docs/architecture is stale.

    1. Generated sources are re-derived from code and compared as text.
    2. Each rendered SVG must match the manifest, and the manifest must
       match the current inputs (D2 version, flags, style, source). This
       proves every SVG was rendered from exactly what is committed,
       without comparing SVG bytes across CPU architectures.
    3. Every source still compiles with the pinned D2.
    4. index.html and README.md are rebuilt from the committed files and
       compared byte for byte.
    """
    root = repo_root()
    arch = root / ARCH_DIR
    conf = read_conf(arch)
    d2 = d2_binary(conf["d2_version"])
    problems: list[str] = []

    # 1. Generated sources.
    with tempfile.TemporaryDirectory() as tmp:
        scratch_arch = Path(tmp) / "arch"
        scratch_arch.mkdir()
        shutil.copy(arch / "diagrams.conf", scratch_arch / "diagrams.conf")
        run_generators(root, scratch_arch, conf)
        fresh = {p.name: p.read_text() for p in (scratch_arch / "generated").glob("*.d2")}
    committed = {p.name: p.read_text() for p in (arch / "generated").glob("*.d2")} if (arch / "generated").exists() else {}
    for name in sorted(set(fresh) | set(committed)):
        if name not in committed:
            problems.append(f"generated/{name} (missing)")
        elif name not in fresh:
            problems.append(f"generated/{name} (no longer produced by any generator)")
        elif fresh[name] != committed[name]:
            problems.append(f"generated/{name} (out of date with the code)")

    # 2. Rendered SVGs vs manifest vs inputs.
    srcs = sources(arch)
    check_names(srcs)
    manifest_path = arch / "rendered" / "manifest.json"
    manifest = json.loads(manifest_path.read_text()) if manifest_path.exists() else {"diagrams": {}}
    if manifest.get("d2_version") != conf["d2_version"]:
        problems.append("rendered/manifest.json (rendered with a different D2 version)")
    entries = manifest.get("diagrams", {})
    for src in srcs:
        entry = entries.get(src.stem)
        svg = arch / "rendered" / f"{src.stem}.svg"
        if not entry or not svg.exists():
            problems.append(f"rendered/{src.stem}.svg (missing)")
        elif entry.get("inputs") != inputs_hash(arch, conf, src):
            problems.append(f"rendered/{src.stem}.svg (source, style or settings changed since it was rendered)")
        elif entry.get("svg") != sha256(svg.read_bytes()):
            problems.append(f"rendered/{src.stem}.svg (edited by hand)")
    stems = {s.stem for s in srcs}
    for extra in sorted(set(entries) - stems):
        problems.append(f"rendered/{extra}.svg (its source was removed)")
    for svg in sorted((arch / "rendered").glob("*.svg")):
        if svg.stem not in stems:
            problems.append(f"rendered/{svg.name} (no source)")

    # 3. Every source compiles.
    with tempfile.TemporaryDirectory() as tmp:
        for src in srcs:
            compile_d2(d2, conf, src, Path(tmp) / f"{src.stem}.svg", root)

    # 4. Site files.
    items = site_items(arch)
    for rel, expected in (("rendered/index.html", viewer_html(items)), ("README.md", readme_md(items))):
        path = arch / rel
        if not path.exists() or path.read_text() != expected:
            problems.append(f"{rel} (out of date)")

    if problems:
        print("diagrams are stale:", file=sys.stderr)
        for p in problems:
            print(f"  - docs/architecture/{p}", file=sys.stderr)
        print(
            "\nFix: run `python3 docs/architecture/tools/diagrams.py render` and commit the result.\n"
            "If code changed what the authored diagrams show, update src/*.d2 first.",
            file=sys.stderr,
        )
        sys.exit(1)
    print(f"diagrams are current ({len(srcs)} diagrams)")


def cmd_view(args: argparse.Namespace) -> None:
    cmd_render(args)
    index = repo_root() / ARCH_DIR / "rendered" / "index.html"
    print(f"viewer: {index}")
    if args.open:
        opener = shutil.which("xdg-open") or shutil.which("open")
        if opener:
            subprocess.Popen([opener, str(index)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def cmd_init(args: argparse.Namespace) -> None:
    root = repo_root()
    arch = root / ARCH_DIR
    skill = Path(__file__).resolve().parent.parent
    (arch / "src").mkdir(parents=True, exist_ok=True)
    (arch / "generated").mkdir(exist_ok=True)
    (arch / "rendered").mkdir(exist_ok=True)
    (arch / "tools").mkdir(exist_ok=True)
    if not (arch / "diagrams.conf").exists():
        (arch / "diagrams.conf").write_text(DEFAULT_CONF)
    if not (arch / "style.d2").exists():
        shutil.copy(skill / "assets" / "style.d2", arch / "style.d2")
    if Path(__file__).resolve() != (arch / "tools" / "diagrams.py").resolve():
        shutil.copy(Path(__file__).resolve(), arch / "tools" / "diagrams.py")
    wf = root / ".github" / "workflows" / "diagrams.yml"
    if not wf.exists() and not args.no_ci:
        wf.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(skill / "assets" / "diagrams.yml", wf)
    print(f"initialized {ARCH_DIR}/ (conf, style, tools) and .github/workflows/diagrams.yml")


def main() -> None:
    p = argparse.ArgumentParser(prog="diagrams", description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    sub.add_parser("gen").set_defaults(fn=cmd_gen)
    sub.add_parser("render").set_defaults(fn=cmd_render)
    sub.add_parser("check").set_defaults(fn=cmd_check)
    v = sub.add_parser("view")
    v.add_argument("--open", action="store_true", help="open the viewer in a browser")
    v.set_defaults(fn=cmd_view)
    i = sub.add_parser("init")
    i.add_argument("--no-ci", action="store_true", help="do not add the GitHub workflow")
    i.set_defaults(fn=cmd_init)
    d = sub.add_parser("install-d2")
    d.add_argument("--prefix", default="~/.local")
    d.set_defaults(fn=cmd_install_d2)
    args = p.parse_args()
    args.fn(args)


if __name__ == "__main__":
    main()
