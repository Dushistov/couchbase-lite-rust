mod callbacks;
#[cfg(feature = "use-tokio-websocket")]
mod tokio_socket;

use crate::{
    collection::CollectionSpec,
    error::{c4error_init, Error, Result},
    ffi::{
        c4address_fromURL, c4repl_free, c4repl_getStatus, c4repl_newWithContextOwner, c4repl_retry,
        c4repl_start, c4repl_stop, C4Address, C4CollectionSpec, C4DocumentEnded, C4Progress,
        C4ReplicationCollection, C4Replicator, C4ReplicatorActivityLevel, C4ReplicatorMode,
        C4ReplicatorParameters, C4ReplicatorStatus, C4RevisionFlags, C4String, FLDict,
        FLSliceResult,
    },
    Database,
};
use callbacks::{Callbacks, NativeContext};
use log::trace;
use std::{
    collections::HashSet,
    mem::MaybeUninit,
    num::NonZero,
    ptr::{self, NonNull},
    str,
    sync::{Arc, Once},
};

// Copying this pointer does not retain or release the native object. Replicator
// and its cleanup job manage the owning native reference explicitly.
#[derive(Clone, Copy, Debug)]
#[repr(transparent)]
struct C4ReplicatorPtr(NonNull<C4Replicator>);

impl C4ReplicatorPtr {
    fn as_ptr(&self) -> *mut C4Replicator {
        self.0.as_ptr()
    }
}

// SAFETY: LiteCore supports using a retained replicator on another thread:
// - Replicator/c4ReplicatorImpl.hh: start(), stop(), getStatus(), and
//   stopCallbacks() lock _mutex; c4RemoteReplicator.hh also locks start()/retry().
// - C/Cpp_include/c4Replicator.hh derives from fleece::RefCounted, whose
//   vendor/fleece/API/fleece/RefCounted.hh stores an atomic _refCount. Its
//   _release() in vendor/fleece/Fleece/Support/RefCounted.cc deletes on last release.
// - Replicator/c4Replicator_CAPI.cc: c4repl_free() calls stopCallbacks() and
//   release(), allowing the owning reference to be released on the cleanup thread.
// - LiteCore/Support/Timer.hh/~Timer and Timer.cc/Manager::unschedule wait for an
//   executing retry timer before destruction continues. dispose() therefore frees
//   on a separate thread, never inside that timer's callback.
// Paths are relative to couchbase-lite-core/. This private wrapper is used only
// while Replicator or its cleanup job owns the native reference and keeps the
// Send + Sync callback context alive. No Rust reference to C4Replicator is exposed.
// See also https://github.com/couchbase/couchbase-lite-core/wiki/Thread-Safety
unsafe impl Send for C4ReplicatorPtr {}

/// Database replicator. Callbacks may still execute after this value is dropped.
/// Use [`Replicator::stop_and_wait`] for deterministic callback completion, keeping
/// the socket transport runtime alive until shutdown finishes.
pub struct Replicator {
    inner: Option<C4ReplicatorPtr>,
    callbacks: Option<Callbacks>,
    mode: ReplicatorMode,
    heartbeat_secs: Option<i32>,
    collections: Option<Vec<ReplicationCollection>>,
}

/// One local collection and its replication settings. The parameter-level validation callback
/// is used as the pull filter for every configured collection.
#[derive(Clone, Debug)]
pub struct ReplicationCollection {
    pub spec: CollectionSpec,
    pub push: C4ReplicatorMode,
    pub pull: C4ReplicatorMode,
    channels: Option<Vec<String>>,
    document_ids: Option<Vec<String>>,
}

impl ReplicationCollection {
    pub fn new(spec: CollectionSpec, push: C4ReplicatorMode, pull: C4ReplicatorMode) -> Self {
        Self {
            spec,
            push,
            pull,
            channels: None,
            document_ids: None,
        }
    }
    pub fn with_channels(mut self, channels: Vec<String>) -> Self {
        self.channels = Some(channels);
        self
    }
    pub fn with_document_ids(mut self, ids: Vec<String>) -> Self {
        self.document_ids = Some(ids);
        self
    }
}

/// Parameters describing a replication, used when creating `Replicator`
pub struct ReplicatorParameters<StateCallback, DocumentsEndedCallback, ValidationF> {
    validation_cb: ValidationF,
    state_changed_callback: StateCallback,
    documents_ended_callback: DocumentsEndedCallback,
    auth: ReplicatorAuthentication,
    mode: ReplicatorMode,
    heartbeat_interval: Option<NonZero<u32>>,
    collections: Option<Vec<ReplicationCollection>>,
}

