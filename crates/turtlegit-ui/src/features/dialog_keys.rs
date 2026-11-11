//! Keyboard conventions shared by all dialogs (Tab / Shift+Tab, Enter, Esc), enforced as a test
//! over the `.slint` sources, because the behaviour lives in the shared base
//! (`ui/dialogs/fileop_parts.slint`: `DialogScope`, `OpButton`, `OpCheckBox`, `TabStop`).
//!
//! * Every dialog window uses `DialogScope` as its root key handler: Esc cancels, Enter confirms
//!   the primary action (or the dialog states `confirm-enabled: false` because it has none).
//! * Buttons are the shared `OpButton` (a Tab stop that activates itself on Enter/Space with a
//!   visible focus ring); the std `Button` is not used in dialogs.
//! * The shared controls really are Tab stops (contain a `FocusScope`).
//!
//! The behaviour itself is exercised end to end by `docs/dev/tab_audit.sh` (Xvfb + xdotool).

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    /// Windows that keep their own key handling, with the reason.
    const OWN_KEYS: &[(&str, &str)] = &[(
        "viewer.slint",
        "text viewer: Esc/q close, its own navigation keys",
    )];

    fn dialog_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui/dialogs")
    }

    fn sources() -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = fs::read_dir(dialog_dir())
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "slint"))
            .map(|e| {
                (
                    e.file_name().to_string_lossy().into_owned(),
                    fs::read_to_string(e.path()).unwrap(),
                )
            })
            .collect();
        v.sort();
        v
    }

    fn windows(src: &str) -> usize {
        src.matches("inherits Window").count()
    }

    #[test]
    fn every_dialog_window_uses_the_shared_key_handler() {
        let mut checked = 0;
        for (name, src) in sources() {
            if windows(&src) == 0 || OWN_KEYS.iter().any(|(n, _)| *n == name) {
                continue;
            }
            checked += windows(&src);
            assert!(
                src.contains("DialogScope {"),
                "{name}: the window must use DialogScope (Esc/Enter/Tab conventions)"
            );
            assert!(
                src.contains("cancel =>"),
                "{name}: DialogScope needs a `cancel =>` handler (Esc closes)"
            );
            assert!(
                src.contains("confirm =>") || src.contains("confirm-enabled: false"),
                "{name}: DialogScope needs `confirm =>` (Enter = primary button) or an explicit \
                 `confirm-enabled: false`"
            );
        }
        assert!(checked >= 30, "only {checked} dialog windows found");
    }

    /// Every revision field is the shared `RevisionPicker`, wired to the search dialog.
    #[test]
    fn revision_pickers_open_the_commit_search() {
        let mut users = 0;
        for (name, src) in sources() {
            let n = src.matches("RevisionPicker {").count();
            if n == 0 {
                continue;
            }
            users += 1;
            let wired = src.matches("find-clicked =>").count();
            assert_eq!(
                n, wired,
                "{name}: every RevisionPicker needs `find-clicked =>`"
            );
        }
        assert!(users >= 4, "only {users} dialogs use the RevisionPicker");
    }

    fn src_of(name: &str) -> String {
        sources().into_iter().find(|(n, _)| n == name).unwrap().1
    }

    /// Cancel is drawn left of the main button, so Tab ends on the main button.
    #[test]
    fn revert_dialog_draws_cancel_before_the_main_button() {
        let src = src_of("git_revert.slint");
        let cancel = src.find("text: \"Cancel\"").expect("Cancel button");
        let main = src.find("text: root.run-label").expect("main button");
        assert!(cancel < main, "Cancel must come before the main button");
    }

    /// Deleting a branch goes through the confirmation card; Enter / Esc act on the card.
    #[test]
    fn branch_delete_confirmation_takes_enter_and_esc() {
        let src = src_of("git_branch.slint");
        assert!(src.contains("confirm => { if root.card { root.confirm-delete(); }"));
        assert!(src.contains("cancel => { if root.card { root.keep-branch(); }"));
        // the card is a ConfirmOverlay (Tab stays inside it)
        assert!(src.contains("ConfirmOverlay {"));
        assert!(src.contains("cancelled => { root.keep-branch(); }"));
        assert!(src.contains("ok-label: root.confirm-primary;"));
    }

    /// The Diff and Log windows offer the commit search next to their revision fields.
    #[test]
    fn diff_and_log_windows_open_the_commit_search() {
        let diff = src_of("git_diff.slint");
        assert!(diff.contains("find-a-clicked();") && diff.contains("find-b-clicked();"));
        assert!(diff.contains("clicked => { root.find-a-clicked(); }"));
        assert!(diff.contains("clicked => { root.find-b-clicked(); }"));
        let log = src_of("git_log.slint");
        assert!(log.contains("clicked => { root.find-clicked(); }"));
    }

    /// The "Open this tab as administrator?" card is a ConfirmOverlay in the main window: Enter
    /// takes the primary choice, Esc is No; the result window offers the retry before Close.
    #[test]
    fn administrator_offer_uses_the_shared_card_and_buttons() {
        let app =
            fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui/app.slint"))
                .unwrap();
        let card = &app[app
            .find("if root.offer-visible: ConfirmOverlay")
            .expect("offer card")..];
        let card = &card[..card.len().min(500)];
        assert!(
            card.contains("ok-primary: true;"),
            "Enter = the primary choice"
        );
        assert!(card.contains("accepted =>") && card.contains("cancelled =>"));
        let progress = src_of("progress.slint");
        let retry = progress
            .find("text: \"Retry as administrator\"")
            .expect("retry button");
        let close = progress.find("text: \"Close\"").expect("close button");
        assert!(retry < close, "Retry comes before the main button (Close)");
    }

    #[test]
    fn dialogs_use_the_shared_buttons() {
        for (name, src) in sources() {
            for line in src.lines() {
                let t = line.trim_start();
                assert!(
                    !(t.starts_with("Button {") || t.contains(": Button {")),
                    "{name}: use OpButton, not the std Button (focus ring, Enter on the focused \
                     button): {line}"
                );
            }
        }
    }

    #[test]
    fn shared_controls_are_tab_stops() {
        let parts = fs::read_to_string(dialog_dir().join("fileop_parts.slint")).unwrap();
        for comp in ["OpButton", "OpCheckBox", "TabStop", "DialogScope"] {
            let start = parts
                .find(&format!("export component {comp} "))
                .unwrap_or_else(|| panic!("{comp} missing"));
            let rest = &parts[start + 10..];
            let end = rest.find("export component ").unwrap_or(rest.len());
            let body = &rest[..end];
            assert!(body.contains("FocusScope"), "{comp} must be a Tab stop");
        }
        // Enter activates the focused button itself, Esc / Enter reach the dialog otherwise.
        let btn = &parts[parts.find("export component OpButton").unwrap()..];
        let btn = &btn[..btn.find("export component OpTextField").unwrap()];
        assert!(btn.contains("Key.Return") && btn.contains("\" \""));
        let scope = &parts[parts.find("export component DialogScope").unwrap()..];
        assert!(scope.contains("Key.Escape") && scope.contains("Key.Return"));
    }
}
