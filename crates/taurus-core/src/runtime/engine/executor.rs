//! Runtime engine execution loop for compiled flow plans.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use crate::handler::argument::{
    Argument, FunctionThunk, ParameterNode, TemplateArgument, TemplateReferenceArgument, Thunk,
};
use crate::handler::registry::{AsyncThunkRunner, FunctionStore, HandlerFunctionEntry, HandlerFuture};
use crate::runtime::engine::model::{
    CompiledArg, CompiledFlow, CompiledNode, CompiledThunk, NodeExecutionTarget, SubFlowSetting,
};
use crate::runtime::engine::sub_flow_registry::SubFlowRegistry;
use crate::runtime::execution::trace::{
    ArgKind, ArgTrace, EdgeKind, Outcome, ReferenceKind, TraceRun,
};
use crate::runtime::execution::tracer::{ExecutionTracer, Tracer};
use crate::runtime::execution::value_store::{ValueStore, ValueStoreResult};
use crate::runtime::remote::{RemoteExecution, RemoteRuntime};
use crate::time::now_unix_micros;
use crate::types::errors::runtime_error::RuntimeError;
use crate::types::signal::Signal;
use crate::value::{node_value_result_to_value, raw_value_of, raw_value_result};
use tokio::sync::Notify;
use tucana::aquila::{
    ActionExecutionRequest, ActionInlineReferenceValue, ActionLiteralValue, ActionNodeSubFlowValue,
    ActionNodeValue, action_node_value,
};
use tucana::shared::node_execution_result::{
    Id as TucanaNodeResultId, Result as TucanaNodeResult,
};
use tucana::shared::reference_value::Target;
use tucana::shared::value::Kind;
use tucana::shared::{
    InputType, ListValue, NodeExecutionResult as TucanaNodeExecutionResult,
    NodeValueExecutionResult, ReferenceValue, Struct, SubFlowFunctionResult, Value,
    node_value_execution_result,
};

/// Executes a compiled flow plan starting at `start_idx` -- used both by a
/// normal top-level run (`start_idx == flow.start_idx`) and by the
/// `sub_flow_execution.*` subscriber running a previously minted sub-flow
/// node range standalone (`ExecutionEngine::execute_sub_flow`).
#[allow(clippy::too_many_arguments)]
pub async fn execute_compiled_from(
    execution_id: &str,
    flow_execution_id: &str,
    flow: &Arc<CompiledFlow>,
    start_idx: usize,
    handlers: &FunctionStore,
    value_store: &mut ValueStore,
    remote: Option<&dyn RemoteRuntime>,
    with_trace: bool,
    sub_flow_registry: SubFlowRegistry,
) -> (Signal, Option<TraceRun>) {
    // Keep trace allocation fully optional so the hot path stays lean when tracing is disabled.
    let tracer = with_trace.then(Mutex::default);
    let executor = EngineExecutor {
        execution_id,
        flow_execution_id,
        flow: Arc::clone(flow),
        handlers,
        remote,
        tracer: tracer.as_ref(),
        sub_flow_registry,
    };

    let result = executor.execute_from_index(start_idx, value_store).await;
    let trace = tracer.and_then(|collector| collector.into_inner().ok()?.take_run());
    (result.signal, trace)
}

/// Runs a sub flow function standalone -- the `sub_flow_execution.*`
/// counterpart of [`execute_compiled_from`] for a function a remote runtime
/// returned and Taurus handed on to an action, which now invokes it. The
/// function reads its arguments from the input slots `value_store` was
/// seeded with for its caller.
///
/// Async so the function's own remote call is `.await`ed rather than blocking
/// a runtime worker thread: this path is driven from the `sub_flow_execution.*`
/// subscriber while the parent call is outstanding, and blocking it stalled
/// delivery of every other message until a timeout fired (code0-tech/taurus#347).
#[allow(clippy::too_many_arguments)]
pub async fn execute_function_standalone(
    execution_id: &str,
    flow_execution_id: &str,
    flow: &Arc<CompiledFlow>,
    function: &FunctionThunk,
    handlers: &FunctionStore,
    value_store: &mut ValueStore,
    remote: Option<&dyn RemoteRuntime>,
    with_trace: bool,
    sub_flow_registry: SubFlowRegistry,
) -> (Signal, Option<TraceRun>) {
    let tracer = with_trace.then(Mutex::default);
    let executor = EngineExecutor {
        execution_id,
        flow_execution_id,
        flow: Arc::clone(flow),
        handlers,
        remote,
        tracer: tracer.as_ref(),
        sub_flow_registry,
    };

    let result = executor
        .execute_function_thunk(function, value_store)
        .await;
    let trace = tracer.and_then(|collector| collector.into_inner().ok()?.take_run());
    (result.signal, trace)
}

/// Result of executing one linear node chain (entry node + `next` links).
/// `root_frame` is used to connect this chain into the caller frame in trace mode.
struct ExecutionResult {
    signal: Signal,
    root_frame: Option<u64>,
}

/// Result of executing exactly one compiled node.
struct NodeResult {
    signal: Signal,
    frame_id: Option<u64>,
}

struct ExecutedNode {
    signal: Signal,
    parameter_results: Vec<NodeValueExecutionResult>,
}

struct EngineExecutor<'a> {
    /// The originating flow execution's id — reused verbatim as the
    /// `execution_identifier` on every remote call this flow makes, so an
    /// action can correlate a callback (e.g. `respond`) against the run
    /// that triggered it.
    execution_id: &'a str,
    /// Id of the top-level flow execution this executor belongs to. Equal to
    /// `execution_id` for a top-level run; for a sub-flow run it is inherited
    /// from the pending entry so every sub-flow registry id minted here is
    /// owned by -- and swept with -- the same top-level flow (see
    /// `sub_flow_registry` and code0-tech/taurus#346).
    flow_execution_id: &'a str,
    /// `Arc`-wrapped so minting a sub-flow registry entry (which captures
    /// the flow standalone -- see `sub_flow_registry`) is a cheap refcount
    /// bump rather than a deep clone of the node graph.
    flow: Arc<CompiledFlow>,
    handlers: &'a FunctionStore,
    remote: Option<&'a dyn RemoteRuntime>,
    tracer: Option<&'a Mutex<Tracer>>,
    sub_flow_registry: SubFlowRegistry,
}

/// The [`AsyncThunkRunner`] a handler is handed so it can run its lazy args /
/// callback bodies back through the executor. Carries the executor and the
/// calling node's trace frame so each re-entrant run is linked into the trace
/// exactly as the old synchronous `run` closure did -- the difference is that
/// a remote node reached inside the callback now `.await`s rather than
/// blocking the worker thread.
struct ThunkExec<'e, 'x> {
    executor: &'x EngineExecutor<'e>,
    frame_id: Option<u64>,
}

impl AsyncThunkRunner for ThunkExec<'_, '_> {
    fn run_thunk<'a>(&'a mut self, thunk: &'a Thunk, ctx: &'a mut ValueStore) -> HandlerFuture<'a> {
        Box::pin(async move {
            self.executor.trace_mark_thunk_executed(self.frame_id, thunk);
            let label = ctx.pop_runtime_trace_label();
            let child = self.executor.execute_thunk(thunk, ctx).await;
            if let (Some(parent), Some(child_root)) = (self.frame_id, child.root_frame) {
                self.executor
                    .trace_link_child(parent, child_root, EdgeKind::RuntimeCall { label });
            }
            child.signal
        })
    }
}

impl<'a> EngineExecutor<'a> {
    async fn execute_from_index(
        &self,
        start_idx: usize,
        value_store: &mut ValueStore,
    ) -> ExecutionResult {
        // A compiled flow is executed as a linear walk through `next_idx` pointers.
        let mut current_idx = start_idx;
        let mut call_root_frame = None;
        let mut previous_frame = None;

        loop {
            let next_idx = self.flow.nodes[current_idx].next_idx;
            let result = self.execute_single_node(current_idx, value_store).await;

            if call_root_frame.is_none() {
                call_root_frame = result.frame_id;
            }
            if let (Some(prev), Some(current)) = (previous_frame, result.frame_id) {
                self.trace_link_child(prev, current, EdgeKind::Next);
            }
            if let Some(frame) = result.frame_id {
                previous_frame = Some(frame);
            }

            match result.signal {
                // Only `Success` keeps walking through the current linear chain.
                Signal::Success(value) => match next_idx {
                    Some(next) => current_idx = next,
                    None => {
                        return ExecutionResult {
                            signal: Signal::Success(value),
                            root_frame: call_root_frame,
                        };
                    }
                },
                // `Return`/`Stop`/`Failure` unwind immediately to the direct caller.
                other => {
                    return ExecutionResult {
                        signal: other,
                        root_frame: call_root_frame,
                    };
                }
            }
        }
    }

