use crate::{
    database::DbInner,
    doc_enumerator::{DocEnumerator, DocEnumeratorFlags},
    document::{C4DocumentOwner, Document},
    error::{c4error_init, Error, Result},
    ffi::{
        c4coll_getDoc, c4coll_getDocumentCount, c4coll_getIndexesInfo, c4coll_isValid,
        c4coll_release, c4coll_retain, kC4DefaultCollectionName, kC4DefaultScopeID, C4Collection,
        C4CollectionSpec, C4DocContentLevel,
    },
    index::{DbIndexesListIterator, IndexInfo},
    Database,
};
use fallible_streaming_iterator::FallibleStreamingIterator;
use std::{borrow::Cow, marker::PhantomData, ptr::NonNull};

/// Rust variant of [`kC4DefaultScopeID`] (excluding its trailing NUL)
pub const DEFAULT_SCOPE_ID: &str = {
    // SAFETY: The native constant references a static string literal, and its size
    // excludes the trailing NUL while remaining within that allocation.
    match unsafe { kC4DefaultScopeID.as_str_unchecked() } {
        Ok(text) => text,
        Err(_) => panic!("default scope identifier must be UTF-8"),
    }
};

/// Rust variant of [`kC4DefaultCollectionName`] (excluding its trailing NUL)
pub const DEFAULT_COLLECTION_NAME: &str = {
    // SAFETY: The native constant references a static string literal, and its size
    // excludes the trailing NUL while remaining within that allocation.
    match unsafe { kC4DefaultCollectionName.as_str_unchecked() } {
        Ok(text) => text,
        Err(_) => panic!("default collection name must be UTF-8"),
    }
};

/// Full identifier of a collection in a database, including its scope
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct CollectionSpec {
    scope: Cow<'static, str>,
    name: Cow<'static, str>,
}

impl CollectionSpec {
    /// Creates an identifier with the scope first and collection name second.
    /// Both values are stored unchanged. Use [`Self::new_with_default_scope`] for
    /// a collection in the default scope.
    #[inline]
    pub fn new(scope: impl Into<Cow<'static, str>>, name: impl Into<Cow<'static, str>>) -> Self {
        Self {
            scope: scope.into(),
            name: name.into(),
        }
    }

    /// Creates an identifier in [`DEFAULT_SCOPE_ID`], storing the name unchanged.
    #[inline]
    pub fn new_with_default_scope(name: impl Into<Cow<'static, str>>) -> Self {
        Self::new(DEFAULT_SCOPE_ID, name)
    }

    #[inline]
    pub const fn default_collection() -> Self {
        Self {
            scope: Cow::Borrowed(DEFAULT_SCOPE_ID),
            name: Cow::Borrowed(DEFAULT_COLLECTION_NAME),
        }
    }

    #[inline]
    pub fn scope(&self) -> &str {
        &self.scope
    }

    #[inline]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Copies a native callback identifier while its borrowed strings are valid.
    /// An empty scope is normalized to `_default`. Invalid UTF-8 returns an error.
    ///
    /// # Safety
    ///
    /// Each nonempty slice in `spec` must reference initialized bytes in a single
    /// allocation, valid for reads and unchanged for the duration of this call.
    /// Its pointer must be non-null and its size must not exceed `isize::MAX`.
    /// Empty slices may have null pointers. The returned identifier does not borrow
    /// from `spec`: default names use static storage, and other names are copied.
    ///
    /// ```compile_fail,E0133
    /// use couchbase_lite::{CollectionSpec, C4CollectionSpec};
    /// let native = C4CollectionSpec { scope: "app".into(), name: "info".into() };
    /// let spec = CollectionSpec::from_native(native);
    /// ```
    pub unsafe fn from_native(spec: C4CollectionSpec) -> Result<Self> {
        let scope = unsafe { spec.scope.as_str_unchecked() }.map_err(|_| Error::InvalidUtf8)?;
        let name = unsafe { spec.name.as_str_unchecked() }.map_err(|_| Error::InvalidUtf8)?;
        Ok(Self {
            scope: if scope.is_empty() || scope == DEFAULT_SCOPE_ID {
                Cow::Borrowed(DEFAULT_SCOPE_ID)
            } else {
                Cow::Owned(scope.to_owned())
            },
            name: if name == DEFAULT_COLLECTION_NAME {
                Cow::Borrowed(DEFAULT_COLLECTION_NAME)
            } else {
                Cow::Owned(name.to_owned())
            },
        })
    }