#[derive(Clone, Copy)]
struct ReplicatorMode {
    push: C4ReplicatorMode,
    pull: C4ReplicatorMode,
}

impl<SC, DEC, V> ReplicatorParameters<SC, DEC, V> {
    /// Explicit collections replace the implicit default collection. Global push/pull mode
    /// builders only affect the implicit default, regardless of setter order.
    pub fn with_collections(self, collections: Vec<ReplicationCollection>) -> Self {
        Self {
            collections: Some(collections),
            ..self
        }
    }
    #[inline]
    pub fn with_auth(self, auth: ReplicatorAuthentication) -> Self {
        Self { auth, ..self }
    }
    /// Set the interval, in seconds, between WebSocket keepalive pings.
    /// The default is 300 seconds; a Pong must arrive within 10 seconds.
    /// Values above `i32::MAX` are rejected when creating the replicator.
    #[inline]
    pub fn with_heartbeat_interval(self, seconds: NonZero<u32>) -> Self {
        Self {
            heartbeat_interval: Some(seconds),
            ..self
        }
    }
    /// Set callback that can reject incoming revisions.
    /// Arguments: collection_name, doc_id, rev_id, rev_flags, doc_body.
    /// It should return false to reject document.
    #[inline]
    pub fn with_validation_func<ValidationF>(
        self,
        validation_cb: ValidationF,
    ) -> ReplicatorParameters<SC, DEC, ValidationF>
    where
        ValidationF: ReplicatorValidationFunction,
    {
        ReplicatorParameters {
            validation_cb,
            state_changed_callback: self.state_changed_callback,
            documents_ended_callback: self.documents_ended_callback,
            auth: self.auth,
            mode: self.mode,
            heartbeat_interval: self.heartbeat_interval,
            collections: self.collections,
        }
    }
    /// Set callback to reports back change of replicator state
    #[inline]
    pub fn with_state_changed_callback<StateCallback>(
        self,
        state_changed_callback: StateCallback,
    ) -> ReplicatorParameters<StateCallback, DEC, V>
    where
        StateCallback: ReplicatorStatusChangedCallback,
    {
        ReplicatorParameters {
            validation_cb: self.validation_cb,
            state_changed_callback,
            documents_ended_callback: self.documents_ended_callback,
            auth: self.auth,
            mode: self.mode,
            heartbeat_interval: self.heartbeat_interval,
            collections: self.collections,
        }
    }
    /// Set callback to reports about the replication status of documents
    #[inline]
    pub fn with_documents_ended_callback<DocumentsEndedCallback>(
        self,
        documents_ended_callback: DocumentsEndedCallback,
    ) -> ReplicatorParameters<SC, DocumentsEndedCallback, V>
    where
        DocumentsEndedCallback: ReplicatorDocumentsEndedCallback,
    {
        ReplicatorParameters {
            validation_cb: self.validation_cb,
            state_changed_callback: self.state_changed_callback,
            documents_ended_callback,
            auth: self.auth,
            mode: self.mode,
            heartbeat_interval: self.heartbeat_interval,
            collections: self.collections,
        }
    }
    /// Set push mode (from db to remote/other db)
    #[inline]
    pub fn with_push_mode(self, push: C4ReplicatorMode) -> Self {
        Self {
            mode: ReplicatorMode {
                push,
                pull: self.mode.pull,
            },
            ..self
        }
    }
    /// Set pull mode (from db to remote/other db)
    #[inline]
    pub fn with_pull_mode(self, pull: C4ReplicatorMode) -> Self {
        Self {
            mode: ReplicatorMode {
                pull,
                push: self.mode.push,
            },
            ..self
        }
    }
}

impl Default
    for ReplicatorParameters<
        fn(ReplicatorState),
        fn(bool, &mut dyn Iterator<Item = &C4DocumentEnded>),
        fn(C4CollectionSpec, C4String, C4String, C4RevisionFlags, FLDict) -> bool,
    >
{
    fn default() -> Self {
        Self {
            validation_cb: |_coll_name, _doc_id, _rev_id, _rev_flags, _body| true,
            state_changed_callback: |_repl_state| {},
            documents_ended_callback: |_pushing, _doc_iter| {},
            auth: ReplicatorAuthentication::None,
            heartbeat_interval: None,
            collections: None,
            mode: ReplicatorMode {
                push: C4ReplicatorMode::kC4Continuous,
                pull: C4ReplicatorMode::kC4Continuous,
            },
        }
    }
}