    /// Runs a node range reached through a handler callback (an `if`/`if_else`
    /// branch body, a `for_each`/`map` consumer, an eager parameter node).
    /// Routes through the same async `execute_from_index` as a top-level run,
    /// so a remote node inside a callback `.await`s rather than blocking a
    /// worker thread (code0-tech/taurus#347).
    fn execute_from_node_id<'n>(
        &'n self,
        node_id: i64,
        value_store: &'n mut ValueStore,
    ) -> Pin<Box<dyn Future<Output = ExecutionResult> + Send + 'n>> {
        Box::pin(async move {
            match self.flow.node_idx_by_id.get(&node_id).copied() {
                Some(idx) => self.execute_from_index(idx, value_store).await,
                None => ExecutionResult {
                    signal: Signal::Failure(RuntimeError::new(
                        "T-CORE-000001",
                        "NodeNotFound",
                        format!("Node {} not found", node_id),
                    )),
                    root_frame: None,
                },
            }
        })
    }

    // Boxed (rather than a plain `async fn`) to break the otherwise infinite
    // future type: this re-enters the executor and so appears in its own async
    // call cycle (execute_thunk -> execute_function_thunk -> ... -> execute_thunk).
    fn execute_thunk<'t>(
        &'t self,
        thunk: &'t Thunk,
        value_store: &'t mut ValueStore,
    ) -> Pin<Box<dyn Future<Output = ExecutionResult> + Send + 't>> {
        Box::pin(async move {
            match thunk {
                Thunk::Node { node_id, .. } => {
                    self.execute_from_node_id(*node_id, value_store).await
                }
                Thunk::Function(function) => {
                    self.execute_function_thunk(function, value_store).await
                }
            }
        })
    }

    async fn execute_function_thunk(
        &self,
        function: &FunctionThunk,
        value_store: &mut ValueStore,
    ) -> ExecutionResult {
        match &function.execution_target {
            NodeExecutionTarget::Local => {
                self.execute_local_function_thunk(function, value_store).await
            }
            NodeExecutionTarget::Remote { service } => {
                self.execute_remote_function_thunk(function, service.as_str(), value_store)
                    .await
            }
        }
    }

    async fn execute_local_function_thunk(
        &self,
        function: &FunctionThunk,
        value_store: &mut ValueStore,
    ) -> ExecutionResult {
        let started_at = now_unix_micros();
        let entry = match self.handlers.get(function.identifier.as_str()).copied() {
            Some(entry) => entry,
            None => {
                let error = RuntimeError::new(
                    "T-CORE-000002",
                    "FunctionNotFound",
                    format!("Function {} not found", function.identifier),
                );
                value_store.insert_function_error_with_timing(
                    function_result_id(function),
                    error.clone(),
                    Vec::new(),
                    started_at,
                    now_unix_micros(),
                );
                return ExecutionResult {
                    signal: Signal::Failure(error),
                    root_frame: None,
                };
            }
        };

        let frame_id = self.trace_enter_function(
            value_store.get_current_node_id(),
            function.identifier.as_str(),
            value_store,
        );

        let mut args = match self.build_function_thunk_args(function, value_store, frame_id).await {
            Ok(args) => args,
            Err(err) => {
                let signal = Signal::Failure(err);
                self.trace_exit(frame_id, &signal, value_store);
                let parameter_results = Vec::new();
                self.commit_function_result(
                    function,
                    signal.clone(),
                    parameter_results,
                    started_at,
                    now_unix_micros(),
                    value_store,
                );
                return ExecutionResult {
                    signal,
                    root_frame: frame_id,
                };
            }
        };
        let parameter_results = parameter_results_from_args(&args);

        let signal = match self
            .force_eager_args(&entry, &mut args, value_store, frame_id)
            .await
        {
            Some(signal) => signal,
            None => {
                let mut run = ThunkExec {
                    executor: self,
                    frame_id,
                };
                (entry.handler)(&args, value_store, &mut run).await
            }
        };

        self.trace_exit(frame_id, &signal, value_store);
        self.commit_function_result(
            function,
            signal.clone(),
            parameter_results,
            started_at,
            now_unix_micros(),
            value_store,
        );

        ExecutionResult {
            signal,
            root_frame: frame_id,
        }
    }

    async fn execute_remote_function_thunk(
        &self,
        function: &FunctionThunk,
        service: &str,
        value_store: &mut ValueStore,
    ) -> ExecutionResult {
        let started_at = now_unix_micros();
        let frame_id = self.trace_enter_function(
            value_store.get_current_node_id(),
            function.identifier.as_str(),
            value_store,
        );

        let args = match self.build_function_thunk_args(function, value_store, frame_id).await {
            Ok(args) => args,
            Err(err) => {
                let signal = Signal::Failure(err);
                self.trace_exit(frame_id, &signal, value_store);
                self.commit_function_result(
                    function,
                    signal.clone(),
                    Vec::new(),
                    started_at,
                    now_unix_micros(),
                    value_store,
                );
                return ExecutionResult {
                    signal,
                    root_frame: frame_id,
                };
            }
        };
        let parameter_results = parameter_results_from_args(&args);

        let signal = match self.remote {
            None => Signal::Failure(RuntimeError::new(
                "T-CORE-000003",
                "RemoteRuntimeNotConfigured",
                "Remote runtime not configured",
            )),
            Some(remote_runtime) => {
                let request = self.build_remote_function_request(function, &args);
                match request {
                    Err(err) => Signal::Failure(err),
                    Ok(request) => match remote_runtime
                        .execute_remote(RemoteExecution {
                            target_service: service.to_string(),
                            request,
                            // This call doesn't mint anything itself (function-
                            // thunk settings are eagerly resolved to literals,
                            // see `build_function_thunk_args`), but it is itself
                            // a sub-flow invocation running under the flow's
                            // execution id -- so it waits on the flow's shared
                            // activity and is renewed by any sub-flow traffic
                            // this invocation drives in turn, instead of being
                            // bounded by the flat deadline alone.
                            sub_flow_activity: Some(
                                self.sub_flow_registry.activity_for(self.flow_execution_id),
                            ),
                        })
                        .await
                    {
                        Ok(result) => remote_result_to_signal(result),
                        Err(err) => Signal::Failure(err),
                    },
                }
            }
        };

        self.trace_exit(frame_id, &signal, value_store);
        self.commit_function_result(
            function,
            signal.clone(),
            parameter_results,
            started_at,
            now_unix_micros(),
            value_store,
        );
        ExecutionResult {
            signal,
            root_frame: frame_id,
        }
    }


    async fn execute_single_node(
        &self,
        node_idx: usize,
        value_store: &mut ValueStore,
    ) -> NodeResult {
        let node = &self.flow.nodes[node_idx];
        // InputType references resolve against the currently running node.
        value_store.set_current_node_id(node.id);

        let frame_id = self.trace_enter(node, value_store);
        let result = match &node.execution_target {
            NodeExecutionTarget::Local => {
                let started_at = now_unix_micros();
                let executed = self.execute_local_node(node, value_store, frame_id).await;
                let finished_at = now_unix_micros();
                let parameter_results = executed.parameter_results;
                let signal = self.commit_result(
                    node.id,
                    executed.signal,
                    parameter_results.clone(),
                    started_at,
                    finished_at,
                    value_store,
                );
                NodeResult { signal, frame_id }
            }
            NodeExecutionTarget::Remote { service } => {
                let signal = self
                    .execute_remote_node(node, service, value_store, frame_id)
                    .await;
                NodeResult { signal, frame_id }
            }
        };
        self.trace_exit(frame_id, &result.signal, value_store);

        result
    }

    async fn execute_local_node(
        &self,
        node: &CompiledNode,
        value_store: &mut ValueStore,
        frame_id: Option<u64>,
    ) -> ExecutedNode {
        let entry = match self.handlers.get(node.handler_id.as_str()) {
            Some(entry) => entry,
            None => {
                return ExecutedNode {
                    signal: Signal::Failure(RuntimeError::new(
                        "T-CORE-000002",
                        "FunctionNotFound",
                        format!("Function {} not found", node.handler_id),
                    )),
                    parameter_results: Vec::new(),
                };
            }
        };

        let mut args = match self.build_args(node, value_store, frame_id) {
            Ok(args) => args,
            Err(err) => {
                return ExecutedNode {
                    signal: Signal::Failure(err),
                    parameter_results: Vec::new(),
                };
            }
        };

        if let Err(err) = self
            .resolve_local_templates(&mut args, value_store, frame_id)
            .await
        {
            return ExecutedNode {
                signal: Signal::Failure(err),
                parameter_results: Vec::new(),
            };
        }

        if let Some(signal) = self
            .force_eager_args(entry, &mut args, value_store, frame_id)
            .await
        {
            return ExecutedNode {
                signal,
                parameter_results: parameter_results_from_args(&args),
            };
        }

        let parameter_results = parameter_results_from_args(&args);

        // Handler-owned runtime calls (for lazy args / callbacks) re-enter the
        // same executor through the async path, so a remote node inside the
        // callback awaits instead of blocking a worker thread.
        let mut run = ThunkExec {
            executor: self,
            frame_id,
        };

        ExecutedNode {
            signal: (entry.handler)(&args, value_store, &mut run).await,
            parameter_results,
        }
    }

    async fn execute_remote_node(
        &self,
        node: &CompiledNode,
        service: &str,
        value_store: &mut ValueStore,
        frame_id: Option<u64>,
    ) -> Signal {
        let started_at = now_unix_micros();
        let remote_runtime = match self.remote {
            Some(remote) => remote,
            None => {
                return self.commit_result(
                    node.id,
                    Signal::Failure(RuntimeError::new(
                        "T-CORE-000003",
                        "RemoteRuntimeNotConfigured",
                        "Remote runtime not configured",
                    )),
                    Vec::new(),
                    started_at,
                    now_unix_micros(),
                    value_store,
                );
            }
        };

        let mut args = match self.build_args(node, value_store, frame_id) {
            Ok(args) => args,
            Err(err) => {
                return self.commit_result(
                    node.id,
                    Signal::Failure(err),
                    Vec::new(),
                    started_at,
                    now_unix_micros(),
                    value_store,
                );
            }
        };

        // The flow execution's shared idle-timeout activity: every remote call
        // of this flow waits on it and the `sub_flow_execution.*` subscriber
        // bumps it on every lookup+run, so this call's deadline only fires on
        // genuine inactivity across the *whole* flow, not because a legitimately
        // long-lived sub-flow invocation happens to be driven by another call
        // (see `SubFlowRegistry::activity_for`). References minted below also
        // record this same `Notify` so a later invocation renews it too.
        let activity = self.sub_flow_registry.activity_for(self.flow_execution_id);
        let (params, minted_ids) =
            match self
                .resolve_remote_args(&mut args, value_store, frame_id, &activity)
                .await
            {
                Ok(resolved) => resolved,
                Err(signal) => {
                    return self.commit_result(
                        node.id,
                        signal,
                        parameter_results_from_args(&args),
                        started_at,
                        now_unix_micros(),
                        value_store,
                    );
                }
            };
        let parameter_results = parameter_results_from_remote_params(&params);

        let request = match self.build_remote_request(node, params) {
            Ok(request) => request,
            Err(err) => {
                for id in &minted_ids {
                    self.sub_flow_registry.remove(id);
                }
                return self.commit_result(
                    node.id,
                    Signal::Failure(err),
                    parameter_results,
                    started_at,
                    now_unix_micros(),
                    value_store,
                );
            }
        };

        // Every remote call gets the flow execution's renewable idle timeout,
        // not only one that minted a reference itself: the action may invoke a
        // reference minted by an *earlier* call while this one is outstanding,
        // and that invocation must reset *this* call's deadline. For a flow
        // with no sub-flow traffic at all the `Notify` is simply never bumped,
        // so the wait degrades to the flat from-the-start deadline exactly as
        // before (see `NATSRemoteRuntime::wait_for_reply`).
        let result = remote_runtime
            .execute_remote(RemoteExecution {
                target_service: service.to_string(),
                request,
                sub_flow_activity: Some(Arc::clone(&activity)),
            })
            .await;

        // Deliberately *not* removing `minted_ids` here. A reference this call
        // minted may be carried by a sub flow function the action returns and
        // invoked by a *later* node, long after this call resolved (e.g. a
        // model handed to `create agent`, invoked only when the agent runs in
        // `invoke agent`). Dropping it now would make that invocation fail with
        // T-TAURUS-000002. The whole flow execution sweeps these at the end
        // instead (`SubFlowRegistry::remove_for_execution`, code0-tech/taurus#346).

        match result {
            Ok(result) => self.commit_remote_result(
                node.id,
                result,
                parameter_results,
                started_at,
                now_unix_micros(),
                value_store,
            ),
            Err(err) => self.commit_result(
                node.id,
                Signal::Failure(err),
                parameter_results,
                started_at,
                now_unix_micros(),
                value_store,
            ),
        }
    }

    fn build_args(
        &self,
        node: &CompiledNode,
        value_store: &mut ValueStore,
        frame_id: Option<u64>,
    ) -> Result<Vec<Argument>, RuntimeError> {
        let mut args = Vec::with_capacity(node.parameters.len());

        for (index, parameter) in node.parameters.iter().enumerate() {
            match &parameter.arg {
                CompiledArg::Literal(value) => {
                    self.trace_record_arg(
                        frame_id,
                        ArgTrace {
                            index,
                            kind: ArgKind::Literal,
                            preview: preview_value(value),
                        },
                    );
                    args.push(Argument::Eval(value.clone()));
                }
                CompiledArg::Reference(reference) => match value_store.get(reference) {
                    ValueStoreResult::Success(value) => {
                        self.trace_record_arg(
                            frame_id,
                            ArgTrace {
                                index,
                                kind: ArgKind::Reference {
                                    reference: match &reference.target {
                                        Some(Target::FlowInput(_)) => ReferenceKind::FlowInput,
                                        Some(Target::NodeId(id)) => {
                                            ReferenceKind::Result { node_id: *id }
                                        }
                                        Some(Target::InputType(input_type)) => {
                                            ReferenceKind::InputType {
                                                node_id: input_type.node_id,
                                                input_index: input_type.input_index,
                                                parameter_index: input_type.parameter_index,
                                            }
                                        }
                                        None => ReferenceKind::Empty,
                                    },
                                    hit: true,
                                },
                                preview: format!(
                                    "store.get({}) -> {}",
                                    preview_reference(reference),
                                    preview_value(&value)
                                ),
                            },
                        );
                        args.push(Argument::Eval(value));
                    }
                    ValueStoreResult::SubFlowFunction(function) => {
                        let thunk = returned_function_thunk(function, index)?;
                        let target = thunk.trace_target();
                        self.trace_record_arg(
                            frame_id,
                            ArgTrace {
                                index,
                                kind: ArgKind::Thunk {
                                    target: target.clone(),
                                    eager: false,
                                    executed: false,
                                },
                                preview: format!(
                                    "store.get({}) -> sub_flow({})",
                                    preview_reference(reference),
                                    target
                                ),
                            },
                        );
                        args.push(Argument::Thunk(thunk));
                    }
                    ValueStoreResult::Error(err) => {
                        self.trace_record_arg(
                            frame_id,
                            ArgTrace {
                                index,
                                kind: ArgKind::Reference {
                                    reference: match &reference.target {
                                        Some(Target::FlowInput(_)) => ReferenceKind::FlowInput,
                                        Some(Target::NodeId(id)) => {
                                            ReferenceKind::Result { node_id: *id }
                                        }
                                        Some(Target::InputType(input_type)) => {
                                            ReferenceKind::InputType {
                                                node_id: input_type.node_id,
                                                input_index: input_type.input_index,
                                                parameter_index: input_type.parameter_index,
                                            }
                                        }
                                        None => ReferenceKind::Empty,
                                    },
                                    hit: false,
                                },
                                preview: format!(
                                    "store.get({}) -> error({}:{})",
                                    preview_reference(reference),
                                    err.code,
                                    err.category
                                ),
                            },
                        );
                        return Err(err);
                    }
                    ValueStoreResult::NotFound => {
                        self.trace_record_arg(
                            frame_id,
                            ArgTrace {
                                index,
                                kind: ArgKind::Reference {
                                    reference: match &reference.target {
                                        Some(Target::FlowInput(_)) => ReferenceKind::FlowInput,
                                        Some(Target::NodeId(id)) => {
                                            ReferenceKind::Result { node_id: *id }
                                        }
                                        Some(Target::InputType(input_type)) => {
                                            ReferenceKind::InputType {
                                                node_id: input_type.node_id,
                                                input_index: input_type.input_index,
                                                parameter_index: input_type.parameter_index,
                                            }
                                        }
                                        None => ReferenceKind::Empty,
                                    },
                                    hit: false,
                                },
                                preview: format!(
                                    "store.get({}) -> not-found",
                                    preview_reference(reference)
                                ),
                            },
                        );
                        return Err(RuntimeError::new(
                            "T-CORE-000004",
                            "ReferenceValueNotFound",
                            "Reference not found in execution value store",
                        ));
                    }
                },
                CompiledArg::Deferred(thunk) => {
                    let thunk = compiled_thunk_to_argument(thunk);
                    let target = thunk.trace_target();
                    self.trace_record_arg(
                        frame_id,
                        ArgTrace {
                            index,
                            kind: ArgKind::Thunk {
                                target: target.clone(),
                                eager: false,
                                executed: false,
                            },
                            preview: format!("thunk({})", target),
                        },
                    );
                    args.push(Argument::Thunk(thunk));
                }
                CompiledArg::Template(template) => {
                    let argument =
                        self.compiled_arg_to_argument(&parameter.arg, index, value_store)?;
                    self.trace_record_arg(
                        frame_id,
                        ArgTrace {
                            index,
                            kind: ArgKind::Template {
                                references: template.references.len(),
                            },
                            preview: format!("template({} refs)", template.references.len()),
                        },
                    );
                    args.push(argument);
                }
            }
        }

        Ok(args)
    }

    async fn build_function_thunk_args(
        &self,
        function: &FunctionThunk,
        value_store: &mut ValueStore,
        frame_id: Option<u64>,
    ) -> Result<Vec<Argument>, RuntimeError> {
        let current_node_id = value_store.get_current_node_id();

        // A returned sub flow function declares no parameters: it is called
        // with exactly the positional inputs its caller seeded.
        if function.sub_flow_function.is_some() {
            let inputs = value_store.positional_inputs(current_node_id, function.parameter_index);
            let mut args = Vec::with_capacity(inputs.len());
            for (index, value) in inputs.into_iter().enumerate() {
                self.trace_record_arg(
                    frame_id,
                    ArgTrace {
                        index,
                        kind: ArgKind::Literal,
                        preview: format!("input({}) -> {}", index, preview_value(&value)),
                    },
                );
                args.push(Argument::Eval(value));
            }
            return Ok(args);
        }

        let mut args = Vec::with_capacity(function.settings.len());

        for (index, setting) in function.settings.iter().enumerate() {
            let input_type = InputType {
                node_id: current_node_id,
                parameter_index: function.parameter_index,
                input_index: index as i64,
            };
            let value = self
                .resolve_function_setting(function, setting, index, input_type, value_store)
                .await?;
            self.trace_record_arg(
                frame_id,
                ArgTrace {
                    index,
                    kind: ArgKind::Literal,
                    preview: format!(
                        "setting({}) -> {}",
                        setting.identifier,
                        preview_value(&value)
                    ),
                },
            );
            args.push(Argument::Eval(value));
        }

        Ok(args)
    }

    /// Converts one compiled parameter expression into a runtime `Argument`,
    /// recursing into `CompiledTemplate` references. Unlike `build_args`
    /// this performs no tracing -- it's used both for the top-level
    /// `CompiledArg::Template` case and for each nested reference inside it.
    /// `parameter_index` is the position of the node parameter `arg` belongs
    /// to, which a referenced sub flow function's inputs are addressed by.
    fn compiled_arg_to_argument(
        &self,
        arg: &CompiledArg,
        parameter_index: usize,
        value_store: &mut ValueStore,
    ) -> Result<Argument, RuntimeError> {
        match arg {
            CompiledArg::Literal(value) => Ok(Argument::Eval(value.clone())),
            CompiledArg::Reference(reference) => match value_store.get(reference) {
                ValueStoreResult::Success(value) => Ok(Argument::Eval(value)),
                ValueStoreResult::SubFlowFunction(function) => Ok(Argument::Thunk(
                    returned_function_thunk(function, parameter_index)?,
                )),
                ValueStoreResult::Error(err) => Err(err),
                ValueStoreResult::NotFound => Err(RuntimeError::new(
                    "T-CORE-000004",
                    "ReferenceValueNotFound",
                    "Reference not found in execution value store",
                )),
            },
            CompiledArg::Deferred(thunk) => Ok(Argument::Thunk(compiled_thunk_to_argument(thunk))),
            CompiledArg::Template(template) => {
                let mut references = Vec::with_capacity(template.references.len());
                for reference in &template.references {
                    let arg = self.compiled_arg_to_argument(
                        &reference.arg,
                        parameter_index,
                        value_store,
                    )?;
                    references.push(TemplateReferenceArgument {
                        signature: reference.signature.clone(),
                        arg: Box::new(arg),
                    });
                }
                Ok(Argument::Template(TemplateArgument {
                    value: template.value.clone(),
                    references,
                }))
            }
        }
    }

    /// Collapses every `Argument::Template` in `args` into `Argument::Eval`
    /// by substituting `${signature}` placeholders with their resolved
    /// values. Local handlers only understand `Eval`/`Thunk`, so this must
    /// run before a local node's handler is invoked -- unlike the remote
    /// path, which forwards the template structure as-is (see
    /// `resolve_remote_args`) so the action can interpolate on its own
    /// schedule and decide when (or whether) to run any nested sub flow.
    async fn resolve_local_templates(
        &self,
        args: &mut [Argument],
        value_store: &mut ValueStore,
        frame_id: Option<u64>,
    ) -> Result<(), RuntimeError> {
        for argument in args.iter_mut() {
            if let Argument::Template(template) = argument {
                let value = self
                    .resolve_template_value(template, value_store, frame_id)
                    .await?;
                *argument = Argument::Eval(value);
            }
        }
        Ok(())
    }

    async fn resolve_template_value(
        &self,
        template: &TemplateArgument,
        value_store: &mut ValueStore,
        frame_id: Option<u64>,
    ) -> Result<Value, RuntimeError> {
        let mut resolved = HashMap::with_capacity(template.references.len());
        for reference in &template.references {
            let value = self
                .resolve_argument_value(&reference.arg, value_store, frame_id)
                .await?;
            resolved.insert(reference.signature.clone(), value);
        }
        Ok(substitute_template(&template.value, &resolved))
    }

    /// Resolves one inline reference to a concrete value, running a deferred
    /// sub-flow thunk synchronously since the interpolated result is needed
    /// immediately.
    // Boxed to break the mutual async recursion with `resolve_template_value`
    // (a template reference can itself be a nested template).
    fn resolve_argument_value<'s>(
        &'s self,
        argument: &'s Argument,
        value_store: &'s mut ValueStore,
        frame_id: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, RuntimeError>> + Send + 's>> {
        Box::pin(async move {
            match argument {
                Argument::Eval(value) => Ok(value.clone()),
                Argument::Thunk(thunk) => {
                    self.trace_mark_thunk_executed(frame_id, thunk);
                    match self.execute_thunk(thunk, value_store).await.signal {
                        // A reference resolved via `return` inside the sub flow
                        // it points at yields that value the same as `Success`
                        // would -- there's no meaningful difference for the
                        // purpose of filling in one `${signature}` slot.
                        Signal::Success(value) | Signal::Return(value) => Ok(value),
                        Signal::Failure(err) => Err(err),
                        Signal::Stop => Err(RuntimeError::new(
                            "T-CORE-000108",
                            "TemplateReferenceStopped",
                            "Inline reference resolution was stopped before producing a value",
                        )),
                    }
                }
                Argument::Template(nested) => {
                    self.resolve_template_value(nested, value_store, frame_id).await
                }
            }
        })
    }

    async fn force_eager_args(
        &self,
        entry: &HandlerFunctionEntry,
        args: &mut [Argument],
        value_store: &mut ValueStore,
        frame_id: Option<u64>,
    ) -> Option<Signal> {
        for (index, argument) in args.iter_mut().enumerate() {
            let mode = entry.param_mode(index);

            if matches!(mode, ParameterNode::Eager)
                && let Argument::Thunk(thunk) = argument
            {
                self.trace_mark_thunk(frame_id, index, true, true);
                let child = self.execute_thunk(thunk, value_store).await;
                if let (Some(parent), Some(child_root)) = (frame_id, child.root_frame) {
                    self.trace_link_child(
                        parent,
                        child_root,
                        EdgeKind::EagerCall { arg_index: index },
                    );
                }
                match child.signal {
                    Signal::Success(value) => {
                        *argument = Argument::Eval(value);
                    }
                    // Return in an eager parameter block exits only this node invocation,
                    // so the caller continues with its own `next` node.
                    Signal::Return(value) => return Some(Signal::Success(value)),
                    other => return Some(other),
                }
            }
        }

        None
    }

    /// Resolves one remote node's arguments to either a materialized literal
    /// or a minted sub-flow UUID, per positional slot. Returns the resolved
    /// slots alongside every id minted along the way, so the caller can
    /// remove them all once the remote call this request belongs to
    /// resolves (see `execute_remote_node`).
    async fn resolve_remote_args(
        &self,
        args: &mut [Argument],
        value_store: &mut ValueStore,
        frame_id: Option<u64>,
        activity: &Arc<Notify>,
    ) -> Result<(Vec<RemoteParam>, Vec<String>), Signal> {
        let mut params = Vec::with_capacity(args.len());
        let mut minted_ids = Vec::new();

        for (index, argument) in args.iter_mut().enumerate() {
            let param = self
                .resolve_remote_argument(
                    argument,
                    index,
                    value_store,
                    frame_id,
                    activity,
                    &mut minted_ids,
                )
                .await?;
            params.push(param);
        }

        Ok((params, minted_ids))
    }

    /// Resolves one remote-call argument (top-level or nested inside a
    /// `Template`'s inline references) into a `RemoteParam`, minting any
    /// sub-flow UUID it needs into `minted_ids`.
    fn resolve_remote_argument<'s>(
        &'s self,
        argument: &'s mut Argument,
        index: usize,
        value_store: &'s mut ValueStore,
        frame_id: Option<u64>,
        activity: &'s Arc<Notify>,
        minted_ids: &'s mut Vec<String>,
    ) -> Pin<Box<dyn Future<Output = Result<RemoteParam, Signal>> + Send + 's>> {
        Box::pin(async move {
        match argument {
            Argument::Eval(value) => Ok(RemoteParam::Literal(value.clone())),
            // A sub-flow reference destined for a *remote* node's parameter
            // is not resolved here at all -- unlike the same thunk reached
            // through the local `build_args` path, where the consuming
            // handler decides when (and whether) to run it (`std::control::if`
            // runs its `runnable`, an eager param is forced, see
            // `control.rs`/`force_eager_args`). A remote action is the
            // consumer instead, and it may invoke the sub flow zero, one, or
            // many times over `ActionSubFlowExecutionRequest` while this call
            // is outstanding. So Taurus -- which is *not* the consumer of a
            // remote node's arguments -- never runs it: it mints a UUID and
            // hands the action a `SubFlow` reference it can invoke on its own
            // schedule (see `sub_flow_registry`). This applies to both
            // sub-flow variants below: a bare node range (`Thunk::Node`) and
            // a flow-declared function (`Thunk::Function`), exactly like a
            // function a remote runtime returned as a node result.
            Argument::Thunk(Thunk::Node {
                node_id,
                settings,
                input_schema,
                output_schema,
                name,
                description,
            }) => {
                // Resolve overrides now, in the parent context (the standalone
                // run's store has a null flow input). Empty for a plain consumer.
                let settings = std::mem::take(settings);
                let resolved_overrides = self
                    .resolve_overrides(&settings, index as i64, value_store)
                    .await
                    .map_err(Signal::Failure)?;
                // Not executed, so left exactly as `build_args` already
                // recorded it: `eager: false, executed: false`.
                match self.sub_flow_registry.mint(
                    &self.flow,
                    *node_id,
                    self.execution_id,
                    self.flow_execution_id,
                    Arc::clone(activity),
                    value_store.get_current_node_id(),
                    index as i64,
                    resolved_overrides,
                ) {
                    Some(id) => {
                        minted_ids.push(id.clone());
                        Ok(RemoteParam::SubFlow {
                            execution_identifier: id,
                            input_schema: input_schema.clone(),
                            output_schema: output_schema.clone(),
                            name: name.clone(),
                            description: description.clone(),
                            sub_flow_function: None,
                        })
                    }
                    None => Err(Signal::Failure(RuntimeError::new(
                        "T-CORE-000001",
                        "NodeNotFound",
                        format!("Node {} not found", node_id),
                    ))),
                }
            }
            // A sub flow function -- whether a remote runtime returned it as a
            // node result (`sub_flow_function: Some`) or it was declared in
            // the flow and compiled (`None`) -- is handed on as a callable
            // reference, never run here: the receiving action is the consumer
            // and decides whether and how often to invoke it. Either way the
            // `FunctionThunk` carries the declared `input_schema`/
            // `output_schema` (from `shared::SubFlow` for a flow-declared
            // function, from the result for a returned one), forwarded on the
            // wire exactly like a node range above. When the action invokes
            // the minted id, `execute_sub_flow` seeds the caller's input slots
            // and `execute_function_standalone` -> `build_function_thunk_args`
            // resolves the declared `settings` from them (see `engine.rs`).
            Argument::Thunk(Thunk::Function(function)) => {
                // Resolve overrides in this node's (parent) store; a returned
                // function has no settings to resolve. See the node branch above.
                if function.sub_flow_function.is_none() && function.resolved_overrides.is_empty() {
                    let settings = function.settings.clone();
                    function.resolved_overrides = self
                        .resolve_overrides(&settings, function.parameter_index, value_store)
                        .await
                        .map_err(Signal::Failure)?;
                }
                let returned = function.sub_flow_function.clone();
                let input_schema = function.input_schema.clone();
                let output_schema = function.output_schema.clone();
                let name = function.name.clone();
                let description = function.description.clone();
                let id = self.sub_flow_registry.mint_function(
                    &self.flow,
                    function.clone(),
                    self.execution_id,
                    self.flow_execution_id,
                    Arc::clone(activity),
                    value_store.get_current_node_id(),
                    index as i64,
                );
                minted_ids.push(id.clone());
                Ok(RemoteParam::SubFlow {
                    execution_identifier: id,
                    input_schema,
                    output_schema,
                    name,
                    description,
                    sub_flow_function: returned,
                })
            }
            // The template's own text is forwarded to the action as-is
            // (see `ActionLiteralValue`/`ActionInlineReferenceValue`) -- only
            // its references are resolved, recursively, the same way a
            // top-level argument would be. This preserves any nested
            // sub-flow reference as a mintable UUID instead of forcing it to
            // run now, exactly like the top-level `Thunk::Node` case above.
            Argument::Template(template) => {
                let mut references = Vec::with_capacity(template.references.len());
                for reference in &mut template.references {
                    let param = self
                        .resolve_remote_argument(
                            &mut *reference.arg,
                            index,
                            value_store,
                            frame_id,
                            activity,
                            minted_ids,
                        )
                        .await?;
                    references.push((reference.signature.clone(), param));
                }
                Ok(RemoteParam::Template {
                    value: template.value.clone(),
                    references,
                })
            }
        }
        })
    }

    fn build_remote_request(
        &self,
        node: &CompiledNode,
        params: Vec<RemoteParam>,
    ) -> Result<ActionExecutionRequest, RuntimeError> {
        if node.parameters.len() != params.len() {
            return Err(RuntimeError::new(
                "T-CORE-000005",
                "RemoteParameterMismatch",
                "Remote parameter count mismatch",
            ));
        }

        // Parameters are matched positionally on the receiving end, not by
        // key — `node.parameters` must already be in the function's declared
        // parameter order.
        let parameters = params
            .into_iter()
            .map(|param| ActionNodeValue {
                value: Some(remote_param_to_action_value(param)),
            })
            .collect();

        Ok(ActionExecutionRequest {
            execution_identifier: self.execution_id.to_string(),
            function_identifier: node.handler_id.clone(),
            parameters,
            project_id: self.flow.project_id,
        })
    }

    fn build_remote_function_request(
        &self,
        function: &FunctionThunk,
        args: &[Argument],
    ) -> Result<ActionExecutionRequest, RuntimeError> {
        // A returned sub flow function declares no parameters and forwards
        // whatever its caller passed (see `build_function_thunk_args`).
        if function.sub_flow_function.is_none() && function.settings.len() != args.len() {
            return Err(RuntimeError::new(
                "T-CORE-000005",
                "RemoteParameterMismatch",
                "Remote function parameter count mismatch",
            ));
        }

        // Parameters are matched positionally on the receiving end, not by
        // key — `function.settings` must already be in the function's
        // declared parameter order.
        let mut parameters = Vec::with_capacity(args.len());
        for argument in args {
            let Argument::Eval(value) = argument else {
                return Err(RuntimeError::new(
                    "T-CORE-000005",
                    "RemoteParameterMismatch",
                    "Remote function parameters must be evaluated values",
                ));
            };
            parameters.push(ActionNodeValue {
                value: Some(action_node_value::Value::LiteralValue(ActionLiteralValue {
                    value: Some(value.clone()),
                    references: Vec::new(),
                })),
            });
        }

        Ok(ActionExecutionRequest {
            execution_identifier: self.execution_id.to_string(),
            function_identifier: function.identifier.clone(),
            parameters,
            project_id: self.flow.project_id,
        })
    }

    fn commit_result(
        &self,
        node_id: i64,
        signal: Signal,
        parameter_results: Vec<NodeValueExecutionResult>,
        started_at: i64,
        finished_at: i64,
        value_store: &mut ValueStore,
    ) -> Signal {
        match signal {
            Signal::Success(value) => {
                value_store.insert_success_with_timing(
                    node_id,
                    value.clone(),
                    parameter_results,
                    started_at,
                    finished_at,
                );
                Signal::Success(value)
            }
            Signal::Failure(err) => {
                value_store.insert_error_with_timing(
                    node_id,
                    err.clone(),
                    parameter_results,
                    started_at,
                    finished_at,
                );
                Signal::Failure(err)
            }
            // `Stop` carries no value and the `NodeExecutionResult` schema
            // (tucana) has no dedicated variant for it, so it's recorded as
            // a `Success(null)` -- the node still gets an entry in the
            // report instead of silently vanishing, including every node
            // that merely relayed a nested `Stop` upward (e.g. `if`/`if_else`
            // wrapping a branch that called `stop`). The *returned* signal
            // stays `Signal::Stop`, unconverted -- only the recorded value
            // is Success-shaped; execution still halts exactly as before.
            Signal::Stop => {
                value_store.insert_success_with_timing(
                    node_id,
                    Value {
                        kind: Some(Kind::NullValue(0)),
                    },
                    parameter_results,
                    started_at,
                    finished_at,
                );
                Signal::Stop
            }
            // `Return` is left transient/unrecorded for now -- scoped out
            // of this fix. It's often converted to `Success` before
            // reaching here (e.g. inside an eager-argument thunk, see
            // `force_eager_args`), but a top-level node whose own handler
            // is `std::control::return` hits this same `other` branch and
            // would have the identical missing-entry symptom as `Stop` did.
            // Not addressed here since it wasn't part of what was reported.
            other => other,
        }
    }

    fn commit_function_result(
        &self,
        function: &FunctionThunk,
        signal: Signal,
        parameter_results: Vec<NodeValueExecutionResult>,
        started_at: i64,
        finished_at: i64,
        value_store: &mut ValueStore,
    ) -> Signal {
        let result_id = function_result_id(function);
        match signal {
            Signal::Success(value) => {
                value_store.insert_function_success_with_timing(
                    result_id,
                    value.clone(),
                    parameter_results,
                    started_at,
                    finished_at,
                );
                Signal::Success(value)
            }
            Signal::Failure(err) => {
                value_store.insert_function_error_with_timing(
                    result_id,
                    err.clone(),
                    parameter_results,
                    started_at,
                    finished_at,
                );
                Signal::Failure(err)
            }
            // See `commit_result` -- same rationale, recorded as
            // `Success(null)` while still returning `Signal::Stop`
            // unconverted so control flow halts exactly as before.
            Signal::Stop => {
                value_store.insert_function_success_with_timing(
                    result_id,
                    Value {
                        kind: Some(Kind::NullValue(0)),
                    },
                    parameter_results,
                    started_at,
                    finished_at,
                );
                Signal::Stop
            }
            other => other,
        }
    }

    fn commit_remote_result(
        &self,
        node_id: i64,
        mut result: TucanaNodeExecutionResult,
        parameter_results: Vec<NodeValueExecutionResult>,
        started_at: i64,
        finished_at: i64,
        value_store: &mut ValueStore,
    ) -> Signal {
        if result.parameter_results.is_empty() {
            result.parameter_results = parameter_results;
        }
        ensure_subflow_identifier(&mut result);
        match result.result.clone() {
            Some(TucanaNodeResult::Success(value)) => {
                // A returned sub flow function stays in the store as-is, so a
                // later node referencing it receives it as a sub flow (see
                // `ValueStore::get`) and decides itself whether to run it.
                // The node's own signal carries null, since a function isn't
                // a `Value`.
                let signal_value = raw_value_of(&value).cloned().unwrap_or_else(null_value);
                value_store.insert_node_result(node_id, result);
                Signal::Success(signal_value)
            }
            Some(TucanaNodeResult::Error(error)) => {
                value_store.insert_node_result(node_id, result);
                Signal::Failure(RuntimeError::from_tucana_error(&error))
            }
            None => {
                let runtime_error = RuntimeError::new(
                    "T-CORE-000006",
                    "NodeExecutionResultMissingOutcome",
                    "Remote node execution result is missing success/error outcome",
                );
                value_store.insert_error_with_timing(
                    node_id,
                    runtime_error.clone(),
                    result.parameter_results,
                    started_at,
                    finished_at,
                );
                Signal::Failure(runtime_error)
            }
        }
    }

    fn trace_enter(&self, node: &CompiledNode, value_store: &ValueStore) -> Option<u64> {
        self.trace_enter_function(node.id, node.handler_id.as_str(), value_store)
    }

    fn trace_enter_function(
        &self,
        node_id: i64,
        function_name: &str,
        value_store: &ValueStore,
    ) -> Option<u64> {
        self.tracer.map(|tracer| {
            tracer
                .lock()
                .expect("trace collector should not be poisoned")
                .enter_node(node_id, function_name, value_store.trace_snapshot())
        })
    }

    fn trace_exit(&self, frame_id: Option<u64>, signal: &Signal, value_store: &ValueStore) {
        let Some(frame_id) = frame_id else {
            return;
        };
        let Some(tracer) = self.tracer else {
            return;
        };

        let outcome = match signal {
            Signal::Success(value) => Outcome::Success {
                value_preview: preview_value(value),
            },
            Signal::Failure(error) => Outcome::Failure {
                error_preview: format!("{}:{} {}", error.code, error.category, error.message),
            },
            Signal::Return(value) => Outcome::Return {
                value_preview: preview_value(value),
            },
            Signal::Stop => Outcome::Stop,
        };
        tracer
            .lock()
            .expect("trace collector should not be poisoned")
            .exit_node(frame_id, outcome, value_store.trace_snapshot());
    }

    fn trace_record_arg(&self, frame_id: Option<u64>, arg: ArgTrace) {
        if let (Some(frame_id), Some(tracer)) = (frame_id, self.tracer) {
            tracer
                .lock()
                .expect("trace collector should not be poisoned")
                .record_arg(frame_id, arg);
        }
    }

    fn trace_link_child(&self, parent: u64, child: u64, edge: EdgeKind) {
        if let Some(tracer) = self.tracer {
            tracer
                .lock()
                .expect("trace collector should not be poisoned")
                .link_child(parent, child, edge);
        }
    }

    fn trace_mark_thunk(
        &self,
        frame_id: Option<u64>,
        arg_index: usize,
        eager: bool,
        executed: bool,
    ) {
        if let (Some(frame_id), Some(tracer)) = (frame_id, self.tracer) {
            tracer
                .lock()
                .expect("trace collector should not be poisoned")
                .mark_thunk(frame_id, arg_index, eager, executed);
        }
    }

    fn trace_mark_thunk_executed(&self, frame_id: Option<u64>, thunk: &Thunk) {
        if let (Some(frame_id), Some(tracer)) = (frame_id, self.tracer) {
            tracer
                .lock()
                .expect("trace collector should not be poisoned")
                .mark_thunk_executed(frame_id, thunk.trace_target().as_str());
        }
    }

    /// Resolves the value a function sub-flow callback receives for one
    /// parameter: the caller-supplied input if present (and non-null),
    /// otherwise the parameter's compiled default. The default is resolved the
    /// same way a node parameter is -- so it may be a literal, a reference, a
    /// template, or a nested sub-flow (code0-tech/taurus#346 follow-up). A
    /// parameter with no caller value and no default is an error.
    async fn resolve_function_setting(
        &self,
        function: &FunctionThunk,
        setting: &SubFlowSetting,
        index: usize,
        input_type: InputType,
        value_store: &mut ValueStore,
    ) -> Result<Value, RuntimeError> {
        let reference = ReferenceValue {
            target: Some(Target::InputType(input_type)),
            paths: Vec::new(),
        };

        // Minted/tool path: `resolved_overrides` holds overrides pre-resolved
        // in the parent context. Rule: a present override wins over the caller
        // value (even null); an absent one (`None`) lets the caller value stand
        // -- there is no default to fall back on.
        if !function.resolved_overrides.is_empty() {
            if let Some(Some(value)) = function.resolved_overrides.get(index) {
                return Ok(value.clone());
            }
            return match value_store.get(&reference) {
                ValueStoreResult::Success(value) => Ok(value),
                ValueStoreResult::Error(err) => Err(err),
                ValueStoreResult::NotFound | ValueStoreResult::SubFlowFunction(_) => {
                    Err(missing_setting_error(function, setting))
                }
            };
        }

        // Local consumer path (`for_each`/`map`/`filter`): `default` is a
        // fallback, used only when the caller value is absent or null
        // (code0-tech/taurus#346).
        match value_store.get(&reference) {
            ValueStoreResult::Success(value) => {
                if is_null_value(&value) && setting.default.is_some() {
                    self.resolve_setting_default(function, setting, value_store)
                        .await
                } else {
                    Ok(value)
                }
            }
            ValueStoreResult::Error(err) => Err(err),
            ValueStoreResult::NotFound | ValueStoreResult::SubFlowFunction(_) => {
                self.resolve_setting_default(function, setting, value_store)
                    .await
            }
        }
    }

    /// Resolves a sub-flow parameter's compiled default to a concrete value,
    /// or errors if it has no default (required parameter, unsupplied).
    async fn resolve_setting_default(
        &self,
        function: &FunctionThunk,
        setting: &SubFlowSetting,
        value_store: &mut ValueStore,
    ) -> Result<Value, RuntimeError> {
        let Some(default) = setting.default.as_ref() else {
            return Err(missing_setting_error(function, setting));
        };
        self.resolve_override(default, function.parameter_index, value_store)
            .await
    }

    /// Resolves a compiled override value against the current store, like a
    /// node parameter (literal/reference/template/nested sub-flow). Shared by
    /// the function-default path and mint-time pre-resolution.
    async fn resolve_override(
        &self,
        default: &CompiledArg,
        parameter_index: i64,
        value_store: &mut ValueStore,
    ) -> Result<Value, RuntimeError> {
        match self.compiled_arg_to_argument(default, parameter_index as usize, value_store)? {
            Argument::Eval(value) => Ok(value),
            Argument::Template(template) => {
                self.resolve_template_value(&template, value_store, None).await
            }
            // A reference resolving to a sub flow function, or a nested sub
            // flow default, runs to produce the value.
            Argument::Thunk(thunk) => match self.execute_thunk(&thunk, value_store).await.signal {
                Signal::Success(value) | Signal::Return(value) => Ok(value),
                Signal::Failure(err) => Err(err),
                Signal::Stop => Ok(Value {
                    kind: Some(Kind::NullValue(0)),
                }),
            },
        }
    }

    /// Resolves a sub-flow's overrides in the parent context at mint time,
    /// parallel to `settings`: `Some` for a configured value (even null), `None`
    /// where there was none. `parameter_index` is the sub-flow's position among
    /// the remote node's parameters.
    async fn resolve_overrides(
        &self,
        settings: &[SubFlowSetting],
        parameter_index: i64,
        value_store: &mut ValueStore,
    ) -> Result<Vec<Option<Value>>, RuntimeError> {
        let mut resolved = Vec::with_capacity(settings.len());
        for setting in settings {
            let value = match setting.default.as_ref() {
                Some(default) => {
                    Some(self.resolve_override(default, parameter_index, value_store).await?)
                }
                None => None,
            };
            resolved.push(value);
        }
        Ok(resolved)
    }
}

