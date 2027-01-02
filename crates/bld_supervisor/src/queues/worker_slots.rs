use bld_core::workers::Worker;
use std::collections::{HashSet, VecDeque};
use tokio::sync::oneshot;

pub trait SlotItem {
    fn has_exited(&mut self) -> bool;
    fn has_pid(&self, pid: u32) -> bool;
    fn has_run_id(&self, run_id: &str) -> bool;
}

impl SlotItem for Worker {
    fn has_exited(&mut self) -> bool {
        Worker::has_exited(self)
    }

    fn has_pid(&self, pid: u32) -> bool {
        Worker::has_pid(self, pid)
    }

    fn has_run_id(&self, run_id: &str) -> bool {
        Worker::has_run_id(self, run_id)
    }
}

/// Keeps track of which workers hold one of the limited slots and which are put aside.
///
/// - `active` workers are spawned and hold a slot.
/// - `parked` workers are spawned but only wait for remote runs, so they hold no slot.
/// - `resuming` workers are parked workers that asked for a slot and haven't received it yet.
/// - `backlog` workers haven't been spawned yet.
pub struct WorkerSlots<T> {
    capacity: usize,
    max_waiting: usize,
    active: Vec<T>,
    parked: Vec<T>,
    resuming: VecDeque<(T, oneshot::Sender<()>)>,
    backlog: VecDeque<T>,
    waiting: HashSet<u32>,
}

#[derive(Debug, PartialEq)]
pub enum RemovedWorker<T> {
    Spawned(T),
    Queued(T),
}

impl<T: SlotItem> WorkerSlots<T> {
    pub fn new(capacity: usize, max_waiting: usize) -> Self {
        Self {
            capacity,
            max_waiting,
            active: Vec::with_capacity(capacity),
            parked: Vec::new(),
            resuming: VecDeque::new(),
            backlog: VecDeque::new(),
            waiting: HashSet::new(),
        }
    }

    pub fn has_free_slot(&self) -> bool {
        self.active.len() < self.capacity
    }

    pub fn activate(&mut self, worker: T) {
        self.active.push(worker);
    }

    pub fn queue(&mut self, worker: T) {
        self.backlog.push_back(worker);
    }

    /// Returns the next worker of the backlog if there is a free slot for it.
    pub fn next_queued(&mut self) -> Option<T> {
        if self.has_free_slot() {
            self.backlog.pop_front()
        } else {
            None
        }
    }

    /// Registers that a worker has a job waiting for a remote run, whether or not it still holds
    /// a slot. Returns false when the maximum number of such workers has been reached.
    pub fn begin_wait(&mut self, pid: u32) -> bool {
        if self.waiting.len() >= self.max_waiting && !self.waiting.contains(&pid) {
            return false;
        }
        self.waiting.insert(pid);
        true
    }

    pub fn end_wait(&mut self, pid: u32) {
        self.waiting.remove(&pid);
    }

    pub fn park(&mut self, pid: u32) {
        if let Some(idx) = self.active.iter().position(|w| w.has_pid(pid)) {
            self.parked.push(self.active.remove(idx));
        }
    }

    /// Asks for a slot for a parked worker. The sender is used once the worker has one.
    pub fn resume(&mut self, pid: u32, resp_tx: oneshot::Sender<()>) {
        if let Some(idx) = self.parked.iter().position(|w| w.has_pid(pid)) {
            self.resuming.push_back((self.parked.remove(idx), resp_tx));
            self.grant_resuming();
        } else {
            let _ = resp_tx.send(());
        }
    }

    pub fn grant_resuming(&mut self) {
        while self.has_free_slot()
            && let Some((worker, resp_tx)) = self.resuming.pop_front()
        {
            self.active.push(worker);
            // A worker that is gone is removed when its connection closes.
            let _ = resp_tx.send(());
        }
    }

    pub fn remove_by_pid(&mut self, pid: u32) -> Option<T> {
        self.waiting.remove(&pid);
        self.remove_spawned(|w| w.has_pid(pid))
    }

    pub fn remove_by_run_id(&mut self, run_id: &str) -> Option<RemovedWorker<T>> {
        if let Some(worker) = self.remove_spawned(|w| w.has_run_id(run_id)) {
            self.waiting.retain(|pid| !worker.has_pid(*pid));
            return Some(RemovedWorker::Spawned(worker));
        }
        let idx = self.backlog.iter().position(|w| w.has_run_id(run_id))?;
        self.backlog.remove(idx).map(RemovedWorker::Queued)
    }

    fn remove_spawned(&mut self, matches: impl Fn(&T) -> bool) -> Option<T> {
        for workers in [&mut self.active, &mut self.parked] {
            if let Some(idx) = workers.iter().position(&matches) {
                return Some(workers.remove(idx));
            }
        }
        let idx = self.resuming.iter().position(|(w, _)| matches(w))?;
        self.resuming.remove(idx).map(|(w, _)| w)
    }

    /// Removes the spawned workers whose process is gone.
    pub fn remove_exited(&mut self) -> Vec<T> {
        let mut exited: Vec<T> = Vec::new();
        for workers in [&mut self.active, &mut self.parked] {
            exited.extend(workers.extract_if(.., |w| w.has_exited()));
        }
        let (gone, resuming) = self
            .resuming
            .drain(..)
            .map(|(mut w, tx)| (w.has_exited(), w, tx))
            .partition::<Vec<_>, _>(|(has_exited, ..)| *has_exited);
        exited.extend(gone.into_iter().map(|(_, w, _)| w));
        self.resuming = resuming.into_iter().map(|(_, w, tx)| (w, tx)).collect();

        // The pid of a worker isn't available anymore once its process is gone.
        let mut waiting = std::mem::take(&mut self.waiting);
        waiting.retain(|pid| self.contains(*pid));
        self.waiting = waiting;
        exited
    }

