//! What the current thread holds, to refuse calls that would wait for it.

use std::cell::RefCell;
use std::sync::atomic::{AtomicUsize, Ordering};

thread_local! {
    /// Ids of the files this thread has a view of or runs a commit on, one
    /// entry each. Almost always empty or one long.
    static HELD: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn new_id() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Must be dropped on the thread that made it, which `!Send` ensures.
pub(crate) struct Held {
    id: usize,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Held {
    pub(crate) fn new(id: usize) -> Self {
        HELD.with(|h| h.borrow_mut().push(id));
        Self {
            id,
            _not_send: std::marker::PhantomData,
        }
    }

    pub(crate) fn count(id: usize) -> usize {
        HELD.with(|h| h.borrow().iter().filter(|&&x| x == id).count())
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // The list is gone when a thread-local that outlived it drops us.
        let _ = HELD.try_with(|h| {
            let mut h = h.borrow_mut();
            if let Some(at) = h.iter().rposition(|&x| x == self.id) {
                h.swap_remove(at);
            }
        });
    }
}