fn parameter_results_from_args(args: &[Argument]) -> Vec<NodeValueExecutionResult> {
    args.iter()
        .map(|arg| match arg {
            Argument::Eval(value) => raw_value_result(value.clone()),
            Argument::Thunk(Thunk::Function(FunctionThunk {
                sub_flow_function: Some(function),
                ..
            })) => sub_flow_function_value_result(function),
            // A template not yet collapsed to `Eval` (remote path) has
            // no single materialized value, same as an unresolved thunk.
            Argument::Thunk(_) | Argument::Template(_) => NodeValueExecutionResult::default(),
        })
        .collect()
}

/// Reports a returned sub flow function passed on as a parameter, so the
/// execution result shows which function the node received.
fn sub_flow_function_value_result(function: &SubFlowFunctionResult) -> NodeValueExecutionResult {
    NodeValueExecutionResult {
        value: Some(node_value_execution_result::Value::SubFlowFunctionResult(
            function.clone(),
        )),
    }
}

/// The result id to record every `NodeExecutionResult` an executed sub flow
/// function produces under. A sub flow function a remote runtime *returned* as
/// a node result is reported under its `subflow_identifier` -- the id Taurus
/// minted for it (see `ensure_subflow_identifier`) -- so Sagittarius can map
/// the entry back to the node result that returned it, even when the same sub
/// flow is called many times. A function compiled from the flow has no such id
/// and is reported under its `function_identifier`, as before.
fn function_result_id(function: &FunctionThunk) -> TucanaNodeResultId {
    match &function.sub_flow_function {
        Some(returned) if !returned.subflow_identifier.is_empty() => {
            TucanaNodeResultId::SubflowIdentifier(returned.subflow_identifier.clone())
        }
        _ => TucanaNodeResultId::FunctionIdentifier(function.identifier.clone()),
    }
}

