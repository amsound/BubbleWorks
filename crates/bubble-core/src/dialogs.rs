//! Non-blocking native file dialogs.
//!
//! Synchronous dialogs run a nested modal event loop inside the UI callback, which
//! re-enters winit on macOS and aborted the app (crash 2026-10-18, panic in
//! `ApplicationDelegate::maybe_queue_event` while the Open panel was up). Instead the
//! dialog future is created on the UI thread (on macOS it is shown as a sheet without
//! blocking) and awaited on a helper thread; the result is picked up on a later frame.

use std::future::Future;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake};
use std::thread;

use uuid::Uuid;

pub const AUDIO_EXTS: &[&str] = &[
    "wav", "wave", "aif", "aiff", "flac", "mp3", "m4a", "aac", "mp4", "ogg", "oga",
];

/// What the chosen file(s) will be used for.
#[derive(Clone, Debug, PartialEq)]
pub enum Purpose {
    Assign {
        page: crate::app::PageAt,
        row: u16,
        col: u16,
        /// The tile there, whose file is replaced: it may move meanwhile.
        tile: Option<Uuid>,
        many: bool,
    },
    Relink(Uuid),
    /// A Bubble session, or a reference session (.dta) or package (.pkg) to import, and
    /// the agreement to leave the open session if it was asked for before the panel.
    Open(Option<crate::app::Agreement>),
    /// Where new sessions are created.
    ChooseFolder,
}

/// File types File ▸ Open accepts.
pub const OPEN_EXTS: &[&str] = &["bubble", "dta", "pkg"];

pub struct FileDialogs {
    queue: Vec<Purpose>,
    /// What the open dialog is for, until its answer is taken in.
    current: Option<Purpose>,
    /// The next dialog's heading (the message line of a Mac panel).
    title: Option<String>,
    busy: Arc<Mutex<bool>>,
    tx: Sender<(Purpose, Vec<PathBuf>)>,
    rx: Receiver<(Purpose, Vec<PathBuf>)>,
    repaint: Arc<dyn Fn() + Send + Sync>,
}