    pub(crate) fn native(&self) -> C4CollectionSpec {
        C4CollectionSpec {
            name: self.name.as_ref().into(),
            scope: self.scope.as_ref().into(),
        }
    }
}

impl Default for CollectionSpec {
    fn default() -> Self {
        Self::default_collection()
    }
}

#[derive(Debug)]
pub(crate) struct CollectionHandle {
    pub(crate) inner: NonNull<C4Collection>,
    /// The database reference keeps its connection alive
    pub(crate) db: DbInner,
    /// Cache to not do additional allocation
    pub(crate) spec: CollectionSpec,
}

impl CollectionHandle {
    pub(crate) fn new(inner: NonNull<C4Collection>, db: &Database, spec: CollectionSpec) -> Self {
        // LiteCore returns a database-owned pointer; retain it for this handle.
        unsafe { c4coll_retain(inner.as_ptr()) };
        Self {
            inner,
            db: db.inner.clone(),
            spec,
        }
    }

    pub(crate) fn check_valid(&self) -> Result<()> {
        if unsafe { c4coll_isValid(self.inner.as_ptr()) } {
            Ok(())
        } else {
            Err(Error::LogicError(
                format!(
                    "Collection {}.{} has been deleted or its database closed",
                    self.spec.scope(),
                    self.spec.name()
                )
                .into(),
            ))
        }
    }

    pub(crate) fn get_doc(&self, id: &str, level: C4DocContentLevel) -> Result<C4DocumentOwner> {
        self.check_valid()?;
        let mut err = c4error_init();
        let ptr = unsafe { c4coll_getDoc(self.inner.as_ptr(), id.into(), true, level, &mut err) };
        NonNull::new(ptr)
            .map(C4DocumentOwner)
            .ok_or_else(|| err.into())
    }
}

impl Clone for CollectionHandle {
    fn clone(&self) -> Self {
        unsafe { c4coll_retain(self.inner.as_ptr()) };
        Self {
            inner: self.inner,
            db: self.db.clone(),
            spec: self.spec.clone(),
        }
    }
}

impl Drop for CollectionHandle {
    fn drop(&mut self) {
        unsafe {
            c4coll_release(self.inner.as_ptr());
        }
    }
}

/// Collection is a named grouping of documents in a database.
/// This type provides read operations through a shared database borrow.
/// For document writes, use [`crate::Transaction::collection`].
/// Holding a read view prevents starting an exclusive transaction on the same connection.
///
/// ```compile_fail,E0502
/// # use couchbase_lite::Database;
/// # fn overlapping(db: &mut Database) {
/// let view = db.default_collection().unwrap().unwrap();
/// let transaction = db.transaction().unwrap();
/// view.document_count().unwrap();
/// drop(transaction);
/// # }
/// ```
pub struct Collection<'db> {
    pub(crate) handle: CollectionHandle,
    // [`handle`] already has copy of database, so just make sure that we have reference
    // to prevent write to database while [`Collection`] exists
    database_borrow: PhantomData<&'db Database>,
}

impl<'db> Collection<'db> {
    pub(crate) fn new(_db: &'db Database, handle: CollectionHandle) -> Self {
        Self {
            handle,
            database_borrow: PhantomData,
        }
    }

    #[inline]
    pub fn spec(&self) -> &CollectionSpec {
        &self.handle.spec
    }
    #[inline]
    pub fn is_valid(&self) -> bool {
        unsafe { c4coll_isValid(self.handle.inner.as_ptr()) }
    }
    #[inline]
    pub fn document_count(&self) -> Result<u64> {
        self.handle.check_valid()?;
        Ok(unsafe { c4coll_getDocumentCount(self.handle.inner.as_ptr()) })
    }

    pub fn get_indexes(
        &self,
    ) -> Result<impl FallibleStreamingIterator<Item = IndexInfo, Error = Error>> {
        self.handle.check_valid()?;
        let mut err = c4error_init();
        let data = unsafe { c4coll_getIndexesInfo(self.handle.inner.as_ptr(), &mut err) };
        if data.buf.is_null() {
            return Err(err.into());
        }
        DbIndexesListIterator::new(data)
    }

    pub fn get_existing(&self, doc_id: &str) -> Result<Document> {
        let doc = self
            .handle
            .get_doc(doc_id, C4DocContentLevel::kDocGetCurrentRev)?;
        Ok(Document::new_in_collection(doc, doc_id, &self.handle))
    }

    pub fn enumerate_all_docs(&self, flags: DocEnumeratorFlags) -> Result<DocEnumerator<'db>> {
        DocEnumerator::from_collection(self, flags)
    }
}
