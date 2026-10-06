//! `remotease dash` — a ratatui pane dashboard over the bridged API.
//! Bridge-only by design: the TUI exists to manage a running serve;
//! offline inspection is the plain commands' job (they fall back to
//! `--local`). Six tabs: Dashboard overview, then one pane per GUI
//! section (Hosts, Jobs, Providers, Plugins, VMs).
//!
//! Keys: Tab/1-6 switch · j/k or ↑/↓ move · Enter opens the detail
//! pane · `a` approves the selected awaiting job · `s`/`x` start/stop
//! the selected VM · `/` filters · `r` refreshes · `?` help · `q` quits.

use std::io;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::ExecutableCommand;
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use remotease_core::config::Config;
use serde_json::{Value, json};

use crate::cli::client::ApiClient;
use crate::cli::transport::Transport;

const JOBS_POLL: Duration = Duration::from_secs(2);
const LIST_POLL: Duration = Duration::from_secs(5);
const TABS: [&str; 6] = ["Dashboard", "Hosts", "Jobs", "Providers", "Plugins", "VMs"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Dashboard = 0,
    Hosts = 1,
    Jobs = 2,
    Providers = 3,
    Plugins = 4,
    Vms = 5,
}

impl Tab {
    fn from_i(i: usize) -> Self {
        match i {
            1 => Self::Hosts,
            2 => Self::Jobs,
            3 => Self::Providers,
            4 => Self::Plugins,
            5 => Self::Vms,
            _ => Self::Dashboard,
        }
    }
}

#[derive(Default)]
struct Data {
    hosts: Vec<Value>,
    jobs: Vec<Value>,
    providers: Vec<Value>,
    plugins: Vec<Value>,
    vms: Vec<Value>,
}

struct App {
    api: ApiClient,
    tab: Tab,
    data: Data,
    /// List cursor per tab (index into the *filtered* rows).
    sel: [usize; 6],
    filter: String,
    filtering: bool,
    detail: bool,
    show_help: bool,
    /// Latest poll/refresh failure — drawn as a banner until a poll
    /// succeeds again.
    last_err: Option<String>,
    last_jobs_poll: Instant,
    last_list_poll: Instant,
    /// One-shot status line after an action (approve/start/stop).
    flash: Option<String>,
    /// The bind we're connected to, for the header.
    bind: String,
    /// Rows the dashboard summary needs regardless of active tab.
    caps_count: usize,
    done: bool,
}

impl App {
    fn new(api: ApiClient) -> Self {
        Self {
            bind: api.bind.to_string(),
            api,
            tab: Tab::Dashboard,
            data: Data::default(),
            sel: [0; 6],
            filter: String::new(),
            filtering: false,
            detail: false,
            show_help: false,
            last_err: None,
            last_jobs_poll: Instant::now() - JOBS_POLL,
            last_list_poll: Instant::now() - LIST_POLL,
            flash: None,
            caps_count: 0,
            done: false,
        }
    }

    /// Rows the active tab lists, post-filter.
    fn rows(&self) -> Vec<Value> {
        let all: &Vec<Value> = match self.tab {
            Tab::Dashboard => &self.data.jobs,
            Tab::Hosts => &self.data.hosts,
            Tab::Jobs => &self.data.jobs,
            Tab::Providers => &self.data.providers,
            Tab::Plugins => &self.data.plugins,
            Tab::Vms => &self.data.vms,
        };
        if self.filter.is_empty() {
            return all.clone();
        }
        let needle = self.filter.to_lowercase();
        all.iter()
            .filter(|r| r.to_string().to_lowercase().contains(&needle))
            .cloned()
            .collect()
    }

    fn selected(&self) -> Option<Value> {
        let rows = self.rows();
        if rows.is_empty() {
            return None;
        }
        rows.get(self.sel[self.tab as usize].min(rows.len() - 1))
            .cloned()
    }

    async fn poll_jobs(&mut self) {
        match self.api.get("/api/jobs").await {
            Ok(v) => {
                self.data.jobs = v.as_array().cloned().unwrap_or_default();
                self.last_err = None;
            }
            Err(e) => self.last_err = Some(format!("{e:#}")),
        }
        self.last_jobs_poll = Instant::now();
    }

