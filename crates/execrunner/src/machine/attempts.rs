//! Finds a value that is slow to find once, for all the targets that need it.

use std::future::Future;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

/// After this many failures heph does not try again.
const MAX_ATTEMPTS: u32 = 2;

/// A value that the first caller finds.
///
/// Callers that ask during an attempt share its result, also when it fails. After
/// a failure one later caller tries again, and after that nobody does. An attempt
/// that is dropped, because its run was cancelled, does not count.
#[derive(Debug)]
pub struct Attempts<T> {
    found: OnceLock<T>,
    failed: AtomicU32,
    /// Why the last attempt failed. Locked during an attempt.
    last: tokio::sync::Mutex<Arc<str>>,
}

impl<T> Default for Attempts<T> {
    fn default() -> Self {
        Self {
            found: OnceLock::new(),
            failed: AtomicU32::new(0),
            last: tokio::sync::Mutex::new(Arc::from("")),
        }
    }
}

impl<T: Clone> Attempts<T> {
    /// The value, or why it could not be found.
    pub async fn get<F>(&self, attempt: impl FnOnce() -> F) -> Result<T, Arc<str>>
    where
        F: Future<Output = anyhow::Result<T>>,
    {
        if let Some(found) = self.found.get() {
            return Ok(found.clone());
        }
        let before = self.failed.load(Ordering::Acquire);
        let mut last = self.last.lock().await;
        if let Some(found) = self.found.get() {
            return Ok(found.clone());
        }
        let failed = self.failed.load(Ordering::Acquire);
        if failed > before || failed >= MAX_ATTEMPTS {
            return Err(Arc::clone(&last));
        }
        match attempt().await {
            Ok(found) => Ok(self.found.get_or_init(|| found).clone()),
            Err(e) => {
                *last = Arc::from(format!("{e:#}"));
                self.failed.fetch_add(1, Ordering::Release);
                Err(Arc::clone(&last))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn ask_together(cell: &Arc<Attempts<u32>>, tries: &Arc<AtomicU32>, fails: bool) -> usize {
        let mut asking = tokio::task::JoinSet::new();
        for _ in 0..10_000 {
            let (cell, tries) = (Arc::clone(cell), Arc::clone(tries));
            asking.spawn(async move {
                cell.get(|| async {
                    tries.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    anyhow::ensure!(!fails, "no answer");
                    Ok(7)
                })
                .await
            });
        }
        let answers = asking.join_all().await;
        answers.iter().filter(|a| a.is_ok()).count()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ten_thousand_commands_look_once() {
        let (cell, tries) = (Arc::default(), Arc::default());
        assert_eq!(ask_together(&cell, &tries, false).await, 10_000);
        assert_eq!(tries.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failure_is_shared_and_tried_at_most_once_more() {
        let (cell, tries) = (Arc::default(), Arc::default());
        for _ in 0..3 {
            assert_eq!(ask_together(&cell, &tries, true).await, 0);
        }
        assert_eq!(tries.load(Ordering::SeqCst), 2);
    }

    /// If each caller that shares a failure counted as an attempt, the first
    /// failure would be the last, and a second look could not succeed.
    #[tokio::test]
    async fn a_failure_that_callers_share_is_one_attempt() {
        let (cell, tries) = (Attempts::<u32>::default(), AtomicU32::new(0));
        for expected in [1, 2, 2] {
            // `join_all` starts every caller before the first attempt fails.
            let asking = (0..10).map(|_| {
                cell.get(|| async {
                    tries.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    anyhow::bail!("no answer")
                })
            });
            let answers = futures::future::join_all(asking).await;
            assert!(answers.iter().all(Result::is_err));
            assert_eq!(tries.load(Ordering::SeqCst), expected);
        }
    }

    #[tokio::test]
    async fn a_dropped_attempt_does_not_count() {
        let cell: Attempts<u32> = Attempts::default();
        for _ in 0..5 {
            let hangs = cell.get(std::future::pending);
            let soon = std::time::Duration::from_millis(1);
            tokio::time::timeout(soon, hangs)
                .await
                .expect_err("it hangs");
        }
        assert_eq!(cell.get(|| async { Ok(1) }).await.expect("found"), 1);
    }
}
