//! Starting at login from inside a Flatpak, where only the desktop's
//! background portal can set that up.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gtk::glib::{self, VariantDict, prelude::*};
use gtk::gio;

const DESKTOP: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
/// The desktop may ask the user first.
const PATIENCE: Duration = Duration::from_secs(60);

/// Asks the portal, and waits for what it (or the user) decides.
pub fn set(on: bool) -> Result<(), String> {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).map_err(|e| e.to_string())?;
    let sender = bus.unique_name().ok_or("no name on the session bus")?;
    let token = format!("klinke{}", std::process::id());
    let request = format!("{PATH}/request/{}/{token}", sender.trim_start_matches(':').replace('.', "_"));

    let main_loop = glib::MainLoop::new(None, false);
    let answer: Rc<Cell<Option<(u32, bool)>>> = Rc::default();
    // Before the call, so that a quick answer is not missed.
    let subscription = {
        let (answer, main_loop) = (Rc::clone(&answer), main_loop.clone());
        bus.subscribe_to_signal(
            Some(DESKTOP),
            Some("org.freedesktop.portal.Request"),
            Some("Response"),
            Some(&request),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                let code = signal.parameters.child_value(0).get::<u32>().unwrap_or(2);
                let results = VariantDict::new(Some(&signal.parameters.child_value(1)));
                let autostart = results.lookup::<bool>("autostart").ok().flatten().unwrap_or(false);
                answer.set(Some((code, autostart)));
                main_loop.quit();
            },
        )
    };

    let options = VariantDict::new(None);
    options.insert("handle_token", &token);
    options.insert("reason", crate::text("Your Sonos rooms are there as sound outputs right after login.", "Deine Sonos-Räume stehen gleich nach der Anmeldung als Tonausgaben bereit."));
    options.insert("autostart", on);
    options.insert("commandline", vec!["klinke".to_string(), "speakers".to_string()]);
    let arguments = glib::Variant::tuple_from_iter(["".to_variant(), options.end()]);
    bus.call_sync(
        Some(DESKTOP),
        PATH,
        "org.freedesktop.portal.Background",
        "RequestBackground",
        Some(&arguments),
        None,
        gio::DBusCallFlags::NONE,
        10_000,
        gio::Cancellable::NONE,
    )
    .map_err(|e| format!("this desktop cannot start apps at login ({})", e.message()))?;

    if answer.get().is_none() {
        let give_up = main_loop.clone();
        glib::timeout_add_local_once(PATIENCE, move || give_up.quit());
        main_loop.run();
    }
    drop(subscription);
    match answer.get() {
        Some((0, autostart)) if autostart == on => Ok(()),
        // Turning it off is reported as "not granted" by some desktops.
        Some((_, false)) if !on => Ok(()),
        Some(_) => Err("the desktop did not allow Klinke to start at login".into()),
        None => Err("the desktop did not answer".into()),
    }
}
