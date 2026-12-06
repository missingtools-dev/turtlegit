# Keyboard shortcuts

Generated from the action registry by the test `features::shortcut_table`
(`TG_WRITE_SHORTCUTS=1 ./dev.sh test -p turtlegit-ui shortcut_table` rewrites it).
Do not edit by hand.

| Shortcut | Action id | Label | Feature file |
|---|---|---|---|
| Ctrl+; | `app.focus-command` | Command line | `features/builtin.rs` |
| F9 | `app.menu` | Commands | `features/builtin.rs` |
| F10 | `app.quit` | Quit | `features/builtin.rs` |
| Alt+F9 | `archive.browse` | Browse archive... | `features/archive.rs` |
| Alt+F5 | `archive.pack` | Pack... | `features/archive.rs` |
| Ctrl+C | `file.clip-copy` | Copy to clipboard | `features/fileops/mod.rs` |
| Ctrl+X | `file.clip-cut` | Cut to clipboard | `features/fileops/mod.rs` |
| Ctrl+Shift+X | `file.compare` | Compare files | `features/git_diff.rs` |
| F5 | `file.copy` | Copy | `features/fileops/mod.rs` |
| F8 | `file.delete` | Delete | `features/fileops/mod.rs` |
| Shift+F8 | `file.delete-permanent` | Delete permanently | `features/fileops/mod.rs` |
| Shift+Del | `file.delete-permanent.alt` | Delete permanently | `features/fileops/mod.rs` |
| Del | `file.delete.alt` | Delete | `features/fileops/mod.rs` |
| F4 | `file.edit` | Edit | `features/edit.rs` |
| F7 | `file.mkdir` | New folder | `features/fileops/mod.rs` |
| F6 | `file.move` | Move | `features/fileops/mod.rs` |
| Ctrl+M | `file.multirename` | Multi-rename... | `features/multirename.rs` |
| Shift+F4 | `file.newfile` | New file | `features/fileops/mod.rs` |
| Ctrl+Shift+O | `file.open` | Open with default application | `features/edit.rs` |
| Ctrl+V | `file.paste` | Paste | `features/fileops/mod.rs` |
| Alt+Enter | `file.properties` | Properties | `features/fileops/mod.rs` |
| F2 | `file.rename` | Rename | `features/fileops/mod.rs` |
| Shift+F6 | `file.rename.alt` | Rename | `features/fileops/mod.rs` |
| Ctrl+Shift+W | `file.show-progress` | Show copy/move progress | `features/builtin.rs` |
| F3 | `file.view` | View | `features/fileops/mod.rs` |
| Ctrl+Shift+N | `git.am` | Apply patch(es)... | `features/git_am.rs` |
| Ctrl+Shift+B | `git.branch` | Create branch... | `features/git_branch.rs` |
| Ctrl+Shift+C | `git.clone` | Git Clone here... | `features/git_clone.rs` |
| Ctrl+K | `git.commit` | Commit... | `features/git_commit.rs` |
| Ctrl+Shift+K | `git.conflicts` | Resolve conflicts... | `features/git_conflicts.rs` |
| Ctrl+Shift+D | `git.diff` | Diff | `features/git_diff.rs` |
| Ctrl+Shift+F | `git.fetch` | Git Fetch... | `features/git_fetch.rs` |
| Ctrl+Shift+I | `git.init` | Create repository here... | `features/git_init.rs` |
| Ctrl+Shift+G | `git.log` | Show log | `features/git_log.rs` |
| Ctrl+Shift+M | `git.merge` | Merge... | `features/git_merge.rs` |
| Ctrl+Shift+V | `git.overlays` | Toggle git status overlays | `features/git_overlays.rs` |
| Ctrl+Shift+L | `git.pull` | Git Pull... | `features/git_pull.rs` |
| Ctrl+Shift+P | `git.push` | Git Push... | `features/git_push.rs` |
| Ctrl+Shift+R | `git.resolve` | Open merge editor... | `features/git_merge_editor.rs` |
| Ctrl+Shift+Q | `git.revgraph` | Revision graph | `features/git_revgraph.rs` |
| Ctrl+Shift+T | `git.settings` | Repository settings... | `features/git_settings.rs` |
| Ctrl+Shift+H | `git.stash` | Stash changes... | `features/git_stash.rs` |
| Ctrl+Shift+J | `git.stash-list` | Stash list... | `features/git_stash.rs` |
| Ctrl+Shift+S | `git.switch` | Switch/Checkout... | `features/git_switch.rs` |
| Alt+Left | `pane.back` | Back | `features/builtin.rs` |
| Ctrl+L | `pane.edit-path` | Edit path | `features/builtin.rs` |
| Alt+Right | `pane.forward` | Forward | `features/builtin.rs` |
| Ctrl+O | `pane.mirror` | Open this folder in the other pane | `features/builtin.rs` |
| Alt+Up | `pane.parent` | Parent folder | `features/builtin.rs` |
| Ctrl+Left | `pane.push-left` | Show folder in the left pane | `features/builtin.rs` |
| Ctrl+Right | `pane.push-right` | Show folder in the right pane | `features/builtin.rs` |
| Ctrl+R | `pane.refresh` | Refresh | `features/builtin.rs` |
| Ctrl+U | `pane.swap` | Swap panes | `features/builtin.rs` |
| Ctrl+H | `pane.toggle-hidden` | Show/hide hidden files | `features/builtin.rs` |
| Alt+F7 | `search.find` | Search files... | `features/search.rs` |
| Ctrl+Shift+E | `settings.editor` | Integration… | `features/edit.rs` |
| Ctrl+Shift+U | `tab.admin` | Administrator mode for this tab | `features/admin_tab.rs` |
| Ctrl+W | `tabs.close` | Close tab | `features/tabs.rs` |
| Ctrl+1 | `tabs.goto-1` | Go to tab 1 | `features/tabs.rs` |
| Ctrl+2 | `tabs.goto-2` | Go to tab 2 | `features/tabs.rs` |
| Ctrl+3 | `tabs.goto-3` | Go to tab 3 | `features/tabs.rs` |
| Ctrl+4 | `tabs.goto-4` | Go to tab 4 | `features/tabs.rs` |
| Ctrl+5 | `tabs.goto-5` | Go to tab 5 | `features/tabs.rs` |
| Ctrl+6 | `tabs.goto-6` | Go to tab 6 | `features/tabs.rs` |
| Ctrl+7 | `tabs.goto-7` | Go to tab 7 | `features/tabs.rs` |
| Ctrl+8 | `tabs.goto-8` | Go to tab 8 | `features/tabs.rs` |
| Ctrl+9 | `tabs.goto-9` | Go to last tab | `features/tabs.rs` |
| Ctrl+Shift+PgUp | `tabs.move-left` | Move tab left | `features/tabs.rs` |
| Ctrl+Shift+PgDn | `tabs.move-right` | Move tab right | `features/tabs.rs` |
| Ctrl+T | `tabs.new` | New tab | `features/tabs.rs` |
| Ctrl+Up | `tabs.new-up` | New tab | `features/tabs.rs` |
| Ctrl+Tab | `tabs.next` | Next tab | `features/tabs.rs` |
| Ctrl+Enter | `tabs.open-dir` | Open folder in new tab | `features/tabs.rs` |
| Ctrl+Shift+Tab | `tabs.prev` | Previous tab | `features/tabs.rs` |
| Shift+F2 | `tools.compare-dirs` | Compare directories... | `features/dircompare.rs` |
| Ctrl+Shift+Y | `view.theme` | Toggle theme | `features/view_theme.rs` |
| - | `archive.extract-here` | Extract here | `features/archive.rs` |
| - | `archive.extract-other` | Extract to other pane | `features/archive.rs` |
| - | `checksum.crc32` | CRC-32 | `features/checksum.rs` |
| - | `checksum.md5` | MD5 | `features/checksum.rs` |
| - | `checksum.sha1` | SHA-1 | `features/checksum.rs` |
| - | `checksum.sha256` | SHA-256 | `features/checksum.rs` |
| - | `fav.manage` | Manage favorites... | `features/favorites.rs` |
| - | `file.compare-marked` | Compare files by content | `features/builtin.rs` |
| - | `file.multirename-undo` | Undo last multi-rename | `features/multirename.rs` |
| - | `git.abort` | Abort operation... | `features/git_conflicts.rs` |
| - | `git.continue` | Continue operation | `features/git_conflicts.rs` |
| - | `git.merge-abort` | Abort merge | `features/git_merge.rs` |
| - | `git.merge-continue` | Continue (commit merge) | `features/git_merge.rs` |
| - | `git.revert` | Revert... | `features/git_revert.rs` |
| - | `git.skip` | Skip current commit... | `features/git_conflicts.rs` |
| - | `mark.copy-names` | Copy selected names to clipboard | `features/builtin.rs` |
| - | `mark.copy-paths` | Copy selected names with path to clipboard | `features/builtin.rs` |
| - | `mark.invert` | Invert selection | `features/builtin.rs` |
| - | `mark.select-all` | Select all | `features/builtin.rs` |
| - | `mark.select-group` | Select group | `features/builtin.rs` |
| - | `mark.unselect-all` | Unselect all | `features/builtin.rs` |
| - | `mark.unselect-group` | Unselect group | `features/builtin.rs` |
| - | `settings.appearance` | Appearance... | `features/settings_appearance.rs` |
| - | `settings.archives` | Archive tools... | `features/archive.rs` |
| - | `settings.options` | Options... | `features/options.rs` |
| - | `sftp.connect` | Connect to server... | `features/sftp.rs` |

## Rules

* No shortcut uses Ctrl+Alt: AltGr is reported as Ctrl+Alt on some layouts and
desktop environments own Ctrl+Alt+<letter> (lock screen, terminal, workspaces).
Git actions use Ctrl+Shift+<letter> (Ctrl+K for commit).
* Shortcuts are only dispatched while the file table has focus; dialogs and text
fields (path bar, rename, select prompt) never trigger them.
* Table navigation keys (arrows, PgUp/PgDn, Home/End, Ins, Space, Tab, Backspace,
Enter, Ctrl+A, Ctrl+D, `*`, `+`, `-`) are reserved for the table.
