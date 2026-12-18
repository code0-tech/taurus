//! Handler argument representation and typed extraction contracts.

use crate::types::errors::runtime_error::RuntimeError;
use crate::types::signal::Signal;
use std::convert::Infallible;
use std::sync::Arc;
use tucana::shared::value::Kind;
use tucana::shared::{ListValue, NumberValue, Struct, SubFlowFunctionResult, Value};

use crate::runtime::engine::model::NodeExecutionTarget;
use crate::runtime::engine::model::SubFlowSetting;
use crate::value::{number_to_f64, number_to_i64_lossy};
use std::fmt;

#[derive(Clone)]
pub struct FunctionThunk {
    pub identifier: String,
    pub execution_target: NodeExecutionTarget,
    pub parameter_index: i64,
    pub settings: Vec<SubFlowSetting>,
    /// Declared shape of the sub flow's input/output, carried from
    /// `shared::SubFlow` (for a flow-declared function) or the
    /// `SubFlowFunctionResult` (for a returned one) so a remote node that
    /// mints this function as a callable reference can forward them on the
    /// wire. `None` when the frontend/result omits them.
    pub input_schema: Option<Struct>,
    pub output_schema: Option<Struct>,
    /// Human-facing name/description of the sub flow, carried from
    /// `shared::SubFlow` (for a flow-declared function) or the
    /// `SubFlowFunctionResult` (for a returned one) on the same path as the
    /// schemas above, so an action using it as a tool receives them.
    pub name: Option<String>,
    pub description: Option<String>,
    /// Set when this function is a sub flow a remote runtime returned as a
    /// node result, rather than one compiled from the flow. Such a function
    /// declares no parameters, so it receives every positional input its
    /// caller seeds; and it is handed on to remote nodes as a callable sub
    /// flow (and reported) as-is instead of being run eagerly.
    pub sub_flow_function: Option<Arc<SubFlowFunctionResult>>,
    /// Overrides resolved in the parent context at mint time (parallel to
    /// `settings`): `Some` wins over the caller's value for that slot (even
    /// `Some(null)`), `None` keeps it. Empty on the local path and for
    /// returned functions. See `resolve_function_setting`.
    pub resolved_overrides: Vec<Option<Value>>,
}

impl fmt::Debug for FunctionThunk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FunctionThunk")
            .field("identifier", &self.identifier)
            .field("execution_target", &self.execution_target)
            .field("parameter_index", &self.parameter_index)
            .field("settings_len", &self.settings.len())
            .field("returned_sub_flow", &self.sub_flow_function.is_some())
            .finish()
    }
}

#[derive(Clone)]
pub enum Thunk {
    Node {
        node_id: i64,
        /// Node-range overrides (from `CompiledThunk::Node::settings`); empty
        /// for a local consumer. Resolved and applied at mint time.
        settings: Vec<SubFlowSetting>,
        input_schema: Option<Struct>,
        output_schema: Option<Struct>,
        name: Option<String>,
        description: Option<String>,
    },
    Function(FunctionThunk),
}

impl fmt::Debug for Thunk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Thunk::Node { node_id, .. } => write!(f, "{}", node_id),
            Thunk::Function(function) => function.fmt(f),
        }
    }
}

impl Thunk {
    pub fn trace_target(&self) -> String {
        match self {
            Thunk::Node { node_id, .. } => format!("node={}", node_id),
            Thunk::Function(function) => format!("function={}", function.identifier),
        }
    }
}

/// A literal value template plus its named inline references (`${signature}`),
/// mirrored from `CompiledTemplate` at argument-build time so each reference
/// can be resolved (or, on the remote path, minted/forwarded) independently.
#[derive(Clone, Debug)]
pub struct TemplateArgument {
    pub value: Value,
    pub references: Vec<TemplateReferenceArgument>,
}

#[derive(Clone, Debug)]
pub struct TemplateReferenceArgument {
    pub signature: String,
    pub arg: Box<Argument>,
}

