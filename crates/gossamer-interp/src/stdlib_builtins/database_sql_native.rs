#![allow(clippy::unnecessary_wraps)]
//! Interpreter-tier builtins for `std::database::sql` drivers written in
//! Gossamer (`sql::register_native`).
//!
//! The injected `sql::register_native` wraps a driver in an adapter and hands
//! over the closure that runs its ops. Here that closure becomes a host
//! dispatch in the runtime's one driver registry, so a connection is the same
//! handle whether bytecode or compiled code uses it, and every op runs through
//! `gossamer_runtime::c_abi::sql` as it does on the compiled tiers. The closure
//! runs on the interpreter active on the calling thread, or, on a thread the
//! program did not start (the blocking pool runs connection ops), on one of
//! that thread's own.

use std::sync::Arc;

use gossamer_runtime::c_abi::sql as sql_core;
use parking_lot::Mutex;

use crate::value::{
    ForeignThreadRunner, NativeCall, NativeDispatch, RuntimeError, RuntimeResult, Value,
};

/// A side-channel or op builtin, which needs no dispatch context.
type HelperFn = fn(&[Value]) -> RuntimeResult<Value>;

fn arg_str(args: &[Value], i: usize) -> String {
    args.get(i)
        .and_then(crate::builtins::as_str)
        .unwrap_or("")
        .to_string()
}

fn arg_i64(args: &[Value], i: usize) -> i64 {
    args.get(i)
        .and_then(crate::builtins::value_to_int)
        .unwrap_or(0)
}

fn arg_bytes(args: &[Value], i: usize) -> Vec<u8> {
    args.get(i).map(Value::bytes_or_empty).unwrap_or_default()
}

/// Runs `dispatch(op, h)` for the runtime on whatever thread asked: on the
/// interpreter running there, or else on one `runner` builds for the thread.
/// A fault leaves its report as the op's error message.
fn run_dispatch(dispatch: &Value, runner: Option<&ForeignThreadRunner>, op: i64, h: i64) -> i64 {
    let args = vec![Value::Int(op), Value::Int(h)];
    let outcome = match crate::vm::call_value_on_running_vm(dispatch, args.clone()) {
        Some(outcome) => outcome,
        None => match runner {
            Some(runner) => {
                #[cfg(not(target_arch = "wasm32"))]
                gossamer_runtime::c_abi::ffi::attach_foreign_thread();
                let run = std::panic::AssertUnwindSafe(|| runner(dispatch, args));
                std::panic::catch_unwind(run).unwrap_or_else(|_| {
                    Err(RuntimeError::Panic(
                        "the driver failed inside the interpreter".to_string(),
                    ))
                })
            }
            None => Err(RuntimeError::Panic(
                "no interpreter can run the driver on this thread".to_string(),
            )),
        },
    };
    match outcome {
        Ok(Value::Int(n)) => n,
        Ok(_) => 0,
        // A `process::exit` inside the driver, or a stack it overflowed,
        // ends the program as it would anywhere else.
        Err(fault @ RuntimeError::StackOverflow(_))
            if gossamer_runtime::platform::CAN_END_PROCESS =>
        {
            crate::flush_runtime_stdout();
            eprintln!("{fault}");
            std::process::exit(101);
        }
        Err(RuntimeError::Exit(code)) if gossamer_runtime::platform::CAN_END_PROCESS => {
            crate::flush_runtime_stdout();
            crate::run_exit_hooks();
            std::process::exit(code);
        }
        // Any other fault is the op's error, as on the compiled tiers.
        Err(fault) => {
            let text = match &fault {
                RuntimeError::Panic(message) => format!("panic: {message}"),
                other => other.report_text(),
            };
            sql_core::native_set_error(h, &text);
            -1
        }
    }
}

/// `__gos_sql_register_dispatch_raw(name, dispatch)`, which the injected
/// `sql::register_native` calls with the closure that runs a driver's ops.
fn register_dispatch(dispatch: &mut dyn NativeDispatch, args: &[Value]) -> RuntimeResult<Value> {
    let name = arg_str(args, 0);
    let callee = Mutex::new(args.get(1).cloned().unwrap_or(Value::Unit));
    let runner = dispatch.foreign_thread_runner();
    sql_core::register_host_driver(
        &name,
        Arc::new(move |op: i64, h: i64| {
            let callee = callee.lock().clone();
            run_dispatch(&callee, runner.as_ref(), op, h)
        }),
    );
    Ok(Value::Unit)
}

/// The builtins that need the calling interpreter.
pub(crate) fn native_dispatch_builtins() -> Vec<(&'static str, NativeCall)> {
    vec![("__gos_sql_register_dispatch_raw", register_dispatch)]
}

