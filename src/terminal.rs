//! Terminal tabs: the system `ssh` to a host, or a local shell.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, gio, glib, pango};
use vte4::prelude::*;

use crate::{App, ssh, store};

/// A terminal running `ssh` to `alias`.
pub fn open(app: &Rc<App>, alias: &str) {
    open_remote(app, ssh::Remote::host(alias));
}

/// A terminal running `ssh` to `remote`: a config host, or one typed in a
/// local terminal (Duplicate of that tab), with the options it was typed with.
pub fn open_remote(app: &Rc<App>, remote: ssh::Remote) {
    open_remote_in(app, remote, None);
}

/// Like `open_remote`, starting in folder `dir` on the host when known.
pub fn open_remote_in(app: &Rc<App>, remote: ssh::Remote, dir: Option<String>) {
    app.connected_to(&remote);
    let args = match &dir {
        Some(dir) => ssh::terminal_args_in(&remote, dir),
        None => ssh::terminal_args(&remote),
    };
    let name = remote.destination.clone();
    let page = add_tab(
        app,
        &args,
        None,
        &name,
        &name,
        "utilities-terminal-symbolic",
    );
    // Duplicate, Re-connect and Open Files go to the same host, the same way.
    app.remember_remote(&page.child(), remote);
}

/// Log in to the ssh tab's host again in the same tab, keeping what it
/// shows: for a session that dropped, froze or ended (say the server
/// rebooted). The host's shared connection may be frozen too, so it is told
/// to take no new sessions first (`ssh -O stop`): this login gets a fresh
/// connection, and other tabs still on the old one keep it.
pub fn reconnect(app: &Rc<App>, page: &adw::TabPage) {
    let Some(remote) = app.remote_of(page) else {
        return;
    };
    let Some(terminal) = terminal_in(page) else {
        return;
    };
    terminal.feed(format!("\r\n[Reconnecting to {}…]\r\n", remote.destination).as_bytes());
    let stop = ssh::stop_args(&remote);
    let app = app.clone();
    crate::spawn(
        async move {
            if let Some(args) = stop {
                let stopped = tokio::process::Command::new(&args[0])
                    .args(&args[1..])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .status();
                // Fails at once when no shared connection is left.
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), stopped).await;
            }
            Ok(())
        },
        move |_: anyhow::Result<()>| {
            app.connected_to(&remote);
            spawn_in(&app, &terminal, &ssh::terminal_args(&remote), None, false);
            terminal.grab_focus();
        },
    );
}

/// A terminal running the user's shell in their home folder.
pub fn open_local(app: &Rc<App>) {
    open_local_in(app, None);
}

/// A terminal running the user's shell in `dir`, else the home folder.
pub fn open_local_in(app: &Rc<App>, dir: Option<PathBuf>) {
    let home = store::home_dir();
    let dir = dir.filter(|dir| dir.to_str().is_some()).unwrap_or(home);
    let page = add_tab(
        app,
        &[user_shell()],
        dir.to_str(),
        "",
        "Local",
        "computer-symbolic",
    );
    // Show the title the shell sets (fish does by default; bash and zsh
    // through their prompt settings), like other terminals do.
    if let Some(terminal) = terminal_in(&page) {
        terminal.connect_window_title_changed(glib::clone!(
            #[weak]
            page,
            move |terminal| {
                let title = terminal.window_title().filter(|t| !t.trim().is_empty());
                page.set_title(title.as_deref().unwrap_or("Local"));
            }
        ));
    }
}

/// The user's shell (bash, zsh, fish, …): the login shell from the user
/// database, which follows `chsh` right away, else `$SHELL` (which only
/// changes at the next login), else bash, else sh. A shell that is no longer
/// installed is skipped.
fn user_shell() -> String {
    pick_shell(
        [
            login_shell(),
            std::env::var("SHELL").ok(),
            Some("/bin/bash".to_owned()),
        ],
        is_executable,
    )
    .unwrap_or_else(|| "/bin/sh".to_owned())
}

