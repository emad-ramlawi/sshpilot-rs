//! Command lines for the system `ssh`.
//!
//! Everything about a host (address, user, port, keys, jump hosts…) comes
//! from `~/.ssh/config`: we only ever pass the alias. The terminal and the
//! file manager share one SSH connection per host (OpenSSH multiplexing), so
//! a password typed in the terminal also unlocks the file manager.
//!
//! The shared connection runs in its own background ssh (`ControlPersist`),
//! not inside the first tab: otherwise closing that tab would cut every other
//! tab to the same host. It stays up 10 minutes after its last tab closes,
//! so reopening a tab is instant (no new login), and the app ends it right
//! away when it quits (`exit_args`). Keep-alives keep idle sessions through
//! NAT/firewall timeouts and notice a dead link within about two minutes.

use std::path::{Path, PathBuf};

/// Where an ssh session goes: a host from `~/.ssh/config`, or one typed in
/// a local terminal (`ssh root@203.0.113.7`) with the options that matter
/// for reaching it again.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Remote {
    /// The alias, or what was typed (`user@host`, `ssh://user@host:port`).
    pub destination: String,
    /// Options from the typed command that were kept (see `parse_command`).
    pub options: Vec<String>,
    /// Typed in a terminal: no tab of ours shares its login, so the file
    /// manager logs in itself and may have to ask for a password.
    pub typed: bool,
}

impl Remote {
    /// A `Host` from `~/.ssh/config`.
    pub fn host(alias: &str) -> Remote {
        Remote {
            destination: alias.to_owned(),
            options: Vec::new(),
            typed: false,
        }
    }
}

/// Private folder for the multiplexing sockets, or `None` without a safe
/// per-user runtime dir (sharing is then skipped rather than put in /tmp).
fn control_dir() -> Option<PathBuf> {
    crate::store::runtime_dir()
}

fn base_args() -> Vec<String> {
    let mut args = vec!["ssh".to_owned()];
    args.extend([
        "-o".into(),
        "ServerAliveInterval=30".into(),
        "-o".into(),
        "ServerAliveCountMax=4".into(),
    ]);
    if let Some(dir) = control_dir() {
        args.extend([
            "-o".into(),
            "ControlMaster=auto".into(),
            "-o".into(),
            format!("ControlPath={}/%C", dir.display()),
            "-o".into(),
            "ControlPersist=10m".into(),
        ]);
    }
    args
}

/// `ssh`, our options, then the remote's own, then `args`. Ours come first
/// so they win (for `-o`, ssh keeps the first value it is given).
fn args_for(remote: &Remote, args: &[&str]) -> Vec<String> {
    let mut all = base_args();
    all.extend(remote.options.iter().cloned());
    all.extend(args.iter().map(|a| (*a).to_owned()));
    all
}

/// Interactive login shell. It asks for passwords in the terminal.
pub fn terminal_args(remote: &Remote) -> Vec<String> {
    // `--` ends option parsing: the host can never be read as an option.
    let mut args = args_for(remote, &["--"]);
    args.push(remote.destination.clone());
    args
}

/// Interactive login shell that starts in `dir` on the host (Duplicate of a
/// tab whose remote folder is known). `cd` failing (folder gone) still
/// leaves a shell, in the home folder; the line works in sh, bash, zsh and
/// fish, which is what `$SHELL` runs it with.
pub fn terminal_args_in(remote: &Remote, dir: &str) -> Vec<String> {
    let Some(command) = shell_in(dir) else {
        return terminal_args(remote);
    };
    // A command turns off the tty; `-t` asks for one, as a login has.
    let mut args = args_for(remote, &["-t", "--"]);
    args.extend([remote.destination.clone(), command]);
    args
}