#[derive(Clone)]
pub enum ReplicatorAuthentication {
    SessionToken(Box<str>),
    Basic {
        username: Box<str>,
        password: Box<str>,
    },
    None,
}

impl Drop for Replicator {
    fn drop(&mut self) {
        trace!("repl drop {:?}", self.inner);
        if let Err(error) = self.dispose() {
            // Resource exhaustion: preserve both the native reference and its Rust
            // cleanup owner. Neither can be freed safely on an arbitrary callback thread.
            log::warn!("Cannot schedule replicator cleanup; retaining resources: {error}");
            if let Some(callbacks) = self.callbacks.take() {
                std::mem::forget(callbacks);
            }
        }
    }
}

macro_rules! define_trait_alias {
    ($alias:ident, $($tt:tt)+) => {
        pub trait $alias: $($tt)+ {}
        impl<T> $alias for T where T: $($tt)+ {}
    };
}

define_trait_alias!(ReplicatorValidationFunction, FnMut(C4CollectionSpec, C4String, C4String, C4RevisionFlags, FLDict) -> bool + Send + 'static);
define_trait_alias!(
    ReplicatorStatusChangedCallback,
    FnMut(ReplicatorState) + Send + 'static
);
define_trait_alias!(
    ReplicatorDocumentsEndedCallback,
    FnMut(bool, &mut dyn Iterator<Item = &C4DocumentEnded>) + Send + 'static
);

impl Replicator {
    /// # Arguments
    /// * `url` - should be something like "ws://192.168.1.132:4984/demo/"
    /// * `params` - parameters of replicator
    pub fn new<StateCallback, DocumentsEndedCallback, ValidationF>(
        db: &Database,
        url: &str,
        params: ReplicatorParameters<StateCallback, DocumentsEndedCallback, ValidationF>,
    ) -> Result<Self>
    where
        ValidationF: ReplicatorValidationFunction,
        StateCallback: ReplicatorStatusChangedCallback,
        DocumentsEndedCallback: ReplicatorDocumentsEndedCallback,
    {
        let heartbeat_secs = params
            .heartbeat_interval
            .map(|seconds| {
                i32::try_from(seconds.get()).map_err(|_| {
                    Error::LogicError("heartbeat interval exceeds i32::MAX seconds".into())
                })
            })
            .transpose()?;
        let callbacks = Callbacks::new(
            params.validation_cb,
            params.state_changed_callback,
            params.documents_ended_callback,
        );
        Replicator::do_new(
            db,
            url,
            &params.auth,
            callbacks,
            params.mode,
            heartbeat_secs,
            params.collections,
        )
    }

    /// starts database replication
    /// * `reset` - If true, the replicator will reset its checkpoint and start replication from the beginning.
    pub fn start(&mut self, reset: bool) -> Result<()> {
        let inner = self.inner.ok_or_else(|| {
            Error::LogicError("Replicator was disposed; use restart to recreate it".into())
        })?;
        unsafe { c4repl_start(inner.as_ptr(), reset) };
        let status: ReplicatorState = self.status().into();
        if let ReplicatorState::Stopped(err) = status {
            Err(err)
        } else {
            Ok(())
        }
    }

    /// Waits for the old instance's disposal before recreating the replicator with
    /// the same user callbacks. Cannot be called from a replicator callback.
    /// The socket runtime must progress independently during this blocking call.
    ///
    /// * `url`   - new url
    /// * `auth`  - new auth information
    /// * `reset` - If true, the replicator will reset its checkpoint and start replication from the beginning.
    pub fn restart(
        mut self,
        db: &Database,
        url: &str,
        auth: &ReplicatorAuthentication,
        reset: bool,
    ) -> Result<Self> {
        self.stop_and_wait()?;
        // Keep this pattern exhaustive so field changes require reviewing restart
        let Replicator {
            inner: _,
            callbacks,
            mode,
            heartbeat_secs,
            collections,
        } = &mut self;
        let callbacks = callbacks
            .take()
            .expect("replicator callbacks missing")
            .next_instance();
        let mode = *mode;
        let heartbeat_secs = *heartbeat_secs;
        let collections = collections.take();
        // stop and delete old replicator
        drop(self);
        let mut repl =
            Replicator::do_new(db, url, auth, callbacks, mode, heartbeat_secs, collections)?;
        repl.start(reset)?;
        Ok(repl)
    }

    /// Tells a replicator that's in the offline state to reconnect immediately.
    /// return `true` if the replicator will reconnect, `false` if it won't.
    pub fn retry(&mut self) -> Result<bool> {
        trace!("repl retry {:?}", self.inner);
        let inner = self
            .inner
            .ok_or_else(|| Error::LogicError("Replicator has been disposed".into()))?;
        let mut c4err = c4error_init();
        let will_reconnect = unsafe { c4repl_retry(inner.as_ptr(), &mut c4err) };
        if c4err.code == 0 {
            Ok(will_reconnect)
        } else {
            Err(c4err.into())
        }
    }

    fn do_new(
        db: &Database,
        url: &str,
        auth: &ReplicatorAuthentication,
        callbacks: Callbacks,
        mode: ReplicatorMode,
        heartbeat_secs: Option<i32>,
        collections: Option<Vec<ReplicationCollection>>,
    ) -> Result<Self> {
        use consts::*;

        let default_collection = [ReplicationCollection::new(
            CollectionSpec::default(),
            mode.push,
            mode.pull,
        )];
        let effective = collections.as_deref().unwrap_or(&default_collection);
        if effective.is_empty() {
            return Err(Error::LogicError(
                "Explicit replication collections cannot be empty".into(),
            ));
        }
        let mut seen = HashSet::new();
        for collection in effective {
            if !seen.insert(&collection.spec) {
                return Err(Error::LogicError(
                    format!(
                        "Duplicate replication collection {}.{}",
                        collection.spec.scope(),
                        collection.spec.name()
                    )
                    .into(),
                ));
            }
            if db.collection(&collection.spec)?.is_none() {
                return Err(Error::LogicError(
                    format!(
                        "Replication collection {}.{} does not exist",
                        collection.spec.scope(),
                        collection.spec.name()
                    )
                    .into(),
                ));
            }
        }
        let mut remote_addr = MaybeUninit::<C4Address>::uninit();
        let mut db_name = C4String::default();
        if !unsafe { c4address_fromURL(url.into(), remote_addr.as_mut_ptr(), &mut db_name) } {
            return Err(Error::LogicError(format!("Can not parse URL {url}").into()));
        }
        let remote_addr = unsafe { remote_addr.assume_init() };

        let options_dict: FLSliceResult = match auth {
            ReplicatorAuthentication::SessionToken(token) => serde_fleece::fleece!({
                kC4ReplicatorHeartbeatInterval: i64::from(heartbeat_secs.unwrap_or_default()),
                kC4ReplicatorOptionAuthentication: {
                    kC4ReplicatorAuthType: kC4AuthTypeSession,
                    kC4ReplicatorAuthToken: *token,
                }
            }),
            ReplicatorAuthentication::Basic { username, password } => {
                serde_fleece::fleece!({
                    kC4ReplicatorHeartbeatInterval: i64::from(heartbeat_secs.unwrap_or_default()),
                    kC4ReplicatorOptionAuthentication: {
                        kC4ReplicatorAuthType: kC4AuthTypeBasic,
                        kC4ReplicatorAuthUserName: *username,
                        kC4ReplicatorAuthPassword: *password
                    }
                })
            }
            ReplicatorAuthentication::None => serde_fleece::fleece!({
                kC4ReplicatorHeartbeatInterval: i64::from(heartbeat_secs.unwrap_or_default())
            }),
        }?;

        let collection_options: Vec<Option<FLSliceResult>> = effective
            .iter()
            .map(|collection| {
                let mut options = std::collections::BTreeMap::new();
                if let Some(channels) = &collection.channels {
                    options.insert("channels", channels);
                }
                if let Some(ids) = &collection.document_ids {
                    options.insert("docIDs", ids);
                }
                if options.is_empty() {
                    Ok(None)
                } else {
                    serde_fleece::to_fl_slice_result(&options)
                        .map(Some)
                        .map_err(Error::from)
                }
            })
            .collect::<Result<_>>()?;
        let mut native_collections: Vec<C4ReplicationCollection> = effective
            .iter()
            .zip(&collection_options)
            .map(|(collection, options)| C4ReplicationCollection {
                collection: collection.spec.native(),
                push: collection.push,
                pull: collection.pull,
                optionsDictFleece: options
                    .as_ref()
                    .map(FLSliceResult::as_fl_slice)
                    .unwrap_or_default(),
                pushFilter: None,
                pullFilter: callbacks.validation(),
                callbackContext: callbacks.context_ptr(),
            })
            .collect();

        let repl_params = C4ReplicatorParameters {
            onStatusChanged: callbacks.status_changed(),
            onDocumentsEnded: callbacks.documents_ended(),
            onBlobProgress: None,
            propertyEncryptor: ptr::null_mut(),
            propertyDecryptor: ptr::null_mut(),
            callbackContext: callbacks.context_ptr(),
            socketFactory: ptr::null_mut(),
            optionsDictFleece: options_dict.as_fl_slice(),
            collections: native_collections.as_mut_ptr(),
            collectionCount: native_collections.len(),
        };
        let mut c4err = c4error_init();
        // LiteCore copies the collection names and options while creating the replicator.
        // The local buffers only need to remain alive through this call.
        let repl = unsafe {
            c4repl_newWithContextOwner(
                db.inner.0.as_ptr(),
                remote_addr,
                db_name,
                repl_params,
                callbacks.native_owner(),
                C4String::default(),
                &mut c4err,
            )
        };
        trace!("repl new result {repl:?}");
        let inner = NonNull::new(repl)
            .map(C4ReplicatorPtr)
            .ok_or_else(|| Error::from(c4err))?;
        Ok(Replicator {
            inner: Some(inner),
            callbacks: Some(callbacks),
            heartbeat_secs,
            mode,
            collections,
        })
    }
    /// Requests stop without waiting. May synchronously deliver a status callback.
    pub fn stop(&mut self) {
        trace!("repl stop {:?}", self.inner);
        if let Some(inner) = self.inner {
            unsafe { c4repl_stop(inner.as_ptr()) };
        }
    }

    /// Stops and disposes the native instance, waiting for all native callback uses
    /// and queued Rust status deliveries to finish. Repeated calls are harmless.
    /// Disposal can suppress pending notifications; return signals completion.
    /// `start`/`retry` cannot reuse a disposed instance; use `restart` to recreate it.
    ///
    /// Returns an error inside any replicator callback. With the Tokio transport,
    /// its socket runtime must keep running on another thread during this wait.
    /// There is no timeout: a callback that never returns can prevent completion.
    pub fn stop_and_wait(&mut self) -> Result<()> {
        callbacks::check_can_wait()?;
        self.dispose()?;
        self.callbacks
            .as_ref()
            .expect("replicator callbacks missing")
            .native_context()
            .completion()
            .wait();
        Ok(())
    }

    // Keep native destruction off callback/socket threads (retry timer destruction
    // can join an executing native timer). The job retains NativeContext through final
    // native release, then destroys captures outside LiteCore locks.
    fn dispose(&mut self) -> Result<()> {
        let Some(inner) = self.inner else {
            return Ok(());
        };
        struct Cleanup {
            native: C4ReplicatorPtr,
            native_context: Arc<NativeContext>,
        }
        let job = Cleanup {
            native: inner,
            native_context: self
                .callbacks
                .as_ref()
                .expect("replicator callbacks missing")
                .native_context()
                .clone(),
        };
        let spawned = std::thread::Builder::new()
            .name("replicator-cleanup".into())
            .spawn(move || {
                let completion = job.native_context.completion();
                // SAFETY: LiteCore permits stop/free on this thread. On successful
                // spawn, the job takes over the wrapper's owning native reference;
                // its callbacks remain retained through the final native release.
                unsafe {
                    c4repl_stop(job.native.as_ptr());
                    c4repl_free(job.native.as_ptr());
                }
                job.native_context.wait_native();
                drop(job);
                completion.finish();
            });
        if let Err(error) = spawned {
            // The thread never started, so its closure drops the native context clone.
            // This wrapper still owns the native reference and callbacks for retry.
            return Err(Error::LogicError(
                format!("Cannot spawn replicator cleanup: {error}").into(),
            ));
        }
        self.inner = None;
        Ok(())
    }

    #[inline]
    pub fn state(&self) -> ReplicatorState {
        self.status().into()
    }
    pub(crate) fn status(&self) -> C4ReplicatorStatus {
        self.inner
            .map(|inner| unsafe { c4repl_getStatus(inner.as_ptr()) })
            .unwrap_or_else(stopped_status)
    }
}

fn stopped_status() -> C4ReplicatorStatus {
    C4ReplicatorStatus {
        level: C4ReplicatorActivityLevel::kC4Stopped,
        progress: C4Progress {
            unitsCompleted: 0,
            unitsTotal: 0,
            documentCount: 0,
        },
        error: c4error_init(),
        flags: crate::ffi::C4ReplicatorStatusFlags(0),
    }
}

/// Represents the current progress of a replicator.
/// The `units` fields should not be used directly, but divided (`unitsCompleted`/`unitsTotal`)
/// to give a _very_ approximate progress fraction.
pub type ReplicatorProgress = C4Progress;

/// The possible states of a replicator
#[derive(Debug)]
pub enum ReplicatorState {
    /// Finished, or got a fatal error.
    Stopped(Error),
    /// Offline, replication doesn't not work
    Offline,
    /// Connection is in progress.
    Connecting,
    /// Continuous replicator has caught up and is waiting for changes.
    Idle,
    ///< Connected and actively working.
    Busy(ReplicatorProgress),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DatabaseFlags, DEFAULT_SCOPE_ID};
    use std::sync::Arc;

    #[test]
    fn test_stop_and_wait_disposes_never_started_instance() {
        let dir = tempfile::tempdir().unwrap();
        let db =
            Database::open_with_flags(&dir.path().join("dispose.cblite2"), DatabaseFlags::CREATE)
                .unwrap();
        let captured = Arc::new(());
        let context = captured.clone();
        let mut repl = Replicator::new(
            &db,
            "ws://localhost:4984/db",
            ReplicatorParameters::default().with_state_changed_callback(move |_| {
                let _ = &context;
            }),
        )
        .unwrap();
        repl.stop_and_wait().unwrap();
        repl.stop_and_wait().unwrap();
        repl.stop();
        assert!(matches!(repl.state(), ReplicatorState::Stopped(_)));
        assert!(repl.start(false).is_err());
        assert!(repl.retry().is_err());
        drop(repl);
        assert_eq!(Arc::strong_count(&captured), 1);
    }

    #[test]
    fn test_callback_released_on_native_creation_failure() {
        let dir = tempfile::tempdir().unwrap();
        let db =
            Database::open_with_flags(&dir.path().join("failure.cblite2"), DatabaseFlags::CREATE)
                .unwrap();
        let captured = Arc::new(());
        let context = captured.clone();
        let result = Replicator::new(
            &db,
            "ws://localhost:4984/db",
            ReplicatorParameters::default()
                .with_push_mode(C4ReplicatorMode::kC4Disabled)
                .with_pull_mode(C4ReplicatorMode::kC4Disabled)
                .with_state_changed_callback(move |_| {
                    let _ = &context;
                }),
        );
        assert!(result.is_err());
        assert_eq!(Arc::strong_count(&captured), 1);
    }

    #[test]
    fn test_callback_released_when_replicator_creation_fails() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_with_flags(&dir.path().join("repl.cblite2"), DatabaseFlags::CREATE)
            .unwrap();

        let context = Arc::new(());
        let captured = Arc::clone(&context);
        let params = ReplicatorParameters::default()
            .with_validation_func(|_: C4CollectionSpec, _, _, _, _| true)
            .with_state_changed_callback(move |_| {
                let _ = &captured;
            });
        assert!(Replicator::new(&db, "not-a-url", params).is_err());
        assert_eq!(Arc::strong_count(&context), 1);
    }

    #[test]
    fn test_callback_released_when_replicator_restart_fails() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_with_flags(&dir.path().join("repl.cblite2"), DatabaseFlags::CREATE)
            .unwrap();

        let context = Arc::new(());
        let captured = Arc::clone(&context);
        let params = ReplicatorParameters::default()
            .with_validation_func(|_: C4CollectionSpec, _, _, _, _| true)
            .with_state_changed_callback(move |_| {
                let _ = &captured;
            });
        let repl = Replicator::new(&db, "ws://localhost:4984/db", params).unwrap();
        assert_eq!(Arc::strong_count(&context), 2);
        assert!(repl
            .restart(&db, "not-a-url", &ReplicatorAuthentication::None, false)
            .is_err());
        assert_eq!(Arc::strong_count(&context), 1);
    }

    #[test]
    fn test_explicit_collection_configuration_validation() {
        let dir = tempfile::tempdir().unwrap();
        let mut db =
            Database::open_with_flags(&dir.path().join("repl.cblite2"), DatabaseFlags::CREATE)
                .unwrap();
        let info = CollectionSpec::new_with_default_scope("info");
        db.create_collection(&info).unwrap();
        let entry = ReplicationCollection::new(
            info.clone(),
            C4ReplicatorMode::kC4Disabled,
            C4ReplicatorMode::kC4OneShot,
        )
        .with_channels(vec!["news".into()])
        .with_document_ids(vec!["one".into()]);

        let make_params =
            |collections| ReplicatorParameters::default().with_collections(collections);
        assert!(Replicator::new(&db, "ws://localhost:4984/db", make_params(vec![])).is_err());
        assert!(Replicator::new(
            &db,
            "ws://localhost:4984/db",
            make_params(vec![entry.clone(), entry.clone()])
        )
        .is_err());
        let mut explicit_scope = entry.clone();
        explicit_scope.spec = CollectionSpec::new(DEFAULT_SCOPE_ID, "info");
        let duplicate = Replicator::new(
            &db,
            "ws://localhost:4984/db",
            make_params(vec![entry.clone(), explicit_scope]),
        );
        assert!(
            matches!(duplicate, Err(Error::LogicError(message)) if message.contains("Duplicate replication collection"))
        );
        let missing = ReplicationCollection::new(
            CollectionSpec::new_with_default_scope("missing"),
            C4ReplicatorMode::kC4OneShot,
            C4ReplicatorMode::kC4Disabled,
        );
        assert!(
            Replicator::new(&db, "ws://localhost:4984/db", make_params(vec![missing])).is_err()
        );

        let context = Arc::new(());
        let captured = context.clone();
        let params = make_params(vec![entry]).with_state_changed_callback(move |_| {
            let _ = &captured;
        });
        assert!(Replicator::new(&db, "not-a-url", params).is_err());
        assert_eq!(Arc::strong_count(&context), 1);
    }
}

