// Logging in: the page shown instead of the chats until there's a working
// login, and the bar above the chat list when a session ends while the chats
// show. Both offer the same button and report the same way.
use super::APP;
use gtk::{gio, prelude::*};
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Clone)]
pub struct Page {
    pub root: gtk::Box,
    text: gtk::Label,
    button: gtk::Button,
    cancel: gtk::Button,
    params: Rc<RefCell<Option<serde_json::Value>>>, // the login to run, once the core asked for one
    window: Rc<RefCell<Option<gio::Subprocess>>>,   // the login window, while it's open
}

impl Page {
    pub fn new() -> Page {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 16);
        root.add_css_class("login");
        root.set_halign(gtk::Align::Center);
        root.set_valign(gtk::Align::Center);
        let title = gtk::Label::new(Some("Mask Grimoire Courier"));
        title.add_css_class("title");
        root.append(&title);
        let page = Page::around(root, gtk::Align::Center);
        page.text.set_max_width_chars(48);
        page.text.set_justify(gtk::Justification::Center);
        page
    }

    pub fn bar() -> Page {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        root.add_css_class("session");
        root.set_visible(false);
        let page = Page::around(root, gtk::Align::Start);
        page.text.set_xalign(0.0);
        page
    }

    fn around(root: gtk::Box, align: gtk::Align) -> Page {
        let text = gtk::Label::new(None);
        text.set_wrap(true);
        let button = gtk::Button::with_label("Log in with Facebook");
        button.add_css_class("suggested-action");
        button.set_visible(false);
        let cancel = gtk::Button::with_label("Cancel");
        cancel.set_visible(false);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        buttons.set_halign(align);
        buttons.append(&button);
        buttons.append(&cancel);
        root.append(&text);
        root.append(&buttons);
        let page = Page { root, text, button, cancel, params: Rc::default(), window: Rc::default() };
        let params = page.params.clone();
        page.button.connect_clicked(move |_| {
            let (Some(app), Some(p)) = (APP.with(|a| a.borrow().clone()), params.borrow().clone()) else { return };
            app.start_login(p);
        });
        // closing the window ends the login the same way
        let window = page.window.clone();
        page.cancel.connect_clicked(move |_| window.borrow().iter().for_each(|w| w.force_exit()));
        page
    }

    // The core needs a login: say why, and offer the button (not in offline
    // mode, where there's no login to run).
    pub fn ask(&self, params: serde_json::Value) {
        if params["url"].as_str().is_none_or(str::is_empty) {
            return self.failed(params["reason"].as_str().unwrap_or("Logging in is off."), false);
        }
        let reason = params["reason"].as_str().filter(|r| !r.is_empty()).unwrap_or("Log in to your Facebook account to use Messenger here.");
        self.text.set_text(reason);
        *self.params.borrow_mut() = Some(params);
        self.show_buttons(true, false);
        self.button.set_sensitive(true);
    }

    pub fn focus(&self) {
        self.button.grab_focus();
    }

    // The login window is open until it's done or cancelled.
    pub fn waiting(&self, window: &gio::Subprocess) {
        self.text.set_text("Waiting for login… Log in to Facebook in the window that opened.");
        *self.window.borrow_mut() = Some(window.clone());
        self.show_buttons(false, true);
        self.cancel.grab_focus();
    }

    // Something went wrong; the button stays if trying again can help.
    pub fn failed(&self, why: &str, retry: bool) {
        self.text.set_text(why);
        let can = retry && self.params.borrow().is_some();
        self.show_buttons(can, false);
        self.button.set_sensitive(can);
    }

    pub fn busy(&self, text: &str) {
        self.text.set_text(text);
        self.show_buttons(true, false);
        self.button.set_sensitive(false);
    }

    fn show_buttons(&self, login: bool, cancel: bool) {
        if !cancel {
            self.window.take();
        }
        self.button.set_visible(login);
        self.cancel.set_visible(cancel);
    }

    // Connection news, shown while there's nothing to ask yet.
    pub fn status(&self, text: &str) {
        if !self.button.is_visible() && !self.cancel.is_visible() {
            self.text.set_text(text);
        }
    }
}
