/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A generic, safe mechanism by which DOM objects can be pinned and transferred
//! between threads (or intra-thread for asynchronous events). Akin to Gecko's
//! nsMainThreadPtrHandle, this uses thread-safe reference counting and ensures
//! that the actual SpiderMonkey GC integration occurs on the script thread via
//! weak refcounts. Ownership of a `Trusted<T>` object means the DOM object of
//! type T to which it points remains alive. Any other behaviour is undefined.
//! To guarantee the lifetime of a DOM object when performing asynchronous operations,
//! obtain a `Trusted<T>` from that object and pass it along with each operation.
//! A usable pointer to the original DOM object can be obtained on the script thread
//! from a `Trusted<T>` via the `root` method.
//!
//! The implementation of `Trusted<T>` is as follows:
//! The `Trusted<T>` object contains an atomic reference counted pointer to the Rust DOM object.
//! A hashtable resides in the script thread, keyed on the pointer.
//! The values in this hashtable are weak reference counts. When a `Trusted<T>` object is
//! created or cloned, the reference count is increased. When a `Trusted<T>` is dropped, the count
//! decreases. If the count hits zero, the weak reference is emptied, and is removed from
//! its hash table during the next GC. During GC, the entries of the hash table are counted
//! as JS roots.

use std::cell::RefCell;
use std::collections::hash_map::Entry::{Occupied, Vacant};
use std::hash::Hash;
use std::marker::PhantomData;
use std::sync::{Arc, Weak};

use js::jsapi::JSTracer;
use rustc_hash::FxHashMap;

thread_local!(pub(super) static LIVE_DOM_REFERENCES: LiveDOMReferences =
    LiveDOMReferences {
        reflectable_table: RefCell::new(FxHashMap::default()),
    }
);

use crate::root::DomRoot;
use crate::trace::trace_reflector;
use crate::{DomObject, Reflector};

/// A pointer to a Rust DOM object that needs to be destroyed, along with its
/// static Rust type name for GC root attribution and heap graph diagnostics.
#[derive(MallocSizeOf)]
struct TrustedReference {
    #[ignore_malloc_size_of = "This is a shared reference."]
    ptr: *const libc::c_void,
    #[ignore_malloc_size_of = "Static type name string."]
    type_name: &'static str,
}
unsafe impl Send for TrustedReference {}

impl TrustedReference {
    /// Creates a new TrustedReference from a pointer to a value that implements DOMObject.
    /// This is not enforced by the type system to reduce duplicated generic code,
    /// which is acceptable since this method is internal to this module.
    unsafe fn new(ptr: *const libc::c_void, type_name: &'static str) -> TrustedReference {
        TrustedReference { ptr, type_name }
    }
}

/// A safe wrapper around a raw pointer to a DOM object that can be
/// shared among threads for use in asynchronous operations. The underlying
/// DOM object is guaranteed to live at least as long as the last outstanding
/// `Trusted<T>` instance.
#[cfg_attr(crown, crown::unrooted_must_root_lint::allow_unrooted_interior)]
#[derive(MallocSizeOf)]
pub struct Trusted<T: DomObject> {
    /// A pointer to the Rust DOM object of type T, but void to allow
    /// sending `Trusted<T>` between threads, regardless of T's sendability.
    #[conditional_malloc_size_of]
    refcount: Arc<TrustedReference>,
    #[ignore_malloc_size_of = "These are shared by all `Trusted` types."]
    owner_thread: *const LiveDOMReferences,
    phantom: PhantomData<T>,
}

impl<T: DomObject> std::fmt::Debug for Trusted<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        f.write_str("...")
    }
}

unsafe impl<T: DomObject> Send for Trusted<T> {}

impl<T: DomObject> Trusted<T> {
    /// Create a new `Trusted<T>` instance from an existing DOM pointer. The DOM object will
    /// be prevented from being GCed for the duration of the resulting `Trusted<T>` object's
    /// lifetime.
    pub fn new(ptr: &T) -> Trusted<T> {
        fn add_live_reference(
            ptr: *const libc::c_void,
            type_name: &'static str,
        ) -> (Arc<TrustedReference>, *const LiveDOMReferences) {
            LIVE_DOM_REFERENCES.with(|live_references| {
                let refcount = unsafe { live_references.addref(ptr, type_name) };
                (refcount, live_references as *const _)
            })
        }

        let (refcount, owner_thread) =
            add_live_reference(ptr as *const T as *const _, std::any::type_name::<T>());
        Trusted {
            refcount,
            owner_thread,
            phantom: PhantomData,
        }
    }

    /// Obtain a usable DOM pointer from a pinned `Trusted<T>` value. Fails if used on
    /// a different thread than the original value from which this `Trusted<T>` was
    /// obtained.
    pub fn root(&self) -> DomRoot<T> {
        fn validate(owner_thread: *const LiveDOMReferences) {
            assert!(
                LIVE_DOM_REFERENCES.with(|live_references| { owner_thread == live_references })
            );
        }
        validate(self.owner_thread);
        unsafe { DomRoot::from_ref(&*(self.refcount.ptr as *const T)) }
    }
}

