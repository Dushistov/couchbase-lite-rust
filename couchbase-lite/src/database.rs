use crate::{
    collection::{Collection, CollectionHandle, CollectionSpec},
    doc_enumerator::{DocEnumerator, DocEnumeratorFlags},
    document::Document,
    error::{c4error_init, Error, Result},
    ffi::{
        _FLArray, c4coll_createIndex, c4coll_deleteIndex, c4db_collectionNames,
        c4db_createCollection, c4db_deleteCollection, c4db_getCollection, c4db_getDocumentCount,
        c4db_getName, c4db_getSharedFleeceEncoder, c4db_getUUIDs, c4db_maintenance, c4db_openNamed,
        c4db_release, c4db_retain, c4db_scopeNames, C4Database, C4DatabaseConfig2, C4DatabaseFlags,
        C4EncryptionAlgorithm, C4EncryptionKey, C4Error, C4ErrorCode, C4ErrorDomain,
        C4IndexOptions, C4IndexType, C4MaintenanceType, FLArray_Count, FLArray_Get,
        FLArray_Release, FLMutableArray, FLString, FLValueType, FLValue_AsString, FLValue_GetType,
        C4UUID,
    },
    index::{IndexInfo, IndexOptions, IndexType},
    log_reroute::c4log_to_log_init,
    observer::{DatabaseObserver, ObserverdChangesIter},
    query::Query,
    transaction::Transaction,
    QueryLanguage,
};
use bitflags::bitflags;
use fallible_streaming_iterator::FallibleStreamingIterator;
use log::{debug, error, trace};
use serde_fleece::FlEncoderSession;
use std::{
    collections::HashSet,
    ffi::CString,
    marker::PhantomData,
    mem::MaybeUninit,
    path::Path,
    ptr::{self, NonNull},
    sync::{Arc, Mutex, Once},
};
use uuid::Uuid;

/// Database configuration, used during open
pub struct DatabaseConfig<'a> {
    inner: Result<C4DatabaseConfig2>,
    phantom: PhantomData<&'a Path>,
}

bitflags! {
    #[repr(transparent)]
    #[derive(Debug)]
    pub struct DatabaseFlags: u32 {
        /// Create the file if it doesn't exist
        const CREATE = C4DatabaseFlags::kC4DB_Create.0;
        /// Open file read-only
        const READ_ONLY = C4DatabaseFlags::kC4DB_ReadOnly.0;
        /// Disable upgrading an older-version database
        const NO_UPGRADE = C4DatabaseFlags::kC4DB_NoUpgrade.0;
        /// Disable database/collection observers, for slightly faster writes
        const NON_OBSERVABLE = C4DatabaseFlags::kC4DB_NonObservable.0;
    }
}

/// A maintenance operation to perform on a database
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MaintenanceType {
    /// Reclaim unused database pages and delete unreferenced blobs
    Compact,
    /// Rebuild database indexes
    Reindex,
    /// Check the database for corruption
    IntegrityCheck,
    /// Quickly update statistics used to optimize queries
    QuickOptimize,
    /// Fully scan indexes to update statistics used to optimize queries
    FullOptimize,
}

impl From<MaintenanceType> for C4MaintenanceType {
    fn from(value: MaintenanceType) -> Self {
        match value {
            MaintenanceType::Compact => Self::kC4Compact,
            MaintenanceType::Reindex => Self::kC4Reindex,
            MaintenanceType::IntegrityCheck => Self::kC4IntegrityCheck,
            MaintenanceType::QuickOptimize => Self::kC4QuickOptimize,
            MaintenanceType::FullOptimize => Self::kC4FullOptimize,
        }
    }
}

impl<'a> DatabaseConfig<'a> {
    pub fn new(parent_directory: &'a Path, flags: DatabaseFlags) -> Self {
        let os_path_utf8 = match parent_directory.to_str() {
            Some(x) => x,
            None => {
                return Self {
                    inner: Err(Error::InvalidUtf8),
                    phantom: PhantomData,
                }
            }
        };
        Self {
            inner: Ok(C4DatabaseConfig2 {
                parentDirectory: os_path_utf8.into(),
                flags: C4DatabaseFlags(flags.bits()),
                encryptionKey: C4EncryptionKey {
                    algorithm: C4EncryptionAlgorithm::kC4EncryptionNone,
                    bytes: [0; 32],
                },
            }),
            phantom: PhantomData,
        }
    }
}

