//! The command line under the panes: `cd` changes the active pane, anything else
//! runs in a terminal emulator window. Pure parsing and argv building live here
//! (unit tested); only [`run_in_terminal`] spawns a process.

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::external::{on_path, split_command, TERMINALS};

/// What a typed command line means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandLine {
    /// Blank input.
    Empty,
    /// `cd` or `cd <dir>`; the directory is empty for a bare `cd` (go home).
    Cd(String),
    /// Anything else: run through `sh -c` in a terminal.
    Shell(String),
}

/// Classify a command line. `cd` accepts one optional argument, which may be
/// quoted or backslash-escaped; `cd -x` or extra arguments are left to the shell.
pub fn parse_command(line: &str) -> CommandLine {
    let t = line.trim();
    if t.is_empty() {
        return CommandLine::Empty;
    }
    if t == "cd" {
        return CommandLine::Cd(String::new());
    }
    if let Some(rest) = t.strip_prefix("cd") {
        if rest.starts_with(char::is_whitespace) {
            let arg = rest.trim();
            if arg.is_empty() {
                return CommandLine::Cd(String::new());
            }
            if let Some(mut parts) = split_command(arg) {
                if parts.len() == 1 && !parts[0].starts_with('-') {
                    return CommandLine::Cd(parts.remove(0));
                }
            }
        }
    }
    CommandLine::Shell(t.to_string())
}

/// The script given to `sh -c`. When `status_file` is set the command's exit code is
/// written there as soon as the command ends. With `keep_open` the terminal then waits
/// for Enter, so short output can be read. The script exits with the command's code.
pub fn shell_script(cmd: &str, keep_open: bool, status_file: Option<&Path>) -> String {
    if !keep_open && status_file.is_none() {
        return cmd.to_string();
    }
    // a subshell, so `exit N` (or a syntax error) in the command still reaches the code below
    // `trap :` (a handler, not "ignore"): Ctrl-C in the terminal signals the whole foreground
    // process group, and this wrapper must survive it to record the code (130). The subshell
    // resets handled traps, so the command itself is still interrupted.
    let mut s = format!("trap : INT\n(\n{cmd}\n)\nrc=$?\n");
    if let Some(f) = status_file {
        s.push_str(&format!(
            "printf '%s' \"$rc\" > {}\n",
            sh_quote(&f.to_string_lossy())
        ));
    }
    if keep_open {
        s.push_str(
            "printf '\\n[process exited with code %s - press Enter to close]' \"$rc\"\nread _\n",
        );
    }
    s.push_str("exit \"$rc\"");
    s
}

/// Single-quote `s` for a POSIX shell.
pub fn quote_arg(s: &str) -> String {
    sh_quote(s)
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Full argv to run `cmd` in a terminal. `custom` is a user-configured terminal
/// prefix including its "execute" flag (e.g. `xterm -e`); otherwise the first
/// installed emulator of the known list is used. `installed` answers "is this
/// program on PATH".
pub fn terminal_argv(
    cmd: &str,
    custom: Option<&str>,
    keep_open: bool,
    status_file: Option<&Path>,
    installed: &dyn Fn(&str) -> bool,
) -> io::Result<Vec<String>> {
    let script = shell_script(cmd, keep_open, status_file);
    let tail = ["sh".to_string(), "-c".to_string(), script];
    if let Some(c) = custom.map(str::trim).filter(|c| !c.is_empty()) {
        let mut argv = split_command(c).filter(|a| !a.is_empty()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the terminal setting is not valid",
            )
        })?;
        argv.extend(tail);
        return Ok(argv);
    }
    for (term, flags) in TERMINALS {
        if installed(term) {
            let mut argv = vec![(*term).to_string()];
            argv.extend(flags.iter().map(|f| (*f).to_string()));
            argv.extend(tail);
            return Ok(argv);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no terminal emulator found (set one under Settings > Integration)",
    ))
}

/// How a command started by [`run_in_terminal`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finished {
    /// The command ran to the end with this exit code (128+n: killed by signal n).
    Exit(i32),
    /// The terminal went away before the command reported an exit code.
    TerminalClosed,
}

