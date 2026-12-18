//! Persistent zero-allocation worker pool for `ActiveSoA` (`#![forbid(unsafe_code)]`).

use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use crate::SimCore;
use crate::entities::ActiveStepOut;
use crate::flow::FlowScratch;

#[derive(Clone, Copy, PartialEq, Eq)]
enum JobKind {
    Active,
    Flow,
}

struct Job {
    epoch: u64,
    kind: JobKind,
    core: Option<Arc<SimCore>>,
    quit: bool,
}

struct Shared {
    job: Mutex<Job>,
    wake: Condvar,
    done: Mutex<usize>,
    finished: Condvar,
    outs: Vec<Mutex<Vec<ActiveStepOut>>>,
    flow_scratch: Vec<Mutex<FlowScratch>>,
}

pub(crate) struct WorkerPool {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

#[inline]
fn slice_bounds(total: usize, workers: usize, k: usize) -> (usize, usize) {
    let per = total.div_ceil(workers);
    ((k * per).min(total), ((k + 1) * per).min(total))
}

impl WorkerPool {
    pub fn new(workers: usize, max_active: usize) -> Self {
        let workers = workers.max(1);
        let a_cap = max_active.div_ceil(workers) + 8;
        let outs = (0..workers)
            .map(|_| Mutex::new(Vec::with_capacity(a_cap)))
            .collect();
        let shared = Arc::new(Shared {
            job: Mutex::new(Job {
                epoch: 0,
                kind: JobKind::Active,
                core: None,
                quit: false,
            }),
            wake: Condvar::new(),
            done: Mutex::new(0),
            finished: Condvar::new(),
            outs,
            flow_scratch: (0..workers).map(|_| Mutex::new(FlowScratch::default())).collect(),
        });
        let threads = (0..workers)
            .map(|k| {
                let sh = Arc::clone(&shared);
                std::thread::Builder::new()
                    .name(format!("knox-active-{k}"))
                    .spawn(move || worker_loop(&sh, k, workers))
                    .expect("failed to spawn knox-active worker")
            })
            .collect();
        Self { shared, threads }
    }

    pub fn workers(&self) -> usize {
        self.threads.len()
    }

    pub fn compute_active(&self, core: &Arc<SimCore>) {
        self.run(core, JobKind::Active);
    }

    /// Builds the flow fields `plan` listed, split evenly across the workers.
    pub fn build_flow(&self, core: &Arc<SimCore>) {
        self.run(core, JobKind::Flow);
    }

    fn run(&self, core: &Arc<SimCore>, kind: JobKind) {
        *self.shared.done.lock().unwrap() = 0;
        {
            let mut job = self.shared.job.lock().unwrap();
            job.epoch = job.epoch.wrapping_add(1);
            job.kind = kind;
            job.core = Some(Arc::clone(core));
        }
        self.shared.wake.notify_all();
        let mut done = self.shared.done.lock().unwrap();
        while *done < self.threads.len() {
            done = self.shared.finished.wait(done).unwrap();
        }
        drop(done);
        self.shared.job.lock().unwrap().core = None;
    }

    pub fn apply_active(&self, core: &mut SimCore) {
        let workers = self.threads.len();
        let n = core.active.n;
        for (k, slot) in self.shared.outs.iter().enumerate().take(workers) {
            let guard = slot.lock().unwrap();
            let (from, to) = slice_bounds(n, workers, k);
            debug_assert_eq!(guard.len(), to - from);
            for (idx, out) in (from..to).zip(guard.iter()) {
                core.apply_active_one(idx, out);
            }
        }
    }
}

fn worker_loop(shared: &Shared, k: usize, workers: usize) {
    let mut seen_epoch = 0u64;
    loop {
        let core = {
            let mut job = shared.job.lock().unwrap();
            while job.epoch == seen_epoch && !job.quit {
                job = shared.wake.wait(job).unwrap();
            }
            if job.quit {
                return;
            }
            seen_epoch = job.epoch;
            (job.kind, job.core.as_ref().expect("job carries SimCore").clone())
        };
        let (kind, core) = core;
        if kind == JobKind::Flow {
            let mut scratch = shared.flow_scratch[k].lock().unwrap();
            let (from, to) = slice_bounds(core.flow.pending_len(), workers, k);
            core.flow.build_slice(from, to, &mut scratch, &core.chunks, &core.world);
        } else {
            let mut out = shared.outs[k].lock().unwrap();
            out.clear();
            let (from, to) = slice_bounds(core.active.n, workers, k);
            for i in from..to {
                out.push(core.compute_active_one(i));
            }
        }
        drop(core);
        *shared.done.lock().unwrap() += 1;
        shared.finished.notify_one();
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shared.job.lock().unwrap().quit = true;
        self.shared.wake.notify_all();
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}
