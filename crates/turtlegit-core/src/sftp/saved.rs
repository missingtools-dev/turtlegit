//! Saved connections (settings `[[sftp_connections]]`, never a password) and the hosts of the
//! user's `~/.ssh/config`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::session::Target;

/// One entry of the "Connect to server" list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SavedConnection {
    /// Label in the list; empty = show `user@host`.
    pub name: String,
    /// Host name, address or a `Host` alias of `~/.ssh/config`.
    pub host: String,
    pub user: String,
    /// 0 = the default (22 or what ssh config says).
    pub port: u16,
    /// Folder to start in; empty = the home folder.
    pub path: String,
    /// Private key file; empty = ssh's own choice (agent, config, default keys).
    pub identity: String,
    /// The password is kept in the system keyring (never in this file).
    pub save_password: bool,
}

impl SavedConnection {
    pub fn target(&self) -> Option<Target> {
        let host = self.host.trim();
        if host.is_empty() || host.starts_with('-') || host.contains(char::is_whitespace) {
            return None;
        }
        let user = self.user.trim();
        let identity = self.identity.trim();
        Some(Target {
            user: (!user.is_empty()).then(|| user.to_owned()),
            host: host.to_owned(),
            port: (self.port != 0).then_some(self.port),
            identity: (!identity.is_empty()).then(|| PathBuf::from(identity)),
        })
    }

    pub fn start_path(&self) -> Option<PathBuf> {
        let p = self.path.trim();
        (!p.is_empty()).then(|| PathBuf::from(p))
    }

    /// Text of the list: the name, else `user@host[:port]`.
    pub fn label(&self) -> String {
        let n = self.name.trim();
        if !n.is_empty() {
            return n.to_owned();
        }
        self.target().map_or_else(String::new, |t| t.display())
    }
}

/// Host aliases of an ssh config file (`Host` lines without wildcards or negations), in file
/// order and without duplicates. `Include` lines are not followed.
pub fn config_hosts(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line
            .strip_prefix("Host ")
            .or_else(|| line.strip_prefix("Host\t"))
            .or_else(|| line.strip_prefix("host "))
        else {
            continue;
        };
        for h in rest.split_whitespace() {
            if h.starts_with('#') {
                break;
            }
            if h.contains(['*', '?', '!']) || h.starts_with('-') {
                continue;
            }
            if !out.iter().any(|o| o == h) {
                out.push(h.to_owned());
            }
        }
    }
    out
}

/// Aliases from `~/.ssh/config` (empty when there is none).
pub fn user_config_hosts(home: &Path) -> Vec<String> {
    std::fs::read_to_string(home.join(".ssh").join("config"))
        .map(|t| config_hosts(&t))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_hosts_skip_patterns_and_duplicates() {
        let t = "Host *\n  User x\nHost web db # comment\n  HostName a\nhost web\nHost *.corp !bad ok\nHost\tlab\n";
        assert_eq!(config_hosts(t), ["web", "db", "ok", "lab"]);
    }

    #[test]
    fn saved_connection_makes_a_target() {
        let c = SavedConnection {
            host: " h ".into(),
            user: "bob".into(),
            port: 2200,
            path: "/srv".into(),
            ..Default::default()
        };
        let t = c.target().unwrap();
        assert_eq!(t.display(), "bob@h:2200");
        assert_eq!(c.start_path(), Some(PathBuf::from("/srv")));
        assert_eq!(c.label(), "bob@h:2200");
        assert!(SavedConnection::default().target().is_none());
        assert!(SavedConnection {
            host: "-oX=y".into(),
            ..Default::default()
        }
        .target()
        .is_none());
    }

    #[test]
    fn settings_round_trip_through_toml() {
        let c = SavedConnection {
            name: "NAS".into(),
            host: "nas".into(),
            ..Default::default()
        };
        #[derive(Serialize, Deserialize)]
        struct W {
            sftp_connections: Vec<SavedConnection>,
        }
        let s = toml::to_string(&W {
            sftp_connections: vec![c.clone()],
        })
        .unwrap();
        let back: W = toml::from_str(&s).unwrap();
        assert_eq!(back.sftp_connections, [c]);
    }
}
