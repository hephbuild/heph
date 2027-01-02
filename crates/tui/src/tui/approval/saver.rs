//! Saves the text of approval notices in the run's session, without ever
//! holding the build for long.
//!
//! Reading and writing a text can hang, for example on a dead network mount. So
//! one detached thread per [`ApprovalCenter`] does both. No tokio pool waits for
//! that thread, and the process can exit while it hangs.
//!
//! The thread and the request's handler share a [`Progress`]. It gives each
//! notice to exactly one of them: the thread takes a notice just before the
//! rename that makes its file visible, and a handler that stops waiting takes
//! all the others. So a notice has a file or a record that says why it has none,
//! and no text appears after the target may have changed it.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;

use hcore::approval_notice::{NoticeRoots, NoticeSource, ReadNotice};
use tokio::sync::oneshot;

use super::ApprovalCenter;
use crate::tui::session::NoticeNotSaved;

/// How long a decided request waits for its notices to be saved. The target may
/// change the file its notice was read from, so it starts after the copy. A
/// store that hangs must not hold the build, so the wait ends here.
pub const SAVE_WAIT: Duration = Duration::from_secs(2);

/// The notices of one request, as the saver gets them.
pub enum NoticeTexts {
    /// Already read. `None` is a notice that could not be read.
    Read(Vec<Option<String>>),
    /// To read on the saver's thread, with `read`.
    Unread {
        roots: NoticeRoots,
        sources: Vec<Vec<NoticeSource>>,
        read: ReadNotice,
    },
}

impl std::fmt::Debug for NoticeTexts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NoticeTexts")
            .field("notices", &self.len())
            .finish_non_exhaustive()
    }
}

