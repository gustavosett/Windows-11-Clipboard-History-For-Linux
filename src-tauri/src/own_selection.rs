//! Clipboard ownership through the application's own display connection.
//!
//! On Wayland a client may only set the selection while it has keyboard
//! focus. Helpers such as `wl-copy` work around that, on compositors without
//! a data-control protocol (GNOME), by mapping a transient surface that takes
//! focus. That focus round trip overlaps the simulated paste keystroke and
//! the keystroke is lost.
//!
//! The popup already has keyboard focus when the user picks an item, so it
//! can publish the selection itself, with no helper and no focus change.

use gtk::prelude::*;
use std::sync::mpsc;
use std::time::Duration;

/// Upper bound for a hop to the GTK main thread. The work itself is a few
/// non-blocking calls; this only guards against a stalled main loop.
const MAIN_THREAD_TIMEOUT: Duration = Duration::from_millis(750);

/// Targets under which plain text is offered, matching what GTK itself
/// advertises for text so that every toolkit finds a format it understands.
const PLAIN_TEXT_TARGETS: &[&str] = &[
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];

const INFO_PRIMARY: u32 = 0;
const INFO_PLAIN_TEXT: u32 = 1;

/// Publishes `text` as the clipboard selection if one of the application's
/// windows currently has keyboard focus.
///
/// Returns `false` when nothing was written, so the caller can fall back to
/// another clipboard writer.
pub fn set_text_while_focused(text: &str) -> bool {
    let text = text.to_owned();
    publish_while_focused(move |clipboard| {
        clipboard.set_text(&text);
        true
    })
}

/// Publishes `html` with `plain` as its plain-text alternative. Same focus
/// requirement and return value as [`set_text_while_focused`].
pub fn set_html_while_focused(html: &str, plain: &str) -> bool {
    let html = html.as_bytes().to_vec();
    let plain = plain.to_owned();
    publish_while_focused(move |clipboard| {
        let mut targets = vec![target("text/html", INFO_PRIMARY)];
        targets.extend(
            PLAIN_TEXT_TARGETS
                .iter()
                .map(|name| target(name, INFO_PLAIN_TEXT)),
        );
        clipboard.set_with_data(&targets, move |_, selection, info| {
            if info == INFO_PLAIN_TEXT {
                selection.set_text(&plain);
            } else {
                selection.set(&selection.target(), 8, &html);
            }
        })
    })
}

/// Publishes PNG-encoded image bytes. Same focus requirement and return value
/// as [`set_text_while_focused`].
pub fn set_png_while_focused(png: Vec<u8>) -> bool {
    publish_while_focused(move |clipboard| {
        let targets = [target("image/png", INFO_PRIMARY)];
        clipboard.set_with_data(&targets, move |_, selection, _| {
            selection.set(&selection.target(), 8, &png);
        })
    })
}

fn target(name: &str, info: u32) -> gtk::TargetEntry {
    gtk::TargetEntry::new(name, gtk::TargetFlags::empty(), info)
}

/// Runs `publish` against the clipboard on the GTK main thread, but only
/// while the application has keyboard focus: without it the compositor
/// ignores the request and the previous selection would silently remain.
fn publish_while_focused<F>(publish: F) -> bool
where
    F: FnOnce(&gtk::Clipboard) -> bool + Send + 'static,
{
    on_main_thread(move || {
        application_has_keyboard_focus()
            && publish(&gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD))
    })
    .unwrap_or(false)
}

fn application_has_keyboard_focus() -> bool {
    gtk::Window::list_toplevels()
        .iter()
        .filter_map(|widget| widget.downcast_ref::<gtk::Window>())
        .any(|window| window.is_active())
}

/// Runs `work` on the GTK main thread and returns its result, or `None` if
/// the main loop did not get to it in time.
///
/// `MainContext::invoke` would run `work` right here, on the calling thread,
/// whenever the main context has no owner; an idle source always runs on the
/// thread that iterates the main context.
fn on_main_thread<T, F>(work: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (result_tx, result_rx) = mpsc::channel();
    gtk::glib::idle_add_once(move || {
        let _ = result_tx.send(work());
    });
    result_rx.recv_timeout(MAIN_THREAD_TIMEOUT).ok()
}