#[derive(Clone, Debug)]
pub enum Argument {
    /// Eager value that can be consumed immediately by a handler.
    Eval(Value),
    /// Deferred execution handle, evaluated by calling `run(thunk)`.
    Thunk(Thunk),
    /// A literal with unresolved `${signature}` placeholders. Always
    /// collapsed to `Eval` before a local handler runs (see
    /// `EngineExecutor::resolve_local_templates`); preserved as-is on the
    /// remote path so an action can interpolate itself (see
    /// `EngineExecutor::resolve_remote_args`).
    Template(TemplateArgument),
}

#[derive(Clone, Copy, Debug)]
pub enum ParameterNode {
    /// Argument must be resolved before the handler is called.
    Eager,
    /// Argument is passed as a thunk and may be executed by the handler.
    Lazy,
}

/// Conversion interface used by `args!` to parse typed handler inputs.
pub trait TryFromArgument: Sized {
    fn try_from_argument(a: &Argument) -> Result<Self, Signal>;
}

fn type_err(msg: &str, a: &Argument) -> Signal {
    Signal::Failure(RuntimeError::new(
        "T-CORE-000202",
        "InvalidArgumentRuntimeError",
        format!("{} but it was the arugment: {:?}", msg, a),
    ))
}

impl TryFromArgument for Value {
    fn try_from_argument(a: &Argument) -> Result<Self, Signal> {
        match a {
            Argument::Eval(v) => Ok(v.clone()),
            _ => Err(type_err("Expected evaluated value but got lazy thunk", a)),
        }
    }
}

impl TryFromArgument for NumberValue {
    fn try_from_argument(a: &Argument) -> Result<Self, Signal> {
        match a {
            Argument::Eval(Value {
                kind: Some(Kind::NumberValue(n)),
            }) => Ok(*n),
            _ => Err(type_err("Expected number", a)),
        }
    }
}

impl TryFromArgument for i64 {
    fn try_from_argument(a: &Argument) -> Result<Self, Signal> {
        match a {
            Argument::Eval(Value {
                kind: Some(Kind::NumberValue(n)),
            }) => number_to_i64_lossy(n).ok_or_else(|| type_err("Expected number", a)),
            _ => Err(type_err("Expected number", a)),
        }
    }
}

impl TryFromArgument for f64 {
    fn try_from_argument(a: &Argument) -> Result<Self, Signal> {
        match a {
            Argument::Eval(Value {
                kind: Some(Kind::NumberValue(n)),
            }) => number_to_f64(n).ok_or_else(|| type_err("Expected number", a)),
            _ => Err(type_err("Expected number", a)),
        }
    }
}

impl TryFromArgument for bool {
    fn try_from_argument(a: &Argument) -> Result<Self, Signal> {
        match a {
            Argument::Eval(Value {
                kind: Some(Kind::BoolValue(b)),
            }) => Ok(*b),
            _ => Err(type_err("Expected boolean", a)),
        }
    }
}

impl TryFromArgument for String {
    fn try_from_argument(a: &Argument) -> Result<Self, Signal> {
        match a {
            Argument::Eval(Value {
                kind: Some(Kind::StringValue(s)),
            }) => Ok(s.clone()),
            _ => Err(type_err("Expected string", a)),
        }
    }
}

impl TryFromArgument for Struct {
    fn try_from_argument(a: &Argument) -> Result<Self, Signal> {
        match a {
            Argument::Eval(Value {
                kind: Some(Kind::StructValue(s)),
            }) => Ok(s.clone()),
            _ => Err(type_err("Expected struct", a)),
        }
    }
}

impl TryFromArgument for ListValue {
    fn try_from_argument(a: &Argument) -> Result<Self, Signal> {
        match a {
            Argument::Eval(Value {
                kind: Some(Kind::ListValue(list)),
            }) => Ok(list.clone()),
            _ => Err(Signal::Failure(RuntimeError::new(
                "T-CORE-000202",
                "InvalidArgumentRuntimeError",
                format!("Expected array (ListValue) but it was: {:?}", a),
            ))),
        }
    }
}

impl From<Infallible> for RuntimeError {
    fn from(never: Infallible) -> Self {
        match never {}
    }
}
