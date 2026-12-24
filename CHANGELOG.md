# Changelog

## 0.3.0

- **Duplicate finds the remote folder on any Linux server.** 0.2.9 only knew it when the server's shell announced it (in the window title or a directory report), so with a plain prompt, such as root's on Debian, the copy started in the home folder. Now the app asks the server which folder your shell is in, over the shared connection, so the shell and prompt no longer matter. With several logins to one server, it picks the one last typed in when the tab was. If the server can't tell (not Linux), it falls back to what the shell announced, then to the home folder.
- Duplicating a tab where you typed `ssh` yourself: if the server wants a password, the app's login dialog asks for it, and the new tab shares that login.
- Fixed: in such a tab, a folder announced by the local shell could be taken for the server's.

## 0.2.9

- **Duplicate keeps the remote folder.** Duplicating an SSH tab (or a local tab running a typed `ssh`) starts the new login in the folder the remote shell is in, when the terminal knows it: from the shell's directory report (OSC 7, sent by fish) or a bash-style title like `user@host: /var/www` (the default prompts of Debian, Ubuntu and Fedora). It runs `cd '<folder>'; exec "$SHELL" -l` there, so a folder that is gone just gives the home folder.
- Dependencies updated: `serde` 1.0.230 (1.0.229 was yanked), `tokio` 1.54.2, `jiff` 1.1.1, `mio`, `indexmap` and others; two fewer packages in the build.
- CI: the security audit tries up to three times, so a failed download of the advisory database no longer fails the run; a real advisory still does.

## 0.2.8

- **Duplicate follows a typed `ssh`.** Duplicating a local tab that runs an ssh login you typed opens a new SSH tab to that host, with the same options; Re-connect and Open Files work there too. If the server wants a password, the new tab asks in the terminal. Further duplicates and Open Files from it share its connection (no new login), and if Files was already open for that host, the new tab joins that connection instead.
- A plain local tab still duplicates as a local shell in the same folder.

## 0.2.7

- **Open Files for hosts you `ssh` to by hand.** While a local terminal runs an ssh login you typed (`ssh root@203.0.113.7`), its tab menu offers Open Files for that host; no `~/.ssh/config` entry needed. Detected from the tab's foreground process, so it works in any shell. The file manager logs in with the same connection options (an allowlist: port, user, keys, jump hosts, known-hosts settings…; forwardings and remote commands are left out). If the login needs a password, passphrase or code, a small dialog asks for it (OpenSSH's `SSH_ASKPASS`); nothing is stored. More Files tabs to that host share the first one's connection.

## 0.2.6

- Security: `serde_json` 1.0.154 → 1.0.157 for RUSTSEC-2026-0649 and RUSTSEC-2026-0650. The app only parses its own config files (`layout.json`, and sshPilot's `config.json` for the font), so the practical risk was low. Also replaces `pin-project-lite` 0.2.18, which was yanked.
- Dependencies updated: `jiff` 1.1 (dates, used by the SFTP library), `memchr`, `signal-hook-registry`. `target-lexicon` stays at 0.13.5: a build-time helper of the GTK bindings pins that exact version, and it isn't part of the app.

## 0.2.5

- **Re-connect** in the tab menu (under Duplicate): logs in again in the same SSH tab, keeping what it shows. For when the server rebooted or the connection froze: it starts a fresh connection rather than reusing a frozen shared one, and other tabs to the host keep theirs.
- Dependencies updated, including `russh-sftp` 4 (the SFTP library; same speed or a little faster in tests, and about 15 fewer packages in the build) and the GTK bindings. Building from source needs Rust 1.92, which the GTK bindings already required; 1.88 was listed before by mistake.

## 0.2.4

**Faster**
- Large configs: with 10,000 hosts, reloading `~/.ssh/config` and redrawing the sidebar takes about 0.4–0.5 s instead of 1.1–1.6 s (host lookups, duplicate checks and layout matching no longer rescan every host). No difference you'd notice at a few hundred hosts.
- Folder listings sort about 4–5× faster (31 → 7 ms for 20,000 files).

**Security**
- The private runtime folder (connection-sharing sockets, icon copies) is used only if `$XDG_RUNTIME_DIR` is really private: owned by you, `0700`, not a symlink. Before, a shared one such as `/tmp` let another user plant a symlink the app would follow, or a fake ssh control socket.
- Release workflow: actions pinned to exact commits; only the publish job can write to the repository.

## 0.2.3

- A tab closes when its session ends (`exit`, <kbd>Ctrl</kbd>+<kbd>D</kbd>). If `ssh` itself fails (can't connect, login refused, connection lost), the tab stays open with the error.
- Duplicating a local terminal starts the copy in the folder the original is in (any shell, no setup).

## 0.2.2

- Clicking the app icon in the top-left corner opens a new local terminal (when your desktop shows the window icon there, as KDE does by default).

## 0.2.1

- Starts maximized; <kbd>F11</kbd> switches full screen on and off.

## 0.2.0

Faster, steadier for long sessions, and the look of sshPilot.

**New**
- File manager with your files and the server's side by side: Name / Size / Modified columns, color file-type icons, Upload and Download buttons, a hidden-files toggle, and a progress bar with speed.
- Terminal font picker (monospace fonts, applied as you choose) and text size (− / + or <kbd>Ctrl</kbd>+<kbd>+</kbd> / <kbd>-</kbd> / <kbd>0</kbd>), both remembered.
- Local terminals: one opens at launch, more with <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>T</kbd>. They run your login shell (bash, zsh, fish, …), even right after `chsh`.
- Copy and paste with <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>C</kbd> / <kbd>V</kbd>.
- Tab right-click menu: Duplicate, Open Files, Close.
- The connections panel folds away (arrow or <kbd>F9</kbd>) and stays that way.
- Hosts from files that `~/.ssh/config` `Include`s.
- `sshpilot-rs --install` adds the menu entry and icon (needed for the right icon on Wayland); `--uninstall`, `--version`.
- Looks like sshPilot: white on black with the Tango palette, tabs in the title bar, roomy sidebar with color folder and server icons.

**Faster**
- Uploads about 12× faster on a 20 ms link (5 → 66 MB/s): writes fill OpenSSH's channel window.
- Tabs to one host share a login that stays up 10 minutes after the last tab closes, so reopening is instant.

**Fixed**
- Closing a tab no longer cuts the other tabs to the same host.
- Long idle sessions: keep-alives hold them open, and the file manager reconnects by itself after a drop.
- A second launch raises the open window instead of starting another that overwrote the same layout file.
- An unreadable `layout.json` is kept as `layout.json.broken` instead of being overwritten.
- Uploads can never replace a remote file (exclusive create); failed transfers leave no partial file.
- Double-clicking a symlinked file downloads it; rename and delete act on the folder that was listed.

**Releases** are now plain executables with a `.sha256` next to each, instead of tarballs.

## 0.1.0

First release: your `~/.ssh/config` hosts in groups you sort by hand, terminal tabs running the system `ssh`, and an SFTP file manager that reuses the terminal's login.