/// Terminals that hand the window to a server process and return at once, so their
/// own exit says nothing about the command. Symlinks such as the Debian
/// `x-terminal-emulator` alternative are resolved first.
fn forks_into_server(program: &str) -> bool {
    let resolved = resolve_program(program);
    let base = resolved
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program);
    matches!(
        base,
        "gnome-terminal" | "gnome-terminal.wrapper" | "kgx" | "gnome-console"
    )
}

/// Path of `program` (searching `PATH`), with symlinks resolved when possible.
fn resolve_program(program: &str) -> std::path::PathBuf {
    let found = if program.contains('/') {
        Some(std::path::PathBuf::from(program))
    } else {
        std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|d| d.join(program))
                .find(|p| p.is_file())
        })
    };
    found.map_or_else(
        || std::path::PathBuf::from(program),
        |p| std::fs::canonicalize(&p).unwrap_or(p),
    )
}

fn status_path() -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    std::env::temp_dir().join(format!(
        "turtlegit-cmd-{}-{}.status",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}

/// Give up waiting for an exit code after this long.
const WATCH_LIMIT: Duration = Duration::from_secs(12 * 3600);
const WATCH_STEP: Duration = Duration::from_millis(250);

/// Run `cmd` in a terminal window with `cwd` as working directory. `on_done` is
/// called once, from a background thread, when the command has ended.
pub fn run_in_terminal(
    cmd: &str,
    cwd: &Path,
    custom: Option<&str>,
    keep_open: bool,
    on_done: impl FnOnce(Finished) + Send + 'static,
) -> io::Result<()> {
    let status = status_path();
    let _ = std::fs::remove_file(&status);
    let argv = terminal_argv(cmd, custom, keep_open, Some(&status), &on_path)?;
    let forking = forks_into_server(&argv[0]);
    let mut child = spawn_in(&argv, cwd)?;
    std::thread::spawn(move || {
        let started = Instant::now();
        let mut child_gone: Option<Instant> = None;
        let outcome = loop {
            if let Some(code) = read_status(&status) {
                break Finished::Exit(code);
            }
            if child_gone.is_none() && matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                child_gone = Some(Instant::now());
            }
            if let Some(t) = child_gone {
                // a normal terminal that ended without reporting: closed by the user
                if !forking && t.elapsed() > Duration::from_secs(1) {
                    break Finished::TerminalClosed;
                }
            }
            if started.elapsed() > WATCH_LIMIT {
                break Finished::TerminalClosed;
            }
            std::thread::sleep(WATCH_STEP);
        };
        let _ = std::fs::remove_file(&status);
        on_done(outcome);
    });
    Ok(())
}

