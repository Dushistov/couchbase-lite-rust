//! Native Options retain an owner before any callback can be selected. Rust entry
//! must never try to acquire ownership from an unprotected raw pointer.

use super::{
    ReplicatorDocumentsEndedCallback, ReplicatorStatusChangedCallback, ReplicatorValidationFunction,
};
use crate::{
    error::{Error, Result},
    ffi::{
        C4CollectionSpec, C4DocumentEnded, C4Replicator, C4ReplicatorContextOwner,
        C4ReplicatorDocumentsEndedCallback, C4ReplicatorStatus, C4ReplicatorStatusChangedCallback,
        C4ReplicatorValidationFunction, C4RevisionFlags, C4String, FLDict,
    },
};
use std::{
    any::Any,
    cell::Cell,
    collections::VecDeque,
    os::raw::c_void,
    slice,
    sync::{Arc, Condvar, Mutex},
};

thread_local! { static CALLBACK_DEPTH: Cell<usize> = const { Cell::new(0) }; }
struct CallbackScope;
impl CallbackScope {
    fn enter() -> Self {
        CALLBACK_DEPTH.with(|depth| depth.set(depth.get() + 1));
        Self
    }
}
impl Drop for CallbackScope {
    fn drop(&mut self) {
        CALLBACK_DEPTH.with(|depth| depth.set(depth.get() - 1));
    }
}

pub(super) fn check_can_wait() -> Result<()> {
    if CALLBACK_DEPTH.with(|depth| depth.get() != 0) {
        Err(Error::LogicError(
            "Blocking replicator shutdown/restart cannot run inside a replicator callback".into(),
        ))
    } else {
        Ok(())
    }
}

struct StatusDispatch<S> {
    callback: Option<S>,
    pending: VecDeque<C4ReplicatorStatus>,
}
struct RustCallbacks<V, S, D> {
    validation_cb: Mutex<V>,
    state_cb: Mutex<StatusDispatch<S>>,
    docs_ended_cb: Mutex<D>,
}

#[derive(Default)]
struct CompletionState {
    native_owners: usize,
    disposed: bool,
}
#[derive(Default)]
pub(super) struct Completion {
    state: Mutex<CompletionState>,
    changed: Condvar,
}
impl Completion {
    pub(super) fn wait(&self) {
        let mut state = self.state.lock().unwrap();
        while !state.disposed {
            state = self.changed.wait(state).unwrap();
        }
    }
    fn wait_native(&self) {
        let mut state = self.state.lock().unwrap();
        while state.native_owners != 0 {
            state = self.changed.wait(state).unwrap();
        }
    }
    pub(super) fn finish(&self) {
        self.state.lock().unwrap().disposed = true;
        self.changed.notify_all();
    }
}

type ErasedRustCallbacks = dyn Any + Send + Sync;

pub(super) struct NativeContext<C: ?Sized = ErasedRustCallbacks> {
    // Both LiteCore callbackContext and its ownership hooks point to this object.
    // Also held by the cleanup job until the native release hook has finished.
    // Thus native release never drops Rust callback closures or their captured
    // values while holding LiteCore locks.
    completion: Arc<Completion>,
    // Must be last so Arc<NativeContext<RustCallbacks<...>>> can be coerced to
    // Arc<NativeContext<ErasedRustCallbacks>> without a separate allocation.
    rust_callbacks: C,
}

impl<C: ?Sized> NativeContext<C> {
    pub(super) fn completion(&self) -> Arc<Completion> {
        self.completion.clone()
    }

    pub(super) fn wait_native(&self) {
        self.completion.wait_native();
    }
}

impl<C> NativeContext<C> {
    unsafe extern "C" fn retain(ctx: *mut c_void) {
        // SAFETY: Callbacks::new() pairs these hooks with the original concrete allocation
        // type, before erasing C. The creator or an existing native owner keeps
        // the allocation alive. LiteCore's void* carries no trait-object metadata.
        let ptr = ctx.cast::<Self>();
        unsafe { Arc::increment_strong_count(ptr) };
        unsafe { &*ptr }
            .completion
            .state
            .lock()
            .unwrap()
            .native_owners += 1;
    }

