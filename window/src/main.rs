//! The window Klinke's control panel is shown in.
//!
//! `klinke open` starts it with the panel's address. The sound does not
//! depend on it: closing the window leaves Klinke running.

mod autostart;

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::process::{Command, ExitCode, Stdio};
use std::rc::Rc;
use std::sync::Once;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use webkit::prelude::*;

const APP_ID: &str = "io.github.mcdax.klinke";
const CHECK_EVERY: Duration = Duration::from_secs(2);
/// A restart from the panel takes a moment and is no reason for alarm.
const MISSES_ALLOWED: u32 = 3;

/// The panel's own background, so that window and page are one surface.
const LIGHT: &str = "#e6e8e3";
const DARK: &str = "#23272a";

fn text(english: &'static str, german: &'static str) -> &'static str {
    let german_first = glib::language_names().first().is_some_and(|name| name.starts_with("de"));
    if german_first { german } else { english }
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if let [option, wanted] = arguments.as_slice()
        && option == "--autostart"
    {
        return match autostart::set(wanted == "on") {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        };
    }

    let app = adw::Application::builder().application_id(APP_ID).flags(gio::ApplicationFlags::HANDLES_OPEN).build();
    let panel: Rc<RefCell<Option<Rc<Panel>>>> = Rc::default();

    let current = Rc::clone(&panel);
    app.connect_open(move |app, files, _| {
        let Some(address) = files.first().map(|file| file.uri().to_string()) else { return };
        if !is_panel(&address) {
            return;
        }
        let shown = current.borrow().clone();
        match shown {
            Some(panel) => panel.show(&address),
            None => {
                let panel = Panel::new(app);
                let forget = Rc::clone(&current);
                panel.window.connect_destroy(move |_| {
                    forget.take();
                });
                panel.show(&address);
                current.replace(Some(panel));
            }
        }
    });
    // Without an address: Klinke knows it, and comes back here with it.
    app.connect_activate(move |app| match app.active_window() {
        Some(window) => window.present(),
        None => {
            let hold = app.hold();
            open_klinke();
            glib::timeout_add_local_once(Duration::from_secs(15), move || drop(hold));
        }
    });

    app.set_accels_for_action("window.close", &["<Control>w", "<Control>q"]);
    ExitCode::from(app.run().get())
}

/// `klinke open` starts Klinke if need be and hands over the address.
fn open_klinke() {
    let started = Command::new("klinke").arg("open").stdin(Stdio::null()).stdout(Stdio::null()).spawn();
    match started {
        // Collected in the background, so that it does not stay as a zombie.
        Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
        Err(e) => glib::g_warning!("klinke-window", "could not run klinke: {e}"),
    }
}

/// `klinke open` waits for this, and takes the browser if the window ends
/// without it.
fn say_it_is_open() {
    static SAID: Once = Once::new();
    SAID.call_once(|| {
        let mut output = std::io::stdout();
        let _ = writeln!(output, "open").and_then(|()| output.flush());
    });
}

/// Only Klinke's own page is shown here; it is always on this PC.
fn is_panel(address: &str) -> bool {
    glib::Uri::parse(address, glib::UriFlags::NONE)
        .is_ok_and(|uri| uri.scheme() == "http" && matches!(uri.host().as_deref(), Some("127.0.0.1" | "localhost")))
}

struct Panel {
    window: adw::ApplicationWindow,
    stack: gtk::Stack,
    web: webkit::WebView,
    address: RefCell<String>,
    misses: Cell<u32>,
}

impl Panel {
    fn new(app: &adw::Application) -> Rc<Self> {
        let web = webkit::WebView::new();
        web.set_vexpand(true);

        let start = gtk::Button::builder()
            .label(text("Start Klinke", "Klinke starten"))
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        start.connect_clicked(|_| open_klinke());
        let stopped = adw::StatusPage::builder()
            .icon_name(APP_ID)
            .title(text("Klinke is not running", "Klinke läuft nicht"))
            .description(text("Your rooms are not available as sound outputs right now.", "Deine Räume stehen gerade nicht als Tonausgaben bereit."))
            .child(&start)
            .build();

        let stack = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).build();
        stack.add_named(&web, Some("panel"));
        stack.add_named(&stopped, Some("stopped"));

        let view = adw::ToolbarView::new();
        // The panel carries the name itself.
        view.add_top_bar(&adw::HeaderBar::builder().show_title(false).build());
        view.set_content(Some(&stack));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Klinke")
            .icon_name(APP_ID)
            .default_width(960)
            .default_height(780)
            .width_request(360)
            .height_request(400)
            .content(&view)
            .build();
        window.add_css_class("klinke");