impl From<C4ReplicatorStatus> for ReplicatorState {
    #[inline]
    fn from(status: C4ReplicatorStatus) -> Self {
        match status.level {
            C4ReplicatorActivityLevel::kC4Stopped => ReplicatorState::Stopped(status.error.into()),
            C4ReplicatorActivityLevel::kC4Offline => ReplicatorState::Offline,
            C4ReplicatorActivityLevel::kC4Connecting => ReplicatorState::Connecting,
            C4ReplicatorActivityLevel::kC4Idle => ReplicatorState::Idle,
            C4ReplicatorActivityLevel::kC4Busy => ReplicatorState::Busy(status.progress),
            C4ReplicatorActivityLevel::kC4Stopping => ReplicatorState::Busy(status.progress),
        }
    }
}

#[allow(non_upper_case_globals)]
pub(crate) mod consts {
    macro_rules! define_const_str {
	($($name:ident,)+) => {
	    $(pub(crate) const $name: &'static str = match ($crate::ffi::$name).to_str() {
                Ok(x) => x,
                Err(_) => panic!("Invalid utf-8 constant"),
            };)*
	};
    }

    define_const_str!(
        kC4AuthTypeBasic,
        kC4AuthTypeSession,
        kC4ReplicatorAuthPassword,
        kC4ReplicatorAuthToken,
        kC4ReplicatorAuthType,
        kC4ReplicatorAuthUserName,
        kC4ReplicatorHeartbeatInterval,
        kC4ReplicatorOptionAuthentication,
    );

    #[cfg(feature = "use-tokio-websocket")]
    define_const_str!(
        kC4ReplicatorOptionExtraHeaders,
        kC4ReplicatorOptionCookies,
        kC4SocketOptionWSProtocols,
    );
}

static WEBSOCKET_IMPL: Once = Once::new();

#[cfg(feature = "use-couchbase-lite-websocket")]
pub(crate) fn init_builtin_socket_impl() {
    WEBSOCKET_IMPL.call_once(|| {
        unsafe { crate::ffi::C4RegisterBuiltInWebSocket() };
    });
}

#[cfg(feature = "use-tokio-websocket")]
pub(crate) fn init_tokio_socket_impl(handle: tokio::runtime::Handle) {
    WEBSOCKET_IMPL.call_once(|| {
        tokio_socket::c4socket_init(handle);
    });
}
