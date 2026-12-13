/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![cfg_attr(crown, allow(crown::jscontext_first_arg))]

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
#[cfg(feature = "tracing")]
use std::time::Instant;

use crossbeam_channel::{Receiver, Select};
#[cfg(feature = "devtools")]
use devtools_traits::DevtoolScriptControlMsg;
#[cfg(feature = "tracing")]
use js::jsapi::JSGCParamKey;
use js::jsapi::{GCOptions, GCReason};
#[cfg(feature = "tracing")]
use js::rust::wrappers2::JS_GetGCParameter;
use js::rust::wrappers2::{NonIncrementalGC, PrepareForFullGC};
use rustc_hash::FxHashSet;
#[cfg(feature = "tracing")]
use script_bindings::refcounted::LiveDOMReferences;
use script_bindings::reflector::DomObject;
use servo_base::generic_channel::RoutedReceiver;
use servo_constellation_traits::WorkerAnimationFrameTick;

use crate::dom::bindings::conversions::DerivedFrom;
use crate::dom::dedicatedworkerglobalscope::AutoWorkerReset;
use crate::dom::globalscope::GlobalScope;
use crate::dom::worker::TrustedWorkerAddress;
use crate::dom::workerglobalscope::WorkerGlobalScope;
use crate::realms::enter_auto_realm;
use crate::tasks::task_queue::{QueuedTaskConversion, TaskQueue};

/// How long a worker has to be idle before it runs a shrinking GC. A worker's JS
/// runtime otherwise only collects when it allocates, so memory it used while busy
/// (its grown nursery, empty GC chunks) stays resident for as long as it lives.
/// Gecko uses the same delay (`IDLE_GC_TIMER_DELAY_SEC`).
const IDLE_GC_DELAY: Duration = Duration::from_secs(5);

static IDLE_WORKER_COUNT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Whether this worker thread has run anything since its last idle GC. It starts
    /// as true because the worker's script has run before its event loop starts.
    static NEEDS_IDLE_GC: Cell<bool> = const { Cell::new(true) };
}

struct IdleWorkerGuard;

impl IdleWorkerGuard {
    fn enter() -> Self {
        let idle = IDLE_WORKER_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        profile_traits::counter_event!(
            "worker.idle_count",
            category = "worker",
            audience = profile_traits::audience::BOTH,
            value = idle as u64
        );
        Self
    }
}

impl Drop for IdleWorkerGuard {
    fn drop(&mut self) {
        let idle = IDLE_WORKER_COUNT
            .fetch_sub(1, Ordering::Relaxed)
            .saturating_sub(1);
        profile_traits::counter_event!(
            "worker.idle_count",
            category = "worker",
            audience = profile_traits::audience::BOTH,
            value = idle as u64
        );
    }
}

/// Collect everything and give empty GC chunks and unused nursery space back to the
/// system, like Gecko's idle GC for workers, while emitting observability counters.
#[expect(unsafe_code)]
fn run_idle_gc(scope: &WorkerGlobalScope, cx: &mut js::context::JSContext) {
    #[cfg(feature = "tracing")]
    let (before_bytes, before_trusted_refs, start) = (
        unsafe { JS_GetGCParameter(cx, JSGCParamKey::JSGC_BYTES) } as u64,
        LiveDOMReferences::live_count() as u64,
        Instant::now(),
    );

    unsafe {
        PrepareForFullGC(cx);
        NonIncrementalGC(cx, GCOptions::Shrink, GCReason::DOM_WORKER);
    }

    #[cfg(feature = "tracing")]
    {
        let after_bytes = unsafe { JS_GetGCParameter(cx, JSGCParamKey::JSGC_BYTES) } as u64;
        let after_trusted_refs = LiveDOMReferences::live_count() as u64;
        let url = scope.get_url();

        profile_traits::info_event!(
            "worker.idle_gc",
            category = "gc",
            audience = profile_traits::audience::BOTH,
            url = url.as_str(),
            duration_us = start.elapsed().as_micros() as u64,
            before_bytes = before_bytes,
            after_bytes = after_bytes,
            reclaimed_bytes = before_bytes.saturating_sub(after_bytes),
            before_trusted_refs = before_trusted_refs,
            after_trusted_refs = after_trusted_refs
        );
        profile_traits::counter_event!(
            "worker.js_heap_bytes",
            category = "memory",
            audience = profile_traits::audience::BOTH,
            value = after_bytes,
            url = url.as_str()
        );
    }
    #[cfg(not(feature = "tracing"))]
    let _ = scope;
}

pub(crate) trait WorkerEventLoopMethods {
    type WorkerMsg: QueuedTaskConversion + Send;
    type ControlMsg;
    type Event;
    fn task_queue(&self) -> &TaskQueue<Self::WorkerMsg>;
    fn handle_event(&self, event: Self::Event, cx: &mut js::context::JSContext) -> bool;
    fn handle_worker_post_event(
        &self,
        worker: &TrustedWorkerAddress,
    ) -> Option<AutoWorkerReset<'_>>;
    fn from_control_msg(msg: Self::ControlMsg) -> Self::Event;
    fn from_worker_msg(msg: Self::WorkerMsg) -> Self::Event;
    #[cfg(feature = "devtools")]
    fn from_devtools_msg(msg: DevtoolScriptControlMsg) -> Self::Event;
    fn from_timer_msg() -> Self::Event;
    fn from_animation_frame_tick_msg(_msg: WorkerAnimationFrameTick) -> Option<Self::Event> {
        None
    }
    fn animation_frame_tick_receiver(&self) -> Option<&RoutedReceiver<WorkerAnimationFrameTick>> {
        None
    }
    fn control_receiver(&self) -> &Receiver<Self::ControlMsg>;
}

