mod askpass;
mod desktop;
mod dialogs;
mod files;
mod sidebar;
mod ssh;
mod store;
mod terminal;

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::OnceLock;

use adw::prelude::*;
use gtk::{gdk, gio, glib};

use store::{Host, Layout};

const APP_ID: &str = "io.github.emad_ramlawi.SshPilotRs";

const CSS: &str = "
row.drop-before { box-shadow: inset 0 2px @accent_color; }
row.drop-after { box-shadow: inset 0 -2px @accent_color; }
row.drop-into { background-color: alpha(@accent_color, 0.2); }

.terminal-card { background-color: #000000; border-radius: 12px; }

/* File manager cards, as in sshPilot. */
.pane-bar { padding: 6px; }
.file-header { padding: 10px 18px 4px 46px; }
.file-list { background-color: transparent; }
.terminal-card vte-terminal { padding: 6px 8px; }

/* Connections, spaced like sshPilot: roomy one-line rows, rounded selection. */
.connections > row { border-radius: 8px; }
.connections > row.host { padding: 8px 10px; margin-top: 2px; margin-bottom: 2px; }
.connections > row.group { padding: 8px 10px; margin-top: 4px; }
";

/// One background runtime for SSH/SFTP I/O; the UI stays on the GTK thread.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

/// Run `work` in the background, then `done` with its result on the GTK thread.
pub fn spawn<T: Send + 'static>(
    work: impl Future<Output = anyhow::Result<T>> + Send + 'static,
    done: impl FnOnce(anyhow::Result<T>) + 'static,
) {
    let handle = runtime().spawn(work);
    glib::spawn_future_local(async move {
        done(handle.await.unwrap_or_else(|e| Err(anyhow::anyhow!(e))));
    });
}

pub struct App {
    pub layout: RefCell<Layout>,
    /// Hosts from ~/.ssh/config, by alias (the sidebar order is the layout's).
    pub hosts: RefCell<HashMap<String, Host>>,
    pub path: PathBuf,
    pub config_path: PathBuf,
    /// Watched files and folders of the ssh config (it can `Include` others).
    watched: RefCell<(Vec<PathBuf>, Vec<gio::FileMonitor>)>,
    /// Hosts a tab was opened to, whose shared connection to close on quit.
    pub connected: RefCell<BTreeSet<ssh::Remote>>,
    /// Files tabs and the host each one shows (for Duplicate).
    remotes: RefCell<Vec<(glib::WeakRef<gtk::Widget>, ssh::Remote)>>,
    /// Local terminals and the process ID of their shell.
    pub local_shells: RefCell<Vec<(glib::WeakRef<vte4::Terminal>, i32)>>,
    /// Terminals and when something was last typed in each.
    pub last_input: RefCell<Vec<(glib::WeakRef<vte4::Terminal>, std::time::SystemTime)>>,
    pub window: adw::ApplicationWindow,
    pub list: gtk::ListBox,
    pub rows: RefCell<Vec<sidebar::RowKind>>,
    pub tabs: adw::TabView,
    pub toasts: adw::ToastOverlay,
    /// Terminal text size, shown between the zoom buttons.
    pub zoom_label: gtk::Label,
    /// The tab whose right-click menu is open.
    menu_page: RefCell<Option<adw::TabPage>>,
    /// Where that menu's Open Files goes, found when the menu opened.
    menu_files: RefCell<Option<ssh::Remote>>,
}

impl App {
    pub fn toast(&self, message: &str) {
        // Plain text: messages can quote file names, which may contain `<` or `&`.
        self.toasts.add_toast(
            adw::Toast::builder()
                .title(message)
                .use_markup(false)
                .build(),
        );
    }

    pub fn host(&self, alias: &str) -> Option<Host> {
        self.hosts.borrow().get(alias).cloned()
    }

    /// Apply a change to the layout, save it and redraw the sidebar.
    pub fn commit(self: &Rc<Self>, change: impl FnOnce(&mut Layout) -> anyhow::Result<()>) {
        let result = change(&mut self.layout.borrow_mut());
        if let Err(e) = result.and_then(|()| self.layout.borrow().save(&self.path)) {
            self.toast(&e.to_string());
        }
        sidebar::rebuild(self);
    }