/// `'text'` for any shell, a `'` inside written `'\''` (sh) which fish
/// reads the same way.
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// The remote command for a login shell in `dir`, or `None` when there is
/// nothing to change (home folder) or `dir` is not a plain path.
fn shell_in(dir: &str) -> Option<String> {
    if dir.chars().any(char::is_control) {
        return None;
    }
    let target = match dir.strip_prefix('~') {
        None if dir.starts_with('/') => quote(dir),
        Some("" | "/") => return None,
        // `~` must stay outside the quotes to mean the home folder.
        Some(rest) => format!("~/{}", quote(rest.strip_prefix('/')?)),
        None => return None,
    };
    Some(format!("cd {target} 2>/dev/null; exec \"$SHELL\" -l"))
}

/// Lists the login shells this user has on the host from this computer, a
/// line each: seconds since the last key press, a space, the folder it is
/// in. Read from the system, so it works for any shell and prompt (on hosts
/// with /proc; others print nothing). It has no `'`, so it can be quoted
/// for any shell. A login shell leads its session (its PID is the session
/// ID), has a terminal, and got `SSH_CONNECTION` (client address first).
const LIST_SHELLS: &str = r#"me=${SSH_CONNECTION%% *}
[ -n "$me" ] || exit 0
for p in /proc/[0-9]*; do
  [ -O "$p" ] && read -r s < "$p/stat" || continue
  set -- ${s##*) }
  [ "$4" = "${p#/proc/}" ] && [ "$5" != 0 ] || continue
  tr "\000" "\n" < "$p/environ" | grep -q "^SSH_CONNECTION=$me " || continue
  used=$(stat -L -c %X "$p/fd/0") && dir=$(readlink "$p/cwd") || continue
  echo "$(($(date +%s) - used)) $dir"
done 2>/dev/null"#;

/// Run `LIST_SHELLS` on `remote`, over its shared connection if there is
/// one. Asks for a password only for a typed host (see `sftp_args`).
pub fn list_shells_args(remote: &Remote) -> Vec<String> {
    let batch = if remote.typed {
        "BatchMode=no"
    } else {
        "BatchMode=yes"
    };
    let mut args = args_for(
        remote,
        &["-T", "-o", batch, "-o", "ConnectTimeout=15", "--"],
    );
    args.extend([
        remote.destination.clone(),
        format!("exec sh -c {}", quote(LIST_SHELLS)),
    ]);
    args
}

/// From the output of `LIST_SHELLS`, the folder of the shell whose last key
/// press was closest to `idle` seconds ago: the one in the tab where the
/// user last typed then.
pub fn closest_shell(list: &str, idle: i64) -> Option<String> {
    list.lines()
        .filter_map(|line| {
            let (seconds, dir) = line.split_once(' ')?;
            let seconds: i64 = seconds.parse().ok()?;
            dir.starts_with('/')
                .then_some((seconds.abs_diff(idle), dir))
        })
        .min_by_key(|(off, _)| *off)
        .map(|(_, dir)| dir.to_owned())
}

/// The SFTP subsystem over stdin/stdout. For a config host it never
/// prompts: it reuses the terminal's connection, or logs in with a key or
/// agent. A typed host may ask (see `askpass`).
pub fn sftp_args(remote: &Remote) -> Vec<String> {
    let batch = if remote.typed {
        "BatchMode=no"
    } else {
        "BatchMode=yes"
    };
    let mut args = args_for(
        remote,
        &["-o", batch, "-o", "ConnectTimeout=15", "-s", "--"],
    );
    args.extend([remote.destination.clone(), "sftp".into()]);
    args
}

/// Close the shared connection to `remote`, if there is one. Tabs still
/// using it are cut, so this is only for when the app quits.
pub fn exit_args(remote: &Remote) -> Option<Vec<String>> {
    control_dir()?;
    let mut args = args_for(remote, &["-O", "exit", "--"]);
    args.push(remote.destination.clone());
    Some(args)
}

/// Tell the shared connection to `remote` to take no new sessions, so the
/// next login makes a fresh one; sessions already on it carry on.
pub fn stop_args(remote: &Remote) -> Option<Vec<String>> {
    control_dir()?;
    let mut args = args_for(remote, &["-O", "stop", "--"]);
    args.push(remote.destination.clone());
    Some(args)
}

/// ssh options that take a value (OpenSSH 10: `ssh -?`).
const WITH_VALUE: &str = "BbcDEeFIiJLlmOoPpQRSWw";
/// Flags kept from a typed command: IP version, compression, GSSAPI, no
/// agent forwarding. Others (forwarding, tty, background, verbose…) are
/// about that terminal session, not about reaching the host.
const KEPT_FLAGS: &str = "46CKka";
/// Options with a value that are kept: how to reach and log in to the host.
const KEPT_WITH_VALUE: &str = "BbcFIiJlmPp";
/// Options that mean this ssh is not a login session (a control command, a
/// query, printing its config or version, a stdio forward such as the one
/// ProxyJump runs).
const NOT_A_SESSION: &str = "GOQVW";
/// `-o` settings that are kept (lowercase): where the host is, how to log
/// in and check its key. Forwardings, remote commands, tty and multiplexing
/// settings are dropped.
const KEPT_SETTINGS: &[&str] = &[
    "addressfamily",
    "bindaddress",
    "bindinterface",
    "canonicaldomains",
    "canonicalizefallbacklocal",
    "canonicalizehostname",
    "canonicalizemaxdots",
    "canonicalizepermittedcnames",
    "casignaturealgorithms",
    "certificatefile",
    "checkhostip",
    "ciphers",
    "compression",
    "connectionattempts",
    "connecttimeout",
    "fingerprinthash",
    "globalknownhostsfile",
    "gssapiauthentication",
    "gssapidelegatecredentials",
    "hashknownhosts",
    "hostbasedacceptedalgorithms",
    "hostbasedauthentication",
    "hostkeyalgorithms",
    "hostkeyalias",
    "hostname",
    "identitiesonly",
    "identityagent",
    "identityfile",
    "ipqos",
    "kbdinteractiveauthentication",
    "kbdinteractivedevices",
    "kexalgorithms",
    "knownhostscommand",
    "macs",
    "numberofpasswordprompts",
    "passwordauthentication",
    "pkcs11provider",
    "port",
    "preferredauthentications",
    "proxycommand",
    "proxyjump",
    "proxyusefdpass",
    "pubkeyacceptedalgorithms",
    "pubkeyacceptedkeytypes",
    "pubkeyauthentication",
    "rekeylimit",
    "requiredrsasize",
    "securitykeyprovider",
    "stricthostkeychecking",
    "tag",
    "tcpkeepalive",
    "updatehostkeys",
    "user",
    "userknownhostsfile",
    "verifyhostkeydns",
];
/// Settings whose value is a file path (relative ones are made absolute).
const PATH_SETTINGS: &[&str] = &[
    "certificatefile",
    "globalknownhostsfile",
    "identityfile",
    "userknownhostsfile",
];

/// A path from the typed command, as seen from the folder ssh ran in.
fn absolute(path: &str, cwd: Option<&Path>) -> String {
    match cwd {
        // `~` and `%` tokens are ssh's to expand.
        Some(cwd) if !path.starts_with(['/', '~', '%']) => {
            cwd.join(path).to_string_lossy().into_owned()
        }
        _ => path.to_owned(),
    }
}

/// A kept `-o` setting as `Key=value`, with relative paths made absolute;
/// `None` for one that is dropped.
fn kept_setting(setting: &str, cwd: Option<&Path>) -> Option<String> {
    let setting = setting.trim();
    let (key, value) = setting.split_once(|c: char| c == '=' || c.is_whitespace())?;
    let value = value.trim_start_matches(|c: char| c == '=' || c.is_whitespace());
    let lower = key.to_ascii_lowercase();
    if !KEPT_SETTINGS.contains(&lower.as_str()) {
        return None;
    }
    let value = if PATH_SETTINGS.contains(&lower.as_str()) {
        value
            .split_whitespace()
            .map(|path| absolute(path, cwd))
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        value.to_owned()
    };
    Some(format!("{key}={value}"))
}

/// The session an `ssh` command line opens (`argv[0]` is the program), as a
/// remote the file manager can log in to, or `None` if it is not a login.
/// Options are read the way ssh reads them, including bundled ones (`-Cp22`)
/// and ones after the destination (`ssh host -p 22`); the command after the
/// destination is ignored. `cwd`, where ssh ran, places relative paths.
pub fn parse_command(argv: &[String], cwd: Option<&Path>) -> Option<Remote> {
    let mut options = Vec::new();
    let mut destination: Option<String> = None;
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--" {
            if destination.is_none() {
                destination = Some(args.next()?.clone());
            }
            break;
        }
        let Some(letters) = arg.strip_prefix('-').filter(|l| !l.is_empty()) else {
            if destination.is_some() {
                break; // The command to run there.
            }
            destination = Some(arg.clone());
            continue;
        };
        for (i, flag) in letters.char_indices() {
            if NOT_A_SESSION.contains(flag) {
                return None;
            }
            if !WITH_VALUE.contains(flag) {
                if KEPT_FLAGS.contains(flag) {
                    options.push(format!("-{flag}"));
                }
                continue;
            }
            // The value is the rest of this argument, or the next one.
            let rest = &letters[i + flag.len_utf8()..];
            let value = if rest.is_empty() {
                args.next()?.clone()
            } else {
                rest.to_owned()
            };
            if flag == 'o' {
                if let Some(setting) = kept_setting(&value, cwd) {
                    options.extend(["-o".to_owned(), setting]);
                }
            } else if KEPT_WITH_VALUE.contains(flag) {
                let value = if matches!(flag, 'i' | 'F') {
                    absolute(&value, cwd)
                } else {
                    value
                };
                options.extend([format!("-{flag}"), value]);
            }
            break;
        }
    }
    let destination = destination.filter(|d| !d.is_empty())?;
    Some(Remote {
        destination,
        options,
        typed: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(line: &str) -> Vec<String> {
        line.split(' ').map(str::to_owned).collect()
    }

    fn parse(line: &str) -> Option<Remote> {
        parse_command(&argv(line), Some(Path::new("/work")))
    }

    #[test]
    fn alias_always_follows_double_dash() {
        let web = Remote::host("web");
        let t = terminal_args(&web);
        assert_eq!(&t[t.len() - 2..], ["--", "web"]);
        let s = sftp_args(&web);
        assert_eq!(&s[s.len() - 3..], ["--", "web", "sftp"]);
        assert!(
            s.contains(&"BatchMode=yes".to_owned()),
            "config hosts never prompt"
        );
        if let Some(e) = exit_args(&web) {
            assert_eq!(&e[e.len() - 4..], ["-O", "exit", "--", "web"]);
        }
        if let Some(e) = stop_args(&web) {
            assert_eq!(&e[e.len() - 4..], ["-O", "stop", "--", "web"]);
        }
    }

    #[test]
    fn starts_the_remote_shell_in_a_folder() {
        assert_eq!(
            shell_in("/var/www").unwrap(),
            r#"cd '/var/www' 2>/dev/null; exec "$SHELL" -l"#
        );
        assert_eq!(
            shell_in("~/src/app").unwrap(),
            r#"cd ~/'src/app' 2>/dev/null; exec "$SHELL" -l"#
        );
        assert_eq!(
            shell_in("/it's here").unwrap(),
            r#"cd '/it'\''s here' 2>/dev/null; exec "$SHELL" -l"#
        );
        for nothing in ["~", "~/", "relative", "~other/x", "/a\nb", ""] {
            assert_eq!(shell_in(nothing), None, "{nothing:?}");
        }
        let web = Remote::host("web");
        let t = terminal_args_in(&web, "/srv");
        assert_eq!(
            &t[t.len() - 4..],
            [
                "-t",
                "--",
                "web",
                r#"cd '/srv' 2>/dev/null; exec "$SHELL" -l"#
            ]
        );
        assert_eq!(terminal_args_in(&web, "~"), terminal_args(&web));
    }

    #[test]
    fn picks_the_shell_last_used_when_the_tab_was() {
        let list = "3 /etc\nnoise\n120 /var/my files\n4000 /srv\n";
        for (idle, dir) in [(0, "/etc"), (118, "/var/my files"), (9999, "/srv")] {
            assert_eq!(closest_shell(list, idle).as_deref(), Some(dir));
        }
        assert_eq!(closest_shell("", 1), None);
        assert_eq!(closest_shell("Unknown command\n5 relative\n", 1), None);
        assert!(!LIST_SHELLS.contains('\''), "must quote in any shell");
    }

    #[test]
    fn reads_a_typed_login() {
        let r = parse("ssh root@203.0.113.7").unwrap();
        assert_eq!(r.destination, "root@203.0.113.7");
        assert!(r.options.is_empty() && r.typed);

        let r = parse("/usr/bin/ssh -p 2222 -i key -o StrictHostKeyChecking=no -L 8080:localhost:80 -v me@host uptime -x").unwrap();
        assert_eq!(r.destination, "me@host");
        assert_eq!(
            r.options,
            [
                "-p",
                "2222",
                "-i",
                "/work/key",
                "-o",
                "StrictHostKeyChecking=no"
            ]
        );

        // Bundled flags, a value stuck to its option, options after the host.
        let r = parse("ssh -Cp2222 -tt host -l admin -J jump.example top").unwrap();
        assert_eq!(r.destination, "host");
        assert_eq!(
            r.options,
            ["-C", "-p", "2222", "-l", "admin", "-J", "jump.example"]
        );

        // -o in both spellings; paths made absolute, `~` left to ssh.
        let r = parse("ssh -oIdentityFile=keys/a -o UserKnownHostsFile=~/kh -F cfg host").unwrap();
        assert_eq!(
            r.options,
            [
                "-o",
                "IdentityFile=/work/keys/a",
                "-o",
                "UserKnownHostsFile=~/kh",
                "-F",
                "/work/cfg"
            ]
        );
        let spaced = vec!["ssh".into(), "-o".into(), "Port 2200".into(), "host".into()];
        assert_eq!(
            parse_command(&spaced, None).unwrap().options,
            ["-o", "Port=2200"]
        );

        let r = parse("ssh -- host").unwrap();
        assert_eq!(r.destination, "host");
        let r = parse("ssh ssh://me@host:2200").unwrap();
        assert_eq!(r.destination, "ssh://me@host:2200");
    }

    #[test]
    fn drops_what_belongs_to_the_terminal_session() {
        let r = parse("ssh -A -X -N -f -R 9000:localhost:22 -D 1080 -S sock -E log -e ~ -w 0:0 -o RemoteCommand=top -o LocalForward=1 -o ControlPath=x -o ForwardAgent=yes host").unwrap();
        assert!(r.options.is_empty(), "{:?}", r.options);
    }

    #[test]
    fn ignores_ssh_that_is_not_a_login() {
        for line in [
            "ssh",
            "ssh -v",
            "ssh -W host:22 jump",
            "ssh -O check host",
            "ssh -G host",
            "ssh -V",
            "ssh -Q cipher",
            "ssh -p",
            "ssh --",
        ] {
            assert_eq!(parse(line), None, "{line}");
        }
    }

    #[test]
    fn typed_logins_keep_their_options_and_may_ask() {
        let r = parse("ssh -p 2222 me@host").unwrap();
        let t = terminal_args(&r);
        assert_eq!(&t[t.len() - 4..], ["-p", "2222", "--", "me@host"]);
        let s = sftp_args(&r);
        assert!(s.contains(&"BatchMode=no".to_owned()));
        let at = s.iter().position(|a| a == "2222").unwrap();
        assert_eq!(s[at - 1], "-p");
        assert_eq!(&s[s.len() - 3..], ["--", "me@host", "sftp"]);
        // Our multiplexing settings come first, so they win.
        let ours = s
            .iter()
            .position(|a| a.starts_with("ServerAliveInterval"))
            .unwrap();
        assert!(ours < at);
    }
}