/// Assigns a fresh unique id to a sub flow function a remote runtime returned
/// as this node's result, unless it already carries one. The action that
/// produced it has no stable id to give (nothing in Sagittarius backs the
/// `function_identifier`), so Taurus mints the `subflow_identifier` when the
/// result first enters the engine. Stored on the result, it then travels with
/// the returned function (see `ValueStore::get` -> `returned_function_thunk`)
/// and is reused by every `NodeExecutionResult` the sub flow later produces
/// (see `function_result_id`), so repeated calls all share the one id.
fn ensure_subflow_identifier(result: &mut TucanaNodeExecutionResult) {
    if let Some(TucanaNodeResult::Success(NodeValueExecutionResult {
        value: Some(node_value_execution_result::Value::SubFlowFunctionResult(function)),
    })) = result.result.as_mut()
        && function.subflow_identifier.is_empty()
    {
        function.subflow_identifier = uuid::Uuid::new_v4().to_string();
    }
}

/// Turns a sub flow function a remote runtime returned as a node result into
/// a function thunk for the consuming node's parameter at `parameter_index`.
/// Nothing runs here -- the consumer decides whether and when to call it.
fn returned_function_thunk(
    function: Arc<SubFlowFunctionResult>,
    parameter_index: usize,
) -> Result<Thunk, RuntimeError> {
    let Some(reference) = function.function.as_ref() else {
        return Err(RuntimeError::new(
            "T-CORE-000008",
            "SubFlowFunctionResultInvalid",
            "Returned sub flow function does not name the function to execute",
        ));
    };
    let Some(execution_target) =
        NodeExecutionTarget::for_definition_source(reference.definition_source.as_deref())
    else {
        return Err(RuntimeError::new(
            "T-CORE-000008",
            "SubFlowFunctionResultInvalid",
            format!(
                "Returned sub flow function {} has a definition source without a service",
                reference.function_identifier
            ),
        ));
    };

    Ok(Thunk::Function(FunctionThunk {
        identifier: reference.function_identifier.clone(),
        execution_target,
        parameter_index: parameter_index as i64,
        settings: Vec::new(),
        input_schema: function.input_schema.clone(),
        output_schema: function.output_schema.clone(),
        name: Some(function.name.clone()),
        description: Some(function.description.clone()),
        sub_flow_function: Some(function),
        resolved_overrides: Vec::new(),
    }))
}