/// The driver side-channel helpers and the connection, statement, result-set,
/// and transaction ops, each the runtime call the compiled tiers' shim makes.
pub(crate) fn native_helper_builtins() -> Vec<(&'static str, HelperFn)> {
    vec![
        ("__gos_sql_open_raw", op_open),
        ("__gos_sql_conn_prepare_raw", op_conn_prepare),
        ("__gos_sql_conn_begin_raw", op_conn_begin),
        ("__gos_sql_conn_begin_with_raw", op_conn_begin_with),
        ("__gos_sql_conn_ping_raw", op_conn_ping),
        (
            "__gos_sql_conn_set_busy_timeout_raw",
            op_conn_set_busy_timeout,
        ),
        ("__gos_sql_conn_interrupt_raw", op_conn_interrupt),
        ("__gos_sql_conn_close_raw", op_conn_close),
        ("__gos_sql_conn_execute_raw", op_conn_execute),
        ("__gos_sql_conn_query_raw", op_conn_query),
        ("__gos_sql_conn_copy_in_raw", op_conn_copy_in),
        ("__gos_sql_conn_copy_out_run_raw", op_conn_copy_out_run),
        ("__gos_sql_conn_listen_raw", op_conn_listen),
        ("__gos_sql_conn_unlisten_raw", op_conn_unlisten),
        (
            "__gos_sql_conn_poll_notification_raw",
            op_conn_poll_notification,
        ),
        ("__gos_sql_rows_next_row_raw", op_rows_next),
        ("__gos_sql_rows_close_raw", op_rows_close),
        ("__gos_sql_rows_columns_raw", op_rows_columns),
        ("__gos_sql_stmt_execute_raw", op_stmt_execute),
        ("__gos_sql_stmt_query_raw", op_stmt_query),
        ("__gos_sql_stmt_close_raw", op_stmt_close),
        ("__gos_sql_tx_commit_raw", op_tx_commit),
        ("__gos_sql_tx_rollback_raw", op_tx_rollback),
        ("__gos_sql_tx_execute_raw", op_tx_execute),
        ("__gos_sql_tx_execute_params_raw", op_tx_execute_params),
        ("__gos_sql_tx_query_params_raw", op_tx_query_params),
        ("__gos_sql_tx_savepoint_raw", op_tx_savepoint),
        (
            "__gos_sql_tx_release_savepoint_raw",
            op_tx_release_savepoint,
        ),
        (
            "__gos_sql_tx_rollback_to_savepoint_raw",
            op_tx_rollback_to_savepoint,
        ),
        ("__gos_sql_native_url", helper_url),
        ("__gos_sql_native_sql", helper_sql),
        ("__gos_sql_native_parent", helper_parent),
        ("__gos_sql_native_out_handle", helper_out_handle),
        ("__gos_sql_native_iso", helper_iso),
        ("__gos_sql_native_timeout", helper_timeout),
        ("__gos_sql_native_channel", helper_channel),
        ("__gos_sql_native_param_count", helper_param_count),
        ("__gos_sql_native_param", helper_param),
        ("__gos_sql_native_data", helper_data),
        ("__gos_sql_native_push_column", helper_push_column),
        ("__gos_sql_native_push_value", helper_push_value),
        ("__gos_sql_native_row_ready", helper_row_ready),
        ("__gos_sql_native_set_error", helper_set_error),
        ("__gos_sql_native_emit_bytes", helper_emit_bytes),
        ("__gos_sql_native_set_notification", helper_set_notification),
        (
            "__gos_sql_native_set_last_insert_id",
            helper_set_last_insert_id,
        ),
        (
            "__gos_sql_conn_has_last_insert_id_raw",
            helper_conn_has_last_insert_id,
        ),
        (
            "__gos_sql_conn_last_insert_id_raw",
            helper_conn_last_insert_id,
        ),
        (
            "__gos_sql_tx_has_last_insert_id_raw",
            helper_tx_has_last_insert_id,
        ),
        ("__gos_sql_tx_last_insert_id_raw", helper_tx_last_insert_id),
        ("__gos_sql_native_value_null", helper_value_null),
        ("__gos_sql_native_value_bool", helper_value_bool),
        ("__gos_sql_native_value_int", helper_value_int),
        ("__gos_sql_native_value_float", helper_value_float),
        ("__gos_sql_native_value_text", helper_value_text),
        ("__gos_sql_native_value_blob", helper_value_blob),
        ("__gos_sql_native_value_kind", helper_value_kind),
        ("__gos_sql_native_value_int_of", helper_value_int_of),
        ("__gos_sql_native_value_float_of", helper_value_float_of),
        ("__gos_sql_native_value_text_of", helper_value_text_of),
        ("__gos_sql_native_value_blob_of", helper_value_blob_of),
    ]
}

fn int(n: i64) -> RuntimeResult<Value> {
    Ok(Value::Int(n))
}

