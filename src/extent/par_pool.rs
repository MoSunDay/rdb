//! Zero-spawn persistent 3-worker parallel pool for Extent Store hot paths (`27-1`).
//!
//! Caller executes partition 0 inline while 3 persistent background workers execute partitions
//! 1..3 in parallel, eliminating per-wave OS `clone`/`exit` and TLS scratch `mmap`/`munmap` overhead.

use std::sync::{Arc, Condvar, Mutex, OnceLock};

pub(crate) const PAR_LANES: usize = 4;

struct WorkerTask {
    func: Box<dyn FnOnce() + Send + 'static>,
    done: Arc<(Mutex<usize>, Condvar)>,
}

struct ParWorkerPool {
    queue: Mutex<Vec<WorkerTask>>,
    cv: Condvar,
}

fn par_pool() -> &'static ParWorkerPool {
    static POOL: OnceLock<&'static ParWorkerPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let p: &'static ParWorkerPool = Box::leak(Box::new(ParWorkerPool {
            queue: Mutex::new(Vec::with_capacity(16)),
            cv: Condvar::new(),
        }));
        for i in 0..(PAR_LANES - 1) {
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
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(t.func));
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

/// Partition `items` across up to 4 parallel lanes (caller + 3 persistent workers) and preserve order.
pub(crate) fn run_par_batch<T, R, F>(items: &[T], func: F) -> Vec<R>
where
    T: Sync,
    R: Send + 'static,
    F: Fn(&T) -> R + Sync,
{
    let n = items.len();
    if n < 2 {
        return items.iter().map(&func).collect();
    }
    let groups = PAR_LANES.min(n);
    let per = n.div_ceil(groups);
    let chunks: Vec<&[T]> = items.chunks(per).collect();
    let k = chunks.len();
    if k <= 1 {
        return items.iter().map(&func).collect();
    }
    let pool = par_pool();
    let slots: Arc<Vec<Mutex<Option<Vec<R>>>>> = Arc::new((0..k - 1).map(|_| Mutex::new(None)).collect());
    let done = Arc::new((Mutex::new(k - 1), Condvar::new()));
    let fn_ptr = (&func as *const F) as usize;

    // SAFETY: Caller synchronously blocks on `done` before returning, so all references to
    // `chunks` and `func` strictly outlive every worker execution (identical to `std::thread::scope`).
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

/// Partition mutable `items` across up to 4 parallel lanes (caller + 3 persistent workers).
pub(crate) fn run_par_mut<T, R, F>(items: &mut [T], func: F) -> Vec<R>
where
    T: Send,
    R: Send + 'static,
    F: Fn(&mut T) -> R + Sync,
{
    let n = items.len();
    if n < 2 {
        return items.iter_mut().map(&func).collect();
    }
    let groups = PAR_LANES.min(n);
    let per = n.div_ceil(groups);
    let mut chunks: Vec<&mut [T]> = items.chunks_mut(per).collect();
    let k = chunks.len();
    if k <= 1 {
        return items.iter_mut().map(&func).collect();
    }
    let pool = par_pool();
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
