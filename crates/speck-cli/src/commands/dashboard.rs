use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::terminal;
use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Row, Table, TableState};

use crate::docker_client::DockerClient;

#[cfg(test)]
#[path = "dashboard_tests.rs"]
mod tests;

#[allow(dead_code)]
#[derive(Clone, PartialEq, Eq)]
struct ContainerRow {
    id: String,
    full_id: String,
    name: String,
    image: String,
    status: String,
    ports: Vec<String>,
    created: i64,
}

const MAX_LOG_LINES: usize = 200;
const MAX_LOG_LINE_BYTES: usize = 4096;
const MAX_LOG_FRAME_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
struct LogSelection {
    generation: u64,
    id: Option<String>,
}

impl LogSelection {
    fn new(generation: u64, id: Option<String>) -> Self {
        Self { generation, id }
    }

    fn accepts(&self, generation: u64, id: &str) -> bool {
        self.generation == generation && self.id.as_deref() == Some(id)
    }
}

struct LogHistory {
    lines: VecDeque<String>,
    partial: String,
    limit: usize,
}

impl LogHistory {
    fn new(limit: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            partial: String::new(),
            limit,
        }
    }

    fn push_text(&mut self, text: &str) {
        if self.limit == 0 {
            return;
        }
        for segment in text.split_inclusive('\n') {
            let complete = segment.ends_with('\n');
            let segment = segment.strip_suffix('\n').unwrap_or(segment);
            let remaining = MAX_LOG_LINE_BYTES - self.partial.len();
            let mut end = segment.len().min(remaining);
            while !segment.is_char_boundary(end) {
                end -= 1;
            }
            self.partial.push_str(&segment[..end]);
            if complete {
                if self.lines.len() == self.limit {
                    self.lines.pop_front();
                }
                self.lines.push_back(std::mem::take(&mut self.partial));
            }
        }
    }

    fn lines(&self) -> impl Iterator<Item = &str> {
        let skip = usize::from(!self.partial.is_empty() && self.lines.len() == self.limit);
        self.lines
            .iter()
            .skip(skip)
            .map(String::as_str)
            .chain((!self.partial.is_empty()).then_some(self.partial.as_str()))
    }

    fn clear(&mut self) {
        self.lines.clear();
        self.partial.clear();
    }
}

#[derive(Clone)]
struct ApiSnapshot {
    containers: Vec<ContainerRow>,
    healthy: bool,
    last_refresh: Option<SystemTime>,
}

fn selected_container_id<'a>(rows: &'a [ContainerRow], current: Option<&str>) -> Option<&'a str> {
    current
        .and_then(|id| {
            rows.iter()
                .find(|row| row.full_id == id)
                .map(|row| row.full_id.as_str())
        })
        .or_else(|| rows.first().map(|row| row.full_id.as_str()))
}

#[derive(Default)]
struct LogDecoder {
    pending: Vec<u8>,
    multiplexed: Option<bool>,
}

impl LogDecoder {
    fn for_tty(is_tty: Option<bool>) -> Self {
        Self {
            pending: Vec::new(),
            multiplexed: is_tty.map(|tty| !tty),
        }
    }

    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        if self.multiplexed.is_none() {
            if self.pending.is_empty() {
                return String::new();
            }
            self.multiplexed = Some(matches!(self.pending[0], 1 | 2));
        }
        if self.multiplexed == Some(false) {
            return String::from_utf8_lossy(&std::mem::take(&mut self.pending)).into_owned();
        }
        let mut output = Vec::new();
        let mut offset = 0;
        while self.pending.len().saturating_sub(offset) >= 8 {
            if !matches!(self.pending[offset], 1 | 2)
                || self.pending[offset + 1..offset + 4] != [0, 0, 0]
            {
                self.multiplexed = Some(false);
                return String::from_utf8_lossy(&std::mem::take(&mut self.pending)).into_owned();
            }
            let length =
                u32::from_be_bytes(self.pending[offset + 4..offset + 8].try_into().unwrap())
                    as usize;
            if length > MAX_LOG_FRAME_BYTES {
                self.pending.clear();
                return "[oversized Docker log frame discarded]\n".to_owned();
            }
            let start = offset + 8;
            let Some(end) = start.checked_add(length) else {
                break;
            };
            if end > self.pending.len() {
                break;
            }
            output.extend_from_slice(&self.pending[start..end]);
            offset = end;
        }
        self.pending.drain(..offset);
        String::from_utf8_lossy(&output).into_owned()
    }
}