    /// Re-read ~/.ssh/config (and what it includes) and fit the layout to it.
    pub fn reload_config(self: &Rc<Self>) {
        let config = store::load_ssh_config(&self.config_path);
        self.watch(config.watch);
        let hosts = config.hosts;
        let changed = self.layout.borrow_mut().reconcile(&hosts);
        *self.hosts.borrow_mut() = hosts.into_iter().map(|h| (h.alias.clone(), h)).collect();
        if changed {
            self.commit(|_| Ok(()));
        } else {
            sidebar::rebuild(self);
        }
    }

    /// Reload whenever one of `paths` (config files, or folders an `Include`
    /// pattern reads) changes.
    fn watch(self: &Rc<Self>, paths: Vec<PathBuf>) {
        if self.watched.borrow().0 == paths {
            return;
        }
        let monitors = paths
            .iter()
            .filter_map(|path| {
                let monitor = gio::File::for_path(path)
                    .monitor(
                        gio::FileMonitorFlags::WATCH_MOVES,
                        None::<&gio::Cancellable>,
                    )
                    .ok()?;
                let app = Rc::downgrade(self);
                monitor.connect_changed(move |_, _, _, event| {
                    use gio::FileMonitorEvent as E;
                    if matches!(
                        event,
                        E::ChangesDoneHint
                            | E::Created
                            | E::Deleted
                            | E::Renamed
                            | E::MovedIn
                            | E::MovedOut
                    ) && let Some(app) = app.upgrade()
                    {
                        app.reload_config();
                    }
                });
                Some(monitor)
            })
            .collect();
        *self.watched.borrow_mut() = (paths, monitors);
    }

    /// Note that a tab was opened to `alias`.
    pub fn connected_to(&self, remote: &ssh::Remote) {
        self.connected.borrow_mut().insert(remote.clone());
    }

    /// Note which host the tab showing `child` is for.
    pub fn remember_remote(&self, child: &impl IsA<gtk::Widget>, remote: ssh::Remote) {
        let mut remotes = self.remotes.borrow_mut();
        remotes.retain(|(widget, _)| widget.upgrade().is_some());
        remotes.push((child.upcast_ref::<gtk::Widget>().downgrade(), remote));
    }

    /// The host of an ssh or files tab (`None` for a local terminal).
    pub fn remote_of(&self, page: &adw::TabPage) -> Option<ssh::Remote> {
        let child = page.child();
        self.remotes
            .borrow()
            .iter()
            .find(|(widget, _)| widget.upgrade().as_ref() == Some(&child))
            .map(|(_, remote)| remote.clone())
    }

    /// The host `page` is connected to: an ssh or files tab's own, or the
    /// ssh login running in a local terminal (typed there). Open Files and
    /// Duplicate go there.
    fn files_target(&self, page: &adw::TabPage) -> Option<ssh::Remote> {
        self.remote_of(page)
            .or_else(|| terminal::foreground_ssh(self, page))
    }

    /// Close the shared connections the tabs used, so no ssh outlives the app.
    fn close_connections(&self) {
        let children: Vec<_> = self
            .connected
            .take()
            .iter()
            .filter_map(ssh::exit_args)
            .filter_map(|args| {
                std::process::Command::new(&args[0])
                    .args(&args[1..])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .ok()
            })
            .collect();
        for mut child in children {
            let _ = child.wait();
        }
    }
}