fn op_open(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_open_handle(
        &arg_str(args, 0),
        &arg_str(args, 1),
    ))
}

fn op_conn_prepare(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_conn_prepare(
        arg_i64(args, 0),
        &arg_str(args, 1),
    ))
}

fn op_conn_begin(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_conn_begin(arg_i64(args, 0)))
}

fn op_conn_begin_with(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_conn_begin_with(
        arg_i64(args, 0),
        arg_i64(args, 1),
    ))
}

fn op_conn_ping(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_conn_ping(arg_i64(args, 0)))
}

fn op_conn_set_busy_timeout(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_conn_set_busy_timeout(
        arg_i64(args, 0),
        arg_i64(args, 1),
    ))
}

fn op_conn_interrupt(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_conn_interrupt(arg_i64(args, 0)))
}

fn op_conn_close(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_conn_close(arg_i64(args, 0)))
}

fn op_conn_execute(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_conn_execute_params(
        arg_i64(args, 0),
        &arg_str(args, 1),
        arg_i64(args, 2),
    ))
}

fn op_conn_query(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_conn_query_params(
        arg_i64(args, 0),
        &arg_str(args, 1),
        arg_i64(args, 2),
    ))
}

fn op_conn_copy_in(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_conn_copy_in(
        arg_i64(args, 0),
        &arg_str(args, 1),
        &arg_bytes(args, 2),
    ))
}

fn op_conn_copy_out_run(args: &[Value]) -> RuntimeResult<Value> {
    let conn = arg_i64(args, 0);
    int(match sql_core::sql_conn_copy_out(conn, &arg_str(args, 1)) {
        Some(bytes) => {
            let n = bytes.len() as i64;
            sql_core::sql_copy_out_store(conn, bytes);
            n
        }
        None => -1,
    })
}

fn op_conn_listen(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_conn_listen(
        arg_i64(args, 0),
        &arg_str(args, 1),
    ))
}

fn op_conn_unlisten(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_conn_unlisten(
        arg_i64(args, 0),
        &arg_str(args, 1),
    ))
}

fn op_conn_poll_notification(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_conn_poll_notification(
        arg_i64(args, 0),
        arg_i64(args, 1),
    ))
}

fn op_rows_next(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_rows_next_row(arg_i64(args, 0)))
}

fn op_rows_close(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_rows_close(arg_i64(args, 0)))
}

fn op_rows_columns(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::String(
        sql_core::sql_rows_columns_joined(arg_i64(args, 0)).into(),
    ))
}

fn op_stmt_execute(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_stmt_execute(
        arg_i64(args, 0),
        arg_i64(args, 1),
    ))
}

fn op_stmt_query(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_stmt_query(arg_i64(args, 0), arg_i64(args, 1)))
}

fn op_stmt_close(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_stmt_close(arg_i64(args, 0)))
}

fn op_tx_commit(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_tx_commit(arg_i64(args, 0)))
}

fn op_tx_rollback(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_tx_rollback(arg_i64(args, 0)))
}

fn op_tx_execute(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_tx_execute(
        arg_i64(args, 0),
        &arg_str(args, 1),
    ))
}

fn op_tx_execute_params(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_tx_execute_params(
        arg_i64(args, 0),
        &arg_str(args, 1),
        arg_i64(args, 2),
    ))
}

fn op_tx_query_params(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_tx_query_params(
        arg_i64(args, 0),
        &arg_str(args, 1),
        arg_i64(args, 2),
    ))
}

fn op_tx_savepoint(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_tx_savepoint(
        arg_i64(args, 0),
        &arg_str(args, 1),
    ))
}

fn op_tx_release_savepoint(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_tx_release_savepoint(
        arg_i64(args, 0),
        &arg_str(args, 1),
    ))
}

fn op_tx_rollback_to_savepoint(args: &[Value]) -> RuntimeResult<Value> {
    int(sql_core::sql_tx_rollback_to_savepoint(
        arg_i64(args, 0),
        &arg_str(args, 1),
    ))
}

fn helper_url(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::String(sql_core::native_url(arg_i64(args, 0)).into()))
}

fn helper_sql(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::String(sql_core::native_sql(arg_i64(args, 0)).into()))
}

fn helper_parent(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::Int(sql_core::native_parent(arg_i64(args, 0))))
}

fn helper_out_handle(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::Int(sql_core::native_out_handle(arg_i64(args, 0))))
}

fn helper_iso(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::Int(sql_core::native_iso(arg_i64(args, 0))))
}

fn helper_timeout(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::Int(sql_core::native_timeout(arg_i64(args, 0))))
}

fn helper_channel(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::String(
        sql_core::native_channel(arg_i64(args, 0)).into(),
    ))
}

fn helper_param_count(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::Int(sql_core::native_param_count(arg_i64(args, 0))))
}

fn helper_param(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::Int(sql_core::native_param(
        arg_i64(args, 0),
        arg_i64(args, 1),
    )))
}