        let panel = Rc::new(Self { window, stack, web, address: RefCell::default(), misses: Cell::new(0) });
        panel.follow_colours();
        panel.stay_on_the_panel();
        panel.ask_properly();
        panel.zoom_keys();
        panel.watch();
        panel
    }

    fn show(&self, address: &str) {
        let address = address.trim_end_matches('/');
        let running = self.stack.visible_child_name().is_some_and(|name| name == "panel");
        if *self.address.borrow() != address || !running {
            self.address.replace(address.to_string());
            self.web.load_uri(address);
        }
        self.misses.set(0);
        self.stack.set_visible_child_name("panel");
        self.window.present();
    }

    fn follow_colours(self: &Rc<Self>) {
        let provider = gtk::CssProvider::new();
        gtk::style_context_add_provider_for_display(
            &gtk::prelude::WidgetExt::display(&self.window),
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        let web = self.web.downgrade();
        let apply = move |style: &adw::StyleManager| {
            let colour = if style.is_dark() { DARK } else { LIGHT };
            provider.load_from_string(&format!("window.klinke {{ background-color: {colour}; }}"));
            if let (Some(web), Ok(colour)) = (web.upgrade(), gdk::RGBA::parse(colour)) {
                web.set_background_color(&colour);
            }
        };
        let style = adw::StyleManager::default();
        apply(&style);
        let handler = style.connect_dark_notify(apply);
        let handler = Cell::new(Some(handler));
        self.window.connect_destroy(move |_| {
            if let Some(handler) = handler.take() {
                adw::StyleManager::default().disconnect(handler);
            }
        });
    }

    /// Links to anywhere else belong in the browser.
    fn stay_on_the_panel(self: &Rc<Self>) {
        let window = self.window.downgrade();
        self.web.connect_decide_policy(move |_, decision, kind| {
            if kind == webkit::PolicyDecisionType::Response {
                return false;
            }
            let address = decision
                .downcast_ref::<webkit::NavigationPolicyDecision>()
                .and_then(|decision| decision.navigation_action())
                .and_then(|action| action.request())
                .and_then(|request| request.uri());
            let Some(address) = address else { return false };
            if kind == webkit::PolicyDecisionType::NavigationAction && (is_panel(&address) || address.starts_with("about:")) {
                return false;
            }
            gtk::UriLauncher::new(&address).launch(window.upgrade().as_ref(), gio::Cancellable::NONE, |_| ());
            decision.ignore();
            true
        });
        // Back, reload and the like make no sense here; copy and paste do.
        self.web.connect_context_menu(|_, _, hit| !(hit.context_is_editable() || hit.context_is_selection()));
        // A new port in the settings takes the page elsewhere.
        let panel = Rc::downgrade(self);
        self.web.connect_load_changed(move |web, event| {
            let Some(panel) = panel.upgrade() else { return };
            if event == webkit::LoadEvent::Committed {
                say_it_is_open();
            }
            if event == webkit::LoadEvent::Committed
                && let Some(address) = web.uri().filter(|address| is_panel(address))
            {
                let address = address.split('#').next().unwrap_or_default().trim_end_matches('/');
                panel.address.replace(address.to_string());
            }
        });
        let panel = Rc::downgrade(self);
        self.web.connect_load_failed(move |_, _, _, _| {
            if let Some(panel) = panel.upgrade() {
                panel.stack.set_visible_child_name("stopped");
                say_it_is_open();
            }
            true
        });
    }

    /// The page's questions as the desktop asks them; WebKit's own dialog is
    /// headed "JavaScript" and the address.
    fn ask_properly(self: &Rc<Self>) {
        self.web.connect_script_dialog(|web, question| {
            if question.dialog_type() != webkit::ScriptDialogType::Confirm {
                return false;
            }
            let message = question.message().unwrap_or_default();
            let (heading, body) = match message.split_once("? ") {
                Some((heading, body)) => (format!("{heading}?"), body.to_string()),
                None => (message.to_string(), String::new()),
            };
            let dialog = adw::AlertDialog::new(Some(&heading), Some(&body));
            dialog.add_responses(&[("no", text("Cancel", "Abbrechen")), ("yes", "OK")]);
            dialog.set_response_appearance("yes", adw::ResponseAppearance::Suggested);
            dialog.set_default_response(Some("no"));
            dialog.set_close_response("no");
            let question = question.clone();
            dialog.connect_response(None, move |_, answer| {
                question.confirm_set_confirmed(answer == "yes");
                question.close();
            });
            dialog.present(Some(web));
            true
        });
    }

    fn zoom_keys(self: &Rc<Self>) {
        let shortcuts = gtk::ShortcutController::new();
        shortcuts.set_scope(gtk::ShortcutScope::Managed);
        let change = |keys: &str, zoom: fn(f64) -> f64| {
            let web = self.web.downgrade();
            let action = gtk::CallbackAction::new(move |_, _| {
                if let Some(web) = web.upgrade() {
                    web.set_zoom_level(zoom(web.zoom_level()).clamp(0.5, 3.0));
                }
                glib::Propagation::Stop
            });
            shortcuts.add_shortcut(gtk::Shortcut::new(gtk::ShortcutTrigger::parse_string(keys), Some(action)));
        };
        change("<Control>plus|<Control>equal|<Control>KP_Add", |zoom| zoom + 0.1);
        change("<Control>minus|<Control>KP_Subtract", |zoom| zoom - 0.1);
        change("<Control>0|<Control>KP_0", |_| 1.0);
        self.window.add_controller(shortcuts);
    }

    /// Notices when Klinke goes away or comes back while the window is open.
    fn watch(self: &Rc<Self>) {
        let panel = Rc::downgrade(self);
        glib::timeout_add_local(CHECK_EVERY, move || {
            let Some(panel) = panel.upgrade() else { return glib::ControlFlow::Break };
            glib::spawn_future_local(async move { panel.check().await });
            glib::ControlFlow::Continue
        });
    }

    async fn check(&self) {
        let address = self.address.borrow().clone();
        let client = gio::SocketClient::new();
        client.set_timeout(1);
        let answers = client.connect_to_uri_future(&address, 80).await.is_ok();
        // The panel moved to another port in the meantime: judge that one next time.
        if *self.address.borrow() != address {
            return;
        }
        let stopped = self.stack.visible_child_name().is_some_and(|name| name == "stopped");
        if answers {
            self.misses.set(0);
            if stopped {
                self.web.load_uri(&address);
                self.stack.set_visible_child_name("panel");
            }
        } else if !stopped {
            self.misses.set(self.misses.get() + 1);
            if self.misses.get() >= MISSES_ALLOWED {
                self.stack.set_visible_child_name("stopped");
            }
        }
    }
}