/// A connection to a couchbase-lite database.
pub struct Database {
    pub(crate) inner: DbInner,
    // Hold pointers to [`ffi::C4CollectionObserver`], but becase of ffi::C4CollectionObserver not [`Send`] we use usize
    pub(crate) db_events: Arc<Mutex<HashSet<usize>>>,
    pub(crate) db_observers: Vec<DatabaseObserver>,
}

/// Streams scope or collection names from a LiteCore-owned array
struct NameIter {
    names: NonNull<_FLArray>,
    next: u32,
    current: Option<FLString>,
}

impl NameIter {
    fn new(names: FLMutableArray, err: C4Error) -> Result<Self> {
        let names = NonNull::new(names).ok_or_else(|| Error::from(err))?;
        Ok(Self {
            names,
            next: 0,
            current: None,
        })
    }

    fn len(&self) -> u32 {
        unsafe { FLArray_Count(self.names.as_ptr()) }
    }
}

impl Drop for NameIter {
    #[inline]
    fn drop(&mut self) {
        unsafe { FLArray_Release(self.names.as_ptr()) };
    }
}

impl FallibleStreamingIterator for NameIter {
    type Item = str;
    type Error = Error;

    fn advance(&mut self) -> Result<()> {
        self.current = None;
        if self.next < self.len() {
            let value = unsafe { FLArray_Get(self.names.as_ptr(), self.next) };
            if unsafe { FLValue_GetType(value) } != FLValueType::kFLString {
                return Err(Error::LogicError(
                    "name list contains a non-string value".into(),
                ));
            }
            let name = unsafe { FLValue_AsString(value) };
            unsafe { name.as_str_unchecked() }.map_err(|_| Error::InvalidUtf8)?;
            self.current = Some(name);
            self.next += 1;
        }
        Ok(())
    }

    fn get(&self) -> Option<&str> {
        // SAFETY: advance validated this string, and the iterator owns the unchanged array
        self.current
            .map(|name| unsafe { std::str::from_utf8_unchecked(name.as_bytes_unchecked()) })
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = (self.len() - self.next) as usize;
        (remaining, Some(remaining))
    }
}

#[derive(Debug)]
pub(crate) struct DbInner(pub NonNull<C4Database>);
/// According to
/// https://github.com/couchbase/couchbase-lite-core/wiki/Thread-Safety
/// it is possible to call from any thread, but not concurrently
unsafe impl Send for DbInner {}

impl Clone for DbInner {
    fn clone(&self) -> Self {
        let ptr = unsafe { c4db_retain(self.0.as_ptr()) };
        Self(NonNull::new(ptr).expect("c4db_retain returned null for a live database"))
    }
}

impl Drop for DbInner {
    #[inline]
    fn drop(&mut self) {
        trace!("release db {:?}", self.0.as_ptr());
        unsafe { c4db_release(self.0.as_ptr()) };
    }
}

impl Drop for Database {
    #[inline]
    fn drop(&mut self) {
        self.db_observers.clear();
    }
}