    async fn poll_tab(&mut self) {
        let res = match self.tab {
            Tab::Hosts => self
                .api
                .cap("inventory.vps.list", json!({}))
                .await
                .map(|v| v.as_array().cloned().unwrap_or_default())
                .map(|rows| {
                    self.data.hosts = rows;
                }),
            Tab::Jobs => {
                return self.poll_jobs().await;
            }
            Tab::Providers => self
                .api
                .cap("provider.list", json!({}))
                .await
                .map(|v| self.data.providers = v.as_array().cloned().unwrap_or_default()),
            Tab::Plugins => {
                self.api.cap("plugin.list", json!({})).await.map(|v| {
                    self.data.plugins = v["plugins"].as_array().cloned().unwrap_or_default()
                })
            }
            Tab::Vms => self
                .api
                .cap("localvm.list", json!({}))
                .await
                .map(|v| self.data.vms = v["vms"].as_array().cloned().unwrap_or_default()),
            Tab::Dashboard => {
                // The overview shows counts across every section — poll
                // them all. Envelope shapes differ per cap, so each arm
                // picks its own key.
                let fetches: [(&str, &str); 4] = [
                    ("inventory.vps.list", "hosts"),
                    ("provider.list", "providers"),
                    ("plugin.list", "plugins"),
                    ("localvm.list", "vms"),
                ];
                let mut ok = true;
                for (cap, slot) in fetches {
                    match self.api.cap(cap, json!({})).await {
                        Ok(v) => {
                            let rows = match slot {
                                "plugins" => v["plugins"].as_array().cloned().unwrap_or_default(),
                                "vms" => v["vms"].as_array().cloned().unwrap_or_default(),
                                _ => v.as_array().cloned().unwrap_or_default(),
                            };
                            match slot {
                                "hosts" => self.data.hosts = rows,
                                "providers" => self.data.providers = rows,
                                "plugins" => self.data.plugins = rows,
                                _ => self.data.vms = rows,
                            }
                        }
                        Err(e) => {
                            self.last_err = Some(format!("{e:#}"));
                            ok = false;
                        }
                    }
                }
                if ok {
                    self.last_err = None;
                }
                self.last_list_poll = Instant::now();
                return;
            }
        };
        match res {
            Ok(()) => self.last_err = None,
            Err(e) => self.last_err = Some(format!("{e:#}")),
        }
        self.last_list_poll = Instant::now();
    }

    async fn action(&mut self, key: char) {
        match (self.tab, key) {
            (Tab::Jobs, 'a') => {
                if let Some(job) = self.selected() {
                    let id = job["id"].as_str().unwrap_or("").to_string();
                    let state = job["state"].as_str().unwrap_or("");
                    if state != "awaiting" {
                        self.flash = Some(format!("job {id} is {state}, not awaiting"));
                    } else {
                        match self
                            .api
                            .post(&format!("/api/jobs/{id}/approve"), json!({}))
                            .await
                        {
                            Ok(_) => {
                                self.flash = Some(format!("approved {id}"));
                                self.poll_jobs().await;
                            }
                            Err(e) => self.flash = Some(format!("approve failed: {e:#}")),
                        }
                    }
                }
            }
            (Tab::Vms, 's') | (Tab::Vms, 'x') => {
                if let Some(vm) = self.selected() {
                    let name = vm["name"].as_str().unwrap_or("").to_string();
                    let cap = if key == 's' {
                        "localvm.start"
                    } else {
                        "localvm.stop"
                    };
                    match self.api.cap(cap, json!({ "name": name })).await {
                        Ok(_) => {
                            self.flash = Some(format!("{name}: {cap} submitted"));
                            self.poll_tab().await;
                        }
                        Err(e) => self.flash = Some(format!("{cap} failed: {e:#}")),
                    }
                }
            }
            _ => {}
        }
    }
}

