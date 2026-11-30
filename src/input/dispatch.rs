//! Hook callbacks only enqueue work. All actions and drag work run on the existing hotkey
//! message thread; no worker per event, extra input thread, or idle wake-up is needed.
//!
//! Pointer motion can arrive faster than the message thread applies it (a 1000 Hz mouse
//! against a `SetWindowPos` per preview frame).  Motion that only describes "where the
//! pointer is now" is queued with [`send_coalesced`]: a newer sample merges into an older one
//! *only while that older one is still the last item in the queue*.  Anything queued between
//! them (a key action, a button release, a grab start) keeps both samples apart, so ordering
//! against every other piece of input is exactly what it was.
use crate::overlay::thumbnail_overview::OverviewCommand;
use crate::utils::Point;
use parking_lot::Mutex;
use std::any::Any;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_USER};

use super::Action;

pub const WM_INPUT_WORK: u32 = WM_USER + 305;
pub enum Work {
    Action(Action),
    OverviewAccept(Point),
    OverviewSelection(OverviewCommand),
    /// A `unified-grid` arrow chord: the two arrow presses were merged into one diagonal
    /// action, so the engine continues from the state the first arrow started on.
    ChordedAction(Action),
    Recent(super::recent::RecentInput),
    Task(Box<dyn FnOnce() + Send>),
}

/// Kinds of queued motion whose newer sample supersedes an older one waiting at the tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Coalesce {
    /// Interactive move / resize / column-reorder preview motion.
    Grab,
    /// Drag-and-drop edge observation of an active foreign drag.
    Drag,
    /// Mod+middle spatial gesture motion.
    Gesture,
}

/// The coalescible sample behind the last queued item.  The queued task holds the other
/// reference and empties the slot when it runs; the slot is only reachable from here until
/// [`take`] hands the queue to the consumer, so a merge never races the task that runs it.
struct Tail {
    key: Coalesce,
    sample: Arc<dyn Any + Send + Sync>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pushed {
    /// Folded into the sample already waiting at the tail: no new item, no wake-up.
    Merged,
    /// Appended; `wake` when the queue was empty and the consumer must be told.
    Queued { wake: bool },
}

struct Queue {
    work: VecDeque<Work>,
    tail: Option<Tail>,
}

impl Queue {
    const fn new() -> Self {
        Self {
            work: VecDeque::new(),
            tail: None,
        }
    }

    fn push(&mut self, work: Work) -> bool {
        let wake = self.work.is_empty();
        self.work.push_back(work);
        self.tail = None;
        wake
    }

    /// `merge` folds a newer sample into the pending one and returns true, or returns false
    /// when the two must stay separate (a different gesture).  `run` receives the merged
    /// sample on the consumer.
    fn push_coalesced<T: Send + 'static>(
        &mut self,
        key: Coalesce,
        sample: T,
        merge: impl FnOnce(&mut T, &T) -> bool,
        run: impl FnOnce(T) + Send + 'static,
    ) -> Pushed {
        if let Some(tail) = self.tail.as_ref().filter(|tail| tail.key == key) {
            if let Some(slot) = tail.sample.downcast_ref::<Mutex<Option<T>>>() {
                if slot
                    .lock()
                    .as_mut()
                    .is_some_and(|pending| merge(pending, &sample))
                {
                    return Pushed::Merged;
                }
            }
        }
        let slot = Arc::new(Mutex::new(Some(sample)));
        let queued = Arc::clone(&slot);
        let wake = self.push(Work::Task(Box::new(move || {
            // Taken before running so the sample's own locks are not nested in the slot's.
            let sample = queued.lock().take();
            if let Some(sample) = sample {
                run(sample);
            }
        })));
        self.tail = Some(Tail { key, sample: slot });
        Pushed::Queued { wake }
    }

    fn clear(&mut self) {
        self.work.clear();
        self.tail = None;
    }

    fn take(&mut self) -> VecDeque<Work> {
        self.tail = None;
        std::mem::take(&mut self.work)
    }
}

static THREAD: AtomicU32 = AtomicU32::new(0);
static QUEUE: Mutex<Queue> = Mutex::new(Queue::new());

pub fn initialize(thread: u32) {
    THREAD.store(thread, Ordering::Release);
}
pub fn shutdown() {
    THREAD.store(0, Ordering::Release);
    QUEUE.lock().clear();
}
fn wake(thread: u32, queue: &mut Queue) -> bool {
    if unsafe { PostThreadMessageW(thread, WM_INPUT_WORK, WPARAM(0), LPARAM(0)) }.is_err() {
        queue.clear();
        return false;
    }
    true
}
fn enqueue(work: Work) -> bool {
    let thread = THREAD.load(Ordering::Acquire);
    if thread == 0 {
        return false;
    }
    let mut queue = QUEUE.lock();
    if queue.push(work) {
        return wake(thread, &mut queue);
    }
    true
}
/// Queue pointer motion that a newer sample may supersede while it is still the last queued
/// item (see the module comment).  True when the sample was queued or merged.
pub(crate) fn send_coalesced<T: Send + 'static>(
    key: Coalesce,
    sample: T,
    merge: impl FnOnce(&mut T, &T) -> bool,
    run: impl FnOnce(T) + Send + 'static,
) -> bool {
    let thread = THREAD.load(Ordering::Acquire);
    if thread == 0 {
        return false;
    }
    let mut queue = QUEUE.lock();
    match queue.push_coalesced(key, sample, merge, run) {
        Pushed::Queued { wake: true } => wake(thread, &mut queue),
        Pushed::Queued { wake: false } | Pushed::Merged => true,
    }
}
pub fn is_initialized() -> bool {
    THREAD.load(Ordering::Acquire) != 0
}
pub fn send_recent(input: super::recent::RecentInput) -> bool {
    enqueue(Work::Recent(input))
}
pub fn send(action: Action) -> bool {
    enqueue(Work::Action(action))
}
pub fn send_overview_accept(point: Point) -> bool {
    enqueue(Work::OverviewAccept(point))
}
pub fn send_overview_selection(command: OverviewCommand) -> bool {
    enqueue(Work::OverviewSelection(command))
}
/// Queue the second half of a `unified-grid` arrow chord.
pub fn send_chorded(action: Action) -> bool {
    enqueue(Work::ChordedAction(action))
}
pub fn send_work(work: Box<dyn FnOnce() + Send>) -> bool {
    enqueue(Work::Task(work))
}
pub fn take() -> VecDeque<Work> {
    QUEUE.lock().take()
}

