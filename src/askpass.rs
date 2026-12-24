//! The login dialog for hosts typed in a terminal: when the file manager logs
//! in to one, ssh asks its questions here (a password, a key's passphrase, a
//! one-time code, whether to trust a new host key). ssh runs this program
//! with the question as its argument and reads the answer from its output
//! (`SSH_ASKPASS`, set only for that ssh). Nothing is stored or logged.

use std::cell::RefCell;
use std::io::Write;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

/// Set in ssh's environment by the file manager, so this program knows that
/// ssh started it to ask a question.
pub const ENV: &str = "SSHPILOT_RS_ASKPASS";

/// Have the ssh that `command` starts ask through `program`, which is this
/// program, instead of a terminal.
pub fn answer_for(command: &mut tokio::process::Command, program: &std::path::Path) {
    command
        .env("SSH_ASKPASS", program)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env(ENV, "1");
}

/// What kind of answer ssh wants.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// Text, hidden while typed: a password, passphrase or code.
    Secret,
    /// "yes" or "no", written out: trusting a new host key.
    YesNo,
    /// OK or Cancel, as the exit status (`SSH_ASKPASS_PROMPT=confirm`).
    Confirm,
    /// Only a notice, such as "touch your security key"; ssh closes it when
    /// done (`SSH_ASKPASS_PROMPT=none`).
    Notice,
}

fn kind(prompt: &str, hint: Option<&str>) -> Kind {
    match hint {
        Some("confirm") => Kind::Confirm,
        Some("none") => Kind::Notice,
        _ if prompt.contains("(yes/no") => Kind::YesNo,
        _ => Kind::Secret,
    }
}

/// Ask ssh's question (`argv[1]`) and print the answer for it.
pub fn run() -> glib::ExitCode {
    let prompt = std::env::args().nth(1).unwrap_or_default();
    let kind = kind(&prompt, std::env::var("SSH_ASKPASS_PROMPT").ok().as_deref());
    // `Some` once answered; `None` if cancelled or closed.
    let answer: Rc<RefCell<Option<String>>> = Rc::default();
    // Its own instance: the app's window may be open in another process.
    let application = adw::Application::builder()
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    application.connect_startup(|_| {
        crate::desktop::provide_icon();
        gtk::Window::set_default_icon_name(crate::APP_ID);
    });
    application.connect_activate(glib::clone!(
        #[strong]
        answer,
        move |application| show(application, &prompt, kind, answer.clone())
    ));
    application.run_with_args::<&str>(&[]);

    match (kind, answer.take()) {
        (Kind::Secret | Kind::YesNo, Some(text)) => {
            let mut out = std::io::stdout();
            if writeln!(out, "{text}").and_then(|()| out.flush()).is_err() {
                return glib::ExitCode::FAILURE;
            }
            glib::ExitCode::SUCCESS
        }
        (Kind::Confirm | Kind::Notice, Some(_)) => glib::ExitCode::SUCCESS,
        (_, None) => glib::ExitCode::FAILURE,
    }
}

fn show(
    application: &adw::Application,
    prompt: &str,
    kind: Kind,
    answer: Rc<RefCell<Option<String>>>,
) {
    let window = adw::ApplicationWindow::builder()
        .application(application)
        .title("SSH Pilot RS")
        .default_width(440)
        .resizable(false)
        .build();
    // Plain text: prompts can come from the server (one-time codes), so they
    // are never read as markup.
    let question = gtk::Label::builder()
        .label(prompt.trim())
        .use_markup(false)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .max_width_chars(50)
        .xalign(0.0)
        .build();
    let entry = gtk::PasswordEntry::builder()
        .show_peek_icon(true)
        .activates_default(true)
        .hexpand(true)
        .build();
    let (cancel_label, ok_label) = match kind {
        Kind::Secret => ("Cancel", "Log In"),
        Kind::YesNo => ("No", "Yes"),
        Kind::Confirm => ("Cancel", "OK"),
        Kind::Notice => ("", "OK"),
    };
    let cancel = gtk::Button::with_label(cancel_label);
    let ok = gtk::Button::builder()
        .label(ok_label)
        .css_classes(["suggested-action"])
        .build();
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    if kind != Kind::Notice {
        buttons.append(&cancel);
    }
    buttons.append(&ok);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(6);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);
    content.append(&question);
    if kind == Kind::Secret {
        content.append(&entry);
    }
    content.append(&buttons);
    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(&adw::WindowTitle::new(
        "SSH Pilot RS",
        "File manager login",
    )));
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(&content));
    window.set_content(Some(&view));
    window.set_default_widget(Some(&ok));

    ok.connect_clicked(glib::clone!(
        #[strong]
        answer,
        #[weak]
        window,
        #[weak]
        entry,
        move |_| {
            let text = match kind {
                Kind::Secret => entry.text().to_string(),
                Kind::YesNo => "yes".to_owned(),
                Kind::Confirm | Kind::Notice => String::new(),
            };
            *answer.borrow_mut() = Some(text);
            window.close();
        }
    ));
    // "No" is an answer too; Cancel (or Escape, or closing) is none.
    let refuse = move |window: &adw::ApplicationWindow| {
        if kind == Kind::YesNo {
            *answer.borrow_mut() = Some("no".to_owned());
        }
        window.close();
    };
    let refuse = Rc::new(refuse);
    cancel.connect_clicked(glib::clone!(
        #[weak]
        window,
        #[strong]
        refuse,
        move |_| refuse(&window)
    ));
    let escape = gtk::ShortcutController::new();
    escape.add_shortcut(gtk::Shortcut::new(
        gtk::ShortcutTrigger::parse_string("Escape"),
        Some(gtk::CallbackAction::new(move |widget, _| {
            if let Some(window) = widget.downcast_ref::<adw::ApplicationWindow>() {
                refuse(window);
            }
            glib::Propagation::Stop
        })),
    ));
    window.add_controller(escape);

    window.present();
    if kind == Kind::Secret {
        entry.grab_focus();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_the_questions_apart() {
        assert_eq!(kind("root@203.0.113.7's password: ", None), Kind::Secret);
        assert_eq!(
            kind(
                "Enter passphrase for key '/home/me/.ssh/id_ed25519': ",
                None
            ),
            Kind::Secret
        );
        assert_eq!(
            kind(
                "Are you sure you want to continue connecting (yes/no/[fingerprint])? ",
                None
            ),
            Kind::YesNo
        );
        assert_eq!(kind("Allow use of key?", Some("confirm")), Kind::Confirm);
        assert_eq!(
            kind("Confirm user presence for key", Some("none")),
            Kind::Notice
        );
    }
}
