//! comfy-table rendering with the Remotease look: rounded Unicode
//! borders and bold cyan headers on a TTY, `ASCII` lines when piped or
//! `TERM=dumb`, and borderless padding in `plain` mode for scripts.

use comfy_table::{Attribute, Cell, CellAlignment, ContentArrangement, Table, presets};

use super::out::{Mode, Out};

/// Build the shared table: bold cyan header row on TTY color output,
/// plain header otherwise. `headers`/`rows` are already display strings.
pub fn render(out: &Out, headers: &[&str], rows: Vec<Vec<String>>) -> String {
    let mut table = Table::new();
    if out.mode == Mode::Plain {
        // Bare columns, tab-separated — the shape `awk`/`cut` expect.
        return rows
            .iter()
            .map(|r| r.join("\t"))
            .collect::<Vec<_>>()
            .join("\n");
    }
    let unicode = crate::cli::theme::unicode_ok();
    table
        .set_content_arrangement(ContentArrangement::Dynamic)
        .load_style(if unicode {
            presets::UTF8_FULL_CONDENSED
        } else {
            presets::ASCII_FULL_CONDENSED
        });
    let header_cells: Vec<Cell> = headers
        .iter()
        .map(|h| {
            let c = Cell::new(*h);
            if out.color {
                c.add_attribute(Attribute::Bold)
                    .fg(comfy_table::Color::Cyan)
            } else {
                c
            }
        })
        .collect();
    table.set_header(header_cells);
    for row in rows {
        table.add_row(row);
    }
    table.to_string()
}

/// Print a table when rows exist, else a hint instead of an empty grid.
pub fn render_or_empty(out: &Out, headers: &[&str], rows: Vec<Vec<String>>, empty: &str) {
    if rows.is_empty() {
        out.note(empty);
    } else {
        println!("{}", render(out, headers, rows));
    }
}

/// Right-align helper for numeric columns.
#[allow(dead_code)]
pub fn cell_num(v: impl ToString) -> Cell {
    Cell::new(v.to_string()).set_alignment(CellAlignment::Right)
}