struct App {
    containers: Vec<ContainerRow>,
    selected: usize,
    selected_id: Option<String>,
    logs: LogHistory,
    api_healthy: bool,
    last_refresh: Option<SystemTime>,
    profile: String,
    color: bool,
    should_quit: bool,
}

pub async fn run_dashboard(speck_home: &Path) -> anyhow::Result<()> {
    let sock_path = speck_home.join("speck.sock");
    terminal::enable_raw_mode()?;
    let _restore = TerminalRestore;
    let mut stderr = std::io::stderr();
    crossterm::execute!(stderr, terminal::EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stderr);
    let mut terminal = Terminal::new(backend)?;

    let (tx, mut rx) = tokio::sync::watch::channel(ApiSnapshot {
        containers: Vec::new(),
        healthy: false,
        last_refresh: None,
    });
    let poll_sock = sock_path.to_path_buf();

    tokio::spawn(async move {
        let poll_client = DockerClient::new(&poll_sock);
        let mut containers = Vec::new();
        let mut last_refresh = None;
        loop {
            let healthy = match tokio::time::timeout(
                tokio::time::Duration::from_secs(3),
                fetch_containers(&poll_client),
            )
            .await
            {
                Ok(Ok(rows)) => {
                    containers = rows;
                    last_refresh = Some(SystemTime::now());
                    true
                }
                _ => false,
            };
            let _ = tx.send(ApiSnapshot {
                containers: containers.clone(),
                healthy,
                last_refresh,
            });
            tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
        }
    });

    let (selection_tx, mut selection_rx) = tokio::sync::watch::channel(LogSelection::new(0, None));
    let (log_tx, mut log_rx) = tokio::sync::mpsc::channel::<(u64, String, String)>(16);
    let log_sock = sock_path.to_path_buf();
    tokio::spawn(async move {
        let log_client = DockerClient::new(&log_sock);
        loop {
            let selection = selection_rx.borrow().clone();
            let Some(id) = selection.id.clone() else {
                if selection_rx.changed().await.is_err() {
                    break;
                }
                continue;
            };
            let is_tty = tokio::time::timeout(
                tokio::time::Duration::from_secs(3),
                log_client.get(&format!("/containers/{id}/json")),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|inspect| inspect["Config"]["Tty"].as_bool());
            if *selection_rx.borrow() != selection {
                continue;
            }
            let path = format!("/containers/{id}/logs?follow=true&tail=50&stdout=true&stderr=true");
            if let Ok(Ok(response)) = tokio::time::timeout(
                tokio::time::Duration::from_secs(3),
                log_client.get_stream(&path),
            )
            .await
            {
                if !response.status().is_success() {
                    tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
                    continue;
                }
                let mut body = response.into_body();
                let mut decoder = LogDecoder::for_tty(is_tty);
                loop {
                    tokio::select! {
                        changed = selection_rx.changed() => {
                            if changed.is_err() || *selection_rx.borrow() != selection { break; }
                        }
                        frame = http_body_util::BodyExt::frame(&mut body) => match frame {
                            Some(Ok(frame)) if frame.is_data() => {
                                let text = decoder.push(frame.into_data().unwrap_or_default().as_ref());
                                if !text.is_empty() && log_tx.send((selection.generation, id.clone(), text)).await.is_err() { return; }
                            }
                            Some(Ok(_)) => {}
                            _ => break,
                        }
                    }
                }
            }
            if *selection_rx.borrow() == selection {
                tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
            }
        }
    });

    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let input_running = Arc::new(AtomicBool::new(true));
    let input_stop = InputReaderStop(input_running.clone());
    let input_reader = tokio::task::spawn_blocking(move || {
        while input_running.load(Ordering::Acquire) {
            if !event::poll(std::time::Duration::from_millis(100)).unwrap_or(false) {
                continue;
            }
            if event_tx.send(event::read()).is_err() {
                break;
            }
        }
    });

    let mut app = App {
        containers: Vec::new(),
        selected: 0,
        selected_id: None,
        logs: LogHistory::new(MAX_LOG_LINES),
        api_healthy: false,
        last_refresh: None,
        profile: crate::profile::current().name,
        color: std::env::var_os("NO_COLOR").is_none()
            && std::env::var("TERM").as_deref() != Ok("dumb"),
        should_quit: false,
    };
    let mut selection_generation = 0;
    let mut redraw = true;

    loop {
        tokio::select! {
            changed = rx.changed() => if changed.is_ok() {
                let snapshot = rx.borrow().clone();
                let old_status = api_status(&app);
                let old_containers = app.containers.clone();
                app.containers = snapshot.containers;
                app.api_healthy = snapshot.healthy;
                app.last_refresh = snapshot.last_refresh;
                app.selected = app.selected_id.as_ref()
                    .and_then(|id| app.containers.iter().position(|row| &row.full_id == id))
                    .unwrap_or_else(|| app.selected.min(app.containers.len().saturating_sub(1)));
                let next_id = selected_container_id(&app.containers, app.selected_id.as_deref()).map(str::to_owned);
                if next_id != app.selected_id {
                    app.selected_id = next_id;
                    selection_generation += 1;
                    app.logs.clear();
                    let _ = selection_tx.send(LogSelection::new(selection_generation, app.selected_id.clone()));
                }
                redraw |= old_containers != app.containers || old_status != api_status(&app);
            },
            Some((generation, id, text)) = log_rx.recv() => if LogSelection::new(selection_generation, app.selected_id.clone()).accepts(generation, &id) {
                let old_len = app.logs.lines.len();
                app.logs.push_text(&text);
                redraw |= old_len != app.logs.lines.len() || !text.is_empty();
            },
            Some(event_result) = event_rx.recv() => {
                if matches!(event_result, Ok(Event::Resize(_, _))) { redraw = true; }
                if let Ok(Event::Key(key)) = event_result
                    && key.kind == KeyEventKind::Press
                {
                    let previous_id = app.selected_id.clone();
                    match key.code {
                        KeyCode::Char('q') | KeyCode::Esc => {
                            app.should_quit = true;
                        }
                        KeyCode::Up => {
                            app.selected = app.selected.saturating_sub(1);
                        }
                        KeyCode::Down if !app.containers.is_empty() => {
                            app.selected = (app.selected + 1).min(app.containers.len() - 1);
                        }
                        _ => {}
                    }
                    app.selected_id = app.containers.get(app.selected).map(|row| row.full_id.clone());
                    if previous_id != app.selected_id {
                        selection_generation += 1;
                        let _ = selection_tx.send(LogSelection::new(selection_generation, app.selected_id.clone()));
                        app.logs.clear();
                        redraw = true;
                    }
                }
            }
        }

        if app.should_quit {
            break;
        }

        if redraw {
            terminal.draw(|frame| ui(frame, &app))?;
            redraw = false;
        }
    }

    drop(input_stop);
    input_reader.await?;
    Ok(())
}