/// The tabs' right-click menu: Duplicate, Open Files, Close.
fn tab_menu(app: &Rc<App>) {
    let menu = gio::Menu::new();
    let open = gio::Menu::new();
    open.append(Some("Duplicate"), Some("win.tab-duplicate"));
    open.append(Some("Re-connect"), Some("win.tab-reconnect"));
    open.append(Some("Open Files"), Some("win.tab-files"));
    menu.append_section(None, &open);
    let close = gio::Menu::new();
    close.append(Some("Close"), Some("win.tab-close"));
    menu.append_section(None, &close);
    app.tabs.set_menu_model(Some(&menu));

    // The tab the menu is for, and its host ("" for a local terminal).
    let target = |app: &App| {
        let page = app.menu_page.borrow().clone()?;
        let host = page.keyword().map(|k| k.to_string()).unwrap_or_default();
        Some((page, host))
    };
    let duplicate = gio::SimpleAction::new("tab-duplicate", None);
    duplicate.connect_activate(glib::clone!(
        #[strong]
        app,
        move |_, _| {
            let Some((page, _)) = target(&app) else {
                return;
            };
            let remote = app.files_target(&page);
            match (terminal::terminal_in(&page).is_some(), remote) {
                // A files tab: another one to its host.
                (false, Some(remote)) => files::open(&app, remote),
                (false, None) => {}
                // An ssh tab, or a local one running ssh: log in there too.
                (true, Some(remote)) => {
                    terminal::duplicate_remote(&app, &page, remote);
                }
                // A local shell: another one, in the folder it is in now.
                (true, None) => terminal::open_local_in(&app, terminal::working_dir(&app, &page)),
            }
        }
    ));
    let reconnect = gio::SimpleAction::new("tab-reconnect", None);
    reconnect.connect_activate(glib::clone!(
        #[strong]
        app,
        move |_, _| {
            if let Some((page, _)) = target(&app) {
                terminal::reconnect(&app, &page);
            }
        }
    ));
    let open_files = gio::SimpleAction::new("tab-files", None);
    open_files.connect_activate(glib::clone!(
        #[strong]
        app,
        move |_, _| {
            let remote = app.menu_files.borrow().clone();
            if let Some(remote) = remote {
                files::open(&app, remote);
            }
        }
    ));
    let close_tab = gio::SimpleAction::new("tab-close", None);
    close_tab.connect_activate(glib::clone!(
        #[strong]
        app,
        move |_, _| {
            if let Some((page, _)) = target(&app) {
                app.tabs.close_page(&page);
            }
        }
    ));
    app.tabs.connect_setup_menu(glib::clone!(
        #[strong]
        app,
        #[weak]
        open_files,
        #[weak]
        reconnect,
        move |_, page| {
            *app.menu_page.borrow_mut() = page.cloned();
            // A local terminal has a server to browse only while an ssh
            // login runs in it.
            let files = page.and_then(|p| app.files_target(p));
            open_files.set_enabled(files.is_some());
            *app.menu_files.borrow_mut() = files;
            // Re-connect: ssh terminal tabs (files tabs reconnect by themselves).
            let ssh_terminal = page
                .is_some_and(|p| terminal::terminal_in(p).is_some() && app.remote_of(p).is_some());
            reconnect.set_enabled(ssh_terminal);
        }
    ));
    for action in [&duplicate, &reconnect, &open_files, &close_tab] {
        app.window.add_action(action);
    }
}

/// The title-bar button layout (`icon:minimize,maximize,close`: start side,
/// then end side) without the window icon, if the icon is on the start side;
/// `None` if it is not there.
fn without_start_icon(layout: &str) -> Option<String> {
    let (start, end) = layout.split_once(':').unwrap_or((layout, ""));
    let items: Vec<&str> = start.split(',').filter(|item| !item.is_empty()).collect();
    if !items.contains(&"icon") {
        return None;
    }
    let rest: Vec<&str> = items.into_iter().filter(|item| *item != "icon").collect();
    Some(format!("{}:{end}", rest.join(",")))
}

/// A button showing the app icon that opens a local terminal.
fn corner_button() -> gtk::Button {
    let image = gtk::Image::from_icon_name(APP_ID);
    image.set_pixel_size(20);
    gtk::Button::builder()
        .child(&image)
        .tooltip_text("New Local Terminal (Ctrl+Shift+T)")
        .action_name("win.local-terminal")
        .css_classes(["flat"])
        .build()
}

/// Where the window icon would be drawn, and the corner buttons replacing it.
#[derive(Clone)]
struct Corners {
    split: adw::OverlaySplitView,
    sidebar_header: adw::HeaderBar,
    start_controls: gtk::WindowControls,
    corner: gtk::Button,
    content_corner: gtk::Button,
}

impl Corners {
    /// If the desktop puts the window icon in the top-left corner, show the
    /// app's own corner button there instead (in whichever header is on the
    /// left); otherwise leave the title buttons as they are.
    fn refresh(&self) {
        let layout = gtk::Settings::default()
            .and_then(|settings| settings.gtk_decoration_layout())
            .map(|layout| layout.to_string())
            .unwrap_or_default();
        let stripped = without_start_icon(&layout);
        // `None` lets them follow the desktop's layout again.
        self.sidebar_header
            .set_decoration_layout(stripped.as_deref());
        self.start_controls
            .set_decoration_layout(stripped.as_deref());
        self.corner.set_visible(stripped.is_some());
        self.content_corner
            .set_visible(stripped.is_some() && !self.split.shows_sidebar());
    }
}