pub async fn run(config: &Config) -> Result<()> {
    let client = Transport::bridged_only(config, "remotease dash").await?;
    let caps = client
        .get("/api/capabilities")
        .await
        .ok()
        .and_then(|v| v.as_array().map(Vec::len))
        .unwrap_or(0);

    let mut app = App::new(client);
    app.caps_count = caps;

    // Terminal setup — panic hook must restore the screen or a crash
    // leaves the user's shell in raw mode.
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = io::stdout().execute(LeaveAlternateScreen);
        original_hook(info);
    }));
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    stdout.execute(EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let res = event_loop(&mut terminal, &mut app).await;

    disable_raw_mode()?;
    terminal.show_cursor()?;
    io::stdout().execute(LeaveAlternateScreen)?;
    res
}

async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> Result<()> {
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if app.last_jobs_poll.elapsed() >= JOBS_POLL {
            app.poll_jobs().await;
        }
        if app.last_list_poll.elapsed() >= LIST_POLL {
            app.poll_tab().await;
        }
        terminal.draw(|f| draw(f, app))?;
        if app.done {
            return Ok(());
        }

        tokio::select! {
            _ = tick.tick() => {}
            ev = events.next() => {
                if let Some(Ok(Event::Key(k))) = ev {
                    if k.kind != KeyEventKind::Press {
                        continue;
                    }
                    handle_key(app, k).await;
                }
            }
        }
    }
}

async fn handle_key(app: &mut App, k: KeyEvent) {
    // Filter line owns input while it's open.
    if app.filtering {
        match k.code {
            KeyCode::Esc => {
                app.filtering = false;
                app.filter.clear();
            }
            KeyCode::Enter => app.filtering = false,
            KeyCode::Backspace => {
                app.filter.pop();
            }
            KeyCode::Char(c) => app.filter.push(c),
            _ => {}
        }
        return;
    }
    if app.show_help {
        app.show_help = false;
        return;
    }
    if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
        app.done = true;
        return;
    }
    match k.code {
        KeyCode::Char('q') | KeyCode::Esc => {
            if app.detail {
                app.detail = false;
            } else {
                app.done = true;
            }
        }
        KeyCode::Tab => {
            let i = (app.tab as usize + 1) % TABS.len();
            app.tab = Tab::from_i(i);
            app.detail = false;
            app.last_list_poll = Instant::now() - LIST_POLL; // refresh now
        }
        KeyCode::Char(c @ '1'..='6') => {
            app.tab = Tab::from_i((c as usize) - ('1' as usize));
            app.detail = false;
            app.last_list_poll = Instant::now() - LIST_POLL;
        }
        KeyCode::Char('j') | KeyCode::Down => {
            let n = app.rows().len();
            if n > 0 {
                let i = app.tab as usize;
                app.sel[i] = (app.sel[i] + 1).min(n - 1);
            }
        }
        KeyCode::Char('k') | KeyCode::Up => {
            let i = app.tab as usize;
            app.sel[i] = app.sel[i].saturating_sub(1);
        }
        KeyCode::Char('g') => {
            app.sel[app.tab as usize] = 0;
        }
        KeyCode::Char('G') => {
            let n = app.rows().len();
            if n > 0 {
                app.sel[app.tab as usize] = n - 1;
            }
        }
        KeyCode::Enter => app.detail = !app.detail,
        KeyCode::Char('a') => app.action('a').await,
        KeyCode::Char('s') => app.action('s').await,
        KeyCode::Char('x') => app.action('x').await,
        KeyCode::Char('/') => {
            app.filtering = true;
            app.filter.clear();
        }
        KeyCode::Char('r') => {
            app.last_jobs_poll = Instant::now() - JOBS_POLL;
            app.last_list_poll = Instant::now() - LIST_POLL;
        }
        KeyCode::Char('?') => app.show_help = true,
        _ => {}
    }
}