impl<T: DomObject> Clone for Trusted<T> {
    fn clone(&self) -> Trusted<T> {
        Trusted {
            refcount: self.refcount.clone(),
            owner_thread: self.owner_thread,
            phantom: PhantomData,
        }
    }
}

/// The set of live, pinned DOM objects that are currently prevented
/// from being garbage collected due to outstanding references.
pub struct LiveDOMReferences {
    // keyed on pointer to Rust DOM object
    reflectable_table: RefCell<FxHashMap<*const libc::c_void, Weak<TrustedReference>>>,
}

/// Trace all the references that are in Trusted and live.
/// # Safety
/// tracer must point to a valid, non-null JS tracer.
pub unsafe fn trace_live_domreferences(tracer: *mut JSTracer) {
    LIVE_DOM_REFERENCES.with(|live_references| {
        let mut table = live_references.reflectable_table.borrow_mut();
        remove_nulls(&mut table);
        for (obj, weak_ref) in table.iter() {
            let label = weak_ref
                .upgrade()
                .map(|r| r.type_name)
                .unwrap_or("refcounted");
            unsafe {
                trace_reflector(tracer, label, &*(*obj as *const Reflector));
            }
        }
    })
}

impl LiveDOMReferences {
    pub fn destruct() {
        LIVE_DOM_REFERENCES.with(|live_references| {
            let _ = live_references.reflectable_table.take();
        });
    }

    /// Returns the number of currently live pinned DOM references (`Trusted<T>`)
    /// on the current script/worker thread.
    pub fn live_count() -> usize {
        LIVE_DOM_REFERENCES.with(|live_references| {
            live_references
                .reflectable_table
                .borrow()
                .values()
                .filter(|weak| weak.strong_count() > 0)
                .count()
        })
    }

    /// Returns `(reflector_ptr, type_name, strong_ref_count)` for every live
    /// `Trusted<T>` root on the current script/worker thread.
    pub fn live_entries() -> Vec<(*const Reflector, &'static str, usize)> {
        LIVE_DOM_REFERENCES.with(|live_references| {
            live_references
                .reflectable_table
                .borrow()
                .iter()
                .filter_map(|(ptr, weak)| {
                    let strong = weak.upgrade()?;
                    // Subtract 1 to exclude the temporary `strong` Arc we just upgraded.
                    let count = Arc::strong_count(&strong).saturating_sub(1);
                    Some((*ptr as *const Reflector, strong.type_name, count))
                })
                .collect()
        })
    }

    /// Returns `(type_name, unique_object_count, total_ref_count)` aggregated by
    /// Rust DOM type name, sorted descending by unique object count.
    pub fn live_summary() -> Vec<(&'static str, usize, usize)> {
        let mut by_type: FxHashMap<&'static str, (usize, usize)> = FxHashMap::default();
        for (_, type_name, ref_count) in Self::live_entries() {
            let entry = by_type.entry(type_name).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += ref_count;
        }
        let mut summary: Vec<_> = by_type
            .into_iter()
            .map(|(ty, (objs, refs))| (ty, objs, refs))
            .collect();
        summary.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
        summary
    }

    /// ptr must be a pointer to a type that implements DOMObject.
    /// This is not enforced by the type system to reduce duplicated generic code,
    /// which is acceptable since this method is internal to this module.
    #[expect(clippy::arc_with_non_send_sync)]
    unsafe fn addref(
        &self,
        ptr: *const libc::c_void,
        type_name: &'static str,
    ) -> Arc<TrustedReference> {
        let mut table = self.reflectable_table.borrow_mut();
        let capacity = table.capacity();
        let len = table.len();
        if (0 < capacity) && (capacity <= len) {
            trace!("growing refcounted references by {}", len);
            remove_nulls(&mut table);
            table.reserve(len);
        }
        match table.entry(ptr) {
            Occupied(mut entry) => match entry.get().upgrade() {
                Some(refcount) => refcount,
                None => {
                    let refcount = Arc::new(unsafe { TrustedReference::new(ptr, type_name) });
                    entry.insert(Arc::downgrade(&refcount));
                    refcount
                },
            },
            Vacant(entry) => {
                let refcount = Arc::new(unsafe { TrustedReference::new(ptr, type_name) });
                entry.insert(Arc::downgrade(&refcount));
                refcount
            },
        }
    }
}

/// Remove null entries from the live references table
fn remove_nulls<K: Eq + Hash + Clone, V>(table: &mut FxHashMap<K, Weak<V>>) {
    let to_remove: Vec<K> = table
        .iter()
        .filter(|&(_, value)| Weak::upgrade(value).is_none())
        .map(|(key, _)| key.clone())
        .collect();
    trace!("removing {} refcounted references", to_remove.len());
    for key in to_remove {
        table.remove(&key);
    }
}

unsafe impl<T: DomObject> crate::JSTraceable for Trusted<T> {
    #[inline]
    unsafe fn trace(&self, _: *mut JSTracer) {
        // Do nothing
    }
}
