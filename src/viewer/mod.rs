pub mod app;
pub mod cache;
pub mod chrome;
mod clipboard;
pub mod keys;
mod kitty_order;
mod labels;
pub mod link;
pub mod loading;
pub mod picker;
pub mod position;
pub mod preview;
pub mod themes;
pub mod view;

use crate::term::Key;

pub enum Event {
    Key(Key),
    Gone(u32),
    Scheme(bool),
    Background(bool),
    Cell((u16, u16)),
    /// When the signal came.
    Resize(std::time::Instant),
    FileChanged,
    Reload,
    Listed,
    /// A file list preview finished drawing.
    Previewed,
    Notice(String),
    Quit,
}

#[cfg(test)]
fn sgr_colors(s: &str) -> Vec<crate::theme::Rgb> {
    let re = regex::Regex::new(r"\x1b\[[34]8;2;(\d+);(\d+);(\d+)m").unwrap();
    re.captures_iter(s).map(|c| crate::theme::pack([c[1].parse().unwrap(), c[2].parse().unwrap(), c[3].parse().unwrap()])).collect()
}