    pub fn contains(&self, pid: u32) -> bool {
        self.active
            .iter()
            .chain(&self.parked)
            .chain(self.resuming.iter().map(|(w, _)| w))
            .any(|w| w.has_pid(pid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    struct Item(u32);

    impl SlotItem for Item {
        /// Items with a pid of 100 and above stand for processes that are gone.
        fn has_exited(&mut self) -> bool {
            self.0 >= 100
        }

        fn has_pid(&self, pid: u32) -> bool {
            self.0 == pid
        }

        fn has_run_id(&self, run_id: &str) -> bool {
            self.0.to_string() == run_id
        }
    }

    fn slots(capacity: usize) -> WorkerSlots<Item> {
        WorkerSlots::new(capacity, 10)
    }

    #[test]
    fn parking_a_worker_frees_its_slot_for_the_backlog() {
        let mut slots = slots(1);
        slots.activate(Item(1));
        slots.queue(Item(2));
        assert_eq!(slots.next_queued(), None);

        slots.park(1);

        assert_eq!(slots.next_queued(), Some(Item(2)));
        assert!(slots.contains(1));
    }

    #[test]
    fn resume_is_granted_right_away_when_a_slot_is_free() {
        let mut slots = slots(1);
        slots.activate(Item(1));
        slots.park(1);

        let (tx, mut rx) = oneshot::channel();
        slots.resume(1, tx);

        assert!(rx.try_recv().is_ok());
        assert!(!slots.has_free_slot());
    }

    #[test]
    fn resume_waits_for_a_slot_and_goes_before_the_backlog() {
        let mut slots = slots(1);
        slots.activate(Item(1));
        slots.park(1);
        slots.activate(Item(2));
        slots.queue(Item(3));

        let (tx, mut rx) = oneshot::channel();
        slots.resume(1, tx);
        assert!(rx.try_recv().is_err());

        assert_eq!(slots.remove_by_pid(2), Some(Item(2)));
        slots.grant_resuming();

        assert!(rx.try_recv().is_ok());
        assert_eq!(slots.next_queued(), None);
    }

    #[test]
    fn resuming_workers_are_granted_slots_in_order() {
        let mut slots = slots(1);
        for pid in [1, 2] {
            slots.activate(Item(pid));
            slots.park(pid);
        }
        slots.activate(Item(3));

        let (first_tx, mut first_rx) = oneshot::channel();
        let (second_tx, mut second_rx) = oneshot::channel();
        slots.resume(2, first_tx);
        slots.resume(1, second_tx);
        slots.remove_by_pid(3);
        slots.grant_resuming();

        assert!(first_rx.try_recv().is_ok());
        assert!(second_rx.try_recv().is_err());
    }

    #[test]
    fn resume_of_a_worker_that_was_never_parked_keeps_its_slot() {
        let mut slots = slots(1);
        slots.activate(Item(1));

        let (tx, mut rx) = oneshot::channel();
        slots.resume(1, tx);

        assert!(rx.try_recv().is_ok());
        assert!(!slots.has_free_slot());
    }

    #[test]
    fn workers_are_removed_from_every_spawned_state() {
        let mut slots = slots(1);
        slots.activate(Item(1));
        slots.park(1);
        assert_eq!(
            slots.remove_by_run_id("1"),
            Some(RemovedWorker::Spawned(Item(1)))
        );

        slots.activate(Item(2));
        slots.park(2);
        slots.activate(Item(3));
        let (tx, _rx) = oneshot::channel();
        slots.resume(2, tx);
        assert_eq!(slots.remove_by_pid(2), Some(Item(2)));
        assert!(!slots.contains(2));
        assert_eq!(
            slots.remove_by_run_id("3"),
            Some(RemovedWorker::Spawned(Item(3)))
        );
        assert!(slots.has_free_slot());
    }

    #[test]
    fn exited_workers_are_removed_from_every_spawned_state() {
        let mut slots = WorkerSlots::new(1, 1);
        slots.activate(Item(100));
        assert!(slots.begin_wait(100));
        slots.park(100);
        slots.activate(Item(101));
        slots.park(101);
        slots.activate(Item(1));
        let (tx, _rx) = oneshot::channel();
        slots.resume(101, tx);

        assert_eq!(slots.remove_exited(), vec![Item(100), Item(101)]);
        assert_eq!(slots.remove_exited(), vec![]);
        assert!(slots.contains(1));
        assert!(slots.begin_wait(1));
    }

    #[test]
    fn a_queued_worker_is_removed_as_queued() {
        let mut slots = slots(0);
        slots.queue(Item(1));
        assert_eq!(
            slots.remove_by_run_id("1"),
            Some(RemovedWorker::Queued(Item(1)))
        );
        assert_eq!(slots.remove_by_run_id("1"), None);
    }

    #[test]
    fn waiting_is_limited_until_another_worker_stops_waiting() {
        let mut slots = WorkerSlots::new(4, 1);
        for pid in [1, 2, 3] {
            slots.activate(Item(pid));
        }
        assert!(slots.begin_wait(1));
        assert!(!slots.begin_wait(2));

        slots.end_wait(1);
        assert!(slots.begin_wait(2));

        slots.remove_by_pid(2);
        assert!(slots.begin_wait(3));
    }

    #[test]
    fn stopping_a_waiting_run_releases_its_place_in_the_limit() {
        let mut slots = WorkerSlots::new(1, 1);
        slots.activate(Item(1));
        assert!(slots.begin_wait(1));
        slots.park(1);
        slots.remove_by_run_id("1");

        slots.activate(Item(2));
        assert!(slots.begin_wait(2));
    }
}
