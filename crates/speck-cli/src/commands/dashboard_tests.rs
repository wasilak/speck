use super::{
    App, ContainerRow, LogDecoder, LogHistory, LogSelection, api_status, parse_containers,
    selected_container_id, ui,
};
use ratatui::{Terminal, backend::TestBackend};
use std::time::SystemTime;

fn row(id: &str) -> ContainerRow {
    ContainerRow {
        id: id[..12].to_string(),
        full_id: id.to_string(),
        name: id.to_string(),
        image: String::new(),
        status: String::new(),
        ports: Vec::new(),
        created: 0,
    }
}

#[test]
fn selection_tracks_stable_container_id_when_rows_reorder() {
    let rows = vec![row("bbbbbbbbbbbb2222"), row("aaaaaaaaaaaa1111")];
    assert_eq!(
        selected_container_id(&rows, Some("aaaaaaaaaaaa1111")),
        Some("aaaaaaaaaaaa1111")
    );
}

#[test]
fn selection_becomes_empty_when_container_disappears() {
    assert_eq!(selected_container_id(&[], Some("aaaaaaaaaaaa1111")), None);
}

#[test]
fn decodes_tty_and_docker_multiplexed_log_frames() {
    let tty = b"plain tty\n";
    assert_eq!(LogDecoder::default().push(tty), "plain tty\n");
    assert_eq!(
        LogDecoder::for_tty(Some(true)).push(&[1, 0, 0]),
        "\u{1}\0\0"
    );

    let frame = [1, 0, 0, 0, 0, 0, 0, 5, b'h', b'e', b'l', b'l', b'o'];
    assert_eq!(LogDecoder::for_tty(Some(false)).push(&frame), "hello");
}

#[test]
fn decodes_frames_split_across_body_chunks() {
    let frame = [1, 0, 0, 0, 0, 0, 0, 5, b'h', b'e', b'l', b'l', b'o'];
    let mut decoder = LogDecoder::default();
    assert_eq!(decoder.push(&frame[..6]), "");
    assert_eq!(decoder.push(&frame[6..10]), "");
    assert_eq!(decoder.push(&frame[10..]), "hello");
}

#[test]
fn malformed_multiplexed_frames_do_not_panic_or_leak_headers() {
    let mut decoder = LogDecoder::default();
    assert_eq!(decoder.push(&[1, 0, 0, 0, 0, 0, 0, 8, b'x']), "");
}

#[test]
fn stale_log_updates_are_rejected_after_switching_away_and_back() {
    let first = LogSelection::new(1, Some("aaaaaaaaaaaa1111".to_owned()));
    let second = LogSelection::new(2, Some("bbbbbbbbbbbb2222".to_owned()));
    let selected_again = LogSelection::new(3, Some("aaaaaaaaaaaa1111".to_owned()));

    assert!(!selected_again.accepts(first.generation, "aaaaaaaaaaaa1111"));
    assert!(!selected_again.accepts(second.generation, "bbbbbbbbbbbb2222"));
    assert!(selected_again.accepts(3, "aaaaaaaaaaaa1111"));
}

#[test]
fn retained_log_history_is_bounded_and_keeps_the_newest_lines() {
    let mut history = LogHistory::new(2);
    history.push_text("one\ntwo\nthree\n");

    assert_eq!(history.lines().collect::<Vec<_>>(), ["two", "three"]);
}

#[test]
fn log_history_joins_split_lines_and_bounds_partial_line() {
    let mut history = LogHistory::new(2);
    history.push_text("old\nhel");
    history.push_text("lo\nnew");
    assert_eq!(history.lines().collect::<Vec<_>>(), ["hello", "new"]);
    history.push_text(&"x".repeat(10_000));
    assert_eq!(
        history.lines().last().unwrap().len(),
        super::MAX_LOG_LINE_BYTES
    );
}

#[test]
fn api_status_distinguishes_ready_from_failure_with_stale_data() {
    let mut app = app(false);
    app.last_refresh = Some(SystemTime::now());
    assert!(api_status(&app).starts_with("API stale"));
    app.api_healthy = true;
    assert_eq!(api_status(&app), "API ready");
}

#[test]
fn dashboard_renders_identity_readiness_ports_and_hints_at_small_sizes() {
    let mut app = app(false);
    app.api_healthy = true;
    app.containers = vec![row("aaaaaaaaaaaa1111")];
    app.containers[0].name = "web".to_owned();
    app.containers[0].ports = vec!["8080→80/tcp".to_owned()];

    for (width, height) in [(80, 24), (40, 10)] {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| ui(frame, &app)).unwrap();
        let output = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(output.contains("Speck"));
        assert!(output.contains("API ready"));
        if width >= 80 {
            assert!(output.contains("P:8080→80/tcp"));
        }
    }
}

#[test]
fn empty_ready_api_is_not_presented_as_an_api_failure() {
    let mut app = app(false);
    app.api_healthy = true;
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| ui(frame, &app)).unwrap();
    let output = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(output.contains("no containers"));
    assert!(!output.contains("API unavailable"));
}

#[test]
fn published_and_private_container_ports_are_listed() {
    let rows = parse_containers(&serde_json::json!([{
        "Id": "aaaaaaaaaaaa1111",
        "Ports": [
            {"PrivatePort": 80, "PublicPort": 8080, "Type": "tcp"},
            {"PrivatePort": 53, "Type": "udp"}
        ]
    }]));

    assert_eq!(rows[0].ports, ["8080→80/tcp", "53/udp"]);
}

#[test]
fn no_color_render_uses_ascii_and_no_color_modifiers() {
    let mut app = app(false);
    app.api_healthy = true;
    app.containers = vec![row("aaaaaaaaaaaa1111")];
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| ui(frame, &app)).unwrap();

    let buffer = terminal.backend().buffer();
    let output = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(output.contains("o Speck"));
    assert!(output.contains("> "));
    assert!(buffer.content.iter().all(|cell| {
        cell.fg == ratatui::style::Color::Reset
            && cell.bg == ratatui::style::Color::Reset
            && cell.modifier == ratatui::style::Modifier::empty()
    }));
}

fn app(color: bool) -> App {
    App {
        containers: Vec::new(),
        selected: 0,
        selected_id: None,
        logs: LogHistory::new(200),
        api_healthy: false,
        last_refresh: None,
        profile: "default".to_owned(),
        color,
        should_quit: false,
    }
}
