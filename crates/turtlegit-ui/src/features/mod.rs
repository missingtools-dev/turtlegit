//! Feature modules. Each feature (file operations, viewer, git dialogs, ...) lives
//! in its own file and exposes `register(app, actions, menus)`; the only shared
//! edit is adding its line to [`register_all`]. Do not edit another feature's file.

use turtlegit_core::actions::ActionRegistry;
use turtlegit_core::menu::ContextMenuRegistry;

use crate::app::AppHandle;

pub mod admin_files;
mod admin_tab;
pub mod archive;
mod builtin;
mod checksum;
pub mod dircompare;
pub mod edit;
pub mod favorites;
pub mod fileops;
pub mod git_actions;
pub mod git_am;
pub mod git_askpass;
pub mod git_branch;
pub mod git_clone;
pub mod git_commit;
pub mod git_commit_search;
pub mod git_common;
pub mod git_conflicts;
pub mod git_diff;
pub mod git_diff_preview;
pub mod git_fetch;
pub mod git_init;
pub mod git_keepalive;
pub mod git_log;
pub mod git_menu;
pub mod git_merge;
pub mod git_merge_editor;
pub mod git_net;
pub mod git_overlays;
pub mod git_pull;
pub mod git_push;
pub mod git_revert;
pub mod git_revgraph;
pub mod git_settings;
pub mod git_stash;
pub mod git_switch;
pub mod multirename;
pub mod options;
pub mod properties;
pub mod search;
pub mod settings_appearance;
pub mod sftp;
pub mod sftp_files;
pub mod tabs;
pub mod view_theme;
pub mod viewer;

/// Register every feature's actions and context-menu providers.
pub fn register_all(
    app: &AppHandle,
    actions: &mut ActionRegistry,
    menus: &mut ContextMenuRegistry,
) {
    builtin::register(app, actions, menus);
    // one line per feature, e.g.:
    // fileops::register(app, actions, menus);
    viewer::register(app, actions, menus);
    options::register(app, actions, menus);
    settings_appearance::register(app, actions, menus);
    view_theme::register(app, actions, menus);
    edit::register(app, actions, menus);
    properties::register(app, actions, menus);
    git_menu::register(app, actions, menus);
    fileops::register(app, actions, menus);
    git_init::register(app, actions, menus);
    git_clone::register(app, actions, menus);
    git_commit::register(app, actions, menus);
    git_revert::register(app, actions, menus);
    git_switch::register(app, actions, menus);
    git_branch::register(app, actions, menus);
    git_diff::register(app, actions, menus);
    git_overlays::register(app, actions, menus);
    git_fetch::register(app, actions, menus);
    git_pull::register(app, actions, menus);
    git_push::register(app, actions, menus);
    git_settings::register(app, actions, menus);
    git_merge::register(app, actions, menus);
    git_stash::register(app, actions, menus);
    git_log::register(app, actions, menus);
    git_revgraph::register(app, actions, menus);
    git_merge_editor::register(app, actions, menus);
    git_conflicts::register(app, actions, menus);
    git_am::register(app, actions, menus);
    checksum::register(app, actions, menus);
    search::register(app, actions, menus);
    multirename::register(app, actions, menus);
    dircompare::register(app, actions, menus);
    archive::register(app, actions, menus);
    tabs::register(app, actions, menus);
    favorites::register(app, actions, menus);
    sftp::register(app, actions, menus);
    admin_tab::register(app, actions, menus);
}

#[cfg(test)]
mod shortcut_table;

#[cfg(test)]
mod dialog_keys;