/// One resolved remote-call parameter slot: a materialized literal value, a
/// minted sub-flow UUID standing in for a `CompiledThunk::Node` reference the
/// action may invoke later, or a literal template forwarded to the action
/// with its own references resolved the same way (see `resolve_remote_args`).
enum RemoteParam {
    Literal(Value),
    SubFlow {
        execution_identifier: String,
        input_schema: Option<Struct>,
        output_schema: Option<Struct>,
        /// Human-facing name/description carried from `shared::SubFlow` (or a
        /// returned `SubFlowFunctionResult`) on the same path as the schemas,
        /// forwarded on the wire so the action can use the sub flow as a
        /// named tool instead of `tool_1`, `tool_2`, ...
        name: Option<String>,
        description: Option<String>,
        /// The returned sub flow function this reference was minted for,
        /// if any -- reported in the node's parameter results.
        sub_flow_function: Option<Arc<SubFlowFunctionResult>>,
    },
    Template {
        value: Value,
        references: Vec<(String, RemoteParam)>,
    },
}

fn remote_param_to_action_value(param: RemoteParam) -> action_node_value::Value {
    match param {
        RemoteParam::Literal(value) => action_node_value::Value::LiteralValue(ActionLiteralValue {
            value: Some(value),
            references: Vec::new(),
        }),
        RemoteParam::SubFlow {
            execution_identifier,
            input_schema,
            output_schema,
            name,
            description,
            sub_flow_function: _,
        } => {
            // Name/description are forwarded on the wire the same way the
            // schemas are: carried here from `shared::SubFlow` (a flow-declared
            // node range or function) or from a returned `SubFlowFunctionResult`
            // -- see `resolve_remote_args` and `returned_function_thunk`.
            action_node_value::Value::SubFlow(ActionNodeSubFlowValue {
                execution_identifier,
                input_schema,
                output_schema,
                name,
                description,
            })
        }
        RemoteParam::Template { value, references } => {
            let references = references
                .into_iter()
                .map(|(signature, param)| ActionInlineReferenceValue {
                    signature,
                    value: Some(ActionNodeValue {
                        value: Some(remote_param_to_action_value(param)),
                    }),
                })
                .collect();
            action_node_value::Value::LiteralValue(ActionLiteralValue {
                value: Some(value),
                references,
            })
        }
    }
}