/// The shell field of this user's `passwd` entry (also for LDAP or
/// systemd-homed users, through `getent`).
fn login_shell() -> Option<String> {
    let uid = store::my_uid()?;
    let output = std::process::Command::new("getent")
        .args(["passwd", &uid.to_string()])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    // name:password:uid:gid:gecos:home:shell
    let line = String::from_utf8(output.stdout).ok()?;
    line.trim_end().rsplit(':').next().map(str::to_owned)
}

/// The folder the local shell in `page` is in now, read from the system
/// (works in any shell, no setup), if that folder still exists.
pub fn working_dir(app: &App, page: &adw::TabPage) -> Option<PathBuf> {
    let pid = local_shell(app, page)?;
    // A folder deleted since reads as "/path (deleted)", which is not a folder.
    let dir = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
    dir.is_dir().then_some(dir)
}

/// Duplicate of a terminal logged in to `remote`: a new login that starts in
/// the folder the shell in `page` is in. The host is asked where that is,
/// over the shared connection; if it cannot tell (not Linux, no login), what
/// the terminal was told is used, else the home folder. For a typed host
/// this is also the login the new tab then shares, so a password is asked
/// for once, in our dialog.
pub fn duplicate_remote(app: &Rc<App>, page: &adw::TabPage, remote: ssh::Remote) {
    let reported = reported_dir(app, page);
    let used = terminal_in(page).and_then(|terminal| {
        let inputs = app.last_input.borrow();
        let of_tab =
            |(t, _): &&(glib::WeakRef<vte4::Terminal>, _)| t.upgrade().as_ref() == Some(&terminal);
        inputs.iter().find(of_tab).map(|(_, at)| *at)
    });
    let args = ssh::list_shells_args(&remote);
    let typed = remote.typed;
    let app = app.clone();
    crate::spawn(
        async move {
            let mut command = tokio::process::Command::new(&args[0]);
            command
                .args(&args[1..])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            let mut limit = 8;
            if typed {
                crate::askpass::answer_for(&mut command, &std::env::current_exe()?);
                limit = crate::files::LOGIN_TIMEOUT_SECS;
            }
            let limit = std::time::Duration::from_secs(limit);
            let output = tokio::time::timeout(limit, command.output()).await??;
            // Measured now, as the host just did: a login may take a while.
            let idle = used
                .and_then(|at| at.elapsed().ok())
                .map_or(0, |idle| idle.as_secs() as i64);
            let list = String::from_utf8_lossy(&output.stdout);
            Ok(ssh::closest_shell(&list, idle))
        },
        move |dir| {
            let dir = dir.ok().flatten().or(reported);
            open_remote_in(&app, remote, dir);
        },
    );
}

/// The folder the remote shell in `page` is in, as far as its terminal was
/// told: a bash-style title `user@host: path`, else the shell's directory
/// report (OSC 7, sent by fish and others). In a local tab that runs ssh,
/// what the local shell said before is not taken for the server's.
fn reported_dir(app: &App, page: &adw::TabPage) -> Option<String> {
    let terminal = terminal_in(page)?;
    let local = app.remote_of(page).is_none();
    let here = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let short = |host: &str| host.trim().split('.').next().map(str::to_owned);
    let from_here = |host: &str| local && short(host) == short(&here);
    let title = terminal.window_title();
    if let Some((host, dir)) = title.as_deref().and_then(dir_from_title)
        && !from_here(&host)
    {
        return Some(dir);
    }
    let (host, dir) = dir_from_uri(&terminal.current_directory_uri()?)?;
    (!from_here(&host)).then_some(dir)
}

/// The host and path in a title such as `root@web1: /var/www` or `me@web:~/app`.
fn dir_from_title(title: &str) -> Option<(String, String)> {
    let (user, rest) = title.split_once('@')?;
    let (host, path) = rest.split_once(':')?;
    let path = path.strip_prefix(' ').unwrap_or(path);
    let word = |s: &str| !s.is_empty() && !s.contains(char::is_whitespace);
    let plain = !path.chars().any(char::is_control);
    (word(user) && word(host) && plain && path.starts_with(['/', '~']))
        .then(|| (host.to_owned(), path.to_owned()))
}

