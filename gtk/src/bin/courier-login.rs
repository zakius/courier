// courier-login PARAMS OUT: the web view Courier opens to log in to Facebook.
// Facebook's own pages handle the password, two-factor codes and checkpoints.
// Once the page reaches the inbox, the session's cookies are written to the
// file OUT as JSON (readable only by the user, renamed into place when
// complete) and the window closes. Closing it first writes nothing.
//
// A separate program, so WebKit only runs while logging in, never inside Courier.
// Its session is ephemeral: nothing of the login stays on disk here.
use gtk::{gio, glib, prelude::*};
use serde::Deserialize;
use std::cell::Cell;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use webkit6::prelude::*;

// What the core asks for (core/main.go loginParams).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Params {
    url: String,
    user_agent: String,
    wait_for_url: String,
    cookies: Vec<String>,
}

fn main() -> glib::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let (Some(params), Some(out)) = (args.get(1).and_then(|a| serde_json::from_str::<Params>(a).ok()), args.get(2)) else {
        eprintln!("courier-login is started by courier");
        return glib::ExitCode::FAILURE;
    };
    let (params, out) = (Rc::new(params), PathBuf::from(out));
    let app = gtk::Application::builder().application_id("io.github.zakius.courier.login").flags(gio::ApplicationFlags::NON_UNIQUE).build();
    app.connect_activate(move |app| open(app, params.clone(), out.clone()));
    app.run_with_args::<&str>(&[]) // the JSON argument isn't for GTK
}

fn open(app: &gtk::Application, params: Rc<Params>, out: PathBuf) {
    let session = webkit6::NetworkSession::new_ephemeral();
    let view = webkit6::WebView::builder().network_session(&session).build();
    if let Some(settings) = WebViewExt::settings(&view) {
        // facebook.com turns some browsers away; this is the one the bridge logs in as
        settings.set_user_agent(Some(&params.user_agent));
    }
    let win = gtk::ApplicationWindow::builder().application(app).title("Log in to Facebook").default_width(520).default_height(760).child(&view).build();
    let done = Rc::new(Cell::new(false));
    let check = {
        let (app, params, done) = (app.clone(), params.clone(), done.clone());
        move |view: &webkit6::WebView| {
            let out = out.clone();
            let at_inbox = view.uri().is_some_and(|u| glib::Regex::match_simple(&params.wait_for_url, &u, glib::RegexCompileFlags::empty(), glib::RegexMatchFlags::empty()));
            let Some(cookies) = session.cookie_manager().filter(|_| at_inbox && !done.get()) else { return };
            let (app, params, done) = (app.clone(), params.clone(), done.clone());
            let url = params.url.clone();
            cookies.cookies(&url, gio::Cancellable::NONE, move |r| {
                let mut found = serde_json::Map::new();
                for c in r.unwrap_or_default().iter_mut() {
                    let (Some(name), Some(value)) = (c.name(), c.value()) else { continue };
                    if params.cookies.iter().any(|n| *n == name) {
                        found.insert(name.to_string(), value.to_string().into());
                    }
                }
                // the login page itself matches too, before there's a session
                if found.len() < params.cookies.len() || done.replace(true) {
                    return;
                }
                if let Err(e) = save(&out, &serde_json::Value::Object(found)) {
                    eprintln!("courier-login: can't hand the login over: {e}");
                }
                app.quit();
            });
        }
    };
    let check2 = check.clone();
    view.connect_load_changed(move |view, event| {
        if event == webkit6::LoadEvent::Finished {
            check(view);
        }
    });
    // the inbox can also be reached without a page load
    view.connect_uri_notify(move |view| check2(view));
    view.load_uri(&params.url);
    win.present();
}

fn save(out: &Path, cookies: &serde_json::Value) -> std::io::Result<()> {
    let part = out.with_extension("part");
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part)?;
    writeln!(f, "{cookies}")?;
    f.sync_all()?;
    std::fs::rename(&part, out)
}