fn parameter_results_from_remote_params(params: &[RemoteParam]) -> Vec<NodeValueExecutionResult> {
    params
        .iter()
        .map(|param| match param {
            RemoteParam::Literal(value) => raw_value_result(value.clone()),
            RemoteParam::SubFlow {
                sub_flow_function: Some(function),
                ..
            } => sub_flow_function_value_result(function),
            // No literal value was materialized for a minted sub-flow
            // reference or an unresolved template -- same convention as
            // an unresolved `Argument::Thunk` in `parameter_results_from_args`.
            RemoteParam::SubFlow { .. } | RemoteParam::Template { .. } => {
                NodeValueExecutionResult::default()
            }
        })
        .collect()
}

fn compiled_thunk_to_argument(thunk: &CompiledThunk) -> Thunk {
    match thunk {
        CompiledThunk::Node {
            node_id,
            settings,
            input_schema,
            output_schema,
            name,
            description,
        } => Thunk::Node {
            node_id: *node_id,
            settings: settings.clone(),
            input_schema: input_schema.clone(),
            output_schema: output_schema.clone(),
            name: name.clone(),
            description: description.clone(),
        },
        CompiledThunk::Function {
            identifier,
            execution_target,
            parameter_index,
            settings,
            input_schema,
            output_schema,
            name,
            description,
        } => Thunk::Function(FunctionThunk {
            identifier: identifier.clone(),
            execution_target: execution_target.clone(),
            parameter_index: *parameter_index,
            settings: settings.clone(),
            input_schema: input_schema.clone(),
            output_schema: output_schema.clone(),
            name: name.clone(),
            description: description.clone(),
            sub_flow_function: None,
            // Resolved later, at mint time, if this function is handed to a
            // remote action as a tool (see `resolve_remote_argument`); on the
            // local path the settings' own defaults are resolved at invoke.
            resolved_overrides: Vec::new(),
        }),
    }
}

