//! A flat array that is either owned or a view into a memory-mapped file, so
//! a table loaded from the cache file uses the file's pages directly.
//!
//! Both kinds are read through a plain pointer and length, so indexing costs
//! what indexing a `Vec` costs; a `match` on the kind in every access slowed
//! the row scans down by a fifth.
use memmap2::Mmap;
use std::{fmt, mem::size_of, ops::Deref, ptr::NonNull, sync::Arc};

/// Plain data for which every bit pattern of the right size is a valid value.
///
/// # Safety
/// Implementors have no padding bytes, no invalid bit patterns and no
/// destructor, so reading them out of mapped bytes is sound.
pub(crate) unsafe trait Plain: Copy + 'static {}
// SAFETY: integers have no padding and accept every bit pattern.
unsafe impl Plain for u8 {}
// SAFETY: as above.
unsafe impl Plain for u32 {}

enum Owner<T> {
    Vec(Vec<T>),
    Map(Arc<Mmap>),
}

/// `len` elements at `ptr`, kept alive by `owner`.
///
/// Invariant: `ptr` and `len` always describe memory that `owner` keeps
/// valid and unchanged for as long as it is not replaced: the buffer of the
/// owned `Vec` (which does not move when the column does, and is only
/// changed through `edit`, which refreshes both) or a range inside the
/// mapping.
pub(crate) struct Column<T: Plain> {
    ptr: NonNull<T>,
    len: usize,
    owner: Owner<T>,
}
// SAFETY: a column is a shared view of data it owns (a `Vec`) or keeps alive
// (an `Arc<Mmap>`, which is `Send + Sync`); `T: Plain` is plain integers.
unsafe impl<T: Plain> Send for Column<T> {}
// SAFETY: as above; reads through `&Column` never mutate.
unsafe impl<T: Plain> Sync for Column<T> {}

impl<T: Plain> Default for Column<T> {
    fn default() -> Self {
        Vec::new().into()
    }
}
impl<T: Plain> From<Vec<T>> for Column<T> {
    fn from(vec: Vec<T>) -> Self {
        Self {
            // A Vec's pointer is never null (dangling when empty).
            ptr: NonNull::new(vec.as_ptr().cast_mut()).unwrap_or(NonNull::dangling()),
            len: vec.len(),
            owner: Owner::Vec(vec),
        }
    }
}
impl<T: Plain> Clone for Column<T> {
    fn clone(&self) -> Self {
        match &self.owner {
            Owner::Vec(vec) => vec.clone().into(),
            Owner::Map(map) => Self {
                ptr: self.ptr,
                len: self.len,
                owner: Owner::Map(Arc::clone(map)),
            },
        }
    }
}
impl<T: Plain + fmt::Debug> fmt::Debug for Column<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter().take(8)).finish()
    }
}
impl<T: Plain> Column<T> {
    /// `len` elements at byte `offset` of `map`, or None if they do not lie
    /// inside the map or are misaligned for `T`.
    pub(crate) fn mapped(map: &Arc<Mmap>, offset: usize, len: usize) -> Option<Self> {
        let end = len.checked_mul(size_of::<T>())?.checked_add(offset)?;
        // The map itself is page aligned.
        let fits = end <= map.len() && offset.is_multiple_of(std::mem::align_of::<T>());
        if !fits {
            return None;
        }
        // SAFETY: `offset <= end <= map.len()`, so the pointer stays inside
        // the mapping (or one past its end for an empty column).
        let ptr = unsafe { map.as_ptr().add(offset) }.cast::<T>().cast_mut();
        Some(Self {
            ptr: NonNull::new(ptr)?,
            len,
            owner: Owner::Map(Arc::clone(map)),
        })
    }
    /// Gives a closure the elements as an owned vector (copying them out of
    /// a mapping first), then refreshes the view.
    pub(crate) fn edit<R>(&mut self, edit: impl FnOnce(&mut Vec<T>) -> R) -> R {
        if let Owner::Map(_) = self.owner {
            *self = self.to_vec().into();
        }
        let Owner::Vec(vec) = &mut self.owner else {
            unreachable!("made owned above");
        };
        let result = edit(vec);
        self.ptr = NonNull::new(vec.as_mut_ptr()).unwrap_or(NonNull::dangling());
        self.len = vec.len();
        result
    }
    pub(crate) fn is_mapped(&self) -> bool {
        matches!(self.owner, Owner::Map(_))
    }
    /// Heap bytes held; mapped pages belong to the page cache, not the heap.
    pub(crate) fn heap_bytes(&self) -> usize {
        match &self.owner {
            Owner::Vec(vec) => vec.capacity() * size_of::<T>(),
            Owner::Map(_) => 0,
        }
    }
    pub(crate) fn shrink_to_fit(&mut self) {
        if !self.is_mapped() {
            self.edit(Vec::shrink_to_fit);
        }
    }
}
impl<T: Plain> Deref for Column<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        // SAFETY: by the invariant above, `ptr` is valid for `len` elements
        // as long as `self` lives, and nothing changes them while `&self`
        // is borrowed. For a mapping, `Column::mapped` checked bounds and
        // alignment, `T: Plain` accepts any bytes, and the file is replaced
        // by renaming a new one over it, never written in place (see
        // `store::map`); truncating the file from outside would still make
        // reads fault.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}