impl Database {
    /// Returns the default collection, or `None` if it was deleted
    #[inline]
    pub fn default_collection(&self) -> Result<Option<Collection<'_>>> {
        self.collection(&CollectionSpec::default())
    }

    /// Looks up a collection without creating it.
    /// Returns `None` when it does not exist and propagates other native errors.
    pub fn collection(&self, spec: &CollectionSpec) -> Result<Option<Collection<'_>>> {
        let mut err = c4error_init();
        let ptr = unsafe { c4db_getCollection(self.inner.0.as_ptr(), spec.native(), &mut err) };
        let ptr = match NonNull::new(ptr) {
            Some(ptr) => ptr,
            None if err.code == 0
                || (err.domain == C4ErrorDomain::LiteCoreDomain
                    && err.code == C4ErrorCode::kC4ErrorNotFound.0) =>
            {
                return Ok(None);
            }
            None => return Err(err.into()),
        };
        Ok(Some(Collection::new(
            self,
            CollectionHandle::new(ptr, self, spec.clone()),
        )))
    }

    /// Creates a collection, or returns the existing one
    pub fn create_collection(&mut self, spec: &CollectionSpec) -> Result<Collection<'_>> {
        let mut err = c4error_init();
        let ptr = unsafe { c4db_createCollection(self.inner.0.as_ptr(), spec.native(), &mut err) };
        let ptr = NonNull::new(ptr).ok_or_else(|| Error::from(err))?;
        let handle = CollectionHandle::new(ptr, self, spec.clone());
        Ok(Collection::new(self, handle))
    }

    pub fn delete_collection(&mut self, spec: &CollectionSpec) -> Result<()> {
        let mut err = c4error_init();
        if !unsafe { c4db_deleteCollection(self.inner.0.as_ptr(), spec.native(), &mut err) } {
            return Err(err.into());
        }
        let removed: HashSet<usize> = self
            .db_observers
            .iter()
            .filter(|obs| &obs.collection.spec == spec)
            .map(|obs| obs.inner.as_ptr().addr())
            .collect();
        self.db_observers.retain(|obs| &obs.collection.spec != spec);
        self.db_events
            .lock()
            .expect("db_events lock failed")
            .retain(|event| !removed.contains(event));
        Ok(())
    }

    /// Returns a streaming iterator over scope names in creation order.
    /// Names borrow from the iterator and are valid until it advances.
    pub fn scope_names(&self) -> Result<impl FallibleStreamingIterator<Item = str, Error = Error>> {
        let mut err = c4error_init();
        let names = unsafe { c4db_scopeNames(self.inner.0.as_ptr(), &mut err) };
        NameIter::new(names, err)
    }

    /// Returns a streaming iterator over collection names in creation order.
    /// Names borrow from the iterator and are valid until it advances.
    pub fn collection_names(
        &self,
        scope: &str,
    ) -> Result<impl FallibleStreamingIterator<Item = str, Error = Error>> {
        let mut err = c4error_init();
        let names = unsafe { c4db_collectionNames(self.inner.0.as_ptr(), scope.into(), &mut err) };
        NameIter::new(names, err)
    }

    pub fn open_named(name: &str, cfg: DatabaseConfig) -> Result<Self> {
        DB_LOG_HANDLER.call_once(|| {
            debug!("init couchbase log to rust log rerouting");
            c4log_to_log_init();
        });
        let cfg = cfg.inner?;
        let mut error = c4error_init();
        let db_ptr = unsafe { c4db_openNamed(name.into(), &cfg, &mut error) };
        NonNull::new(db_ptr)
            .map(|inner| Database {
                inner: DbInner(inner),
                db_events: Arc::new(Mutex::new(HashSet::new())),
                db_observers: Vec::new(),
            })
            .ok_or_else(|| error.into())
    }
    pub fn open_with_flags(path: &Path, flags: DatabaseFlags) -> Result<Self> {
        let parent_path = path.parent().ok_or_else(|| {
            Error::LogicError(format!("path {path:?} has no parent diretory").into())
        })?;
        let cfg = DatabaseConfig::new(parent_path, flags);
        let db_name = path
            .file_name()
            .ok_or_else(|| Error::LogicError(format!("path {path:?} has no last part").into()))?
            .to_str()
            .ok_or(Error::InvalidUtf8)?
            .strip_suffix(".cblite2")
            .ok_or_else(|| {
                Error::LogicError(
                    format!("path {path:?} should have last part with .cblite2 suffix").into(),
                )
            })?;

        Database::open_named(db_name, cfg)
    }
    /// Begin a new transaction, the transaction defaults to rolling back
    /// when it is dropped. If you want the transaction to commit,
    /// you must call `Transaction::commit`
    #[inline]
    pub fn transaction<'a>(&'a mut self) -> Result<Transaction<'a>> {
        Transaction::new(self)
    }
    /// Returns the number of (undeleted) documents in the database
    #[inline]
    pub fn document_count(&self) -> u64 {
        unsafe { c4db_getDocumentCount(self.inner.0.as_ptr()) }
    }

    /// Performs the selected maintenance operation on this database
    pub fn maintenance(&mut self, operation: MaintenanceType) -> Result<()> {
        let mut err = c4error_init();
        if unsafe { c4db_maintenance(self.inner.0.as_ptr(), operation.into(), &mut err) } {
            Ok(())
        } else {
            Err(err.into())
        }
    }

    /// Return existing document from database
    #[inline]
    pub fn get_existing(&self, doc_id: &str) -> Result<Document> {
        self.default_collection()?
            .ok_or_else(|| Error::LogicError("Default collection was deleted".into()))?
            .get_existing(doc_id)
    }
    /// Compiles a query from an expression given as JSON.
    /// The expression is a predicate that describes which documents should be returned.
    /// A separate, optional sort expression describes the ordering of the results.
    #[inline]
    pub fn query<'a>(&'a self, query_json: &str) -> Result<Query<'a>> {
        Query::new(self, QueryLanguage::kC4JSONQuery, query_json)
    }
    /// Compiles a query from an expression given as N1QL.
    #[inline]
    pub fn n1ql_query<'a>(&'a self, query: &str) -> Result<Query<'a>> {
        Query::new(self, QueryLanguage::kC4N1QLQuery, query)
    }
    /// Creates an enumerator ordered by docID.
    #[inline]
    pub fn enumerate_all_docs<'a>(
        &'a self,
        flags: DocEnumeratorFlags,
    ) -> Result<DocEnumerator<'a>> {
        DocEnumerator::enumerate_all_docs(self, flags)
    }

    /// Registers an observer for the default collection. The callback is called
    /// once after a change, then again after its pending changes are drained with
    /// [`Self::observed_changes`].
    pub fn register_observer<F>(&mut self, callback_f: F) -> Result<()>
    where
        F: FnMut() + Send + 'static,
    {
        self.register_collection_observer(&CollectionSpec::default(), callback_f)
    }

    /// Registers an observer for changes in one collection
    pub fn register_collection_observer<F>(
        &mut self,
        spec: &CollectionSpec,
        mut callback_f: F,
    ) -> Result<()>
    where
        F: FnMut() + Send + 'static,
    {
        let collection = self.collection(spec)?.ok_or_else(|| {
            Error::LogicError(
                format!("Collection {}.{} does not exist", spec.scope(), spec.name()).into(),
            )
        })?;
        let db_events = self.db_events.clone();
        let obs = DatabaseObserver::new(collection.handle, move |obs| {
            {
                match db_events.lock() {
                    Ok(mut db_events) => {
                        db_events.insert(obs.addr());
                    }
                    Err(err) => {
                        error!(
                            "register_observer::DatabaseObserver::lambda db_events lock failed: {}",
                            err
                        );
                    }
                }
            }
            callback_f();
        })?;
        self.db_observers.push(obs);
        Ok(())
    }

    /// Remove all database observers and their pending notifications
    #[inline]
    pub fn clear_observers(&mut self) {
        self.db_observers.clear();
        self.db_events
            .lock()
            .expect("db_events lock failed")
            .clear();
    }

    /// Drains pending changes for the default collection, leaving other collections queued
    #[inline]
    pub fn observed_changes<'a>(&'a mut self) -> ObserverdChangesIter<'a> {
        self.observed_collection_changes(&CollectionSpec::default())
    }

    /// Drains pending changes for one collection, leaving other collections queued.
    pub fn observed_collection_changes(
        &mut self,
        spec: &CollectionSpec,
    ) -> ObserverdChangesIter<'_> {
        ObserverdChangesIter {
            db: self,
            obs_it: None,
            collection: spec.clone(),
        }
    }

    /// Intialize socket implementation for replication
    /// (builtin couchbase-lite websocket library)
    #[cfg(feature = "use-couchbase-lite-websocket")]
    #[inline]
    pub fn init_socket_impl() {
        crate::replicator::init_builtin_socket_impl();
    }

    /// Intialize socket implementation for replication
    /// (builtin couchbase-lite websocket library)
    #[cfg(feature = "use-tokio-websocket")]
    #[inline]
    pub fn init_socket_impl(handle: tokio::runtime::Handle) {
        crate::replicator::init_tokio_socket_impl(handle);
    }

    /// Borrows the database's shared Fleece encoder exclusively until the session is dropped.
    ///
    /// Sessions cannot overlap:
    /// ```compile_fail,E0499
    /// # fn overlapping(db: &mut couchbase_lite::Database) {
    /// let first = db.shared_encoder_session().unwrap();
    /// let second = db.shared_encoder_session().unwrap();
    /// drop((first, second));
    /// # }
    /// ```
    /// The database must outlive its session:
    /// ```compile_fail,E0505
    /// # fn outliving(mut db: couchbase_lite::Database) {
    /// let session = db.shared_encoder_session().unwrap();
    /// drop(db);
    /// drop(session);
    /// # }
    /// ```
    pub fn shared_encoder_session(&mut self) -> Result<FlEncoderSession<'_>> {
        let enc = unsafe { c4db_getSharedFleeceEncoder(self.inner.0.as_ptr()) };
        NonNull::new(enc)
            .ok_or_else(|| Error::LogicError("c4db_getSharedFleeceEncoder return null".into()))
            .map(|enc| unsafe { FlEncoderSession::new(enc) })
    }

    /// Returns the names of all indexes in the database
    pub fn get_indexes(
        &self,
    ) -> Result<impl FallibleStreamingIterator<Item = IndexInfo, Error = Error>> {
        self.default_collection()?
            .ok_or_else(|| Error::LogicError("Default collection was deleted".into()))?
            .get_indexes()
    }

    /// Creates a database index, of the values of specific expressions across
    /// all documents. The name is used to identify the index for later updating
    /// or deletion; if an index with the same name already exists, it will be
    /// replaced unless it has the exact same expressions.
    /// Note: If some documents are missing the values to be indexed,
    /// those documents will just be omitted from the index. It's not an error.
    pub fn create_index(
        &mut self,
        index_name: &str,
        expression_json: &str,
        index_type: IndexType,
        index_options: Option<IndexOptions>,
    ) -> Result<()> {
        self.create_index_in_collection(
            &CollectionSpec::default(),
            index_name,
            expression_json,
            index_type,
            index_options,
        )
    }

    /// Creates an index in the selected collection. Expressions use JSON query syntax.
    pub fn create_index_in_collection(
        &mut self,
        spec: &CollectionSpec,
        index_name: &str,
        expression_json: &str,
        index_type: IndexType,
        index_options: Option<IndexOptions>,
    ) -> Result<()> {
        let collection = self.collection(spec)?.ok_or_else(|| {
            Error::LogicError(
                format!("Collection {}.{} does not exist", spec.scope(), spec.name()).into(),
            )
        })?;
        collection.handle.check_valid()?;
        use IndexType::*;
        let index_type = match index_type {
            ValueIndex => C4IndexType::kC4ValueIndex,
            FullTextIndex => C4IndexType::kC4FullTextIndex,
            ArrayIndex => C4IndexType::kC4ArrayIndex,
            PredictiveIndex => C4IndexType::kC4PredictiveIndex,
        };
        let mut c4err = c4error_init();
        let result = if let Some(index_options) = index_options {
            let language = CString::new(index_options.language)?;
            let stop_words: Option<CString> = if let Some(stop_words) = index_options.stop_words {
                let mut list = String::with_capacity(stop_words.len() * 5);
                for word in stop_words {
                    if !list.is_empty() {
                        list.push(' ');
                    }
                    list.push_str(word);
                }
                Some(CString::new(list)?)
            } else {
                None
            };

            let opts = C4IndexOptions {
                language: language.as_ptr(),
                disableStemming: index_options.disable_stemming,
                ignoreDiacritics: index_options.ignore_diacritics,
                stopWords: stop_words.as_ref().map_or(ptr::null(), |x| x.as_ptr()),
                unnestPath: ptr::null(),
                where_: ptr::null(),
            };
            unsafe {
                c4coll_createIndex(
                    collection.handle.inner.as_ptr(),
                    index_name.into(),
                    expression_json.into(),
                    QueryLanguage::kC4JSONQuery,
                    index_type,
                    &opts,
                    &mut c4err,
                )
            }
        } else {
            unsafe {
                c4coll_createIndex(
                    collection.handle.inner.as_ptr(),
                    index_name.into(),
                    expression_json.into(),
                    QueryLanguage::kC4JSONQuery,
                    index_type,
                    ptr::null(),
                    &mut c4err,
                )
            }
        };
        if result {
            Ok(())
        } else {
            Err(c4err.into())
        }
    }

    pub fn delete_index_in_collection(&mut self, spec: &CollectionSpec, name: &str) -> Result<()> {
        let collection = self.collection(spec)?.ok_or_else(|| {
            Error::LogicError(
                format!("Collection {}.{} does not exist", spec.scope(), spec.name()).into(),
            )
        })?;
        collection.handle.check_valid()?;
        let mut err = c4error_init();
        if unsafe { c4coll_deleteIndex(collection.handle.inner.as_ptr(), name.into(), &mut err) } {
            Ok(())
        } else {
            Err(err.into())
        }
    }

    /// Returns the name of the database, as given to `c4db_openNamed`.
    /// This is the filename _without_ the ".cblite2" extension.
    #[inline]
    pub fn name(&self) -> Result<&str> {
        unsafe { c4db_getName(self.inner.0.as_ptr()).as_str_unchecked() }
            .map_err(|_| Error::InvalidUtf8)
    }

    /// Returns the database's public and private UUIDs
    #[inline]
    pub fn uuids(&self) -> Result<(Uuid, Uuid)> {
        let mut public = MaybeUninit::<C4UUID>::uninit();
        let mut private = MaybeUninit::<C4UUID>::uninit();
        let mut c4err = c4error_init();
        if unsafe {
            c4db_getUUIDs(
                self.inner.0.as_ptr(),
                public.as_mut_ptr(),
                private.as_mut_ptr(),
                &mut c4err,
            )
        } {
            let public = Uuid::from_bytes(unsafe { public.assume_init() }.bytes);
            let private = Uuid::from_bytes(unsafe { private.assume_init() }.bytes);
            Ok((public, private))
        } else {
            Err(c4err.into())
        }
    }
}