    unsafe extern "C" fn release(ctx: *mut c_void) {
        // SAFETY: each retain is paired with one release of the same concrete
        // Arc allocation; reconstructing its sized type restores the right layout.
        let owner = unsafe { Arc::from_raw(ctx.cast::<Self>()) };
        let completion = owner.completion.clone();
        // Drop this reference BEFORE publishing completion. The Rust creator/cleanup
        // job still owns the context, so this cannot destroy user captures here.
        drop(owner);
        let mut state = completion.state.lock().unwrap();
        state.native_owners -= 1;
        completion.changed.notify_all();
    }
}

pub(super) struct Callbacks {
    native_context: Arc<NativeContext>,
    retain_context: unsafe extern "C" fn(*mut c_void),
    release_context: unsafe extern "C" fn(*mut c_void),
    validation: C4ReplicatorValidationFunction,
    status_changed: C4ReplicatorStatusChangedCallback,
    documents_ended: C4ReplicatorDocumentsEndedCallback,
}

impl Callbacks {
    pub(super) fn new<V, S, D>(validation_cb: V, state_cb: S, docs_ended_cb: D) -> Self
    where
        V: ReplicatorValidationFunction,
        S: ReplicatorStatusChangedCallback,
        D: ReplicatorDocumentsEndedCallback,
    {
        unsafe extern "C" fn validation<V, S, D>(
            coll: C4CollectionSpec,
            doc: C4String,
            rev: C4String,
            flags: C4RevisionFlags,
            body: FLDict,
            ctx: *mut c_void,
        ) -> bool
        where
            V: ReplicatorValidationFunction,
            S: ReplicatorStatusChangedCallback,
            D: ReplicatorDocumentsEndedCallback,
        {
            let _scope = CallbackScope::enter();
            // SAFETY: Callbacks::new() pairs this function with its concrete context type;
            // native Options owns that context through return.
            let native_context = unsafe { &*ctx.cast::<NativeContext<RustCallbacks<V, S, D>>>() };
            let ctx = &native_context.rust_callbacks;
            (ctx.validation_cb
                .lock()
                .expect("validation callback mutex poisoned"))(
                coll, doc, rev, flags, body
            )
        }
        unsafe extern "C" fn status<V, S, D>(
            _: *mut C4Replicator,
            status: C4ReplicatorStatus,
            ctx: *mut c_void,
        ) where
            V: ReplicatorValidationFunction,
            S: ReplicatorStatusChangedCallback,
            D: ReplicatorDocumentsEndedCallback,
        {
            let _scope = CallbackScope::enter();
            // SAFETY: Callbacks::new() pairs this function with its concrete context type;
            // native notification retains Options before selecting this callback.
            let native_context = unsafe { &*ctx.cast::<NativeContext<RustCallbacks<V, S, D>>>() };
            let ctx = &native_context.rust_callbacks;
            let mut dispatch = ctx.state_cb.lock().expect("status callback mutex poisoned");
            dispatch.pending.push_back(status);
            let Some(mut callback) = dispatch.callback.take() else {
                return;
            };
            while let Some(status) = dispatch.pending.pop_front() {
                drop(dispatch);
                callback(status.into());
                dispatch = ctx.state_cb.lock().expect("status callback mutex poisoned");
            }
            dispatch.callback = Some(callback);
            // The outer native invocation owns the context until the entire queue and
            // all dispatcher accesses finish, even if an inner invocation returned early.
        }
        unsafe extern "C" fn documents<V, S, D>(
            _: *mut C4Replicator,
            pushing: bool,
            count: usize,
            docs: *mut *const C4DocumentEnded,
            ctx: *mut c_void,
        ) where
            V: ReplicatorValidationFunction,
            S: ReplicatorStatusChangedCallback,
            D: ReplicatorDocumentsEndedCallback,
        {
            let _scope = CallbackScope::enter();
            // SAFETY: native notification owns Options through return; its document
            // array and each element remain valid for the duration of this call.
            // Callbacks::new() pairs this function with its concrete context type.
            let native_context = unsafe { &*ctx.cast::<NativeContext<RustCallbacks<V, S, D>>>() };
            let ctx = &native_context.rust_callbacks;
            let docs = if count == 0 {
                &[]
            } else {
                unsafe { slice::from_raw_parts(docs, count) }
            };
            let mut docs = docs.iter().map(|doc| unsafe { &**doc });
            (ctx.docs_ended_cb
                .lock()
                .expect("documents callback mutex poisoned"))(pushing, &mut docs);
        }
        Self {
            native_context: Arc::new(NativeContext {
                completion: Arc::new(Completion::default()),
                rust_callbacks: RustCallbacks {
                    validation_cb: Mutex::new(validation_cb),
                    state_cb: Mutex::new(StatusDispatch {
                        callback: Some(state_cb),
                        pending: VecDeque::new(),
                    }),
                    docs_ended_cb: Mutex::new(docs_ended_cb),
                },
            }),
            retain_context: NativeContext::<RustCallbacks<V, S, D>>::retain,
            release_context: NativeContext::<RustCallbacks<V, S, D>>::release,
            validation: Some(validation::<V, S, D>),
            status_changed: Some(status::<V, S, D>),
            documents_ended: Some(documents::<V, S, D>),
        }
    }

