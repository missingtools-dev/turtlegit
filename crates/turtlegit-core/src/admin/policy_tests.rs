//! The polkit policy file shipped in `packaging/` matches what the client expects.

use std::path::PathBuf;

use super::*;

const POLICY: &str =
    include_str!("../../../../packaging/io.github.missingtools_dev.TurtleGit.policy");

/// Minimal well-formedness check (no XML crate in the workspace): comments and declarations are
/// skipped, every start tag must be closed in order, there is exactly one root element.
fn check_well_formed(xml: &str) -> Result<Vec<String>, String> {
    let mut stack: Vec<String> = Vec::new();
    let mut roots = 0;
    let mut names = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find('<') {
        rest = &rest[i..];
        if let Some(r) = rest.strip_prefix("<!--") {
            let end = r.find("-->").ok_or("unterminated comment")?;
            rest = &r[end + 3..];
            continue;
        }
        let end = rest.find('>').ok_or("unterminated tag")?;
        let tag = &rest[1..end];
        rest = &rest[end + 1..];
        if tag.starts_with('?') || tag.starts_with('!') {
            continue;
        }
        if let Some(name) = tag.strip_prefix('/') {
            match stack.pop() {
                Some(open) if open == name.trim() => {}
                other => return Err(format!("mismatched </{name}>, open: {other:?}")),
            }
        } else {
            let name = tag
                .trim_end_matches('/')
                .split_whitespace()
                .next()
                .ok_or("empty tag")?
                .to_string();
            if stack.is_empty() {
                roots += 1;
            }
            names.push(name.clone());
            if !tag.ends_with('/') {
                stack.push(name);
            }
        }
    }
    if !stack.is_empty() {
        return Err(format!("unclosed: {stack:?}"));
    }
    if roots != 1 {
        return Err(format!("{roots} root elements"));
    }
    Ok(names)
}

#[test]
fn polkit_policy_is_well_formed_and_matches_the_client() {
    let names = check_well_formed(POLICY).expect("policy XML");
    assert_eq!(names.first().map(String::as_str), Some("policyconfig"));
    assert_eq!(names.iter().filter(|n| *n == "action").count(), 1);
    assert!(POLICY.contains(&format!("<action id=\"{POLICY_ACTION_ID}\">")));
    assert!(POLICY.contains("<allow_any>auth_admin</allow_any>"));
    assert!(POLICY.contains("<allow_inactive>auth_admin</allow_inactive>"));
    assert!(POLICY.contains("<allow_active>auth_admin_keep</allow_active>"));
    assert!(POLICY
        .contains("<annotate key=\"org.freedesktop.policykit.exec.allow_gui\">false</annotate>"));
    assert!(POLICY.contains(
        "<message>TurtleGIT needs administrator rights to work with protected files in this tab</message>"
    ));
    assert_eq!(
        client::parse_policy_exec_path(POLICY),
        Some(PathBuf::from("/usr/bin/turtlegit"))
    );
    // The checker really rejects broken input.
    assert!(check_well_formed("<a><b></a></b>").is_err());
    assert!(check_well_formed("<a>").is_err());
    assert!(check_well_formed("<a/><b/>").is_err());
}