/// Exit code written by the shell wrapper, once the file is complete.
fn read_status(path: &Path) -> Option<i32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn spawn_in(argv: &[String], cwd: &Path) -> io::Result<std::process::Child> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty command"))?;
    std::process::Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("`{program}` was not found"),
                )
            } else {
                e
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_command_lines() {
        assert_eq!(parse_command("   "), CommandLine::Empty);
        assert_eq!(parse_command("cd"), CommandLine::Cd(String::new()));
        assert_eq!(parse_command("cd /"), CommandLine::Cd("/".into()));
        assert_eq!(
            parse_command("  cd   ~/x y "),
            CommandLine::Shell("cd   ~/x y".into())
        );
        assert_eq!(
            parse_command("cd \"my dir\""),
            CommandLine::Cd("my dir".into())
        );
        assert_eq!(
            parse_command("cd my\\ dir"),
            CommandLine::Cd("my dir".into())
        );
        assert_eq!(
            parse_command("ping 192.168.0.1"),
            CommandLine::Shell("ping 192.168.0.1".into())
        );
        // not `cd` at all
        assert_eq!(
            parse_command("cdrecord x"),
            CommandLine::Shell("cdrecord x".into())
        );
        assert_eq!(
            parse_command("cd -P /x"),
            CommandLine::Shell("cd -P /x".into())
        );
        assert_eq!(parse_command("cd a b"), CommandLine::Shell("cd a b".into()));
    }

    #[test]
    fn script_waits_only_when_asked() {
        assert_eq!(shell_script("ls", false, None), "ls");
        let s = shell_script("ls", true, None);
        assert!(
            s.starts_with("trap : INT\n(\nls\n)\n")
                && s.contains("read _")
                && s.ends_with("exit \"$rc\"")
        );
        // the exit code is recorded before the terminal waits for Enter
        let s = shell_script("ls", true, Some(Path::new("/tmp/it's.status")));
        let (rec, wait) = (s.find("printf '%s'").unwrap(), s.find("read _").unwrap());
        assert!(rec < wait);
        assert!(s.contains("'/tmp/it'\\''s.status'"));
    }

    #[test]
    fn picks_the_first_installed_terminal() {
        let only = |name: &'static str| move |p: &str| p == name;
        let a = terminal_argv("ping x", None, false, None, &only("konsole")).unwrap();
        assert_eq!(a, ["konsole", "-e", "sh", "-c", "ping x"]);
        let b = terminal_argv("ping x", None, false, None, &only("gnome-terminal")).unwrap();
        assert_eq!(b, ["gnome-terminal", "--", "sh", "-c", "ping x"]);
        // earlier entries win
        let both = |p: &str| p == "xterm" || p == "x-terminal-emulator";
        assert_eq!(
            terminal_argv("a", None, false, None, &both).unwrap()[0],
            "x-terminal-emulator"
        );
        let err = terminal_argv("a", None, false, None, &|_| false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn custom_terminal_wins_and_is_validated() {
        let a = terminal_argv("top", Some("  xterm -hold -e "), false, None, &|_| false).unwrap();
        assert_eq!(a, ["xterm", "-hold", "-e", "sh", "-c", "top"]);
        assert!(terminal_argv("top", Some("xterm \"-e"), false, None, &|_| true).is_err());
        // blank setting = auto-detect
        assert_eq!(
            terminal_argv("top", Some("  "), false, None, &|p| p == "xterm").unwrap()[0],
            "xterm"
        );
    }

    fn run_plain(cmd: &str, keep_open: bool) -> Finished {
        // `env sh -c <script>` stands in for a terminal: no window, same script
        let (tx, rx) = std::sync::mpsc::channel();
        run_in_terminal(
            cmd,
            &std::env::temp_dir(),
            Some("env"),
            keep_open,
            move |f| {
                let _ = tx.send(f);
            },
        )
        .unwrap();
        rx.recv_timeout(Duration::from_secs(10))
            .expect("on_done not called")
    }

    #[test]
    fn reports_the_exit_code() {
        assert_eq!(run_plain("true", false), Finished::Exit(0));
        assert_eq!(run_plain("exit 3", false), Finished::Exit(3));
        assert_eq!(run_plain("sleep 0.3; exit 7", false), Finished::Exit(7));
        assert_eq!(run_plain("kill -9 $$", false), Finished::TerminalClosed);
    }

    #[test]
    fn interrupting_the_command_still_reports() {
        // SIGINT to the wrapper itself (what Ctrl-C does to the whole process group)
        // must not stop it from recording the code; the inner `sh` dies of the signal.
        assert_eq!(
            run_plain("sh -c 'kill -INT $$'", false),
            Finished::Exit(130)
        );
        let (tx, rx) = std::sync::mpsc::channel();
        // the wrapper is `env sh -c`, so $PPID of the subshell command is the test; instead
        // signal the wrapper through its own pid ($$ is the wrapper's pid in a subshell)
        run_in_terminal(
            "kill -INT $$; sleep 0.5; exit 9",
            &std::env::temp_dir(),
            Some("env"),
            false,
            move |f| {
                let _ = tx.send(f);
            },
        )
        .unwrap();
        // the wrapper survives and still reports once the command is over
        let f = rx.recv_timeout(Duration::from_secs(10)).expect("no report");
        assert!(matches!(f, Finished::Exit(_)), "{f:?}");
    }

    #[test]
    fn status_file_is_cleaned_up() {
        let before = status_path();
        run_plain("true", false);
        // the next path differs (counter) and nothing is left behind for the finished run
        assert_ne!(before, status_path());
        assert!(!before.exists());
    }

    #[test]
    fn missing_terminal_is_an_error_not_a_hang() {
        let e = run_in_terminal(
            "true",
            Path::new("/"),
            Some("/nonexistent/term -e"),
            false,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }
}