impl NoticeTexts {
    fn len(&self) -> usize {
        match self {
            Self::Read(texts) => texts.len(),
            Self::Unread { sources, .. } => sources.len(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn text(&mut self, index: usize) -> Option<String> {
        match self {
            Self::Read(texts) => texts.get_mut(index)?.take(),
            Self::Unread {
                roots,
                sources,
                read,
            } => read(roots, sources.get(index)?),
        }
    }
}

/// Which notices of a request are still to be settled, by index. A settled one
/// has a file or a record, or gets it from whoever settled it.
#[derive(Debug)]
struct Progress(Mutex<Vec<usize>>);

impl Progress {
    fn lock(&self) -> MutexGuard<'_, Vec<usize>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_open(&self, index: usize) -> bool {
        self.lock().contains(&index)
    }

    /// Settle notice `index`. `false`: it is settled already, so the caller must
    /// neither keep its text nor record it.
    fn take(&self, index: usize) -> bool {
        let mut open = self.lock();
        let found = open.iter().position(|&i| i == index);
        found.map(|at| open.remove(at)).is_some()
    }

    /// Settle every notice that is left, and say which.
    fn take_rest(&self) -> Vec<usize> {
        std::mem::take(&mut *self.lock())
    }
}

/// One request's notices on their way to the saver.
pub(super) struct Job {
    center: ApprovalCenter,
    seq: u64,
    texts: NoticeTexts,
    progress: Arc<Progress>,
    /// Sent once every notice is settled. Dropped without that, the saver failed.
    done: oneshot::Sender<()>,
}

impl Job {
    fn run(mut self) {
        for index in 0..self.texts.len() {
            // The request stopped waiting, so nobody wants the rest.
            if !self.progress.is_open(index) {
                return;
            }
            if let Err(why) = self.save(index) {
                self.center.notice_not_saved(self.seq, index, why);
            }
        }
        // The handler may have stopped waiting. Then nobody needs the answer.
        let _gone = self.done.send(());
    }

    /// Save notice `index`. `Err`: this call settled it, and it has no file.
    fn save(&mut self, index: usize) -> Result<(), NoticeNotSaved> {
        let failed = |why| {
            if self.progress.take(index) {
                Err(why)
            } else {
                Ok(())
            }
        };
        let texts = &mut self.texts;
        let Some(text) = caught(|| texts.text(index)).flatten() else {
            return failed(NoticeNotSaved::ReadFailed);
        };
        let staged = caught(|| self.center.stage_notice(self.seq, index, &text))
            .unwrap_or(Err(NoticeNotSaved::WriteFailed));
        match staged {
            // Not ours anymore: dropping the staged file removes it.
            Ok(_) if !self.progress.take(index) => Ok(()),
            Ok(staged) => staged.keep(),
            Err(why) => failed(why),
        }
    }
}

/// `f`'s answer, or `None` when it panicked. A panic must not end the thread:
/// the notice would then have neither a file nor a record.
fn caught<T>(f: impl FnOnce() -> T) -> Option<T> {
    catch_unwind(AssertUnwindSafe(f))
        .map_err(|_panic| tracing::debug!("saving an approval notice panicked"))
        .ok()
}

/// Start the thread that saves notices. It ends when the sender drops.
pub(super) fn spawn() -> std::io::Result<mpsc::Sender<Job>> {
    let (send, jobs) = mpsc::channel::<Job>();
    std::thread::Builder::new()
        .name("heph-notice-save".into())
        .spawn(move || {
            while let Ok(job) = jobs.recv() {
                job.run();
            }
        })?;
    Ok(send)
}

/// A request's notices while they are being saved. Dropping it gives up on those
/// that are not saved yet, and records nothing: the request was cancelled.
#[derive(Debug)]
#[must_use = "dropping it gives up on the notices"]
pub struct Saving {
    center: ApprovalCenter,
    seq: u64,
    progress: Arc<Progress>,
    done: oneshot::Receiver<()>,
}

impl Saving {
    /// The job for the saver, and what the request's handler waits on.
    pub(super) fn new(center: &ApprovalCenter, seq: u64, texts: NoticeTexts) -> (Job, Self) {
        let progress = Arc::new(Progress(Mutex::new((0..texts.len()).collect())));
        let (done, acked) = oneshot::channel();
        let job = Job {
            center: center.clone(),
            seq,
            texts,
            progress: Arc::clone(&progress),
            done,
        };
        let saving = Self {
            center: center.clone(),
            seq,
            progress,
            done: acked,
        };
        (job, saving)
    }

    /// Wait until the notices are saved, at most [`SAVE_WAIT`]. Each one that is
    /// not saved by then never is, and is recorded as such.
    pub async fn done(mut self) {
        let why = match tokio::time::timeout(SAVE_WAIT, &mut self.done).await {
            Ok(Ok(())) => return,
            Ok(Err(_)) => NoticeNotSaved::WriteFailed,
            Err(_) => NoticeNotSaved::TimedOut,
        };
        for index in self.progress.take_rest() {
            self.center.notice_not_saved(self.seq, index, why);
        }
    }
}

impl Drop for Saving {
    fn drop(&mut self) {
        self.progress.take_rest();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::approval::{ApprovalNoticeView, DecidedBy};
    use crate::tui::session::approvals::{STAGED_PREFIX, read_saved_notice};
    use crate::tui::session::cleanup::Retention;
    use crate::tui::session::recorder::Faults;
    use crate::tui::session::{Session, SessionRoot, SessionSlot, SessionStart};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A center whose session, under `root`, saves at most `cap` bytes of notices.
    fn recording(root: &Path, cap: Option<u64>) -> (Arc<SessionSlot>, ApprovalCenter, PathBuf) {
        let faults = Faults {
            notices_cap: cap,
            ..Faults::default()
        };
        let session = Session::open_with(
            &SessionRoot::new(root),
            SessionStart::default(),
            Retention::default(),
            faults,
        )
        .expect("opens");
        let dir = session.dir().to_path_buf();
        let slot = Arc::new(SessionSlot::new());
        slot.install(session);
        let center = ApprovalCenter::for_session(Arc::clone(&slot));
        (slot, center, dir)
    }

    fn asked(center: &ApprovalCenter, notices: usize) -> u64 {
        let notice = ApprovalNoticeView {
            name: "plan".into(),
            sources: Vec::new(),
        };
        center.settled(
            "//a:b",
            &vec![notice; notices],
            true,
            DecidedBy::AutoApprove,
        )
    }

    fn not_saved(center: &ApprovalCenter) -> Vec<(usize, NoticeNotSaved)> {
        let history = center.history();
        history.entries()[0].not_saved.clone()
    }

    fn unread(notices: usize, read: ReadNotice) -> NoticeTexts {
        NoticeTexts::Unread {
            roots: NoticeRoots {
                home: PathBuf::new(),
                root: PathBuf::new(),
            },
            sources: vec![Vec::new(); notices],
            read,
        }
    }

    /// Files of the session that hold a notice, whole or in part. The recorder's
    /// own temporary files, which come and go beside them, do not count.
    fn notice_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("session dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("notice-") || n.starts_with(STAGED_PREFIX))
            .collect()
    }

    /// A text past the session's limit is recorded as such. The others are saved.
    #[tokio::test]
    async fn a_text_past_the_limit_is_recorded() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_slot, center, dir) = recording(root.path(), Some(4));
        let seq = asked(&center, 2);
        let texts = NoticeTexts::Read(vec![Some("12345".into()), Some("1234".into())]);
        center
            .save_notices(seq, texts)
            .expect("records")
            .done()
            .await;
        assert_eq!(not_saved(&center), [(0, NoticeNotSaved::SessionLimit)]);
        assert_eq!(read_saved_notice(&dir, seq, 1).as_deref(), Some("1234"));
    }

    /// A reader that panics costs its own notice only, and leaves a record.
    #[tokio::test]
    async fn a_panicked_read_is_recorded_and_the_saver_goes_on() {
        fn panics(_: &NoticeRoots, _: &[NoticeSource]) -> Option<String> {
            panic!("injected reader panic");
        }
        let root = tempfile::tempdir().expect("tempdir");
        let (_slot, center, dir) = recording(root.path(), None);
        let seq = asked(&center, 1);
        let saving = center
            .save_notices(seq, unread(1, panics))
            .expect("records");
        saving.done().await;
        assert_eq!(not_saved(&center), [(0, NoticeNotSaved::ReadFailed)]);
        let next = asked(&center, 1);
        let texts = NoticeTexts::Read(vec![Some("next".into())]);
        center
            .save_notices(next, texts)
            .expect("records")
            .done()
            .await;
        assert_eq!(read_saved_notice(&dir, next, 0).as_deref(), Some("next"));
    }

    /// A save that the request gave up on leaves no file when it ends at last, and
    /// each of its notices has one record. The saver then serves the next request.
    #[tokio::test]
    async fn a_late_save_leaves_no_file() {
        static OPEN: AtomicBool = AtomicBool::new(false);
        fn slow(_: &NoticeRoots, _: &[NoticeSource]) -> Option<String> {
            while !OPEN.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Some("late".into())
        }
        let root = tempfile::tempdir().expect("tempdir");
        let (_slot, center, dir) = recording(root.path(), None);
        let seq = asked(&center, 2);
        let saving = center.save_notices(seq, unread(2, slow)).expect("records");
        saving.done().await;
        let timed_out = [(0, NoticeNotSaved::TimedOut), (1, NoticeNotSaved::TimedOut)];
        assert_eq!(not_saved(&center), timed_out);

        OPEN.store(true, Ordering::Release);
        // One thread serves the requests in order, so the late save is over when
        // this one is.
        let next = asked(&center, 1);
        let texts = NoticeTexts::Read(vec![Some("next".into())]);
        center
            .save_notices(next, texts)
            .expect("records")
            .done()
            .await;
        assert_eq!(
            notice_files(&dir),
            [crate::tui::session::approvals::notice_file(next, 0)]
        );
        assert_eq!(not_saved(&center), timed_out);
    }

    /// A cancelled request gives up on its notices without a record.
    #[tokio::test]
    async fn a_dropped_save_records_nothing() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_slot, center, dir) = recording(root.path(), None);
        let seq = asked(&center, 1);
        let texts = NoticeTexts::Read(vec![Some("plan".into())]);
        let (job, saving) = Saving::new(&center, seq, texts);
        drop(saving);
        job.run();
        assert_eq!(not_saved(&center), []);
        assert_eq!(notice_files(&dir), [""; 0]);
    }

    /// A text written before the session finished does not become a file after it.
    #[test]
    fn a_finished_session_takes_no_notice() {
        let root = tempfile::tempdir().expect("tempdir");
        let (slot, center, dir) = recording(root.path(), None);
        let staged = center.stage_notice(1, 0, "late").expect("staged");
        assert_eq!(notice_files(&dir).len(), 1, "a staged text counts");
        slot.finish(Some(0));
        assert_eq!(staged.keep(), Err(NoticeNotSaved::WriteFailed));
        assert_eq!(notice_files(&dir), [""; 0]);
    }
}