    /// Consumes the old instance's sole remaining owner after cleanup has completed
    pub(super) fn next_instance(mut self) -> Self {
        // Native release drops its Arc before updating native_owners, and the cleanup
        // job drops its clone before signaling disposal. stop_and_wait therefore
        // leaves this as the only owner. Reuse the unsized allocation and replace
        // its completion token; observers of the old token remain undisturbed.
        let native_context = Arc::get_mut(&mut self.native_context)
            .expect("replicator callback context still shared after cleanup");
        native_context.completion = Arc::new(Completion::default());
        self
    }
    pub(super) fn native_context(&self) -> &Arc<NativeContext> {
        &self.native_context
    }
    pub(super) fn context_ptr(&self) -> *mut c_void {
        Arc::as_ptr(&self.native_context) as *mut c_void
    }
    pub(super) fn native_owner(&self) -> C4ReplicatorContextOwner {
        C4ReplicatorContextOwner {
            context: self.context_ptr(),
            retain: Some(self.retain_context),
            release: Some(self.release_context),
        }
    }
    pub(super) fn validation(&self) -> C4ReplicatorValidationFunction {
        self.validation
    }
    pub(super) fn status_changed(&self) -> C4ReplicatorStatusChangedCallback {
        self.status_changed
    }
    pub(super) fn documents_ended(&self) -> C4ReplicatorDocumentsEndedCallback {
        self.documents_ended
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::C4ReplicatorActivityLevel as Level;
    use crate::replicator::{stopped_status, ReplicatorState};
    use std::{ptr, sync::mpsc, thread, time::Duration};

    #[test]
    fn test_native_owner_protects_late_entry_and_release_does_not_destroy_captures() {
        // The FFI ownership hooks must recover the concrete Arc layout even when
        // inline callback captures require more alignment than the context header.
        #[repr(align(128))]
        struct AlignedCapture(Arc<()>);
        let captured = AlignedCapture(Arc::new(()));
        let weak = Arc::downgrade(&captured.0);
        let callbacks = Callbacks::new(
            |_, _, _, _, _| true,
            move |_| {
                assert_eq!(std::mem::align_of_val(&captured), 128);
                assert_eq!(Arc::strong_count(&captured.0), 1);
                assert!(check_can_wait().is_err());
            },
            |_, _| {},
        );
        let owner = callbacks.native_owner();
        unsafe {
            owner.retain.unwrap()(owner.context);
        }
        let context = callbacks.context_ptr();
        let callback = callbacks.status_changed().unwrap();
        let cleanup_owner = callbacks.native_context().clone();
        drop(callbacks); // Native selected a callback before the Rust wrapper was dropped.
        unsafe {
            callback(ptr::null_mut(), stopped_status(), context);
        }
        unsafe {
            owner.release.unwrap()(owner.context);
        }
        cleanup_owner.wait_native();
        assert!(weak.upgrade().is_some());
        drop(cleanup_owner);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn test_restart_reuses_context_after_cleanup() {
        let captured = Arc::new(());
        let weak = Arc::downgrade(&captured);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded_calls = calls.clone();
        let mut count = 0;
        let callbacks = Callbacks::new(
            |_, _, _, _, _| true,
            move |_| {
                assert_eq!(Arc::strong_count(&captured), 1);
                count += 1;
                recorded_calls.lock().unwrap().push(count);
            },
            |_, _| {},
        );
        let owner = callbacks.native_owner();
        assert_eq!(owner.context, callbacks.context_ptr());
        let old_context_ptr = callbacks.context_ptr();
        let old_completion = callbacks.native_context().completion();
        unsafe {
            owner.retain.unwrap()(owner.context);
            callbacks.status_changed().unwrap()(ptr::null_mut(), stopped_status(), owner.context);
        }

        let cleanup = callbacks.native_context().clone();
        let release = owner.release.unwrap();
        let native_ctx = owner.context as usize;
        let worker = thread::spawn(move || {
            let completion = cleanup.completion();
            unsafe { release(native_ctx as *mut c_void) };
            cleanup.wait_native();
            drop(cleanup);
            completion.finish();
        });
        old_completion.wait();
        let callbacks = callbacks.next_instance();
        assert_eq!(callbacks.context_ptr(), old_context_ptr);
        worker.join().unwrap();

        // Closure state survives reuse, while the new native instance gets
        // its own completion state. Observers of the old completion remain valid.
        assert!(old_completion.state.lock().unwrap().disposed);
        assert!(
            !callbacks
                .native_context()
                .completion()
                .state
                .lock()
                .unwrap()
                .disposed
        );
        assert!(weak.upgrade().is_some());
        let owner = callbacks.native_owner();
        unsafe {
            owner.retain.unwrap()(owner.context);
        }
        assert_eq!(old_completion.state.lock().unwrap().native_owners, 0);
        assert_eq!(
            callbacks
                .native_context()
                .completion()
                .state
                .lock()
                .unwrap()
                .native_owners,
            1
        );
        unsafe {
            callbacks.status_changed().unwrap()(ptr::null_mut(), stopped_status(), owner.context);
            owner.release.unwrap()(owner.context);
        }
        callbacks.native_context().wait_native();
        assert_eq!(*calls.lock().unwrap(), [1, 2]);
        drop(callbacks);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn test_queued_status_finishes_before_native_completion() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        let callbacks = Callbacks::new(
            |_, _, _, _, _| true,
            move |status| {
                assert!(check_can_wait().is_err());
                if matches!(status, ReplicatorState::Offline) {
                    seen.lock().unwrap().push("offline");
                    entered_tx.send(()).unwrap();
                    resume_rx.recv().unwrap();
                } else {
                    seen.lock().unwrap().push("stopped");
                }
            },
            |_, _| {},
        );
        let callback = callbacks.status_changed().unwrap();
        let context = callbacks.context_ptr() as usize;
        let owner = callbacks.native_owner();
        unsafe {
            owner.retain.unwrap()(owner.context);
        }
        let native_ctx = owner.context as usize;
        let release = owner.release.unwrap();
        let worker = thread::spawn(move || {
            unsafe {
                callback(
                    ptr::null_mut(),
                    C4ReplicatorStatus {
                        level: Level::kC4Offline,
                        ..stopped_status()
                    },
                    context as *mut c_void,
                );
            }
            unsafe {
                release(native_ctx as *mut c_void);
            }
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // A synchronous/reentrant Stopped delivery queues behind the borrowed FnMut.
        unsafe {
            callback(ptr::null_mut(), stopped_status(), context as *mut c_void);
        }
        assert_eq!(*events.lock().unwrap(), ["offline"]);
        let completion = callbacks.native_context().completion();
        assert_eq!(completion.state.lock().unwrap().native_owners, 1);
        resume_tx.send(()).unwrap();
        callbacks.native_context().wait_native();
        worker.join().unwrap();
        assert_eq!(*events.lock().unwrap(), ["offline", "stopped"]);
    }

    #[test]
    fn test_all_callback_kinds_reject_blocking_waits() {
        let callbacks = Callbacks::new(
            |_, _, _, _, _| {
                assert!(check_can_wait().is_err());
                true
            },
            |_| assert!(check_can_wait().is_err()),
            |_, _| assert!(check_can_wait().is_err()),
        );
        let context = callbacks.context_ptr();
        unsafe {
            callbacks.validation().unwrap()(
                C4CollectionSpec {
                    name: C4String::default(),
                    scope: C4String::default(),
                },
                C4String::default(),
                C4String::default(),
                C4RevisionFlags(0),
                ptr::null_mut(),
                context,
            );
            callbacks.status_changed().unwrap()(ptr::null_mut(), stopped_status(), context);
            callbacks.documents_ended().unwrap()(
                ptr::null_mut(),
                false,
                0,
                ptr::null_mut(),
                context,
            );
        }
        assert!(check_can_wait().is_ok());
    }
}