struct InputReaderStop(Arc<AtomicBool>);
impl Drop for InputReaderStop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct TerminalRestore;
impl Drop for TerminalRestore {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        let _ = crossterm::execute!(std::io::stderr(), terminal::LeaveAlternateScreen);
    }
}

fn parse_containers(value: &serde_json::Value) -> Vec<ContainerRow> {
    let arr = match value.as_array() {
        Some(a) => a,
        None => return Vec::new(),
    };

    arr.iter()
        .map(|c| {
            let id = c["Id"].as_str().unwrap_or("");
            let short_id = if id.len() > 12 { &id[..12] } else { id };
            let name = c["Names"]
                .as_array()
                .and_then(|n| n.first())
                .and_then(|n| n.as_str())
                .map(|n| n.trim_start_matches('/').to_string())
                .unwrap_or_default();
            let image = c["Image"].as_str().unwrap_or("").to_string();
            let status = c["State"].as_str().unwrap_or("").to_string();
            let ports = c["Ports"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|port| {
                    let private = port["PrivatePort"].as_u64()?;
                    let protocol = port["Type"].as_str().unwrap_or("tcp");
                    Some(match port["PublicPort"].as_u64() {
                        Some(public) => format!("{public}→{private}/{protocol}"),
                        None => format!("{private}/{protocol}"),
                    })
                })
                .collect();
            let created = c["Created"].as_i64().unwrap_or(0);

            ContainerRow {
                id: short_id.to_string(),
                full_id: id.to_string(),
                name,
                image,
                status,
                ports,
                created,
            }
        })
        .collect()
}

async fn fetch_containers(client: &DockerClient) -> anyhow::Result<Vec<ContainerRow>> {
    let response = client.get_stream("/containers/json?all=true").await?;
    anyhow::ensure!(
        response.status().is_success(),
        "Docker API returned {}",
        response.status()
    );
    let body = http_body_util::BodyExt::collect(response.into_body())
        .await?
        .to_bytes();
    let value: serde_json::Value = serde_json::from_slice(&body)?;
    anyhow::ensure!(value.is_array(), "Docker API returned a non-list response");
    Ok(parse_containers(&value))
}