fn remote_result_to_signal(result: TucanaNodeExecutionResult) -> Signal {
    match result.result {
        Some(TucanaNodeResult::Success(value)) => match node_value_result_to_value(&value) {
            Ok(value) => Signal::Success(value),
            Err(runtime_error) => Signal::Failure(runtime_error),
        },
        Some(TucanaNodeResult::Error(error)) => {
            Signal::Failure(RuntimeError::from_tucana_error(&error))
        }
        None => Signal::Failure(RuntimeError::new(
            "T-CORE-000006",
            "NodeExecutionResultMissingOutcome",
            "Remote function execution result is missing success/error outcome",
        )),
    }
}

fn is_null_value(value: &Value) -> bool {
    matches!(value.kind.as_ref(), None | Some(Kind::NullValue(_)))
}

/// The error for a required sub-flow setting that had neither a configured
/// value/override nor a caller-supplied input.
fn missing_setting_error(function: &FunctionThunk, setting: &SubFlowSetting) -> RuntimeError {
    RuntimeError::new(
        "T-CORE-000107",
        "SubFlowSettingValueMissing",
        format!(
            "Required sub_flow setting {} for function {} is missing",
            setting.identifier, function.identifier
        ),
    )
}

fn null_value() -> Value {
    Value {
        kind: Some(Kind::NullValue(0)),
    }
}

