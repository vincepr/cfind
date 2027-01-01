//! Runs work that mostly waits for the disk on more threads than there are cores. A disk serves many
//! requests at a time much faster than one after the other.

use std::{
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
        mpsc::sync_channel,
    },
    thread,
};

use anyhow::Result;
use rayon::prelude::*;

/// Requests to the disk at a time. More gained nothing on an NVMe drive.
const THREADS: usize = 16;

/// Runs `work` so that its parallel iterators use more threads than there are cores.
pub fn with_more_threads<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    let threads = THREADS.max(rayon::current_num_threads());
    match rayon::ThreadPoolBuilder::new().num_threads(threads).build() {
        Ok(pool) => pool.install(work),
        Err(_) => work(),
    }
}

/// Calls `process` in parallel for every item with what `read` returned for it. Groups of items are
/// read ahead in order, at most twice `THREADS` of them at a time. Every processing thread calls
/// `start` with its number before its first item. Stops early at an error.
pub fn read_ahead<I: Copy + Send + Sync, T: Send>(
    groups: &[&[I]],
    start: impl Fn(usize) -> Result<()> + Sync,
    read: impl Fn(I) -> T + Sync,
    process: impl Fn(I, T) -> Result<()> + Sync,
) -> Result<()> {
    let (next, read) = (AtomicUsize::new(0), &read);
    thread::scope(|scope| {
        // Dropping the receiver, here or while unwinding, is what ends the readers early.
        let (sender, receiver) = sync_channel(THREADS);
        let receiver = Mutex::new(Some(receiver));
        let mut readers = 0;
        for _ in 0..THREADS.min(groups.len()) {
            let (sender, next) = (sender.clone(), &next);
            let read_groups = move || {
                while let Some(group) = groups.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let loaded = group.iter().map(|item| (*item, read(*item)));
                    if sender.send(loaded.collect::<Vec<_>>()).is_err() {
                        return;
                    }
                }
            };
            // Containers can limit the number of threads, and fewer readers are enough.
            match thread::Builder::new().spawn_scoped(scope, read_groups) {
                Ok(_) => readers += 1,
                Err(_) => break,
            }
        }
        drop(sender);
        let receive = || {
            let receiver = receiver.lock().unwrap_or_else(PoisonError::into_inner);
            receiver.as_ref()?.recv().ok()
        };
        let work = |thread| {
            start(thread)?;
            while let Some(loaded) = receive() {
                for (item, content) in loaded {
                    process(item, content)?;
                }
            }
            if readers == 0 {
                while let Some(group) = groups.get(next.fetch_add(1, Ordering::Relaxed)) {
                    group
                        .iter()
                        .try_for_each(|item| process(*item, read(*item)))?;
                }
            }
            Ok(())
        };
        (0..rayon::current_num_threads())
            .into_par_iter()
            .with_max_len(1)
            .try_for_each(|thread| {
                work(thread).inspect_err(|_| {
                    *receiver.lock().unwrap_or_else(PoisonError::into_inner) = None;
                })
            })
    })
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        panic::{self, AssertUnwindSafe},
    };

    use super::*;

    #[test]
    fn every_item_is_processed_once_with_what_was_read() {
        let items = (0..5_000).collect::<Vec<usize>>();
        for group_size in [1, 7, 10_000] {
            let groups = items.chunks(group_size).collect::<Vec<_>>();
            let seen = Mutex::new(Vec::new());
            read_ahead(
                &groups,
                |_| Ok(()),
                |item| item * 2,
                |item, read| {
                    assert_eq!(read, item * 2);
                    seen.lock().unwrap().push(item);
                    Ok(())
                },
            )
            .unwrap();
            let seen = seen.into_inner().unwrap();
            assert_eq!(seen.len(), items.len());
            assert_eq!(seen.into_iter().collect::<BTreeSet<_>>().len(), items.len());
        }
        read_ahead(&[], |_| Ok(()), |item: usize| item, |_, _| Ok(())).unwrap();
    }

    #[test]
    fn an_error_or_panic_ends_the_readers() {
        let items = (0..200_000).collect::<Vec<usize>>();
        let groups = items.chunks(1).collect::<Vec<_>>();
        let reads = AtomicUsize::new(0);
        let read = |item| {
            reads.fetch_add(1, Ordering::Relaxed);
            item
        };
        let error =
            read_ahead(&groups, |_| Ok(()), read, |_, _| anyhow::bail!("broken")).unwrap_err();
        assert_eq!(error.to_string(), "broken");
        assert!(reads.load(Ordering::Relaxed) < items.len());

        let one_thread = rayon::ThreadPoolBuilder::new().num_threads(1).build();
        one_thread.unwrap().install(|| {
            let process = |_, _| panic!("expected by the test");
            let run = AssertUnwindSafe(|| read_ahead(&groups, |_| Ok(()), |item| item, process));
            panic::catch_unwind(run).unwrap_err();
        });
    }

    #[test]
    fn more_threads_are_available() {
        assert!(with_more_threads(rayon::current_num_threads) >= THREADS);
    }
}
