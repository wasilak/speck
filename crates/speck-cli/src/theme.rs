use std::io::{self, IsTerminal};

pub const CYAN: &str = "\x1b[36m";
pub const GREEN: &str = "\x1b[32m";
pub const YELLOW: &str = "\x1b[33m";
pub const RED: &str = "\x1b[31m";
const RESET: &str = "\x1b[0m";

fn allowed() -> bool {
    std::env::var_os("NO_COLOR").is_none() && std::env::var("TERM").as_deref() != Ok("dumb")
}

pub fn stdout_color() -> bool {
    allowed()
        && io::stdout().is_terminal()
        && anstream::AutoStream::choice(&io::stdout()) != anstream::ColorChoice::Never
}

pub fn stderr_color() -> bool {
    allowed()
        && io::stderr().is_terminal()
        && anstream::AutoStream::choice(&io::stderr()) != anstream::ColorChoice::Never
}

pub fn paint(text: &str, color: &str, enabled: bool) -> String {
    if enabled {
        format!("{color}{text}{RESET}")
    } else {
        text.to_owned()
    }
}

pub fn format_status(status: &str) -> String {
    style_status(status, stdout_color())
}

pub fn style_status(status: &str, enabled: bool) -> String {
    let color = match status {
        "running" | "Running" | "ready" | "Ready" => GREEN,
        "starting" | "Starting" => CYAN,
        "paused" | "restarting" | "degraded" | "Degraded" => YELLOW,
        "dead" | "failed" | "Failed" => RED,
        _ => return status.to_owned(),
    };
    paint(status, color, enabled)
}

pub fn format_header(text: &str) -> String {
    paint(text, CYAN, stdout_color())
}

pub fn format_id(id: &str) -> String {
    id.chars().take(12).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_status_running() {
        assert!(format_status("running").contains("running"));
    }

    #[test]
    fn test_format_status_exited() {
        assert_eq!(format_status("exited"), "exited");
    }

    #[test]
    fn test_format_id_truncates() {
        assert_eq!(format_id("abc123def456ghi789"), "abc123def456");
    }
}