fn ui(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(3)])
        .split(area);

    let upper = chunks[0];
    let lower = chunks[1];

    let panels = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(upper);

    render_container_list(frame, panels[0], app);
    render_log_tail(frame, panels[1], app);
    render_status_bar(frame, lower, app);
}

fn render_container_list(frame: &mut Frame, area: Rect, app: &App) {
    let accent = if app.color {
        Color::Rgb(129, 236, 201)
    } else {
        Color::Reset
    };
    let header_cells = ["ID", "NAME", "IMAGE", "STATUS"]
        .iter()
        .map(|h| {
            Line::from(Span::styled(
                *h,
                if app.color {
                    Style::default().fg(accent).add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                },
            ))
        })
        .collect::<Vec<_>>();
    let header = Row::new(header_cells).height(1);

    let rows: Vec<Row> = app
        .containers
        .iter()
        .map(|c| {
            let cells = vec![
                Line::from(Span::raw(&c.id)),
                Line::from(Span::raw(&c.name)),
                Line::from(Span::raw(&c.image)),
                Line::from(Span::raw(&c.status)),
            ];
            Row::new(cells).height(1)
        })
        .collect();

    let mut table_state = TableState::new()
        .with_offset(0)
        .with_selected(Some(app.selected));

    let selected_style = if app.color {
        Style::default().bg(Color::Rgb(24, 55, 48)).fg(accent)
    } else {
        Style::default()
    };

    let table = Table::new(
        rows,
        [
            Constraint::Length(14),
            Constraint::Length(20),
            Constraint::Length(20),
            Constraint::Length(12),
        ],
    )
    .header(header)
    .block(Block::default().borders(Borders::ALL).title(" Containers "))
    .row_highlight_style(selected_style)
    .highlight_symbol(if app.color { "● " } else { "> " });

    frame.render_stateful_widget(table, area, &mut table_state);
}

fn render_log_tail(frame: &mut Frame, area: Rect, app: &App) {
    let width = usize::from(area.width.saturating_sub(2).max(1));
    let total_lines: usize = app
        .logs
        .lines()
        .map(|line| {
            unicode_width::UnicodeWidthStr::width(line)
                .max(1)
                .div_ceil(width)
        })
        .sum();
    let scroll = total_lines
        .saturating_sub(usize::from(area.height.saturating_sub(2)))
        .min(u16::MAX as usize) as u16;
    let log_lines: Vec<Line> = app
        .logs
        .lines()
        .map(|line| Line::from(Span::raw(line)))
        .collect();

    let selected = app
        .containers
        .get(app.selected)
        .map(|row| row.name.as_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("none");
    let paragraph = Paragraph::new(Text::from(log_lines))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" Logs · {selected} ")),
        )
        .wrap(ratatui::widgets::Wrap { trim: true })
        .scroll((scroll, 0));

    frame.render_widget(paragraph, area);
}

fn render_status_bar(frame: &mut Frame, area: Rect, app: &App) {
    let status = api_status(app);
    let ports = app
        .containers
        .get(app.selected)
        .map(|row| row.ports.join(", "))
        .filter(|ports| !ports.is_empty())
        .unwrap_or_else(|| "none".to_owned());
    let dot = if app.color { "●" } else { "o" };
    let count = if app.api_healthy && app.containers.is_empty() {
        "no containers".to_owned()
    } else {
        format!("{} ctr", app.containers.len())
    };
    let line = format!(
        "{dot} Speck | {} | {status} | {count} | P:{ports} | ↑↓ q",
        app.profile
    );
    let color = if !app.api_healthy && app.color {
        Color::Rgb(255, 203, 138)
    } else {
        Color::Reset
    };

    let paragraph = Paragraph::new(Line::from(Span::styled(line, Style::default().fg(color))))
        .block(Block::default().borders(Borders::ALL));

    frame.render_widget(paragraph, area);
}

fn api_status(app: &App) -> String {
    if app.api_healthy {
        return "API ready".to_owned();
    }
    let Some(last_refresh) = app.last_refresh else {
        return "API unavailable".to_owned();
    };
    let age = SystemTime::now()
        .duration_since(last_refresh)
        .unwrap_or_default()
        .as_secs();
    format!("API stale {age}s")
}