impl FileDialogs {
    pub fn new(repaint: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, rx) = channel();
        FileDialogs {
            queue: Vec::new(),
            current: None,
            title: None,
            busy: Arc::new(Mutex::new(false)),
            tx,
            rx,
            repaint,
        }
    }

    /// Queues a dialog; it is shown at the end of the current frame.
    pub fn request(&mut self, p: Purpose) {
        self.queue.push(p);
    }

    /// Queues a dialog with a heading, e.g. which file to locate.
    pub fn request_titled(&mut self, p: Purpose, title: String) {
        self.title = Some(title);
        self.queue.push(p);
    }

    /// What was asked for last and is not shown yet.
    pub fn asked(&self) -> Option<&Purpose> {
        self.queue.last()
    }

    pub fn is_open(&self) -> bool {
        *self.busy.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A dialog is asked for or open.
    pub fn in_progress(&self) -> bool {
        !self.queue.is_empty() || self.is_open()
    }

    /// File ▸ Open's panel is asked for or open, or its answer has not been taken in yet.
    pub fn choosing_session(&self) -> bool {
        self.queue
            .iter()
            .chain(&self.current)
            .any(|p| matches!(p, Purpose::Open(_)))
    }

    /// Shows the next queued dialog (one at a time). Call from the UI thread.
    /// `parent` owns the dialog, so Windows shows it in front of Bubble rather than
    /// behind a (maximised) main window.
    pub fn launch<W>(&mut self, parent: &W)
    where
        W: raw_window_handle::HasWindowHandle + raw_window_handle::HasDisplayHandle + ?Sized,
    {
        if self.queue.is_empty() || self.is_open() {
            self.queue.clear();
            return;
        }
        let purpose = self.queue.remove(0);
        self.queue.clear();
        self.current = Some(purpose.clone());
        let title = self.title.take();
        *self.busy.lock().unwrap_or_else(|e| e.into_inner()) = true;

        type Fut = std::pin::Pin<Box<dyn Future<Output = Vec<PathBuf>> + Send>>;
        let fut: Fut = match &purpose {
            Purpose::Assign { many: true, .. } => {
                let f = rfd::AsyncFileDialog::new()
                    .set_parent(parent)
                    .add_filter("Audio", AUDIO_EXTS)
                    .pick_files();
                Box::pin(async move {
                    f.await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|h| h.path().to_path_buf())
                        .collect()
                })
            }
            Purpose::Assign { many: false, .. } | Purpose::Relink(_) => {
                let mut d = rfd::AsyncFileDialog::new()
                    .set_parent(parent)
                    .add_filter("Audio", AUDIO_EXTS);
                if let Some(t) = &title {
                    d = d.set_title(t);
                }
                let f = d.pick_file();
                Box::pin(async move {
                    f.await
                        .map(|h| h.path().to_path_buf())
                        .into_iter()
                        .collect()
                })
            }
            Purpose::Open(_) => {
                let f = rfd::AsyncFileDialog::new()
                    .set_parent(parent)
                    .add_filter("BubbleWorks session or SpotOn session/package", OPEN_EXTS)
                    .pick_file();
                Box::pin(async move {
                    f.await
                        .map(|h| h.path().to_path_buf())
                        .into_iter()
                        .collect()
                })
            }
            Purpose::ChooseFolder => {
                let f = rfd::AsyncFileDialog::new()
                    .set_parent(parent)
                    .set_title("Where to keep sessions")
                    .pick_folder();
                Box::pin(async move {
                    f.await
                        .map(|h| h.path().to_path_buf())
                        .into_iter()
                        .collect()
                })
            }
        };
        let tx = self.tx.clone();
        let busy = self.busy.clone();
        let repaint = self.repaint.clone();
        // Kept here: if the thread can't start, the dialog counts as cancelled.
        let (failed_tx, failed_busy, failed_purpose) = (self.tx.clone(), self.busy.clone(), purpose.clone());
        let started = thread::Builder::new()
            .name("bubble-file-dialog".into())
            .spawn(move || {
                // The dialog's own code can panic here (on Windows, rfd starts a thread of
                // its own and panics if it can't): the dialog then counts as cancelled,
                // so file dialogs and alerts are not blocked for the rest of the run.
                let paths =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| block_on(fut)))
                        .unwrap_or_else(|_| {
                            crate::log::info("the file dialog failed; counted as cancelled");
                            Vec::new()
                        });
                *busy.lock().unwrap_or_else(|e| e.into_inner()) = false;
                let _ = tx.send((purpose, paths));
                repaint();
            });
        if let Err(e) = started {
            crate::log::info(&format!("could not start the file dialog: {e}"));
            *failed_busy.lock().unwrap_or_else(|e| e.into_inner()) = false;
            let _ = failed_tx.send((failed_purpose, Vec::new()));
        }
    }

    /// Finished dialogs, with the paths chosen (none when cancelled).
    pub fn poll(&mut self) -> Vec<(Purpose, Vec<PathBuf>)> {
        // Cancelled dialogs too (no paths), so a caller can end what waited on them.
        let done: Vec<_> = self.rx.try_iter().collect();
        // The next dialog may be up by now: only its own answer ends it.
        self.current.take_if(|c| done.iter().any(|(p, _)| p == c));
        done
    }

    /// Answers the dialog asked for as if it had been shown (no paths: cancelled).
    #[cfg(test)]
    pub(crate) fn answer(&mut self, paths: Vec<PathBuf>) {
        let purpose = self.queue.remove(0);
        self.current = Some(purpose.clone());
        self.tx.send((purpose, paths)).unwrap();
    }
}

/// Minimal executor: polls a future on the current thread, parking between wake-ups.
fn block_on<F: Future>(f: F) -> F::Output {
    struct Unpark(thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Arc::new(Unpark(thread::current())).into();
    let mut cx = Context::from_waker(&waker);
    let mut f = pin!(f);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        thread::park();
    }
}

/// Opens a file in its usual app, or a web address in the browser.
pub fn open(target: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(target).spawn();
    // `start` is a cmd built-in; its first quoted argument is the window title.
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console flashes up.
        let _ = std::process::Command::new("cmd")
            .raw_arg(format!("/c start \"\" \"{target}\""))
            .creation_flags(0x0800_0000)
            .spawn();
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = std::process::Command::new("xdg-open").arg(target).spawn();
}

/// Shows a file in the platform's file manager (Finder, Explorer), or opens its folder.
pub fn reveal(path: &std::path::Path) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .spawn();
    // Explorer wants `/select,"C:\a b\c"`: given the whole switch in quotes, as Rust
    // quotes an argument with a space in it, it opens Documents instead.
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn();
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    if let Some(dir) = path.parent() {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_ends_only_its_own_dialog() {
        let mut f = FileDialogs::new(Arc::new(|| {}));
        let relink = Purpose::Relink(Uuid::new_v4());
        // Another dialog's answer is taken in while the Open panel is up.
        f.current = Some(Purpose::Open(None));
        f.tx.send((relink, Vec::new())).unwrap();
        assert_eq!(f.poll().len(), 1);
        assert!(f.choosing_session(), "the Open panel no longer counts as open");
        f.tx.send((Purpose::Open(None), Vec::new())).unwrap();
        assert_eq!(f.poll().len(), 1);
        assert!(!f.choosing_session());
    }
}
