//! Colours for text output. `anstream` drops them when they are not wanted.

use std::fmt::Display;

use anstyle::{AnsiColor, Style};

use crate::diff::{Effect, Status};

pub const NAME: Style = Style::new().bold();
pub const PLACE: Style = Style::new().dimmed();
pub const KIND: Style = fg(AnsiColor::Cyan);
pub const SECTION: Style = fg(AnsiColor::Magenta);
pub const GOOD: Style = fg(AnsiColor::Green);
pub const WARN: Style = fg(AnsiColor::Yellow);
pub const BAD: Style = fg(AnsiColor::Red);
pub const MATCH: Style = BAD.bold();

const fn fg(color: AnsiColor) -> Style {
    Style::new().fg_color(Some(anstyle::Color::Ansi(color)))
}

pub fn paint(style: Style, text: impl Display) -> String {
    format!("{style}{text}{style:#}")
}

pub fn status(status: Status) -> Style {
    match status {
        Status::Added => GOOD,
        Status::Removed => BAD,
        Status::Modified => WARN,
        Status::Renamed | Status::Moved => fg(AnsiColor::Blue),
    }
}

pub fn effect(effect: Effect) -> Style {
    match effect {
        Effect::Results => BAD,
        Effect::Type => WARN,
        Effect::Formatting | Effect::Docs | Effect::Resources | Effect::Additions => GOOD,
    }
}