#[cfg(test)]
mod tests {
    use super::*;

    type Log = Arc<Mutex<Vec<String>>>;

    fn task(log: &Log, name: &str) -> Work {
        let log = Arc::clone(log);
        let name = name.to_string();
        Work::Task(Box::new(move || log.lock().push(name)))
    }

    fn motion(queue: &mut Queue, log: &Log, key: Coalesce, gesture: u32, x: i32) -> Pushed {
        let log = Arc::clone(log);
        queue.push_coalesced(
            key,
            (gesture, vec![x]),
            |pending: &mut (u32, Vec<i32>), next: &(u32, Vec<i32>)| {
                if pending.0 != next.0 {
                    return false;
                }
                pending.1.extend_from_slice(&next.1);
                true
            },
            move |(gesture, xs)| log.lock().push(format!("{key:?}:{gesture}:{xs:?}")),
        )
    }

    fn run(queue: &mut Queue) -> usize {
        let work = queue.take();
        let n = work.len();
        for item in work {
            match item {
                Work::Task(task) => task(),
                _ => unreachable!("tests only queue tasks"),
            }
        }
        n
    }

    #[test]
    fn adjacent_motion_merges_without_waking_the_consumer_again() {
        let log = Log::default();
        let mut queue = Queue::new();
        let g = Coalesce::Grab;
        assert_eq!(
            motion(&mut queue, &log, g, 1, 10),
            Pushed::Queued { wake: true }
        );
        assert_eq!(motion(&mut queue, &log, g, 1, 20), Pushed::Merged);
        assert_eq!(motion(&mut queue, &log, g, 1, 30), Pushed::Merged);
        assert_eq!(run(&mut queue), 1);
        assert_eq!(*log.lock(), ["Grab:1:[10, 20, 30]"]);
    }

    #[test]
    fn other_work_between_samples_keeps_them_apart_and_ordered() {
        let log = Log::default();
        let mut queue = Queue::new();
        let g = Coalesce::Grab;
        motion(&mut queue, &log, g, 1, 10);
        motion(&mut queue, &log, g, 1, 11);
        assert!(!queue.push(task(&log, "release")));
        assert_eq!(
            motion(&mut queue, &log, g, 1, 20),
            Pushed::Queued { wake: false }
        );
        assert_eq!(motion(&mut queue, &log, g, 1, 21), Pushed::Merged);
        assert_eq!(run(&mut queue), 3);
        assert_eq!(
            *log.lock(),
            ["Grab:1:[10, 11]", "release", "Grab:1:[20, 21]"]
        );
    }

    #[test]
    fn different_kinds_and_refused_merges_queue_separately() {
        let log = Log::default();
        let mut queue = Queue::new();
        motion(&mut queue, &log, Coalesce::Grab, 1, 10);
        assert_eq!(
            motion(&mut queue, &log, Coalesce::Drag, 1, 20),
            Pushed::Queued { wake: false }
        );
        // Same kind, different gesture: the merge refuses it.
        assert_eq!(
            motion(&mut queue, &log, Coalesce::Drag, 2, 30),
            Pushed::Queued { wake: false }
        );
        assert_eq!(
            motion(&mut queue, &log, Coalesce::Drag, 2, 31),
            Pushed::Merged
        );
        assert_eq!(run(&mut queue), 3);
        assert_eq!(
            *log.lock(),
            ["Grab:1:[10]", "Drag:1:[20]", "Drag:2:[30, 31]"]
        );
    }

    #[test]
    fn taken_work_is_never_merged_into() {
        let log = Log::default();
        let mut queue = Queue::new();
        let g = Coalesce::Gesture;
        motion(&mut queue, &log, g, 1, 10);
        let taken = queue.take();
        // The consumer owns the taken sample now; a new one starts a new item and wakes it.
        assert_eq!(
            motion(&mut queue, &log, g, 1, 20),
            Pushed::Queued { wake: true }
        );
        for item in taken {
            if let Work::Task(task) = item {
                task();
            }
        }
        run(&mut queue);
        assert_eq!(*log.lock(), ["Gesture:1:[10]", "Gesture:1:[20]"]);
    }

    #[test]
    fn clearing_forgets_the_tail() {
        let log = Log::default();
        let mut queue = Queue::new();
        motion(&mut queue, &log, Coalesce::Grab, 1, 10);
        queue.clear();
        assert_eq!(
            motion(&mut queue, &log, Coalesce::Grab, 1, 20),
            Pushed::Queued { wake: true }
        );
        run(&mut queue);
        assert_eq!(*log.lock(), ["Grab:1:[20]"]);
    }
}