fn helper_data(args: &[Value]) -> RuntimeResult<Value> {
    let bytes = sql_core::native_data(arg_i64(args, 0));
    Ok(Value::Array(Arc::new(
        bytes
            .into_iter()
            .map(|b| Value::Int(i64::from(b)))
            .collect(),
    )))
}

fn helper_push_column(args: &[Value]) -> RuntimeResult<Value> {
    sql_core::native_push_column(arg_i64(args, 0), &arg_str(args, 1));
    Ok(Value::Unit)
}

fn helper_push_value(args: &[Value]) -> RuntimeResult<Value> {
    sql_core::native_push_value(arg_i64(args, 0), arg_i64(args, 1));
    Ok(Value::Unit)
}

fn helper_row_ready(args: &[Value]) -> RuntimeResult<Value> {
    sql_core::native_row_ready(arg_i64(args, 0));
    Ok(Value::Unit)
}

fn helper_set_error(args: &[Value]) -> RuntimeResult<Value> {
    sql_core::native_set_error(arg_i64(args, 0), &arg_str(args, 1));
    Ok(Value::Unit)
}

fn helper_emit_bytes(args: &[Value]) -> RuntimeResult<Value> {
    sql_core::native_emit_bytes(arg_i64(args, 0), &arg_bytes(args, 1));
    Ok(Value::Unit)
}

fn helper_set_notification(args: &[Value]) -> RuntimeResult<Value> {
    sql_core::native_set_notification(
        arg_i64(args, 0),
        &arg_str(args, 1),
        &arg_str(args, 2),
        arg_i64(args, 3),
    );
    Ok(Value::Unit)
}

fn helper_set_last_insert_id(args: &[Value]) -> RuntimeResult<Value> {
    sql_core::native_set_last_insert_id(arg_i64(args, 0), arg_i64(args, 1));
    Ok(Value::Unit)
}

fn helper_conn_has_last_insert_id(args: &[Value]) -> RuntimeResult<Value> {
    let id = sql_core::sql_conn_last_insert_id(arg_i64(args, 0));
    Ok(Value::Int(i64::from(id.is_some())))
}

fn helper_conn_last_insert_id(args: &[Value]) -> RuntimeResult<Value> {
    let id = sql_core::sql_conn_last_insert_id(arg_i64(args, 0));
    Ok(Value::Int(id.unwrap_or(0)))
}

fn helper_tx_has_last_insert_id(args: &[Value]) -> RuntimeResult<Value> {
    let id = sql_core::sql_tx_last_insert_id(arg_i64(args, 0));
    Ok(Value::Int(i64::from(id.is_some())))
}

fn helper_tx_last_insert_id(args: &[Value]) -> RuntimeResult<Value> {
    let id = sql_core::sql_tx_last_insert_id(arg_i64(args, 0));
    Ok(Value::Int(id.unwrap_or(0)))
}

fn helper_value_null(_args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::Int(sql_core::native_value_null()))
}

fn helper_value_bool(args: &[Value]) -> RuntimeResult<Value> {
    // The wrapper hands over a Gossamer `bool`.
    let truth = match args.first() {
        Some(Value::Bool(b)) => *b,
        _ => arg_i64(args, 0) != 0,
    };
    Ok(Value::Int(sql_core::native_value_bool(truth)))
}

fn helper_value_int(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::Int(sql_core::native_value_int(arg_i64(args, 0))))
}

fn helper_value_float(args: &[Value]) -> RuntimeResult<Value> {
    let f = match args.first() {
        Some(Value::Float(f)) => *f,
        other => other
            .and_then(crate::builtins::value_to_int)
            .map_or(0.0, |n| n as f64),
    };
    Ok(Value::Int(sql_core::native_value_float(f)))
}

fn helper_value_text(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::Int(sql_core::native_value_text(&arg_str(args, 0))))
}

fn helper_value_blob(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::Int(sql_core::native_value_blob(&arg_bytes(args, 0))))
}

fn helper_value_kind(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::Int(sql_core::native_value_kind(arg_i64(args, 0))))
}

fn helper_value_int_of(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::Int(sql_core::native_value_int_of(arg_i64(args, 0))))
}

fn helper_value_float_of(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::Float(sql_core::native_value_float_of(arg_i64(
        args, 0,
    ))))
}

fn helper_value_text_of(args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::String(
        sql_core::native_value_text_of(arg_i64(args, 0)).into(),
    ))
}

fn helper_value_blob_of(args: &[Value]) -> RuntimeResult<Value> {
    let bytes = sql_core::native_value_blob_of(arg_i64(args, 0));
    Ok(Value::Array(Arc::new(
        bytes
            .into_iter()
            .map(|b| Value::Int(i64::from(b)))
            .collect(),
    )))
}
