//! TurtleGIT core library.
//!
//! Everything that is not UI lives here: the git CLI wrapper, filesystem
//! operations and output parsing. It must not depend on any GUI toolkit, so a
//! toolkit change only ever rewrites `turtlegit-ui`.

pub mod actions;
pub mod admin;
pub mod adminmode;
pub mod checksum;
pub mod clipboard;
pub mod diskspace;
pub mod displaycheck;
pub mod dnd;
pub mod external;
pub mod favorites;
pub mod fileops;
pub mod fsmodel;
pub mod git;
pub mod icons;
pub mod locations;
pub mod logging;
pub mod menu;
pub mod navigation;
pub mod opsupport;
pub mod props;
pub mod selection;
pub mod settings;
pub mod tabs;
pub mod tasks;
pub mod terminal;
pub mod textdiff;
pub mod viewer;
pub mod viewmodel;
pub mod xdnd;

/// Crate version, shown in the About text.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_not_empty() {
        assert!(!version().is_empty());
    }
}