/// <https://html.spec.whatwg.org/multipage/#worker-event-loop>
pub(crate) fn run_worker_event_loop<T, WorkerMsg, Event>(
    worker_scope: &T,
    worker: Option<&TrustedWorkerAddress>,
    cx: &mut js::context::JSContext,
) where
    WorkerMsg: QueuedTaskConversion + Send,
    T: WorkerEventLoopMethods<WorkerMsg = WorkerMsg, Event = Event>
        + DerivedFrom<WorkerGlobalScope>
        + DerivedFrom<GlobalScope>
        + DomObject,
{
    let scope = worker_scope.upcast::<WorkerGlobalScope>();
    if !scope.wait_until_resumed() {
        return;
    }
    let task_queue = worker_scope.task_queue();

    #[cfg(feature = "devtools")]
    let devtools_never = crossbeam_channel::never();
    #[cfg(feature = "devtools")]
    let devtools_receiver = scope.devtools_receiver().unwrap_or(&devtools_never);
    let animation_frame_tick_never = crossbeam_channel::never();
    let animation_frame_tick_receiver = worker_scope
        .animation_frame_tick_receiver()
        .unwrap_or(&animation_frame_tick_never);

    let task_receiver = task_queue.select();
    let timer_receiver = scope.timer_scheduler().wait_channel();
    let mut select = Select::new();
    let control_index = select.recv(worker_scope.control_receiver());
    let task_index = select.recv(task_receiver);
    #[cfg(feature = "devtools")]
    let devtools_index = select.recv(devtools_receiver);
    let animation_frame_tick_index = select.recv(animation_frame_tick_receiver);
    let timer_index = select.recv(&timer_receiver);
    let lifetime_receiver = scope.lifetime_wake_receiver();
    let lifetime_index = select.recv(&lifetime_receiver);

    let _idle_guard = IdleWorkerGuard::enter();
    let operation = if NEEDS_IDLE_GC.get() {
        match select.select_timeout(IDLE_GC_DELAY) {
            Ok(operation) => operation,
            Err(_) => {
                drop(_idle_guard);
                NEEDS_IDLE_GC.set(false);
                run_idle_gc(scope, cx);
                return;
            },
        }
    } else {
        select.select()
    };
    drop(_idle_guard);
    NEEDS_IDLE_GC.set(true);
    let event = match operation.index() {
        index if index == control_index => operation
            .recv(worker_scope.control_receiver())
            .ok()
            .map(T::from_control_msg),
        index if index == task_index => match operation.recv(task_receiver) {
            Ok(msg) => {
                task_queue.take_tasks(msg, &FxHashSet::default());
                task_queue.recv().ok().map(T::from_worker_msg)
            },
            Err(_) => None,
        },
        #[cfg(feature = "devtools")]
        index if index == devtools_index => operation
            .recv(devtools_receiver)
            .ok()
            .and_then(|msg| msg.ok().map(T::from_devtools_msg)),
        index if index == animation_frame_tick_index => {
            match operation.recv(animation_frame_tick_receiver) {
                Ok(Ok(msg)) => T::from_animation_frame_tick_msg(msg),
                Ok(Err(_)) | Err(_) => None,
            }
        },
        index if index == timer_index => operation
            .recv(&timer_receiver)
            .ok()
            .map(|_| T::from_timer_msg()),
        index if index == lifetime_index => {
            if operation.recv(&lifetime_receiver).is_err() {
                warn!("Worker lifetime notification channel closed");
                scope.close();
            }
            return;
        },
        _ => unreachable!("selected an unregistered worker event-loop receiver"),
    };

    // Worker channels can be closed during teardown (for example, after an
    // explicit close/exit Sharedworker path). Treat that as a clean shutdown signal rather
    // than panicking on RecvError.
    let Some(event) = event else {
        scope.close();
        return;
    };

    if !scope.wait_until_resumed() {
        return;
    }
    scope.timer_scheduler().dispatch_completed_timers();

    let mut sequential = vec![event];

    // https://html.spec.whatwg.org/multipage/#worker-event-loop
    // Once the WorkerGlobalScope's closing flag is set to true,
    // the event loop's task queues must discard any further tasks
    // that would be added to them
    // (tasks already on the queue are unaffected except where otherwise specified).
    while !scope.is_closing() {
        // Batch all events that are ready.
        // The task queue will throttle non-priority tasks if necessary.
        match task_queue.take_tasks_and_recv(&FxHashSet::default()) {
            Err(_) => {
                #[cfg(feature = "devtools")]
                if let Ok(message) = devtools_receiver.try_recv() {
                    sequential.push(T::from_devtools_msg(message.unwrap()));
                    continue;
                }

                break;
            },
            Ok(ev) => sequential.push(T::from_worker_msg(ev)),
        }
    }

    // Step 3
    for event in sequential {
        if !scope.wait_until_resumed() {
            return;
        }
        let mut realm = enter_auto_realm(cx, worker_scope);
        let cx = &mut realm.current_realm();
        let _ar = match worker {
            Some(worker) => worker_scope.handle_worker_post_event(worker),
            None => None,
        };
        if !worker_scope.handle_event(event, cx) {
            // Shutdown
            return;
        }
        // Step 6
        scope.perform_a_microtask_checkpoint(cx);
    }
    worker_scope
        .upcast::<GlobalScope>()
        .perform_a_dom_garbage_collection_checkpoint();
}
