//! One download state per model id.
//!
//! A cancelled download keeps its entry, as `Cancelling`, until its own task
//! has unwound, and a new start for that id waits for it. Only the claim that
//! owns an entry, named by its generation, removes it, so a late unwind can
//! never take a newer download's cancel token with it. A cancel withdraws
//! every start still waiting, including ones an unwind already woke that
//! have not started yet.

use super::lock_model_state;
use hf_hub::api::tokio::CancellationToken;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running,
    Cancelling,
}

struct Entry {
    generation: u64,
    phase: Phase,
    cancel: CancellationToken,
    ended: CancellationToken,
    /// Cancels the starts waiting so far; a cancel swaps in a fresh one for
    /// the starts that come after it. Each waiting start holds a clone, so
    /// the count tells whether any still waits.
    queued: Arc<CancellationToken>,
}

enum Begin {
    Started {
        generation: u64,
        cancel: CancellationToken,
    },
    Running,
    Cancelling {
        ended: CancellationToken,
        queued: Arc<CancellationToken>,
    },
}

#[derive(Default)]
pub(super) struct Downloads {
    next_generation: u64,
    entries: HashMap<String, Entry>,
    /// The `queued` token of an ended download that starts still hold: they
    /// were woken and have not asked again yet, and a cancel that lands
    /// before they do still withdraws them.
    woken: HashMap<String, Arc<CancellationToken>>,
}

/// Whether a start other than the registry still holds `queued`.
fn held(queued: &Arc<CancellationToken>) -> bool {
    Arc::strong_count(queued) > 1
}

impl Downloads {
    fn begin(&mut self, model_id: &str) -> Begin {
        if let Some(entry) = self.entries.get(model_id) {
            return match entry.phase {
                Phase::Running => Begin::Running,
                Phase::Cancelling => Begin::Cancelling {
                    ended: entry.ended.clone(),
                    queued: entry.queued.clone(),
                },
            };
        }
        let queued = self.woken.remove(model_id).filter(held).unwrap_or_default();
        self.next_generation += 1;
        let cancel = CancellationToken::new();
        self.entries.insert(
            model_id.to_string(),
            Entry {
                generation: self.next_generation,
                phase: Phase::Running,
                cancel: cancel.clone(),
                ended: CancellationToken::new(),
                queued,
            },
        );
        Begin::Started {
            generation: self.next_generation,
            cancel,
        }
    }

    fn finish(&mut self, model_id: &str, generation: u64) {
        if self
            .entries
            .get(model_id)
            .is_some_and(|entry| entry.generation == generation)
        {
            if let Some(entry) = self.entries.remove(model_id) {
                if held(&entry.queued) {
                    self.woken.insert(model_id.to_string(), entry.queued);
                }
                entry.ended.cancel();
            }
        }
    }

    /// Cancels a running download, or the starts still waiting to begin
    /// one. Returns whether either was in flight for `model_id`.
    pub(super) fn cancel(&mut self, model_id: &str) -> bool {
        let Some(entry) = self.entries.get_mut(model_id) else {
            return self
                .woken
                .remove(model_id)
                .filter(held)
                .map(|queued| queued.cancel())
                .is_some();
        };
        std::mem::take(&mut entry.queued).cancel();
        if entry.phase == Phase::Running {
            entry.cancel.cancel();
            entry.phase = Phase::Cancelling;
        }
        true
    }

    /// Whether `model_id` is downloading and not cancelled: the row's
    /// "downloading" state.
    pub(super) fn is_running(&self, model_id: &str) -> bool {
        self.entries
            .get(model_id)
            .is_some_and(|entry| entry.phase == Phase::Running)
    }

    /// Whether a task, running or still unwinding, may write `model_id`'s files.
    pub(super) fn is_active(&self, model_id: &str) -> bool {
        self.entries.contains_key(model_id)
    }

    pub(super) fn active_ids(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }
}