/// Substitutes every `${signature}` placeholder found in a (possibly nested)
/// string inside `value` with its resolved value from `resolved`, per the
/// `LiteralValue`/`ActionLiteralValue` doc comments in tucana. A string that
/// is *exactly* one placeholder (nothing else around it) is replaced with
/// the resolved value verbatim, preserving its type (e.g. a number reference
/// used as a whole parameter value stays a number); a placeholder embedded
/// in a larger string is spliced in as text (see `stringify_for_template`).
fn substitute_template(value: &Value, resolved: &HashMap<String, Value>) -> Value {
    match value.kind.as_ref() {
        Some(Kind::StringValue(s)) => substitute_string_template(s, resolved),
        Some(Kind::StructValue(struct_value)) => Value {
            kind: Some(Kind::StructValue(Struct {
                fields: struct_value
                    .fields
                    .iter()
                    .map(|(key, value)| (key.clone(), substitute_template(value, resolved)))
                    .collect(),
            })),
        },
        Some(Kind::ListValue(list)) => Value {
            kind: Some(Kind::ListValue(ListValue {
                values: list
                    .values
                    .iter()
                    .map(|value| substitute_template(value, resolved))
                    .collect(),
            })),
        },
        _ => value.clone(),
    }
}

fn substitute_string_template(raw: &str, resolved: &HashMap<String, Value>) -> Value {
    if let Some(signature) = sole_placeholder(raw) {
        return resolved.get(signature).cloned().unwrap_or_else(null_value);
    }

    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let Some(end_rel) = rest[start + 2..].find('}') else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let end = start + 2 + end_rel;
        let signature = &rest[start + 2..end];
        match resolved.get(signature) {
            Some(value) => out.push_str(&stringify_for_template(value)),
            // Unmatched placeholder -- left verbatim rather than silently dropped.
            None => out.push_str(&rest[start..=end]),
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);

    Value {
        kind: Some(Kind::StringValue(out)),
    }
}

/// A string consisting of exactly one `${signature}` placeholder and
/// nothing else -- lets a whole-value reference preserve its original type
/// instead of being stringified (see `substitute_template`).
fn sole_placeholder(raw: &str) -> Option<&str> {
    let inner = raw.strip_prefix("${")?.strip_suffix('}')?;
    if inner.contains("${") || inner.contains('}') {
        None
    } else {
        Some(inner)
    }
}

fn stringify_for_template(value: &Value) -> String {
    match value.kind.as_ref() {
        Some(Kind::StringValue(s)) => s.clone(),
        Some(Kind::NumberValue(v)) => crate::value::number_to_string(v),
        Some(Kind::BoolValue(v)) => v.to_string(),
        Some(Kind::NullValue(_)) | None => String::new(),
        Some(Kind::StructValue(_)) | Some(Kind::ListValue(_)) => format_value_json(value),
    }
}

fn preview_value(value: &Value) -> String {
    // Trace previews are deterministic and human-readable for debugging snapshots.
    format_value_json(value)
}

fn format_value_json(value: &Value) -> String {
    match value.kind.as_ref() {
        Some(Kind::NumberValue(v)) => crate::value::number_to_string(v),
        Some(Kind::BoolValue(v)) => v.to_string(),
        Some(Kind::StringValue(v)) => format!("{:?}", v),
        Some(Kind::NullValue(_)) | None => "null".to_string(),
        Some(Kind::ListValue(list)) => {
            let mut parts = Vec::new();
            for item in &list.values {
                parts.push(format_value_json(item));
            }
            format!("[{}]", parts.join(", "))
        }
        Some(Kind::StructValue(struct_value)) => {
            let mut keys: Vec<_> = struct_value.fields.keys().collect();
            keys.sort();
            let mut parts = Vec::new();
            for key in &keys {
                if let Some(value) = struct_value.fields.get(*key) {
                    parts.push(format!("{:?}: {}", key, format_value_json(value)));
                }
            }
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn preview_reference(reference: &tucana::shared::ReferenceValue) -> String {
    let target = match &reference.target {
        Some(Target::FlowInput(_)) => "flow_input".to_string(),
        Some(Target::NodeId(id)) => format!("node({})", id),
        Some(Target::InputType(input_type)) => format!(
            "input(node={},param={},input={})",
            input_type.node_id, input_type.parameter_index, input_type.input_index
        ),
        None => "empty".to_string(),
    };

    if reference.paths.is_empty() {
        target
    } else {
        format!("{}+paths({})", target, reference.paths.len())
    }
}
