//! gRPC client that reports flow execution results back to Aquila.
//!
//! Results are normalized (via `taurus_core::normalize`) before being sent so
//! every optional proto field Aquila reads is explicitly populated rather
//! than left `None`. Each request carries [`SAMPLED_METADATA_KEY`] so Aquila
//! only forwards sampled (full) results to Sagittarius, while still handing
//! every outcome to the action or test execution waiting on it.

use code0_flow::flow_service::{
    auth::get_authorization_metadata, retry::create_channel_with_retry,
};
use std::time::Duration;
use taurus_core::normalize::{normalize_node_execution_result, normalize_value, null_value};
use tonic::{Extensions, Request, metadata::MetadataValue, transport::Channel};
use tucana::{
    aquila::{ExecutionRequest, execution_service_client::ExecutionServiceClient},
    shared::{ExecutionResult, execution_result},
};

use crate::auth::aquila_jwt;
use crate::telemetry::errors;

/// gRPC metadata key telling Aquila whether this result was sampled
/// (`true`, carries input and node results and is forwarded to Sagittarius)
/// or not (`false`, outcome only).
pub const SAMPLED_METADATA_KEY: &str = "code0-sampled";

// tonic clients over `Channel` are cheap to clone (the channel itself is a
// multiplexed, Arc-backed HTTP/2 connection); cloning per concurrently
// executing flow is the intended usage pattern rather than sharing one
// client behind a lock.
#[derive(Clone)]
pub struct TaurusRuntimeExecutionService {
    channel: Channel,
    aquila_token: String,
}

