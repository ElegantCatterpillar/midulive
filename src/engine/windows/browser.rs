//! Browser source: a WebView2 page drawing off-screen, captured with
//! Windows.Graphics.Capture at the source's frame rate.
//!
//! Each source owns a thread: WebView2 and the page's visual belong to the
//! thread that made them, and that thread pumps their messages. The page only
//! draws while something consumes frames (the preview is visible, or there is
//! a stream or a recording). Windows.Graphics.Capture only emits a frame when
//! the page changes, so a still page publishes nothing new.

use super::capture::FrameSlot;
use crate::config::BrowserSource;
use platform::web::{self, Navigation, WebPage};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long WebView2 gets to start a page.
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);
/// Wait after a crash before opening the page again.
const CRASH_COOLDOWN: Duration = Duration::from_secs(2);
/// Between two reopenings of a page that keeps failing; each failure in a row
/// doubles the wait, up to `RECREATE_MAX`.
const RECREATE_EVERY: Duration = Duration::from_secs(10);
const RECREATE_MAX: Duration = Duration::from_secs(300);

/// A browser source capture. Dropping it closes the page.
pub struct BrowserCapture {
    stop: Arc<AtomicBool>,
}

impl BrowserCapture {
    /// `active`: something consumes frames (visible preview or output).
    pub fn start(source: &BrowserSource, slot: Arc<FrameSlot>, active: Arc<AtomicBool>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (source, thread_stop) = (source.clone(), stop.clone());
        let spawned = std::thread::Builder::new()
            .name("midulive-browser".into())
            .spawn(move || run(&source, &slot, &active, &thread_stop));
        if let Err(e) = spawned {
            log::warn!("Could not start the browser source thread: {e}");
        }
        Self { stop }
    }
}

impl Drop for BrowserCapture {
    fn drop(&mut self) {
        // The thread closes the page itself: it must be closed on its thread.
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Only the server of a URL: overlay URLs carry their key in the path or the
/// query, and the log must not keep it.
fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or_default()
}

/// JavaScript that adds `css` to the page as a style sheet. It runs when the
/// document is created, before `<html>` may exist, so it waits for it.
fn css_script(css: &str) -> String {
    let literal = serde_json::to_string(css).unwrap_or_else(|_| "\"\"".into());
    format!(
        "(function(){{function add(){{var s=document.createElement('style');s.textContent={literal};\
         (document.head||document.documentElement).appendChild(s);}}\
         if(document.documentElement){{add();}}else{{document.addEventListener('DOMContentLoaded',add);}}}})();"
    )
}

/// The WebView2 profile of the browser sources (cookies, local storage).
fn data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("midulive")
        .join("WebView2")
}

/// The wait before the next reopening: `RECREATE_EVERY` after a page that
/// drew, double the last wait after one that never did.
fn next_wait(last: Duration, drew: bool) -> Duration {
    if drew {
        RECREATE_EVERY
    } else {
        (last * 2).min(RECREATE_MAX)
    }
}

/// An open page and its capture.
struct Open {
    page: WebPage,
    session: platform::capture::Session,
    drew: bool,
}

fn open(source: &BrowserSource, url: &str) -> Result<Open, String> {
    let (width, height) = (source.width.clamp(16, 4096), source.height.clamp(16, 4096));
    let script = (!source.css.trim().is_empty()).then(|| css_script(&source.css));
    let page = WebPage::open(width, height, &data_dir(), script.as_deref(), OPEN_TIMEOUT)?;
    page.navigate(url)?;
    let session = page.capture()?;
    Ok(Open {
        page,
        session,
        drew: false,
    })
}

fn run(source: &BrowserSource, slot: &FrameSlot, active: &AtomicBool, stop: &AtomicBool) {
    let Some(url) = source.resolved_url() else {
        return;
    };
    let host = host_of(&source.url);
    let interval = Duration::from_nanos(1_000_000_000 / u64::from(source.fps.clamp(1, 60)));
    let mut current: Option<Open> = None;
    let mut retry_at = Instant::now();
    let mut wait = RECREATE_EVERY;
    let mut awake = true;
    let mut next = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        // Messages keep the page loading and drawing between ticks.
        next += interval;
        let now = Instant::now();
        if next > now {
            web::wait(next - now);
        } else {
            next = now;
            web::wait(Duration::ZERO);
        }
        let now = Instant::now();

        let Some(open_page) = current.as_mut() else {
            if now < retry_at {
                continue;
            }
            match open(source, &url) {
                Ok(opened) => {
                    opened.page.set_visible(awake);
                    current = Some(opened);
                }
                Err(e) => {
                    wait = next_wait(wait, false);
                    retry_at = now + wait;
                    log::warn!(
                        "The browser source of {host} could not open, retrying in {}s: {e}",
                        wait.as_secs()
                    );
                }
            }
            continue;
        };

        // Without consumers (hidden preview, no output) the page sleeps.
        let consuming = active.load(Ordering::Relaxed);
        if consuming != awake {
            awake = consuming;
            open_page.page.set_visible(consuming);
        }

        let failure = if open_page.page.crashed() {
            Some(("its web process stopped", CRASH_COOLDOWN))
        } else if open_page.page.navigation() == Navigation::Failed {
            Some(("could not load", next_wait(wait, open_page.drew)))
        } else if !consuming {
            None
        } else {
            match open_page
                .session
                .next_frame(|captured| super::devices::deliver(slot, captured))
            {
                Ok(drawn) => {
                    open_page.drew |= drawn;
                    None
                }
                Err(_) => Some(("lost its capture", Duration::ZERO)),
            }
        };
        if let Some((why, after)) = failure {
            log::warn!("The browser source of {host} {why}: reopening");
            if after != CRASH_COOLDOWN && !after.is_zero() {
                wait = after;
            } else if open_page.drew {
                wait = RECREATE_EVERY;
            }
            current = None;
            retry_at = now + after;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_never_keep_an_overlay_key() {
        assert_eq!(
            host_of("https://streamlabs.com/alert-box/v3/SECRET?x=1"),
            "streamlabs.com"
        );
        assert_eq!(host_of("file:///C:/Users/me/chat.html"), "");
        assert_eq!(host_of("localhost:3000/overlay#k"), "localhost:3000");
    }

    #[test]
    fn css_is_escaped_as_a_js_string() {
        let js = css_script("body { content: \"</style>\" }\n");
        assert!(
            js.contains(r#"s.textContent="body { content: \"</style>\" }\n""#),
            "{js}"
        );
        assert!(js.contains("DOMContentLoaded"), "{js}");
    }

    #[test]
    fn failing_pages_back_off_until_one_draws() {
        assert_eq!(next_wait(RECREATE_EVERY, false), RECREATE_EVERY * 2);
        assert_eq!(next_wait(Duration::from_secs(200), false), RECREATE_MAX);
        assert_eq!(next_wait(RECREATE_MAX, true), RECREATE_EVERY);
    }
}