fn draw(f: &mut ratatui::Frame, app: &App) {
    let area = f.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // header
            Constraint::Min(5),    // body
            Constraint::Length(2), // status/filter line
        ])
        .split(area);

    // Header: brand + tabs + bind.
    let mut spans = vec![
        Span::styled(
            " remotease ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
    ];
    for (i, name) in TABS.iter().enumerate() {
        let style = if Tab::from_i(i) == app.tab {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        spans.push(Span::styled(format!(" {}·{} ", i + 1, name), style));
    }
    spans.push(Span::raw("   "));
    spans.push(Span::styled(
        &app.bind,
        Style::default().fg(Color::DarkGray),
    ));
    f.render_widget(Paragraph::new(Line::from(spans)), chunks[0]);

    match app.tab {
        Tab::Dashboard => draw_dashboard(f, app, chunks[1]),
        _ => draw_list(f, app, chunks[1]),
    }

    // Status line: error banner > filter editor > flash > hints.
    let line = if let Some(err) = &app.last_err {
        Line::from(Span::styled(
            format!(" ! disconnected — {err} (retrying; r forces) "),
            Style::default().fg(Color::White).bg(Color::Red),
        ))
    } else if app.filtering {
        Line::from(Span::styled(
            format!(" filter: {}▏", app.filter),
            Style::default().fg(Color::Yellow),
        ))
    } else if let Some(msg) = &app.flash {
        Line::from(Span::styled(
            format!(" {msg}"),
            Style::default().fg(Color::Green),
        ))
    } else {
        let filter_hint = if app.filter.is_empty() {
            String::new()
        } else {
            format!("  filter={} ", app.filter)
        };
        Line::from(Span::styled(
            format!(
                " q quit · ? help · / filter · r refresh · a approve · s/x vm{}",
                filter_hint
            ),
            Style::default().fg(Color::DarkGray),
        ))
    };
    f.render_widget(Paragraph::new(line), chunks[2]);

    if app.show_help {
        draw_help(f, area);
    }
}

fn state_style(state: &str) -> Style {
    match state {
        "done" | "live" | "reachable" | "hardened" | "running" | "consented" | "linked"
        | "current" => Style::default().fg(Color::Green),
        "failed" | "unreachable" | "revoked" | "denied" | "outdated" => {
            Style::default().fg(Color::Red)
        }
        "awaiting" | "interrupted" => Style::default().fg(Color::Yellow),
        _ => Style::default().fg(Color::DarkGray),
    }
}

fn row_label(tab: Tab, v: &Value) -> (String, String, Style) {
    // (main text, right-aligned state, its style)
    match tab {
        Tab::Hosts => (
            format!(
                "{} — {}@{}:{}",
                v["name"].as_str().unwrap_or("?"),
                v["ssh_user"].as_str().unwrap_or("root"),
                v["ip"].as_str().unwrap_or("?"),
                v["ssh_port"].as_i64().unwrap_or(22),
            ),
            v["status"].as_str().unwrap_or("?").to_string(),
            state_style(v["status"].as_str().unwrap_or("")),
        ),
        Tab::Jobs | Tab::Dashboard => (
            format!(
                "{} {}  {}",
                v["id"].as_str().unwrap_or("?"),
                v["capability"].as_str().unwrap_or("?"),
                v["checkpoint"].as_str().unwrap_or(""),
            ),
            v["state"].as_str().unwrap_or("?").to_string(),
            state_style(v["state"].as_str().unwrap_or("")),
        ),
        Tab::Providers => (
            v["name"].as_str().unwrap_or("?").to_string(),
            if v["linked"].as_bool().unwrap_or(false) {
                "linked".into()
            } else {
                "not linked".into()
            },
            state_style(if v["linked"].as_bool().unwrap_or(false) {
                "linked"
            } else {
                ""
            }),
        ),
        Tab::Plugins => (
            format!(
                "{} {}",
                v["id"].as_str().unwrap_or("?"),
                v["version"].as_str().unwrap_or(""),
            ),
            if v["consented"].as_bool().unwrap_or(false) {
                "consented".into()
            } else {
                "awaiting".into()
            },
            state_style(if v["consented"].as_bool().unwrap_or(false) {
                "consented"
            } else {
                "awaiting"
            }),
        ),
        Tab::Vms => (
            format!(
                "{} ({} cpu · {} MB)",
                v["name"].as_str().unwrap_or("?"),
                v["cpus"].as_i64().unwrap_or(0),
                v["memory_mb"].as_i64().unwrap_or(0),
            ),
            v["state"].as_str().unwrap_or("?").to_string(),
            state_style(v["state"].as_str().unwrap_or("")),
        ),
    }
}

fn draw_list(f: &mut ratatui::Frame, app: &App, area: Rect) {
    let body = if app.detail {
        let parts = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
            .split(area);
        draw_detail(f, app, parts[1]);
        parts[0]
    } else {
        area
    };

    let rows = app.rows();
    let items: Vec<ListItem> = rows
        .iter()
        .map(|v| {
            let (text, state, style) = row_label(app.tab, v);
            ListItem::new(Line::from(vec![
                Span::raw(format!(" {text}")),
                Span::raw(" "),
                Span::styled(state, style),
            ]))
        })
        .collect();
    let title = format!(" {} — {} rows ", TABS[app.tab as usize], items.len());
    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title(title))
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▸ ");
    let mut st = ListState::default();
    if !rows.is_empty() {
        st.select(Some(app.sel[app.tab as usize].min(rows.len() - 1)));
    }
    f.render_stateful_widget(list, body, &mut st);
}

