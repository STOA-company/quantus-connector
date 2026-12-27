//! Central `tools/call` enforcement gate and router across all 11 read-only tools.
use qb_types::time::{Clock, Deadline, UtcInstant};
use serde_json::{Map, Value};

use crate::{
    core::ReadOnly,
    mcp::{
        policy::{
            is_forbidden_write_tool, load_active_policy, reject_forbidden_argument_keys,
            McpPolicyPort, McpPolicySnapshot, McpReadMode,
        },
        protocol::McpRpcError,
        tools::is_registered_read_tool,
        tools_args::opt_str,
        tools_multi::{call_aggregate_balance, call_compare_prices},
        tools_orders::call_list_orders,
        tools_portfolio::{call_get_executions, call_get_portfolio_summary},
        tools_positions::call_get_positions,
        tools_read::{
            call_get_balance, call_get_capabilities, call_get_order_book, call_get_quote,
        },
        tools_read_rules::call_get_rules,
    },
    Broker,
};

pub(crate) struct DispatchCtx<'a, C: Clock + ?Sized> {
    pub(crate) broker: &'a Broker<ReadOnly>,
    pub(crate) policy: &'a McpPolicySnapshot,
    pub(crate) default_mode: McpReadMode,
    pub(crate) now: UtcInstant,
    pub(crate) clock: &'a C,
    pub(crate) deadline: Deadline,
}

/// Enforces write-tool refusal, forbidden argument key blocking, and live policy verification on
/// every `tools/call` before invoking any `&Broker<ReadOnly>` read method.
pub(crate) async fn dispatch_tool_call<P, C>(
    broker: &Broker<ReadOnly>,
    policy: &P,
    default_mode: McpReadMode,
    params: Option<&Value>,
    clock: &C,
    deadline: Deadline,
) -> Result<Value, McpRpcError>
where
    P: McpPolicyPort + ?Sized,
    C: Clock + ?Sized,
{
    let (tool_name, args_obj) = extract_tool_call_params(params)?;
    if is_forbidden_write_tool(&tool_name) {
        return Err(McpRpcError::write_forbidden("read_only_write_forbidden"));
    }
    if !is_registered_read_tool(&tool_name) {
        return Err(McpRpcError::method_not_found("mcp_unknown_tool"));
    }
    let args_value = Value::Object(args_obj.clone());
    reject_forbidden_argument_keys(&args_value)?;
    let _ = McpReadMode::parse_optional(opt_str(&args_obj, "mode")?, default_mode)?;
    let (active_policy, now) = load_active_policy(policy, clock)?;

    let ctx = DispatchCtx {
        broker,
        policy: &active_policy,
        default_mode,
        now,
        clock,
        deadline,
    };
    route_authorized_tool(&ctx, &tool_name, &args_obj).await
}

async fn route_authorized_tool<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    tool_name: &str,
    args: &Map<String, Value>,
) -> Result<Value, McpRpcError> {
    match tool_name {
        "get_capabilities" => call_get_capabilities(ctx, args),
        "get_quote" => Box::pin(call_get_quote(ctx, args)).await,
        "get_order_book" => Box::pin(call_get_order_book(ctx, args)).await,
        "get_balance" => Box::pin(call_get_balance(ctx, args)).await,
        "get_positions" => Box::pin(call_get_positions(ctx, args)).await,
        "list_orders" => Box::pin(call_list_orders(ctx, args)).await,
        "get_executions" => Box::pin(call_get_executions(ctx, args)).await,
        "get_rules" => Box::pin(call_get_rules(ctx, args)).await,
        "get_portfolio_summary" => Box::pin(call_get_portfolio_summary(ctx, args)).await,
        "compare_prices" => Box::pin(call_compare_prices(ctx, args)).await,
        "aggregate_balance" => Box::pin(call_aggregate_balance(ctx, args)).await,
        _ => Err(McpRpcError::method_not_found("mcp_unknown_tool")),
    }
}

fn extract_tool_call_params(
    params: Option<&Value>,
) -> Result<(String, Map<String, Value>), McpRpcError> {
    let Some(obj) = params.and_then(Value::as_object) else {
        return Err(McpRpcError::invalid_params("mcp_params_must_be_object"));
    };
    let Some(name) = obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Err(McpRpcError::invalid_params("mcp_missing_tool_name"));
    };
    let args = match obj.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return Err(McpRpcError::invalid_params(
                "mcp_tool_arguments_must_be_object",
            ));
        }
    };
    Ok((name.to_owned(), args))
}