/// The host and path of a directory report, `file://host/path` with `%xx`
/// escapes.
fn dir_from_uri(uri: &str) -> Option<(String, String)> {
    let rest = uri.strip_prefix("file://")?;
    let slash = rest.find('/')?;
    let (host, path) = rest.split_at(slash);
    let mut bytes = Vec::with_capacity(path.len());
    let mut chars = path.bytes();
    while let Some(b) = chars.next() {
        if b == b'%' {
            let hex = [chars.next()?, chars.next()?];
            bytes.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
        } else {
            bytes.push(b);
        }
    }
    let path = String::from_utf8(bytes).ok()?;
    (!path.chars().any(char::is_control)).then(|| (host.to_owned(), path))
}

/// The process ID of the shell in local terminal `page`.
fn local_shell(app: &App, page: &adw::TabPage) -> Option<i32> {
    let terminal = terminal_in(page)?;
    app.local_shells
        .borrow()
        .iter()
        .find(|(shell, _)| shell.upgrade().as_ref() == Some(&terminal))
        .map(|(_, pid)| *pid)
}

/// The fields of `/proc/<pid>/stat` that place a process in a terminal.
#[derive(Debug, PartialEq)]
struct ProcStat {
    name: String,
    ppid: i32,
    group: i32,
    session: i32,
    /// The terminal's foreground process group.
    foreground: i32,
}

/// Read `/proc/<pid>/stat` text. The name is in parentheses and may itself
/// contain spaces and parentheses, so fields are counted after the last `)`.
fn parse_stat(text: &str) -> Option<ProcStat> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let name = text.get(open + 1..close)?.to_owned();
    // state ppid pgrp session tty_nr tpgid …
    let fields: Vec<&str> = text.get(close + 1..)?.split_whitespace().collect();
    let field = |i: usize| fields.get(i)?.parse().ok();
    Some(ProcStat {
        name,
        ppid: field(1)?,
        group: field(2)?,
        session: field(3)?,
        foreground: field(5)?,
    })
}

fn proc_stat(pid: i32) -> Option<ProcStat> {
    parse_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// The ssh login running in the foreground of local terminal `page`, if any
/// (say `ssh root@203.0.113.7`, typed there), so its files can be opened.
/// Read from the system like `working_dir`, so any shell works. Only an ssh
/// of ours, in this tab's session and in its foreground job, is considered.
pub fn foreground_ssh(app: &App, page: &adw::TabPage) -> Option<ssh::Remote> {
    let shell = local_shell(app, page)?;
    // The shell leads the tab's session, so the session ID is its PID.
    let foreground = proc_stat(shell)?.foreground;
    let uid = store::my_uid()?;
    let in_job: Vec<(i32, ProcStat)> = std::fs::read_dir("/proc")
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let pid: i32 = entry.file_name().to_str()?.parse().ok()?;
            let stat = proc_stat(pid)?;
            let ours = std::fs::metadata(entry.path()).ok()?.uid() == uid;
            (ours && stat.session == shell && stat.group == foreground).then_some((pid, stat))
        })
        .collect();
    let is_ssh = |pid: i32| in_job.iter().any(|(p, s)| *p == pid && s.name == "ssh");
    // The outermost ssh of the job: a ProxyJump runs another one under it.
    let (pid, _) = in_job
        .iter()
        .find(|(pid, stat)| is_ssh(*pid) && !is_ssh(stat.ppid))?;
    let argv: Vec<String> = std::fs::read(format!("/proc/{pid}/cmdline"))
        .ok()?
        .split(|b| *b == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok();
    ssh::parse_command(&argv, cwd.as_deref())
}

