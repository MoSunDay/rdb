//! Zero-spawn persistent multi-core worker pool for Extent Store hot paths (`27-1` / `27-3`).
//!
//! Caller executes partition 0 inline while up to `min(8, cores) - 1` persistent background workers
//! execute remaining partitions in parallel, eliminating per-wave OS `clone`/`exit` & TLS `mmap`.

use std::cell::Cell;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

thread_local! {
    static IN_PAR_WORKER: Cell<bool> = const { Cell::new(false) };
}

pub(crate) const PAR_LANES: usize = 4;
pub(crate) const MAX_EC_PAR_LANES: usize = 8;

struct WorkerTask {
    func: Box<dyn FnOnce() + Send + 'static>,
    done: Arc<(Mutex<usize>, Condvar)>,
}

struct ParWorkerPool {
    queue: Mutex<Vec<WorkerTask>>,
    cv: Condvar,
    lanes: usize,
}

fn par_pool() -> &'static ParWorkerPool {
    static POOL: OnceLock<&'static ParWorkerPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let cores = std::thread::available_parallelism().map(usize::from).unwrap_or(4);
        let lanes = cores.clamp(2, MAX_EC_PAR_LANES);
        let p: &'static ParWorkerPool = Box::leak(Box::new(ParWorkerPool {
            queue: Mutex::new(Vec::with_capacity(32)),
            cv: Condvar::new(),
            lanes,
        }));
        for i in 0..(lanes - 1) {
            let _ = std::thread::Builder::new()
                .name(format!("rdb-ext-par-{i}"))
                .spawn(move || loop {
                    let task = {
                        let mut q = p.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        while q.is_empty() {
                            q = p.cv.wait(q).unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                        q.pop()
                    };
                    if let Some(t) = task {
                        IN_PAR_WORKER.with(|f| f.set(true));
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(t.func));
                        IN_PAR_WORKER.with(|f| f.set(false));
                        let (m, cv) = &*t.done;
                        let mut rem = m.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        *rem = rem.saturating_sub(1);
                        if *rem == 0 {
                            cv.notify_one();
                        }
                    }
                });
        }
        p
    })
}

/// Number of effective parallel lanes available (`min(max_lanes, cores, 8)`).
#[inline]
pub(crate) fn effective_par_lanes(max_lanes: usize) -> usize {
    par_pool().lanes.min(max_lanes.max(1))
}

/// Partition `items` across up to `max_lanes` parallel lanes (caller + persistent workers).
pub(crate) fn run_par_batch_lanes<T, R, F>(items: &[T], max_lanes: usize, func: F) -> Vec<R>
where
    T: Sync,
    R: Send + 'static,
    F: Fn(&T) -> R + Sync,
{
    let n = items.len();
    if n < 2 || max_lanes < 2 || IN_PAR_WORKER.with(Cell::get) {
        return items.iter().map(&func).collect();
    }
    let pool = par_pool();
    let groups = pool.lanes.min(max_lanes).min(n);
    let per = n.div_ceil(groups);
    let chunks: Vec<&[T]> = items.chunks(per).collect();
    let k = chunks.len();
    if k <= 1 {
        return items.iter().map(&func).collect();
    }
    let slots: Arc<Vec<Mutex<Option<Vec<R>>>>> = Arc::new((0..k - 1).map(|_| Mutex::new(None)).collect());
    let done = Arc::new((Mutex::new(k - 1), Condvar::new()));
    let fn_ptr = (&func as *const F) as usize;

    {
        let mut q = pool.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (gi, &grp) in chunks[1..].iter().enumerate() {
            let (ptr, len) = (grp.as_ptr() as usize, grp.len());
            let (slots_c, done_c) = (Arc::clone(&slots), Arc::clone(&done));
            q.push(WorkerTask {
                func: Box::new(move || {
                    let slice = unsafe { std::slice::from_raw_parts(ptr as *const T, len) };
                    let f = unsafe { &*(fn_ptr as *const F) };
                    let res: Vec<R> = slice.iter().map(f).collect();
                    *slots_c[gi].lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(res);
                }),
                done: done_c,
            });
        }
        pool.cv.notify_all();
    }

    let mut out = Vec::with_capacity(n);
    out.extend(chunks[0].iter().map(&func));

    let (m, cv) = &*done;
    let mut rem = m.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    while *rem > 0 {
        rem = cv.wait(rem).unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    drop(rem);

    for slot in slots.iter() {
        if let Some(v) = slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
            out.extend(v);
        }
    }
    out
}

/// Partition mutable `items` across up to `max_lanes` parallel lanes (caller + persistent workers).
pub(crate) fn run_par_mut_lanes<T, R, F>(items: &mut [T], max_lanes: usize, func: F) -> Vec<R>
where
    T: Send,
    R: Send + 'static,
    F: Fn(&mut T) -> R + Sync,
{
    let n = items.len();
    if n < 2 || max_lanes < 2 || IN_PAR_WORKER.with(Cell::get) {
        return items.iter_mut().map(&func).collect();
    }
    let pool = par_pool();
    let groups = pool.lanes.min(max_lanes).min(n);
    let per = n.div_ceil(groups);
    let mut chunks: Vec<&mut [T]> = items.chunks_mut(per).collect();
    let k = chunks.len();
    if k <= 1 {
        return items.iter_mut().map(&func).collect();
    }
    let slots: Arc<Vec<Mutex<Option<Vec<R>>>>> = Arc::new((0..k - 1).map(|_| Mutex::new(None)).collect());
    let done = Arc::new((Mutex::new(k - 1), Condvar::new()));
    let fn_ptr = (&func as *const F) as usize;

    {
        let mut q = pool.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (gi, grp) in chunks[1..].iter_mut().enumerate() {
            let (ptr, len) = (grp.as_mut_ptr() as usize, grp.len());
            let (slots_c, done_c) = (Arc::clone(&slots), Arc::clone(&done));
            q.push(WorkerTask {
                func: Box::new(move || {
                    let slice = unsafe { std::slice::from_raw_parts_mut(ptr as *mut T, len) };
                    let f = unsafe { &*(fn_ptr as *const F) };
                    let res: Vec<R> = slice.iter_mut().map(f).collect();
                    *slots_c[gi].lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(res);
                }),
                done: done_c,
            });
        }
        pool.cv.notify_all();
    }

    let mut out = Vec::with_capacity(n);
    out.extend(chunks[0].iter_mut().map(&func));

    let (m, cv) = &*done;
    let mut rem = m.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    while *rem > 0 {
        rem = cv.wait(rem).unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    drop(rem);

    for slot in slots.iter() {
        if let Some(v) = slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
            out.extend(v);
        }
    }
    out
}

pub(crate) fn run_par_batch<T, R, F>(items: &[T], func: F) -> Vec<R>
where T: Sync, R: Send + 'static, F: Fn(&T) -> R + Sync {
    run_par_batch_lanes(items, PAR_LANES, func)
}

pub(crate) fn run_par_mut<T, R, F>(items: &mut [T], func: F) -> Vec<R>
where T: Send, R: Send + 'static, F: Fn(&mut T) -> R + Sync {
    run_par_mut_lanes(items, PAR_LANES, func)
}