fn build(application: &adw::Application) {
    // One window: a second launch only raises it (two would overwrite each
    // other's layout file).
    if let Some(window) = application.active_window() {
        window.present();
        return;
    }
    let provider = gtk::CssProvider::new();
    provider.load_from_string(CSS);
    gtk::style_context_add_provider_for_display(
        &gdk::Display::default().expect("display"),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );

    let path = Layout::default_path();
    let (layout, load_error) = match Layout::load(&path) {
        Ok(layout) => (layout, None),
        Err(e) => {
            // Keep the unreadable file: the next save would overwrite it.
            let backup = path.with_extension("json.broken");
            let note = match std::fs::rename(&path, &backup) {
                Ok(()) => format!("{e}. It was kept as {}", backup.display()),
                Err(_) => e.to_string(),
            };
            (Layout::default(), Some(note))
        }
    };

    let window = adw::ApplicationWindow::builder()
        .application(application)
        .title("SSH Pilot RS")
        .default_width(1100)
        .default_height(700)
        // Start maximized; the default size is for when it is restored.
        .maximized(true)
        .build();

    // Sidebar: connection list with a single "+" menu.
    let list = gtk::ListBox::new();
    list.add_css_class("navigation-sidebar");
    list.add_css_class("connections");
    list.set_activate_on_single_click(false);
    let add_menu = gio::Menu::new();
    add_menu.append(Some("New Connection"), Some("win.new-connection"));
    add_menu.append(Some("New Group"), Some("win.new-group"));
    add_menu.append(Some("New Local Terminal"), Some("win.local-terminal"));
    let add_button = gtk::MenuButton::builder()
        .icon_name("list-add-symbolic")
        .tooltip_text("Add")
        .menu_model(&add_menu)
        .build();
    let sidebar_header = adw::HeaderBar::new();
    sidebar_header.set_title_widget(Some(&adw::WindowTitle::new("SSH Pilot RS", "")));
    // The app icon in the top-left corner opens a local terminal (it takes
    // the place of the window icon; see `refresh_corner`).
    let corner = corner_button();
    sidebar_header.pack_start(&corner);
    sidebar_header.pack_start(&add_button);
    let hide_sidebar = gtk::Button::builder()
        .icon_name("pan-start-symbolic")
        .tooltip_text("Hide Connections (F9)")
        .action_name("win.toggle-sidebar")
        .build();
    sidebar_header.pack_end(&hide_sidebar);
    let sidebar_view = adw::ToolbarView::new();
    sidebar_view.add_top_bar(&sidebar_header);
    sidebar_view.set_content(Some(
        &gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&list)
            .vexpand(true)
            .build(),
    ));

    // Content: tabs, or a hint when nothing is open.
    let tabs = adw::TabView::new();
    let tab_bar = adw::TabBar::new();
    tab_bar.set_view(Some(&tabs));
    // Show the tab even when only one connection is open.
    tab_bar.set_autohide(false);
    let empty = adw::StatusPage::builder()
        .icon_name("network-server-symbolic")
        .title("No Open Connections")
        .description("Hosts come from ~/.ssh/config.\nDouble-click one to open a terminal; right-click it for files.")
        .build();
    let stack = gtk::Stack::new();
    stack.add_named(&empty, Some("empty"));
    stack.add_named(&tabs, Some("tabs"));
    // Terminal text size: [-] [100%] [+]
    let zoom_label = gtk::Label::new(None);
    zoom_label.set_width_chars(5);
    zoom_label.add_css_class("caption");
    let zoom_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    for (icon, tooltip, action) in [
        ("zoom-out-symbolic", "Smaller Text (Ctrl+−)", "win.zoom-out"),
        ("", "Default Text Size (Ctrl+0)", "win.zoom-reset"),
        ("zoom-in-symbolic", "Larger Text (Ctrl++)", "win.zoom-in"),
    ] {
        let button = gtk::Button::builder()
            .tooltip_text(tooltip)
            .action_name(action)
            .css_classes(["flat"])
            .build();
        if icon.is_empty() {
            button.set_child(Some(&zoom_label));
        } else {
            button.set_icon_name(icon);
        }
        zoom_box.append(&button);
    }
    // Brings the connections panel back; only shown while it is hidden.
    let show_sidebar = gtk::Button::builder()
        .icon_name("pan-end-symbolic")
        .tooltip_text("Show Connections (F9)")
        .action_name("win.toggle-sidebar")
        .css_classes(["flat"])
        .build();
    // Its popover needs the app, so it is set once that exists.
    let font_button = gtk::MenuButton::builder()
        .icon_name("preferences-desktop-font-symbolic")
        .tooltip_text("Terminal Font")
        .css_classes(["flat"])
        .build();
    // The title row, laid out like sshPilot's: tabs fill it from the left at
    // their natural width, between the window buttons.
    tab_bar.set_hexpand(true);
    tab_bar.set_expand_tabs(false);
    tab_bar.add_css_class("inline");
    let start_controls = gtk::WindowControls::new(gtk::PackType::Start);
    let header_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    header_row.add_css_class("toolbar");
    header_row.set_size_request(-1, 46);
    header_row.append(&start_controls);
    // The same corner button, for when the connections panel is folded away.
    let content_corner = corner_button();
    header_row.append(&content_corner);
    header_row.append(&show_sidebar);
    header_row.append(&tab_bar);
    header_row.append(&font_button);
    header_row.append(&zoom_box);
    header_row.append(&gtk::WindowControls::new(gtk::PackType::End));
    let content_header = gtk::WindowHandle::builder().child(&header_row).build();
    let content_view = adw::ToolbarView::new();
    content_view.add_top_bar(&content_header);
    content_view.set_content(Some(&stack));
    tabs.connect_n_pages_notify(glib::clone!(
        #[weak]
        stack,
        #[weak]
        tab_bar,
        move |tabs| {
            let open = tabs.n_pages() > 0;
            stack.set_visible_child_name(if open { "tabs" } else { "empty" });
            tab_bar.set_visible(open);
        }
    ));
    tab_bar.set_visible(false);

    let split = adw::OverlaySplitView::new();
    split.set_sidebar(Some(&sidebar_view));
    split.set_content(Some(&content_view));
    split.set_min_sidebar_width(270.0);
    split.set_max_sidebar_width(400.0);
    split.set_sidebar_width_fraction(0.28);
    let sidebar_hidden = layout.sidebar_hidden;
    split.set_show_sidebar(!sidebar_hidden);
    show_sidebar.set_visible(sidebar_hidden);
    start_controls.set_visible(sidebar_hidden);
    let corners = Corners {
        split: split.clone(),
        sidebar_header: sidebar_header.clone(),
        start_controls: start_controls.clone(),
        corner,
        content_corner,
    };
    corners.refresh();
    // With the panel shown, its own header has the start-side window buttons.
    split.connect_show_sidebar_notify(glib::clone!(
        #[weak]
        show_sidebar,
        #[weak]
        start_controls,
        #[strong]
        corners,
        move |split| {
            show_sidebar.set_visible(!split.shows_sidebar());
            start_controls.set_visible(!split.shows_sidebar());
            corners.refresh();
        }
    ));
    // Follow changes to the title-bar button layout while running.
    if let Some(settings) = gtk::Settings::default() {
        settings.connect_gtk_decoration_layout_notify(move |_| corners.refresh());
    }

    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&split));
    window.set_content(Some(&toasts));

    let app = Rc::new(App {
        layout: RefCell::new(layout),
        hosts: RefCell::default(),
        path,
        config_path: store::ssh_config_path(),
        watched: RefCell::default(),
        connected: RefCell::default(),
        remotes: RefCell::default(),
        local_shells: RefCell::default(),
        last_input: RefCell::default(),
        window: window.clone(),
        list,
        rows: RefCell::new(Vec::new()),
        tabs,
        toasts,
        zoom_label,
        menu_page: RefCell::default(),
        menu_files: RefCell::default(),
    });
    terminal::show_zoom(&app);

    let new_connection = gio::SimpleAction::new("new-connection", None);
    new_connection.connect_activate(glib::clone!(
        #[strong]
        app,
        move |_, _| dialogs::new_host(&app)
    ));
    let new_group = gio::SimpleAction::new("new-group", None);
    new_group.connect_activate(glib::clone!(
        #[strong]
        app,
        move |_, _| dialogs::new_group(&app)
    ));
    let local_terminal = gio::SimpleAction::new("local-terminal", None);
    local_terminal.connect_activate(glib::clone!(
        #[strong]
        app,
        move |_, _| terminal::open_local(&app)
    ));
    window.add_action(&new_connection);
    window.add_action(&new_group);
    window.add_action(&local_terminal);
    tab_menu(&app);
    let toggle_sidebar = gio::SimpleAction::new("toggle-sidebar", None);
    toggle_sidebar.connect_activate(glib::clone!(
        #[strong]
        app,
        #[weak]
        split,
        move |_, _| {
            let hidden = split.shows_sidebar();
            split.set_show_sidebar(!hidden);
            // Remembered for the next launch.
            app.layout.borrow_mut().sidebar_hidden = hidden;
            if let Err(e) = app.layout.borrow().save(&app.path) {
                app.toast(&e.to_string());
            }
        }
    ));
    window.add_action(&toggle_sidebar);
    font_button.set_popover(Some(&terminal::font_popover(&app)));
    application.set_accels_for_action("win.toggle-sidebar", &["F9"]);
    let fullscreen = gio::SimpleAction::new("fullscreen", None);
    fullscreen.connect_activate(glib::clone!(
        #[weak]
        window,
        move |_, _| window.set_fullscreened(!window.is_fullscreen())
    ));
    window.add_action(&fullscreen);
    application.set_accels_for_action("win.fullscreen", &["F11"]);
    for (name, larger) in [
        ("zoom-in", Some(true)),
        ("zoom-out", Some(false)),
        ("zoom-reset", None),
    ] {
        let zoom = gio::SimpleAction::new(name, None);
        zoom.connect_activate(glib::clone!(
            #[strong]
            app,
            move |_, _| terminal::zoom(&app, larger)
        ));
        window.add_action(&zoom);
    }
    application.set_accels_for_action(
        "win.zoom-in",
        &["<Ctrl>plus", "<Ctrl>equal", "<Ctrl>KP_Add"],
    );
    application.set_accels_for_action("win.zoom-out", &["<Ctrl>minus", "<Ctrl>KP_Subtract"]);
    application.set_accels_for_action("win.zoom-reset", &["<Ctrl>0", "<Ctrl>KP_0"]);
    application.set_accels_for_action("win.new-connection", &["<Ctrl>n"]);
    application.set_accels_for_action("win.local-terminal", &["<Ctrl><Shift>t"]);

    sidebar::setup(&app);
    app.reload_config();
    application.connect_shutdown(glib::clone!(
        #[strong]
        app,
        move |_| app.close_connections()
    ));
    if let Some(error) = load_error {
        app.toast(&error);
    }
    window.present();
    // Start with a local terminal, ready to type in.
    terminal::open_local(&app);
}