/// Whether an ssh tab whose `ssh` ended with wait `status` closes by itself:
/// yes when the remote session ended (`exit`, Ctrl+D, with whatever exit code
/// the remote shell passes back), no when ssh itself failed (255: could not
/// connect, login refused, connection lost) or was killed, so the error
/// stays readable.
fn ssh_session_finished(status: i32) -> bool {
    let exited = status & 0x7f == 0;
    exited && (status >> 8) & 0xff != 255
}

fn pick_shell(
    candidates: impl IntoIterator<Item = Option<String>>,
    usable: impl Fn(&Path) -> bool,
) -> Option<String> {
    candidates.into_iter().flatten().find(|shell| {
        let path = Path::new(shell);
        // `nologin` and `false` are for accounts that must not get a shell.
        let blocked = matches!(
            path.file_name().and_then(|n| n.to_str()),
            Some("nologin" | "false")
        );
        path.is_absolute() && !blocked && usable(path)
    })
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Start `argv` in `terminal`. Starting a new one in a terminal whose
/// program still runs hangs that one up (its pty is replaced), so it ends.
fn spawn_in(
    app: &Rc<App>,
    terminal: &vte4::Terminal,
    argv: &[String],
    dir: Option<&str>,
    local: bool,
) {
    let program = argv[0].clone();
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    let weak_app = Rc::downgrade(app);
    terminal.spawn_async(
        vte4::PtyFlags::DEFAULT,
        dir,
        &argv,
        &[],
        glib::SpawnFlags::SEARCH_PATH,
        || {},
        -1,
        None::<&gio::Cancellable>,
        glib::clone!(
            #[weak]
            terminal,
            move |result| match result {
                // Remember a local shell, so Duplicate can start in its folder.
                Ok(pid) if local => {
                    if let Some(app) = weak_app.upgrade() {
                        let mut shells = app.local_shells.borrow_mut();
                        shells.retain(|(shell, _)| shell.upgrade().is_some());
                        shells.push((terminal.downgrade(), pid.0));
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    terminal.feed(format!("Could not start {program}: {e}\r\n").as_bytes());
                }
            }
        ),
    );
}

/// `host` is the alias for ssh tabs, empty for a local shell.
fn add_tab(
    app: &Rc<App>,
    argv: &[String],
    dir: Option<&str>,
    host: &str,
    title: &str,
    icon: &str,
) -> adw::TabPage {
    let terminal = vte4::Terminal::new();
    terminal.set_vexpand(true);
    terminal.set_hexpand(true);
    terminal.set_scrollback_lines(10_000);
    terminal.set_font_scale(font_scale(app));
    apply_look(app, &terminal);
    add_shortcuts(&terminal);

    // When it was last typed in tells which login on the host is this tab's.
    let mut inputs = app.last_input.borrow_mut();
    inputs.retain(|(t, _)| t.upgrade().is_some());
    inputs.push((terminal.downgrade(), std::time::SystemTime::now()));
    drop(inputs);
    let weak_app = Rc::downgrade(app);
    terminal.connect_commit(move |terminal, _, _| {
        if let Some(app) = weak_app.upgrade() {
            for (t, at) in app.last_input.borrow_mut().iter_mut() {
                if t.upgrade().as_ref() == Some(terminal) {
                    *at = std::time::SystemTime::now();
                }
            }
        }
    });

    let local = host.is_empty();
    spawn_in(app, &terminal, argv, dir, local);

    // A rounded black card with a scrollbar, as in sshPilot.
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&terminal)
        .build();
    let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
    card.add_css_class("terminal-card");
    card.set_overflow(gtk::Overflow::Hidden);
    card.set_margin_start(6);
    card.set_margin_end(6);
    card.set_margin_bottom(6);
    card.append(&scroller);
    let page = app.tabs.append(&card);
    page.set_title(title);
    // Which host the tab is for (the tab menu duplicates it).
    page.set_keyword(host);
    page.set_icon(Some(&gio::ThemedIcon::new(icon)));
    app.tabs.set_selected_page(&page);
    terminal.grab_focus();

    // When the session ends, close the tab, unless ssh failed: then its
    // error stays on screen.
    let weak_app = Rc::downgrade(app);
    terminal.connect_child_exited(glib::clone!(
        #[weak]
        page,
        move |terminal, status| {
            let Some(app) = weak_app.upgrade() else {
                return;
            };
            app.local_shells
                .borrow_mut()
                .retain(|(shell, _)| shell.upgrade().is_some_and(|shell| &shell != terminal));
            if !local && !ssh_session_finished(status) {
                terminal.feed(
                    b"\r\n[ssh stopped with the error above. Close this tab, or duplicate it to try again.]\r\n",
                );
                return;
            }
            // After the signal, not inside it: closing destroys this terminal.
            glib::idle_add_local_once(move || {
                let open = (0..app.tabs.n_pages()).any(|i| app.tabs.nth_page(i) == page);
                if open {
                    app.tabs.close_page(&page);
                }
            });
        }
    ));
    page
}

/// The terminal shown in `page`, if it is a terminal tab.
pub fn terminal_in(page: &adw::TabPage) -> Option<vte4::Terminal> {
    page.child()
        .first_child()?
        .downcast::<gtk::ScrolledWindow>()
        .ok()?
        .child()?
        .downcast()
        .ok()
}

/// White on black with the Tango palette, as in GNOME Terminal (and the
/// default theme of sshPilot, which this app grew out of).
const FOREGROUND: &str = "#FFFFFF";
const BACKGROUND: &str = "#000000";
const PALETTE: [&str; 16] = [
    "#000000", "#CC0000", "#4E9A06", "#C4A000", "#3465A4", "#75507B", "#06989A", "#D3D7CF",
    "#555753", "#EF2929", "#8AE234", "#FCE94F", "#729FCF", "#AD7FA8", "#34E2E2", "#EEEEEC",
];

fn rgba(hex: &str) -> gdk::RGBA {
    gdk::RGBA::parse(hex).expect("valid color")
}

/// Colors and font. Selection colors stay unset, so VTE shows a selection
/// in reverse video and colored output stays readable while selected.
fn apply_look(app: &App, terminal: &vte4::Terminal) {
    let palette: Vec<gdk::RGBA> = PALETTE.iter().map(|hex| rgba(hex)).collect();
    let palette: Vec<&gdk::RGBA> = palette.iter().collect();
    let foreground = rgba(FOREGROUND);
    terminal.set_colors(Some(&foreground), Some(&rgba(BACKGROUND)), &palette);
    terminal.set_color_cursor(Some(&foreground));
    terminal.set_font(Some(&pango::FontDescription::from_string(&font(app))));
}

/// The chosen terminal font; until one is chosen, the one set in sshPilot
/// (read-only, for people coming from it), else "Monospace 12".
pub fn font(app: &App) -> String {
    if let Some(font) = &app.layout.borrow().terminal_font {
        return font.clone();
    }
    static DEFAULT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DEFAULT
        .get_or_init(|| sshpilot_font().unwrap_or_else(|| "Monospace 12".to_owned()))
        .clone()
}

fn sshpilot_font() -> Option<String> {
    let path = store::home_dir().join(".config/sshpilot/config.json");
    let config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let font = config.get("terminal")?.get("font")?.as_str()?.trim();
    (!font.is_empty() && !font.chars().any(char::is_control)).then(|| font.to_owned())
}

/// The terminal font picker: a monospace family and a size, applied to every
/// tab as they are picked.
pub fn font_popover(app: &Rc<App>) -> gtk::Popover {
    let current = pango::FontDescription::from_string(&font(app));
    let current_family = current
        .family()
        .map(|f| f.to_string())
        .unwrap_or_else(|| "Monospace".to_owned());
    let current_size = match current.size() {
        0 => 12.0,
        size => f64::from(size) / f64::from(pango::SCALE),
    };
    let mut families: Vec<String> = app
        .window
        .pango_context()
        .list_families()
        .iter()
        .filter(|family| family.is_monospace())
        .map(|family| family.name().to_string())
        .collect();
    if !families.contains(&current_family) {
        families.push(current_family.clone());
    }
    families.sort_by_key(|family| family.to_lowercase());
    families.dedup();

    let names: Vec<&str> = families.iter().map(String::as_str).collect();
    let family = gtk::DropDown::from_strings(&names);
    // Type to search the list.
    family.set_enable_search(true);
    family.set_expression(Some(gtk::PropertyExpression::new(
        gtk::StringObject::static_type(),
        None::<gtk::Expression>,
        "string",
    )));
    if let Some(index) = families.iter().position(|f| *f == current_family) {
        family.set_selected(index as u32);
    }
    let size = gtk::SpinButton::with_range(6.0, 48.0, 1.0);
    size.set_value(current_size.round());

    let size_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    size_row.append(
        &gtk::Label::builder()
            .label("Size")
            .xalign(0.0)
            .hexpand(true)
            .build(),
    );
    size_row.append(&size);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.set_margin_top(6);
    content.set_margin_bottom(6);
    content.set_margin_start(6);
    content.set_margin_end(6);
    content.append(
        &gtk::Label::builder()
            .label("Terminal Font")
            .xalign(0.0)
            .css_classes(["heading"])
            .build(),
    );
    content.append(&family);
    content.append(&size_row);

    let apply = Rc::new(glib::clone!(
        #[weak]
        app,
        #[weak]
        family,
        #[weak]
        size,
        move || {
            let Some(name) = family
                .selected_item()
                .and_downcast::<gtk::StringObject>()
                .map(|s| s.string())
            else {
                return;
            };
            set_font(&app, &format!("{name} {}", size.value_as_int()));
        }
    ));
    family.connect_selected_notify(glib::clone!(
        #[strong]
        apply,
        move |_| apply()
    ));
    size.connect_value_changed(move |_| apply());

    gtk::Popover::builder().child(&content).build()
}

/// Use `font` ("Hack 12") in every terminal, now and next time.
pub fn set_font(app: &App, font: &str) {
    app.layout.borrow_mut().terminal_font = Some(font.to_owned());
    if let Err(e) = app.layout.borrow().save(&app.path) {
        app.toast(&e.to_string());
    }
    let description = pango::FontDescription::from_string(font);
    for i in 0..app.tabs.n_pages() {
        if let Some(terminal) = terminal_in(&app.tabs.nth_page(i)) {
            terminal.set_font(Some(&description));
        }
    }
}

/// Text sizes the zoom buttons step through.
const SCALES: [f64; 13] = [
    0.5, 0.67, 0.8, 0.9, 1.0, 1.1, 1.2, 1.33, 1.5, 1.7, 2.0, 2.4, 3.0,
];

pub fn font_scale(app: &App) -> f64 {
    app.layout.borrow().font_scale.unwrap_or(1.0)
}

/// Make terminal text one step larger (`Some(true)`), smaller
/// (`Some(false)`) or the default size (`None`), in every tab.
pub fn zoom(app: &Rc<App>, larger: Option<bool>) {
    let now = font_scale(app);
    let scale = match larger {
        Some(true) => SCALES.iter().copied().find(|&s| s > now + 0.001),
        Some(false) => SCALES.iter().copied().rev().find(|&s| s < now - 0.001),
        None => Some(1.0),
    }
    .unwrap_or(now);
    app.layout.borrow_mut().font_scale = (scale != 1.0).then_some(scale);
    if let Err(e) = app.layout.borrow().save(&app.path) {
        app.toast(&e.to_string());
    }
    for i in 0..app.tabs.n_pages() {
        if let Some(terminal) = terminal_in(&app.tabs.nth_page(i)) {
            terminal.set_font_scale(scale);
        }
    }
    show_zoom(app);
}

/// Show the text size on the reset button.
pub fn show_zoom(app: &App) {
    app.zoom_label
        .set_label(&format!("{:.0}%", font_scale(app) * 100.0));
}

/// Copy and paste with Ctrl+Shift+C / Ctrl+Shift+V (VTE has no built-in keys;
/// plain Ctrl+C must still reach the remote program).
fn add_shortcuts(terminal: &vte4::Terminal) {
    let shortcuts = gtk::ShortcutController::new();
    let add = |trigger: &str, run: fn(&vte4::Terminal)| {
        shortcuts.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string(trigger),
            Some(gtk::CallbackAction::new(move |widget, _| {
                if let Some(terminal) = widget.downcast_ref::<vte4::Terminal>() {
                    run(terminal);
                }
                glib::Propagation::Stop
            })),
        ));
    };
    add("<Control><Shift>c", |t| {
        if t.has_selection() {
            t.copy_clipboard_format(vte4::Format::Text);
        }
    });
    add("<Control><Shift>v", |t| t.paste_clipboard());
    terminal.add_controller(shortcuts);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_remote_folder_from_title_or_report() {
        assert_eq!(
            dir_from_title("root@web1: /var/www"),
            Some(("web1".into(), "/var/www".into()))
        );
        assert_eq!(
            dir_from_title("me@web:~/app"),
            Some(("web".into(), "~/app".into()))
        );
        for other in [
            "~/S/sshpilot-rs - fish",
            "~: ssh -p 22 me@host - ssh",
            "me@host",
            "a b@host: /x",
            "me@host: relative",
        ] {
            assert_eq!(dir_from_title(other), None, "{other}");
        }
        assert_eq!(
            dir_from_uri("file://web1/home/me/My%20Files"),
            Some(("web1".into(), "/home/me/My Files".into()))
        );
        assert_eq!(
            dir_from_uri("file:///tmp"),
            Some((String::new(), "/tmp".into()))
        );
        for bad in [
            "http://x/y",
            "file://host",
            "file://h/a%0Ab",
            "file://h/%zz",
        ] {
            assert_eq!(dir_from_uri(bad), None, "{bad}");
        }
    }

    #[test]
    fn reads_proc_stat_with_odd_names() {
        let stat = "4242 (my (odd) ssh) S 77 4242 100 34816 4242 4194560 1 0 0 0";
        assert_eq!(
            parse_stat(stat),
            Some(ProcStat {
                name: "my (odd) ssh".into(),
                ppid: 77,
                group: 4242,
                session: 100,
                foreground: 4242,
            })
        );
        assert_eq!(parse_stat("garbage"), None);
        // This process: its own stat parses, with its real parent.
        let me = proc_stat(std::process::id() as i32).unwrap();
        assert!(me.ppid > 0 && me.session > 0);
    }

    #[test]
    fn ssh_tabs_close_unless_ssh_failed() {
        // Wait statuses: exit code in the second byte, signal in the low bits.
        assert!(ssh_session_finished(0), "exit");
        assert!(ssh_session_finished(1 << 8), "exit after a failed command");
        assert!(ssh_session_finished(130 << 8), "remote shell's own code");
        assert!(!ssh_session_finished(255 << 8), "ssh error");
        assert!(!ssh_session_finished(9), "killed");
    }

    #[test]
    fn picks_the_first_usable_shell() {
        let installed = |p: &Path| p != Path::new("/usr/bin/fish");
        // A shell that was uninstalled after `chsh` falls through to $SHELL.
        let shell = pick_shell(
            [Some("/usr/bin/fish".into()), Some("/usr/bin/zsh".into())],
            installed,
        );
        assert_eq!(shell.as_deref(), Some("/usr/bin/zsh"));
        for blocked in ["/usr/sbin/nologin", "/bin/false", "zsh"] {
            assert_eq!(
                pick_shell([Some(blocked.into())], |_| true),
                None,
                "{blocked}"
            );
        }
        let fallback = pick_shell([None, Some("/bin/bash".into())], |_| true);
        assert_eq!(fallback.as_deref(), Some("/bin/bash"));
    }

    #[test]
    fn finds_a_real_shell_here() {
        assert!(is_executable(Path::new("/bin/sh")));
        assert!(!is_executable(Path::new("/etc/passwd")));
        assert!(is_executable(Path::new(&user_shell())));
    }
}
