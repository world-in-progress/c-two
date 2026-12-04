//! Fork-safe ownership of Python references across detached Rust threads.
//!
//! Dropping a raw `Py<T>` or `PyBackedBytes` on an unattached thread queues it
//! into PyO3's global `ReferencePool`, whose `std::sync::Mutex` has no
//! `pthread_atfork` handler. If another thread holds that mutex during a bare
//! `os.fork()`, every subsequent PyO3 entry in the child deadlocks inside
//! `AttachGuard::assume()` before reaching our own process-ownership checks.
//!
//! Wrapping any Python-backed value that can outlive `py.detach(...)` in
//! `PythonOwned<T>` keeps drops attached to Python in the owner process,
//! forgets references in a forked child or finalized interpreter, and ensures
//! `ReferencePool` is never initialized or locked.

use pyo3::prelude::*;

pub(crate) struct PythonOwned<T>(Option<T>);

impl<T> PythonOwned<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(Some(value))
    }

    pub(crate) fn get(&self) -> &T {
        self.0.as_ref().expect("live Python-owned value")
    }

    pub(crate) fn into_inner(mut self) -> T {
        self.0.take().expect("live Python-owned value")
    }
}

impl<T> Drop for PythonOwned<T> {
    fn drop(&mut self) {
        let Some(value) = self.0.take() else {
            return;
        };
        if c2_config::is_forked_child() {
            std::mem::forget(value);
            return;
        }
        let mut value = Some(value);
        let _ = Python::try_attach(|_py| {
            drop(value.take());
        });
        if let Some(leaked) = value {
            // The interpreter is already finalized or unavailable; leak rather
            // than dropping detached into PyO3's ReferencePool.
            std::mem::forget(leaked);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn detached_drop_releases_python_object_immediately_without_reference_pool() {
        Python::initialize();
        let finalized = Arc::new(AtomicBool::new(false));
        let finalized_flag = finalized.clone();
        let owned = Python::attach(|py| {
            let globals = pyo3::types::PyDict::new(py);
            let mark = pyo3::types::PyCFunction::new_closure(
                py,
                None,
                None,
                move |_args, _kwargs| -> PyResult<()> {
                    finalized_flag.store(true, Ordering::Release);
                    Ok(())
                },
            )
            .unwrap();
            globals.set_item("mark", mark).unwrap();
            py.run(
                pyo3::ffi::c_str!(
                    r#"
class Probe:
    def __del__(self):
        mark()
probe = Probe()
"#
                ),
                Some(&globals),
                Some(&globals),
            )
            .unwrap();
            let probe = globals.get_item("probe").unwrap().unwrap().unbind();
            globals.del_item("probe").unwrap();
            PythonOwned::new(probe)
        });
        let seen_before_reattach = Python::attach(|py| {
            py.detach(move || {
                let worker = std::thread::spawn(move || {
                    drop(owned);
                });
                worker.join().unwrap();
                // Checked BEFORE `py.detach` reattaches so a deferred
                // ReferencePool entry would still be false here.
                finalized.load(Ordering::Acquire)
            })
        });
        assert!(
            seen_before_reattach,
            "PythonOwned drop must release while attached instead of deferring to ReferencePool"
        );
    }
}