/// Ownership of one model's download, released when dropped.
pub(super) struct DownloadClaim<'a> {
    downloads: &'a Mutex<Downloads>,
    model_id: String,
    generation: u64,
    pub(super) cancel: CancellationToken,
}

impl Drop for DownloadClaim<'_> {
    fn drop(&mut self) {
        lock_model_state(self.downloads).finish(&self.model_id, self.generation);
    }
}

/// Claims `model_id`'s download. `None` when one is already running, which
/// the caller joins, or when the start was cancelled while it waited for a
/// cancelled download to unwind.
pub(super) async fn claim<'a>(
    downloads: &'a Mutex<Downloads>,
    model_id: &str,
) -> Option<DownloadClaim<'a>> {
    loop {
        let (ended, queued) = match lock_model_state(downloads).begin(model_id) {
            Begin::Started { generation, cancel } => {
                return Some(DownloadClaim {
                    downloads,
                    model_id: model_id.to_string(),
                    generation,
                    cancel,
                })
            }
            Begin::Running => return None,
            Begin::Cancelling { ended, queued } => (ended, queued),
        };
        ended.cancelled().await;
        if queued.is_cancelled() {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn download_again_after_cancel_stays_cancellable_once_the_old_one_unwinds() {
        let downloads = Mutex::new(Downloads::default());
        let first = claim(&downloads, "m").await.expect("first download starts");
        assert!(lock_model_state(&downloads).cancel("m"));

        let (second, ()) = tokio::join!(claim(&downloads, "m"), async { drop(first) });
        let second = second.expect("second download starts once the first has unwound");

        assert!(lock_model_state(&downloads).is_running("m"));
        assert!(lock_model_state(&downloads).cancel("m"));
        assert!(second.cancel.is_cancelled());
    }

    #[tokio::test]
    async fn a_cancel_while_the_next_download_waits_keeps_it_from_starting() {
        let downloads = Mutex::new(Downloads::default());
        let first = claim(&downloads, "m").await.expect("first download starts");
        lock_model_state(&downloads).cancel("m");

        let (second, ()) = tokio::join!(claim(&downloads, "m"), async {
            lock_model_state(&downloads).cancel("m");
            drop(first);
        });

        assert!(second.is_none());
        assert!(!lock_model_state(&downloads).is_active("m"));
    }

    #[tokio::test]
    async fn a_cancel_after_the_old_download_unwinds_still_stops_the_waiting_start() {
        let downloads = Mutex::new(Downloads::default());
        let first = claim(&downloads, "m").await.expect("first download starts");
        lock_model_state(&downloads).cancel("m");

        let (second, cancelled) = tokio::join!(claim(&downloads, "m"), async {
            drop(first);
            lock_model_state(&downloads).cancel("m")
        });

        assert!(cancelled, "the cancel found the waiting start");
        assert!(second.is_none());
        assert!(!lock_model_state(&downloads).is_active("m"));
    }

    /// One download task as the registry's callers drive it.
    enum Task {
        Idle,
        Holding(u64, CancellationToken),
        Waiting(CancellationToken, Arc<CancellationToken>),
        Done,
    }

    /// Task `t` asks to start, as `claim` does: first, or again after the
    /// download it waited behind ended and it let go of what it waited on.
    fn start(downloads: &mut Downloads, tasks: &mut [Task], t: usize) {
        tasks[t] = match downloads.begin("m") {
            Begin::Started { generation, cancel } => Task::Holding(generation, cancel),
            Begin::Running => Task::Done,
            Begin::Cancelling { ended, queued } => Task::Waiting(ended, queued),
        };
    }

    const TASKS: usize = 3;
    /// Start, wake and unwind for each task, then cancel.
    const ACTIONS: usize = 3 * TASKS + 1;

    /// What a replay left: the registry, the tasks, whether its last step
    /// cancelled a live download, and whether a start took the download
    /// after a cancel landed while it waited.
    struct Replayed {
        downloads: Downloads,
        tasks: Vec<Task>,
        cancelled_live: bool,
        withdrawn_start_held: bool,
    }

    /// Plays `steps` from a fresh registry. `None` when a step is not
    /// possible from where the earlier ones left the tasks.
    fn replay(steps: &[usize]) -> Option<Replayed> {
        let mut downloads = Downloads::default();
        let mut tasks: Vec<Task> = (0..TASKS).map(|_| Task::Idle).collect();
        let mut withdrawn = [false; TASKS];
        let mut cancelled_live = false;
        let mut withdrawn_start_held = false;
        for &action in steps {
            let t = action % TASKS;
            cancelled_live = false;
            match action / TASKS {
                0 if matches!(tasks[t], Task::Idle) => start(&mut downloads, &mut tasks, t),
                1 => match std::mem::replace(&mut tasks[t], Task::Idle) {
                    Task::Waiting(ended, queued) if ended.is_cancelled() => {
                        if queued.is_cancelled() {
                            tasks[t] = Task::Done;
                        } else {
                            drop(queued);
                            start(&mut downloads, &mut tasks, t);
                            withdrawn_start_held |=
                                withdrawn[t] && matches!(tasks[t], Task::Holding(..));
                        }
                    }
                    _ => return None,
                },
                2 => match &tasks[t] {
                    Task::Holding(generation, _) => {
                        downloads.finish("m", *generation);
                        tasks[t] = Task::Done;
                    }
                    _ => return None,
                },
                3 if t == 0 => {
                    cancelled_live = downloads.is_running("m");
                    for (task, withdrawn) in tasks.iter().zip(&mut withdrawn) {
                        *withdrawn |= matches!(task, Task::Waiting(..));
                    }
                    downloads.cancel("m");
                }
                _ => return None,
            }
        }
        Some(Replayed {
            downloads,
            tasks,
            cancelled_live,
            withdrawn_start_held,
        })
    }

    /// The invariants of tla/ModelDownloadFixed.tla, checked on this code
    /// rather than on the model: for every order of up to nine starts,
    /// wakes, unwinds and cancels across three tasks, at most one task
    /// writes the files (OneWriter), a cancel reaches the live download
    /// (CancelReachesLive), and the row shows downloading exactly while an
    /// uncancelled task holds the download (RowShowsLive). Files count as
    /// in use exactly while a task holds them, and a start a cancel
    /// withdrew while it waited never takes the download.
    #[test]
    fn every_order_of_starts_and_cancels_keeps_one_cancellable_writer() {
        fn explore(steps: &mut Vec<usize>, depth: usize, checked: &mut usize) {
            let Some(replayed) = replay(steps) else {
                return;
            };
            *checked += 1;
            let downloads = &replayed.downloads;
            let holding: Vec<&CancellationToken> = replayed
                .tasks
                .iter()
                .filter_map(|task| match task {
                    Task::Holding(_, cancel) => Some(cancel),
                    _ => None,
                })
                .collect();
            assert!(holding.len() <= 1, "{steps:?}: two writers");
            assert_eq!(
                downloads.is_active("m"),
                !holding.is_empty(),
                "{steps:?}: files in use disagree with the writer"
            );
            if replayed.cancelled_live {
                assert!(
                    holding.iter().all(|cancel| cancel.is_cancelled()),
                    "{steps:?}: a cancel missed the live download"
                );
            }
            assert!(
                !replayed.withdrawn_start_held,
                "{steps:?}: a withdrawn start took the download"
            );
            assert_eq!(
                downloads.is_running("m"),
                holding.iter().any(|cancel| !cancel.is_cancelled()),
                "{steps:?}: the row disagrees with the live download"
            );
            if depth == 0 {
                return;
            }
            for action in 0..ACTIONS {
                steps.push(action);
                explore(steps, depth - 1, checked);
                steps.pop();
            }
        }
        let mut checked = 0;
        explore(&mut Vec::new(), 9, &mut checked);
        assert!(checked > 10_000, "only {checked} reachable orders");
    }
}