impl TaurusRuntimeExecutionService {
    pub async fn from_url(
        aquila_url: String,
        aquila_token: String,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> Self {
        let channel =
            create_channel_with_retry("Aquila", aquila_url, connect_timeout, request_timeout).await;
        TaurusRuntimeExecutionService {
            channel,
            aquila_token,
        }
    }

    /// Reuse the multiplexed runtime connection and its timeouts. File calls
    /// authenticate independently of result sampling and action logon.
    pub fn file_service(&self) -> super::files::AquilaFiles {
        super::files::AquilaFiles::new(self.channel.clone(), self.aquila_token.clone())
    }

    pub async fn update_runtime_execution(
        &mut self,
        mut runtime_execution: ExecutionResult,
        sampled: bool,
    ) {
        log::info!(
            "Transmitting execution result to Aquila (execution_id={}, flow_id={}, node_results={}, sampled={})",
            runtime_execution.execution_identifier.as_str(),
            runtime_execution.flow_id,
            runtime_execution.node_execution_results.len(),
            sampled
        );

        normalize_execution_result(&mut runtime_execution);

        let mut metadata = get_authorization_metadata(&aquila_jwt(&self.aquila_token));
        metadata.insert(
            SAMPLED_METADATA_KEY,
            MetadataValue::from_static(if sampled { "true" } else { "false" }),
        );

        let request = Request::from_parts(
            metadata,
            Extensions::new(),
            ExecutionRequest {
                execution_result: Some(runtime_execution),
            },
        );

        match ExecutionServiceClient::new(self.channel.clone())
            .update(request)
            .await
        {
            Ok(response) => {
                log::info!(
                    "Transmitted Execution Result (success: {})",
                    response.into_inner().success
                );
            }
            Err(err) => {
                log::error!("Failed to update RuntimeExecution: {:?}", err);
                errors::record(
                    "transport",
                    "aquila.execution.update",
                    &err,
                    "service=runtime_execution",
                );
            }
        }
    }
}

fn normalize_execution_result(result: &mut ExecutionResult) {
    match &mut result.input {
        Some(input) => normalize_value(input),
        None => {
            result.input = Some(null_value());
        }
    }

    for node_result in &mut result.node_execution_results {
        normalize_node_execution_result(node_result);
    }

    match &mut result.result {
        Some(execution_result::Result::Success(value)) => normalize_value(value),
        Some(execution_result::Result::Error(error)) => {
            if let Some(details) = &mut error.details {
                for value in details.fields.values_mut() {
                    normalize_value(value);
                }
            }
        }
        None => {
            result.result = Some(execution_result::Result::Success(null_value()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use taurus_core::value::{raw_value_of, raw_value_result};
    use tucana::shared::{
        Error, ListValue, NodeExecutionResult, NodeValueExecutionResult, NumberValue, Struct,
        Value, node_execution_result, value::Kind,
    };

    #[test]
    fn normalize_execution_result_fills_missing_results_with_null_success() {
        let mut result = ExecutionResult {
            execution_identifier: "execution-id".to_string(),
            flow_id: 1,
            started_at: 1,
            finished_at: 2,
            input: None,
            node_execution_results: vec![NodeExecutionResult {
                started_at: 1,
                finished_at: 2,
                parameter_results: vec![NodeValueExecutionResult { value: None }],
                id: Some(node_execution_result::Id::NodeId(10)),
                result: None,
            }],
            result: None,
        };

        normalize_execution_result(&mut result);

        assert!(matches!(
            result.input.as_ref(),
            Some(Value {
                kind: Some(Kind::NullValue(_))
            })
        ));
        assert!(matches!(
            result.result.as_ref(),
            Some(execution_result::Result::Success(Value {
                kind: Some(Kind::NullValue(_))
            }))
        ));
        let Some(node_execution_result::Result::Success(node_success)) =
            result.node_execution_results[0].result.as_ref()
        else {
            panic!("expected normalized node success");
        };
        assert!(matches!(
            raw_value_of(node_success),
            Some(Value {
                kind: Some(Kind::NullValue(_))
            })
        ));
        assert!(matches!(
            raw_value_of(&result.node_execution_results[0].parameter_results[0]),
            Some(Value {
                kind: Some(Kind::NullValue(_))
            })
        ));
    }

    #[test]
    fn normalize_execution_result_recurses_into_child_values() {
        let mut fields = std::collections::HashMap::new();
        fields.insert(
            "list".to_string(),
            Value {
                kind: Some(Kind::ListValue(ListValue {
                    values: vec![
                        Value { kind: None },
                        Value {
                            kind: Some(Kind::NumberValue(NumberValue { number: None })),
                        },
                    ],
                })),
            },
        );
        let mut result = ExecutionResult {
            execution_identifier: "execution-id".to_string(),
            flow_id: 1,
            started_at: 1,
            finished_at: 2,
            input: Some(Value {
                kind: Some(Kind::StructValue(Struct { fields })),
            }),
            node_execution_results: vec![NodeExecutionResult {
                started_at: 1,
                finished_at: 2,
                parameter_results: vec![raw_value_result(Value { kind: None })],
                id: Some(node_execution_result::Id::NodeId(10)),
                result: Some(node_execution_result::Result::Error(Error {
                    details: Some(Struct {
                        fields: std::collections::HashMap::from([(
                            "empty".to_string(),
                            Value { kind: None },
                        )]),
                    }),
                    ..Default::default()
                })),
            }],
            result: Some(execution_result::Result::Success(Value { kind: None })),
        };

        normalize_execution_result(&mut result);

        assert!(matches!(
            result.result.as_ref(),
            Some(execution_result::Result::Success(Value {
                kind: Some(Kind::NullValue(_))
            }))
        ));
        assert!(matches!(
            raw_value_of(&result.node_execution_results[0].parameter_results[0]),
            Some(Value {
                kind: Some(Kind::NullValue(_))
            })
        ));
        let Some(Value {
            kind: Some(Kind::StructValue(input)),
        }) = result.input.as_ref()
        else {
            panic!("expected normalized struct input");
        };
        let Some(Value {
            kind: Some(Kind::ListValue(list)),
        }) = input.fields.get("list")
        else {
            panic!("expected normalized list field");
        };
        assert!(matches!(
            list.values[0].kind.as_ref(),
            Some(Kind::NullValue(_))
        ));
        assert!(matches!(
            list.values[1].kind.as_ref(),
            Some(Kind::NullValue(_))
        ));
        let Some(node_execution_result::Result::Error(error)) =
            result.node_execution_results[0].result.as_ref()
        else {
            panic!("expected node error result");
        };
        assert!(matches!(
            error
                .details
                .as_ref()
                .and_then(|details| details.fields.get("empty"))
                .and_then(|value| value.kind.as_ref()),
            Some(Kind::NullValue(_))
        ));
    }
}