fn draw_detail(f: &mut ratatui::Frame, app: &App, area: Rect) {
    let text = match app.selected() {
        Some(v) => serde_json::to_string_pretty(&v).unwrap_or_default(),
        None => "no selection".to_string(),
    };
    f.render_widget(
        Paragraph::new(text)
            .block(Block::default().borders(Borders::ALL).title(" detail "))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_dashboard(f: &mut ratatui::Frame, app: &App, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
        .split(area);

    // Left: counts card.
    let n_running = app
        .data
        .jobs
        .iter()
        .filter(|j| j["state"].as_str() == Some("running"))
        .count();
    let n_awaiting = app
        .data
        .jobs
        .iter()
        .filter(|j| j["state"].as_str() == Some("awaiting"))
        .count();
    let lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled(" hosts      ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                app.data.hosts.len().to_string(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled(" jobs live  ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                n_running.to_string(),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled(" awaiting   ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                n_awaiting.to_string(),
                Style::default()
                    .fg(if n_awaiting > 0 {
                        Color::Yellow
                    } else {
                        Color::DarkGray
                    })
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled(" providers  ", Style::default().fg(Color::DarkGray)),
            Span::raw(app.data.providers.len().to_string()),
        ]),
        Line::from(vec![
            Span::styled(" plugins    ", Style::default().fg(Color::DarkGray)),
            Span::raw(app.data.plugins.len().to_string()),
        ]),
        Line::from(vec![
            Span::styled(" local vms  ", Style::default().fg(Color::DarkGray)),
            Span::raw(app.data.vms.len().to_string()),
        ]),
        Line::from(vec![
            Span::styled(" caps       ", Style::default().fg(Color::DarkGray)),
            Span::raw(app.caps_count.to_string()),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            " Tab or 1-6 switch panes",
            Style::default().fg(Color::DarkGray),
        )),
    ];
    f.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(" remotease ")),
        cols[0],
    );

    // Right: recent jobs (newest first — jobs arrive oldest-first).
    let recent: Vec<ListItem> = app
        .data
        .jobs
        .iter()
        .rev()
        .take(32)
        .map(|v| {
            let (text, state, style) = row_label(Tab::Jobs, v);
            ListItem::new(Line::from(vec![
                Span::raw(format!(" {text} ")),
                Span::styled(state, style),
            ]))
        })
        .collect();
    f.render_widget(
        List::new(recent).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" recent jobs "),
        ),
        cols[1],
    );
}

fn draw_help(f: &mut ratatui::Frame, area: Rect) {
    let w = area.width.min(64);
    let h = area.height.min(20);
    let rect = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    f.render_widget(Clear, rect);
    let lines = vec![
        Line::from(""),
        Line::from(" Tab, 1-6     switch pane"),
        Line::from(" j/k, ↑/↓     move selection · g/G top/bottom"),
        Line::from(" Enter        toggle detail pane"),
        Line::from(" a            approve selected awaiting job"),
        Line::from(" s / x        start / stop selected VM"),
        Line::from(" /            filter rows (Esc clears)"),
        Line::from(" r            refresh now"),
        Line::from(" ?            this help · q quit"),
        Line::from(""),
        Line::from(Span::styled(
            " Bridge-only — start `remotease serve` first.",
            Style::default().fg(Color::DarkGray),
        )),
    ];
    f.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(" keys ")),
        rect,
    );
}
