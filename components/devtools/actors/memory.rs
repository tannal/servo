/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use devtools_traits::{DevtoolScriptControlMsg, HeapDiagnosticReport};
use malloc_size_of_derive::MallocSizeOf;
use serde::Serialize;
use serde_json::{Map, Value};
use servo_base::generic_channel::{self, GenericSender};
use servo_base::id::PipelineId;

use crate::StreamId;
use crate::actor::{Actor, ActorError, ActorRegistry, new_actor_name};
use crate::protocol::ClientRequest;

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

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HeapDiagnosticReply {
    from: String,
    diagnostic: HeapDiagnosticReport,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MeasureReply {
    from: String,
    measurement: TimelineMemoryReply,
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

    fn handle_message(
        &self,
        request: ClientRequest,
        _registry: &ActorRegistry,
        msg_type: &str,
        _msg: &Map<String, Value>,
        _id: StreamId,
    ) -> Result<(), ActorError> {
        match msg_type {
            "measure" => {
                let reply = MeasureReply {
                    from: self.name().into(),
                    measurement: self.measure(),
                };
                request.reply_final(&reply)?
            },
            "takeHeapDiagnostic" => {
                let reply = HeapDiagnosticReply {
                    from: self.name().into(),
                    diagnostic: self.take_heap_diagnostic(),
                };
                request.reply_final(&reply)?
            },
            _ => return Err(ActorError::UnrecognizedPacketType),
        }
        Ok(())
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

    pub fn take_heap_diagnostic(&self) -> HeapDiagnosticReport {
        let Some((tx, rx)) = generic_channel::channel() else {
            return HeapDiagnosticReport::default();
        };
        if self
            .script_sender
            .send(DevtoolScriptControlMsg::GetHeapDiagnostic(
                self.pipeline_id,
                tx,
            ))
            .is_err()
        {
            return HeapDiagnosticReport::default();
        }
        rx.recv().ok().flatten().unwrap_or_default()
    }

    pub fn measure(&self) -> TimelineMemoryReply {
        self.measure_with_mode(false)
    }

    pub fn measure_lightweight(&self) -> TimelineMemoryReply {
        self.measure_with_mode(true)
    }

    fn measure_with_mode(&self, lightweight: bool) -> TimelineMemoryReply {
        let Some((tx, rx)) = generic_channel::channel() else {
            return TimelineMemoryReply::default();
        };
        if self
            .script_sender
            .send(DevtoolScriptControlMsg::GetMemoryMeasurement(
                self.pipeline_id,
                lightweight,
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
            // Fine-grained JS object/string breakdown will be populated when
            // SpiderMonkey JS::CollectRuntimeStats is wired in.
            js_object_size: 0,
            js_string_size: 0,
            js_other_size: measurement
                .js_gc_bytes
                .saturating_add(measurement.js_malloc_bytes),
            dom_size: measurement.dom_size,
            style_size: measurement.style_size,
            other_size: measurement.other_size,
            total_size: measurement.total_size,
            js_milliseconds: measurement.js_milliseconds,
            non_js_milliseconds: measurement.non_js_milliseconds,
        }
    }
}
