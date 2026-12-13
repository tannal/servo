/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use devtools_traits::DevtoolScriptControlMsg;
use malloc_size_of_derive::MallocSizeOf;
use serde::Serialize;
use servo_base::generic_channel::{self, GenericSender};
use servo_base::id::PipelineId;

use crate::actor::{Actor, ActorRegistry, ActorScope, MemoryCategory, new_actor_name};

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TimelineMemoryReply {
    js_object_size: u64,
    js_string_size: u64,
    js_other_size: u64,
    dom_size: u64,
    style_size: u64,
    other_size: u64,
    total_size: u64,
    js_milliseconds: f64,
    #[serde(rename = "nonJSMilliseconds")]
    non_js_milliseconds: f64,
}

#[derive(MallocSizeOf)]
pub(crate) struct MemoryActor {
    name: String,
    pipeline_id: PipelineId,
    script_sender: GenericSender<DevtoolScriptControlMsg>,
}

impl Actor for MemoryActor {
    fn name(&self) -> &str {
        &self.name
    }

    fn scope(&self) -> ActorScope {
        ActorScope::Pipeline(self.pipeline_id)
    }

    fn memory_category(&self) -> MemoryCategory {
        MemoryCategory::Target
    }
}

impl MemoryActor {
    /// return name of actor
    pub fn create(
        registry: &ActorRegistry,
        pipeline_id: PipelineId,
        script_sender: GenericSender<DevtoolScriptControlMsg>,
    ) -> String {
        let actor_name = new_actor_name::<Self>();
        let actor = MemoryActor {
            name: actor_name.clone(),
            pipeline_id,
            script_sender,
        };

        registry.register(actor);
        actor_name
    }

    pub fn measure(&self) -> TimelineMemoryReply {
        let Some((tx, rx)) = generic_channel::channel() else {
            return TimelineMemoryReply::default();
        };
        if self
            .script_sender
            .send(DevtoolScriptControlMsg::GetMemoryMeasurement(
                self.pipeline_id,
                tx,
            ))
            .is_err()
        {
            return TimelineMemoryReply::default();
        }
        let Ok(Some(measurement)) = rx.recv() else {
            return TimelineMemoryReply::default();
        };

        TimelineMemoryReply {
            // Fine-grained JS object/string breakdown will be populated in Phase 2
            // when SpiderMonkey JS::CollectRuntimeStats is exposed through mozjs.
            js_object_size: 0,
            js_string_size: 0,
            js_other_size: measurement.js_gc_bytes,
            dom_size: measurement.dom_size,
            style_size: measurement.style_size,
            other_size: measurement.other_size,
            total_size: measurement.total_size,
            js_milliseconds: measurement.js_milliseconds,
            non_js_milliseconds: measurement.non_js_milliseconds,
        }
    }
}
