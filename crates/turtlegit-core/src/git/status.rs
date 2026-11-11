//! Git status types shared between the git service (which computes them) and
//! the panes (which show them as a column/overlay).
//!
//! CONTRACT (step 0.3, frozen once parallel work starts).

use std::path::Path;

/// Per-path state shown as an overlay in a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileStatus {
    Unmodified,
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Ignored,
    Conflicted,
}

/// Lookup the panes use to decorate entries. Implemented by the git layer
/// (step 2.2); for non-repository directories `status_of` returns `None`.
/// Must be cheap and non-blocking: it reads a cache that is refreshed in the background.
pub trait StatusProvider: Send + Sync {
    /// Status of a file or directory. For a directory this is the "worst"
    /// status of anything below it (conflicted > modified > untracked > ...).
    fn status_of(&self, path: &Path) -> Option<FileStatus>;

    /// Short branch name of the repository containing `dir`, if any.
    fn branch_of(&self, dir: &Path) -> Option<String>;
}
