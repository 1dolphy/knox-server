//! Worker threads for the per-horde part of a tick.
//!
//! Each worker is handed the state to read and a range of hordes, computes what each of them
//! does into its own buffer, and lets go of the state; the caller then applies the buffers in
//! order. A horde's result depends only on that horde and on things no horde changes during
//! the tick, so the outcome is the same as one thread working through them in order. Nothing
//! is allocated per tick: the buffers are sized once, and waking and waiting use locks and
//! condition variables only.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use crate::tick::{Tally, H};
use crate::Core;

struct Job {
    epoch: u64,
    core: Option<Arc<Core>>,
    quit: bool,
}

struct Shared {
    job: Mutex<Job>,
    wake: Condvar,
    done: Mutex<usize>,
    finished: Condvar,
    outs: Vec<Mutex<(Vec<H>, Tally)>>,
}

pub(crate) struct Pool {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

fn range(n: usize, workers: usize, k: usize) -> (usize, usize) {
    let per = n.div_ceil(workers);
    ((k * per).min(n), ((k + 1) * per).min(n))
}

impl Pool {
    pub fn new(workers: usize, capacity: usize) -> Pool {
        let outs = (0..workers).map(|_| Mutex::new((Vec::with_capacity(capacity.div_ceil(workers) + 1), Tally::default()))).collect();
        let shared = Arc::new(Shared { job: Mutex::new(Job { epoch: 0, core: None, quit: false }), wake: Condvar::new(), done: Mutex::new(0), finished: Condvar::new(), outs });
        let threads = (0..workers)
            .map(|k| {
                let shared = shared.clone();
                std::thread::Builder::new().name(format!("horde-{k}")).spawn(move || worker(&shared, k, workers)).expect("a worker thread")
            })
            .collect();
        Pool { shared, threads }
    }

    pub fn workers(&self) -> usize {
        self.threads.len()
    }

    /// Has every worker compute its share of the hordes of `core`. Returns when all have
    /// finished and none holds `core` any longer.
    pub fn run(&mut self, core: &Arc<Core>) {
        *self.shared.done.lock().unwrap() = 0;
        {
            let mut job = self.shared.job.lock().unwrap();
            job.epoch += 1;
            job.core = Some(core.clone());
        }
        self.shared.wake.notify_all();
        let mut done = self.shared.done.lock().unwrap();
        while *done < self.threads.len() {
            done = self.shared.finished.wait(done).unwrap();
        }
        drop(done);
        self.shared.job.lock().unwrap().core = None;
    }

    /// Writes the workers' results into the state, in horde order.
    pub fn apply(&mut self, core: &mut Core) -> Tally {
        let (n, workers) = (core.n, self.threads.len());
        let mut tally = Tally::default();
        for (k, slot) in self.shared.outs.iter().enumerate().take(workers) {
            let out = slot.lock().unwrap();
            let (from, to) = range(n, workers, k);
            debug_assert_eq!(out.0.len(), to - from);
            for (i, h) in (from..to).zip(out.0.iter()) {
                core.apply(i, h);
            }
            tally.add(&out.1);
        }
        tally
    }
}

fn worker(shared: &Shared, k: usize, workers: usize) {
    let mut seen = 0u64;
    loop {
        let core = {
            let mut job = shared.job.lock().unwrap();
            while job.epoch == seen && !job.quit {
                job = shared.wake.wait(job).unwrap();
            }
            if job.quit {
                return;
            }
            seen = job.epoch;
            job.core.clone().expect("a job carries the state")
        };
        {
            let mut out = shared.outs[k].lock().unwrap();
            let (from, to) = range(core.n, workers, k);
            out.0.clear();
            let mut tally = Tally::default();
            for i in from..to {
                let h = core.compute(i, &mut tally);
                out.0.push(h);
            }
            out.1 = tally;
        }
        drop(core); // before reporting, so the caller is the only holder again
        *shared.done.lock().unwrap() += 1;
        shared.finished.notify_one();
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.job.lock().unwrap().quit = true;
        self.shared.wake.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}
