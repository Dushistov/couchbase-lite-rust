//! Owns the callback context together with the functions that know its concrete type

use super::{
    ReplicatorDocumentsEndedCallback, ReplicatorState, ReplicatorStatusChangedCallback,
    ReplicatorValidationFunction,
};
use crate::ffi::{
    C4CollectionSpec, C4DocumentEnded, C4Replicator, C4ReplicatorDocumentsEndedCallback,
    C4ReplicatorStatus, C4ReplicatorStatusChangedCallback, C4ReplicatorValidationFunction,
    C4RevisionFlags, C4String, FLDict,
};
use log::{info, trace};
use std::{
    any::Any,
    os::raw::c_void,
    slice,
    sync::{Arc, Mutex},
};

struct CallbackContext<V, S, D> {
    validation_cb: Mutex<V>,
    state_cb: Mutex<S>,
    docs_ended_cb: Mutex<D>,
}

/*
   This struct's `context` field encode how callbacks of [`C4Replicator`] works with threads.

   Send: Replicator can move between threads, and LiteCore calls closures on workers.
   Sync: those workers can access this same context concurrently, even when only
   the default collection is replicated. Relevant sources in couchbase-lite-core/:

   - C/include/c4ReplicatorTypes.h: C4ReplicatorStatusChangedCallback explicitly
     permits calls on arbitrary background threads.
   - Replicator/Puller.cc: makeIncomingRev() / maybeStartIncomingRevs() create and
     run multiple IncomingRev actors. Replicator/ReplicatorTuning.hh documents this
     parallelism via kMaxIncomingRevs / kMaxActiveIncomingRevs.
   - Replicator/IncomingRev.cc: handleRev() enqueues parseAndInsert() on the actor
     when a pull filter exists; performPullValidation() invokes that filter with
     collectionCallbackContext(). Multiple documents can therefore call the same
     validation closure concurrently, independently of collection count.
   - Replicator/c4ReplicatorImpl.hh: notifyStateChanged() and
     replicatorDocumentsEnded() also pass the replicator's callbackContext.
     notifyStateChanged() deliberately invokes the callback without its native mutex.

   Do not forget when upgrading LiteCore, to trace these scheduling and invocation paths again:
   check which threads execute callbacks, whether calls sharing a context can
   overlap, and whether callbacks can synchronously reenter themselves (our mutexes
   are not reentrant). Mutex grants exclusive access for FnMut and makes a closure
   with Send sufficient for a Sync context; Arc and the bounds alone do not serialize
   calls. Removing synchronization requires a native guarantee of exclusive access.
   Separately recheck shutdown / in-flight callback lifetimes through c4repl_stop(),
   c4repl_free() in Replicator/c4Replicator_CAPI.cc and stopCallbacks() in
   Replicator/c4ReplicatorImpl.hh: Send + Sync cannot prove that native code has
   finished using the context before we release it or reuse it during restart.
*/
pub(super) struct Callbacks {
    context: Arc<dyn Any + Send + Sync>,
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
        unsafe extern "C" fn call_validation<F, F2, F3>(
            coll_spec: C4CollectionSpec,
            doc_id: C4String,
            rev_id: C4String,
            flags: C4RevisionFlags,
            body: FLDict,
            ctx: *mut c_void,
        ) -> bool
        where
            F: ReplicatorValidationFunction,
            F2: ReplicatorStatusChangedCallback,
            F3: ReplicatorDocumentsEndedCallback,
        {
            // SAFETY: [`Callbacks::new`] pairs this function with its matching context.
            // The native caller must keep the context alive for this entire call.
            let ctx = unsafe { &*ctx.cast::<CallbackContext<F, F2, F3>>() };
            (ctx.validation_cb
                .lock()
                .expect("validation callback mutex poisoned"))(
                coll_spec, doc_id, rev_id, flags, body,
            )
        }

        unsafe extern "C" fn call_on_status_changed<F1, F, F3>(
            c4_repl: *mut C4Replicator,
            status: C4ReplicatorStatus,
            ctx: *mut c_void,
        ) where
            F1: ReplicatorValidationFunction,
            F: ReplicatorStatusChangedCallback,
            F3: ReplicatorDocumentsEndedCallback,
        {
            info!("on_status_changed: repl {c4_repl:?}, status {status:?}");

            // SAFETY: [`Callbacks::new`] pairs this function with its matching context.
            // The native caller must keep the context alive for this entire call.
            let ctx = unsafe { &*ctx.cast::<CallbackContext<F1, F, F3>>() };
            (ctx.state_cb.lock().expect("state callback mutex poisoned"))(ReplicatorState::from(
                status,
            ));
        }

        unsafe extern "C" fn call_on_documents_ended<F1, F2, F>(
            c4_repl: *mut C4Replicator,
            pushing: bool,
            num_docs: usize,
            docs: *mut *const C4DocumentEnded,
            ctx: *mut ::std::os::raw::c_void,
        ) where
            F1: ReplicatorValidationFunction,
            F2: ReplicatorStatusChangedCallback,
            F: ReplicatorDocumentsEndedCallback,
        {
            trace!("on_documents_ended: repl {c4_repl:?} pushing {pushing}, num_docs {num_docs}");

            // SAFETY: [`Callbacks::new`] pairs this function with its matching context.
            // The native caller must keep the context alive for this entire call.
            let ctx = unsafe { &*ctx.cast::<CallbackContext<F1, F2, F>>() };
            let docs: &[*const C4DocumentEnded] = if num_docs == 0 {
                &[]
            } else {
                // SAFETY: LiteCore supplies num_docs valid document pointers for this call.
                unsafe { slice::from_raw_parts(docs, num_docs) }
            };
            // SAFETY: the pointed-to documents remain valid for this callback.
            let mut it = docs.iter().map(|x| unsafe { &**x });
            (ctx.docs_ended_cb
                .lock()
                .expect("documents callback mutex poisoned"))(pushing, &mut it);
        }

        Self {
            context: Arc::new(CallbackContext::<V, S, D> {
                validation_cb: Mutex::new(validation_cb),
                state_cb: Mutex::new(state_cb),
                docs_ended_cb: Mutex::new(docs_ended_cb),
            }),
            validation: Some(call_validation::<V, S, D>),
            status_changed: Some(call_on_status_changed::<V, S, D>),
            documents_ended: Some(call_on_documents_ended::<V, S, D>),
        }
    }

    /// The native replicator must stop using this pointer before this owner is dropped
    pub(super) fn context_ptr(&self) -> *mut c_void {
        // Casting the trait object pointer to void* retains the concrete allocation's address
        Arc::as_ptr(&self.context) as *mut c_void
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