static DB_LOG_HANDLER: Once = Once::new();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_full_text_index_keeps_custom_stop_words_alive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("custom-stop-words.cblite2");
        let mut db = Database::open_with_flags(&path, DatabaseFlags::CREATE).unwrap();

        db.create_index(
            "by_text",
            r#"[[".text"]]"#,
            IndexType::FullTextIndex,
            Some(IndexOptions {
                language: "en",
                stop_words: Some(&["gossamer", "unfathomable", "transmogrification"]),
                ..IndexOptions::default()
            }),
        )
        .unwrap();

        let mut indexes = db.get_indexes().unwrap();
        let index = indexes.next().unwrap().unwrap();
        assert_eq!(index.name_as_str().unwrap(), "by_text");
        assert_eq!(index.type_(), C4IndexType::kC4FullTextIndex);
    }

    #[test]
    fn test_clear_observers_discards_pending_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("observer-repro.cblite2");
        let mut db = Database::open_with_flags(&path, DatabaseFlags::CREATE).unwrap();
        db.register_observer(|| {}).unwrap();

        {
            let mut tx = db.transaction().unwrap();
            let body = std::collections::BTreeMap::from([("value", 1u32)]);
            let mut doc = Document::new_with_id("doc", &body).unwrap();
            tx.save(&mut doc).unwrap();
            tx.commit().unwrap();
        }

        assert_eq!(db.db_events.lock().unwrap().len(), 1);
        db.clear_observers();
        assert!(db.db_events.lock().unwrap().is_empty());
    }
}