const USAGE: &str = "\
Usage: sshpilot-rs [OPTION]

  (none)        Open the app
  --install     Add the app menu entry and icon for this user
                (~/.local/share), starting this binary
  --uninstall   Remove them
  --version     Show the version
";

fn main() -> glib::ExitCode {
    // Started by ssh to ask a login question (see `askpass`).
    if std::env::var_os(askpass::ENV).is_some() {
        return askpass::run();
    }
    let done = |result: anyhow::Result<()>| match result {
        Ok(()) => glib::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sshpilot-rs: {e:#}");
            glib::ExitCode::FAILURE
        }
    };
    match std::env::args().nth(1).as_deref() {
        Some("--install") => return done(desktop::install()),
        Some("--uninstall") => return done(desktop::uninstall()),
        Some("--version" | "-V") => {
            println!("sshpilot-rs {}", env!("CARGO_PKG_VERSION"));
            return glib::ExitCode::SUCCESS;
        }
        Some("--help" | "-h") => {
            print!("{USAGE}");
            return glib::ExitCode::SUCCESS;
        }
        Some(other) => {
            eprint!("sshpilot-rs: unknown option {other}\n\n{USAGE}");
            return glib::ExitCode::FAILURE;
        }
        None => {}
    }
    let application = adw::Application::builder().application_id(APP_ID).build();
    // The installed icon (see scripts/install.sh), for X11 window lists.
    application.connect_startup(|_| {
        desktop::provide_icon();
        gtk::Window::set_default_icon_name(APP_ID);
    });
    application.connect_activate(build);
    application.run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_the_window_icon_out_of_the_start_side() {
        assert_eq!(
            without_start_icon("icon:minimize,maximize,close").as_deref(),
            Some(":minimize,maximize,close")
        );
        assert_eq!(
            without_start_icon("close,icon:menu").as_deref(),
            Some("close:menu")
        );
        assert_eq!(without_start_icon("icon").as_deref(), Some(":"));
        // No icon, or the icon on the end side: left alone.
        assert_eq!(without_start_icon(":minimize,maximize,close"), None);
        assert_eq!(without_start_icon("close:icon"), None);
        assert_eq!(without_start_icon(""), None);
    }
}
